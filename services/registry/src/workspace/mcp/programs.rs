//! Registration of an AI program before a person signs in with it (OAuth 2.0 Dynamic Client
//! Registration, RFC 7591). The proxy sends Keycloak's own registration address here: Keycloak
//! would check a program's home page instead of only where the code goes, and would give new
//! clients the realm's scope for API accesses.
//!
//! Anyone who reaches the installation may call this, so it grants nothing: the client is
//! public, its codes go only to the person's own computer, and a person must still sign in and
//! agree.
use super::{Mcp, Service};
use crate::access::keycloak::MCP;
use axum::{
    Json,
    extract::{Request, State},
    http::{StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, sync::Arc};

const PER_MINUTE: u32 = 10;
/// Registered programs of the whole installation.
const MAXIMUM: u64 = 200;
const MAX_NAME_CHARS: usize = 60;

#[derive(Deserialize)]
struct Metadata {
    #[serde(default)]
    client_name: Option<String>,
    redirect_uris: Vec<String>,
}

fn refuse(status: StatusCode, error: &str, description: &str) -> Response {
    let body = json!({"error": error, "error_description": description});
    (status, Json(body)).into_response()
}

/// The name as people see it when they agree: what the program says of itself, without
/// anything a page could read as markup or as a message key.
fn name(given: Option<&str>) -> String {
    let name: String = given
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_alphanumeric() || " -_.+()".contains(*c))
        .take(MAX_NAME_CHARS)
        .collect();
    let name = name.trim();
    if name.is_empty() {
        "Unnamed program".into()
    } else {
        name.into()
    }
}

/// A redirect to the person's own computer, without its port: a program may listen on another
/// one each time (RFC 8252, section 7.3), and Keycloak then accepts any.
fn loopback(uri: &str) -> Option<String> {
    let parsed: Uri = uri.parse().ok()?;
    let host = parsed
        .host()
        .filter(|host| matches!(*host, "127.0.0.1" | "localhost"))?;
    let path = parsed.path();
    let plain = parsed.scheme_str() == Some("http")
        && !parsed.authority()?.as_str().contains('@')
        && parsed.query().is_none()
        && !uri.contains(['#', '*'])
        && path.len() <= 200;
    plain.then(|| format!("http://{host}{path}"))
}

/// The same program gets the same client again, so repeated registrations add nothing.
fn client_id(name: &str, redirects: &BTreeSet<String>) -> String {
    let mut digest = Sha256::new();
    digest.update(name);
    for uri in redirects {
        digest.update([0]);
        digest.update(uri);
    }
    format!("mcp-{}", &hex::encode(digest.finalize())[..32])
}

pub(super) async fn register(
    State((mcp, _)): State<(Arc<Mcp>, Service)>,
    request: Request,
) -> Response {
    if !mcp.registrations.allow((), PER_MINUTE) {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    match mcp.store.anywhere().await {
        Ok(true) => {}
        Ok(false) => {
            return refuse(
                StatusCode::FORBIDDEN,
                "access_denied",
                "Reading with an AI program is switched off here.",
            );
        }
        Err(status) => return status.into_response(),
    }
    let Ok(metadata) = crate::request_json::<Metadata>(request).await else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "The client metadata is not valid.",
        );
    };
    // Redirects elsewhere are left out rather than refused: programs register all they know.
    let accepted: Vec<&String> = metadata
        .redirect_uris
        .iter()
        .take(10)
        .filter(|uri| loopback(uri).is_some())
        .collect();
    let redirects: BTreeSet<String> = accepted.iter().filter_map(|uri| loopback(uri)).collect();
    if redirects.is_empty() {
        return refuse(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "Only programs on the person's own computer can connect: http://127.0.0.1 or \
             http://localhost.",
        );
    }
    let name = name(metadata.client_name.as_deref());
    let id = client_id(&name, &redirects);
    let keycloak = mcp.access.keycloak();
    let known = match mcp.store.known(&id).await {
        Ok(known) => known,
        Err(status) => return status.into_response(),
    };
    if !known {
        for unused in mcp.store.unused().await.unwrap_or_default() {
            if keycloak.delete_program(&unused).await
                != Err(crate::access::keycloak::Failure::Unavailable)
            {
                let _ = mcp.store.remove(&unused).await;
            }
        }
        if mcp.store.count().await.is_none_or(|count| count >= MAXIMUM) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }
    // Also for a known program: its client may have been removed in Keycloak.
    let uris: Vec<String> = redirects.into_iter().collect();
    if keycloak.create_program(&id, &name, &uris).await.is_err() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if !known {
        if mcp.store.add(&id, &name).await.is_err() {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        tracing::info!(
            event = "mcp_program_registered",
            client = id,
            program = name
        );
    }
    let body = json!({
        "client_id": id,
        "client_name": name,
        "redirect_uris": accepted,
        "application_type": "native",
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        "scope": format!("{MCP} offline_access"),
    });
    (StatusCode::CREATED, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_redirects_are_accepted() {
        for (uri, kept) in [
            (
                "http://127.0.0.1:19876/mcp/oauth/callback",
                "http://127.0.0.1/mcp/oauth/callback",
            ),
            ("http://localhost:3000/cb", "http://localhost/cb"),
            ("http://127.0.0.1/", "http://127.0.0.1/"),
        ] {
            assert_eq!(loopback(uri).as_deref(), Some(kept));
        }
        for uri in [
            "https://evil.example/cb",
            "http://127.0.0.1.evil.example/cb",
            "http://127.0.0.1@evil.example/cb",
            "http://user@127.0.0.1/cb",
            "http://localhost.evil.example/",
            "https://localhost/cb",
            "http://127.0.0.1/*",
            "http://127.0.0.1/cb#x",
            "http://127.0.0.1/cb?next=x",
            "app://callback",
            "javascript:alert(1)",
            "",
        ] {
            assert_eq!(loopback(uri), None, "{uri}");
        }
    }

    #[test]
    fn a_name_is_plain_text() {
        assert_eq!(name(Some(" Mein Programm 2 ")), "Mein Programm 2");
        assert_eq!(name(Some("${a}<b>x</b>\u{202e}")), "abxb");
        assert_eq!(name(Some("\n")), "Unnamed program");
        assert_eq!(name(None), "Unnamed program");
        assert_eq!(name(Some(&"x".repeat(100))).len(), MAX_NAME_CHARS);
    }

    #[test]
    fn the_same_program_is_the_same_client() {
        let uris = |list: &[&str]| list.iter().filter_map(|uri| loopback(uri)).collect();
        let one = client_id("a", &uris(&["http://127.0.0.1:1/cb"]));
        assert_eq!(one, client_id("a", &uris(&["http://127.0.0.1:2/cb"])));
        assert_ne!(one, client_id("b", &uris(&["http://127.0.0.1:1/cb"])));
        assert_ne!(one, client_id("a", &uris(&["http://localhost:1/cb"])));
        assert_eq!(one.len(), 36);
    }
}
