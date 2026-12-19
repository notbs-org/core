//! Test-only identity: a fixed signed token and an `Auth` granting it chosen permissions.
use axum::http::{HeaderMap, HeaderValue, header};
use nabs_identity::{Auth, ORGANIZATION_HEADER, Scope, TENANT_HEADER};
use serde_json::json;
use std::fs;
use uuid::Uuid;

#[path = "../../../tests/integration/receipt_identity.rs"]
mod receipt_identity;
use receipt_identity::{AUDIENCE, BEARER, ISSUER, JWKS, SUBJECT};

pub(crate) fn fixture_auth(scope: Scope, audience: Option<&str>, permissions: &[&str]) -> Auth {
    let folder = std::env::temp_dir().join(format!("inventory-owned-auth-{}", Uuid::new_v4()));
    fs::create_dir(&folder).unwrap();
    let policy = folder.join("policy.json");
    let jwks = folder.join("jwks.json");
    let config = json!({
        "issuer": ISSUER,
        "audience": audience.unwrap_or(AUDIENCE),
        "principals": {(SUBJECT): {
            "actor_id": scope.actor,
            "grants": [{
                "tenant_id": scope.tenant, "organization_id": scope.organization,
                "permissions": permissions,
            }]
        }}
    });
    fs::write(&policy, config.to_string()).unwrap();
    fs::write(&jwks, JWKS).unwrap();
    let auth = Auth::load(policy.to_str().unwrap(), jwks.to_str().unwrap());
    fs::remove_file(policy).unwrap();
    fs::remove_file(jwks).unwrap();
    fs::remove_dir(folder).unwrap();
    auth.unwrap()
}

pub(crate) fn fixture_headers(scope: Scope) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, HeaderValue::from_static(BEARER));
    headers.insert(TENANT_HEADER, scope.tenant.to_string().parse().unwrap());
    headers.insert(
        ORGANIZATION_HEADER,
        scope.organization.to_string().parse().unwrap(),
    );
    headers
}
