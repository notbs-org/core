//! Take the letterhead from the Master Data company profile when a document is issued.
//!
//! Sales reads the current profile with the caller's own credentials and keeps one copy per
//! profile revision. The issued document records only the revision, so every print renders the
//! letterhead it was issued with, even after the profile changed or while Master Data is down.
use crate::domain::{Address, Customer, Letterhead};
use crate::store::Store;
use axum::http::{HeaderMap, StatusCode, header};
use nabs_identity::Scope;
use nabs_owner_http::{Method, Request, Scope as OwnerScope, hyper_transport::Peer};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

const MASTER_DATA: (&str, &str) = ("master-data:8080", "master-data");
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PROFILE_BYTES: usize = 64 * 1024;
const MAX_LOGO_BYTES: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
struct Profile {
    #[serde(flatten)]
    letterhead: Letterhead,
    #[serde(default)]
    logo: Option<Value>,
}

/// The current profile revision, kept for printing; `None` when no profile is set up.
pub(crate) async fn current(
    headers: &HeaderMap,
    scope: Scope,
    store: &Store,
) -> Result<Option<u32>, StatusCode> {
    current_from(MASTER_DATA, headers, scope, store).await
}

/// What Sales asks the profile about the company itself.
#[derive(Deserialize)]
struct Company {
    #[serde(default)]
    prices_include_vat: bool,
    legal_name: String,
    address: Address,
}

/// Whether the company's sales prices include VAT now; net without a profile.
pub(crate) async fn prices_include_vat(
    headers: &HeaderMap,
    scope: Scope,
) -> Result<bool, StatusCode> {
    let company = company(headers, scope).await?;
    Ok(company.is_some_and(|company| company.prices_include_vat))
}

/// The country the company sells from, as its profile has it.
pub(crate) async fn country(
    headers: &HeaderMap,
    scope: Scope,
) -> Result<Option<String>, StatusCode> {
    Ok((company(headers, scope).await?).map(|company| company.address.country().to_owned()))
}

/// The company as the customer of its own project; `None` without a profile.
pub(crate) async fn own_customer(
    headers: &HeaderMap,
    scope: Scope,
) -> Result<Option<Customer>, StatusCode> {
    let company = company(headers, scope).await?;
    Ok(company.map(|own| Customer::itself(scope.organization, own.legal_name, own.address)))
}

async fn company(headers: &HeaderMap, scope: Scope) -> Result<Option<Company>, StatusCode> {
    let (address, host) = MASTER_DATA;
    let bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let reply = Peer::new(address, host, TIMEOUT)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .send(
            bearer,
            OwnerScope {
                tenant_id: scope.tenant,
                organization_id: scope.organization,
            },
            Request {
                method: Method::Get,
                path: "/v1/company-profile".into(),
                query: None,
                body: None,
            },
            MAX_PROFILE_BYTES,
            &[200],
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    match reply.response.status {
        200 => reply
            .decode_no_store_json(MAX_PROFILE_BYTES)
            .map(Some)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE),
        404 => Ok(None),
        status => Err(denied(status)),
    }
}

async fn current_from(
    (address, host): (&str, &str),
    headers: &HeaderMap,
    scope: Scope,
    store: &Store,
) -> Result<Option<u32>, StatusCode> {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let peer = Peer::new(address, host, TIMEOUT).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let owner = OwnerScope {
        tenant_id: scope.tenant,
        organization_id: scope.organization,
    };
    let get = |path: &str, query| Request {
        method: Method::Get,
        path: path.to_owned(),
        query,
        body: None,
    };
    let reply = peer
        .send(
            bearer,
            owner,
            get("/v1/company-profile", None),
            MAX_PROFILE_BYTES,
            &[200],
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let profile: Profile = match reply.response.status {
        200 => reply
            .decode_no_store_json(MAX_PROFILE_BYTES)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        404 => return Ok(None),
        status => return Err(denied(status)),
    };
    let revision = profile.letterhead.revision;
    if store
        .has_letterhead(scope, revision)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        return Ok(Some(revision));
    }
    let mut letterhead = profile.letterhead;
    if profile.logo.is_some_and(|logo| !logo.is_null()) {
        let query = json!({ "revision": revision });
        let reply = peer
            .send(
                bearer,
                owner,
                get("/v1/company-profile/logo", Some(query)),
                MAX_LOGO_BYTES,
                &[200],
            )
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        // 409: the profile changed in between; the caller retries the whole command.
        match reply.response.status {
            200 if !reply.response.body.is_empty() => letterhead.logo = Some(reply.response.body),
            status => return Err(denied(status)),
        }
    }
    store
        .keep_letterhead(scope, letterhead)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Some(revision))
}

fn denied(status: u16) -> StatusCode {
    match status {
        401 => StatusCode::UNAUTHORIZED,
        403 => StatusCode::FORBIDDEN,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}
