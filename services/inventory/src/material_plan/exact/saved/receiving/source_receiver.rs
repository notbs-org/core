//! The receiving caller for the exact receipt rehearsal: a verified Inventory scope and the
//! bearer it forwards to the Procurement owner.

use crate::owner_http;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use nabs_identity::{Auth, ORGANIZATION_HEADER, Scope, TENANT_HEADER};
use nabs_owner_http::{Method, Request, Scope as OwnerScope};
use uuid::Uuid;

const POST_PERMISSION: &str = "inventory.purchase-receipt.post";
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

pub(super) struct SourceReceiver {
    identity: Scope,
    bearer: HeaderValue,
}

impl SourceReceiver {
    pub(super) fn verify(auth: &Auth, incoming: &HeaderMap) -> Result<Self, StatusCode> {
        let identity = crate::query::authorize(auth, incoming, POST_PERMISSION)?;
        for (header, id) in [
            (TENANT_HEADER, identity.tenant),
            (ORGANIZATION_HEADER, identity.organization),
        ] {
            if id.is_nil()
                || incoming.get(header).and_then(|value| value.to_str().ok())
                    != Some(id.to_string().as_str())
            {
                return Err(StatusCode::BAD_REQUEST);
            }
        }
        if identity.actor.is_nil() {
            return Err(StatusCode::FORBIDDEN);
        }
        let mut bearer = incoming
            .get(header::AUTHORIZATION)
            .ok_or(StatusCode::UNAUTHORIZED)?
            .clone();
        bearer.set_sensitive(true);
        Ok(Self { identity, bearer })
    }

    pub(super) fn scope(&self) -> Scope {
        self.identity
    }

    pub(super) async fn fetch_exact(
        &self,
        port: u16,
        order: Uuid,
    ) -> Result<axum::body::Bytes, StatusCode> {
        if order.is_nil() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let peer = owner_http::peer(&format!("127.0.0.1:{port}"), "procurement")?;
        let scope = OwnerScope {
            tenant_id: self.identity.tenant,
            organization_id: self.identity.organization,
        };
        let reply = peer
            .send(
                &self.bearer,
                scope,
                Request {
                    method: Method::Get,
                    path: format!("/v3/procurement/purchase-orders/{order}/receipt-source"),
                    query: None,
                    body: None,
                },
                16 * 1024,
                &[200],
            )
            .await
            .map_err(|_| UNAVAILABLE)?;
        match reply.response.status {
            200 if reply
                .metadata
                .content_type
                .first()
                .is_some_and(|value| value == b"application/json")
                && reply
                    .metadata
                    .cache_control
                    .first()
                    .is_some_and(|value| value == b"no-store") =>
            {
                Ok(reply.response.body.into())
            }
            403 => Err(StatusCode::FORBIDDEN),
            404 => Err(StatusCode::NOT_FOUND),
            _ => Err(UNAVAILABLE),
        }
    }
}
