//! Test-only client for the loopback Inventory owner proof.

use super::{Allocation, AllocationEvidence, JsonObject, StatusCode, Store, UNAVAILABLE};
use crate::{Scope, owner_http::OWNER_TIMEOUT};
use axum::http::{HeaderMap, HeaderValue, header};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{Request, body::Bytes};
use hyper_util::rt::TokioIo;
use nabs_identity::{ORGANIZATION_HEADER, TENANT_HEADER};
use tokio::{net::TcpStream, task::JoinSet, time::timeout};
use uuid::Uuid;

const PROCUREMENT_HEADER: &str = "x-nabs-test-procurement";
const MAX_REPLY_BYTES: usize = 7 * 1024;

#[derive(Clone, Copy)]
pub(in crate::query) struct Target {
    pub plan: Uuid,
    pub allocation: Uuid,
    pub order: Uuid,
    pub line: Uuid,
}

impl Target {
    fn path(self) -> String {
        let Self {
            order,
            line,
            allocation,
            ..
        } = self;
        format!("/v1/inventory/reservations/{order}/{line}/material-plan/allocations/{allocation}")
    }

    fn decode(self, scope: Scope, bytes: &[u8]) -> Result<Allocation, StatusCode> {
        let JsonObject(evidence): JsonObject<AllocationEvidence> =
            serde_json::from_slice(bytes).map_err(|_| UNAVAILABLE)?;
        if evidence.schema_version != 1
            || evidence.tenant_id != scope.tenant_id
            || evidence.organization_id != scope.organization_id
            || (
                evidence.allocation.plan_id,
                evidence.allocation.allocation_id,
            ) != (self.plan, self.allocation)
        {
            return Err(UNAVAILABLE);
        }
        evidence.allocation.check().map_err(|_| UNAVAILABLE)?;
        Ok(evidence.allocation)
    }
}

pub(in crate::query) struct InventoryPeer {
    port: u16,
    procurement: HeaderValue,
}

impl InventoryPeer {
    pub(in crate::query) fn new(port: u16, mut procurement: HeaderValue) -> Self {
        procurement.set_sensitive(true);
        Self { port, procurement }
    }

    pub(in crate::query) async fn read(
        &self,
        caller: &HeaderValue,
        scope: Scope,
        target: Target,
    ) -> Result<Allocation, StatusCode> {
        let body = timeout(OWNER_TIMEOUT, self.exchange(caller, scope, target))
            .await
            .map_err(|_| UNAVAILABLE)??;
        target.decode(scope, &body)
    }

    // The pinned SDK transport forwards one verified bearer and does not
    // accept this loopback proof's additional, independently authorized header.
    async fn exchange(
        &self,
        caller: &HeaderValue,
        scope: Scope,
        target: Target,
    ) -> Result<Bytes, StatusCode> {
        let mut caller = caller.clone();
        caller.set_sensitive(true);
        let request = Request::get(target.path())
            .header(header::HOST, format!("127.0.0.1:{}", self.port))
            .header(header::CONNECTION, "close")
            .header(header::AUTHORIZATION, caller)
            .header(TENANT_HEADER, scope.tenant_id.to_string())
            .header(ORGANIZATION_HEADER, scope.organization_id.to_string())
            .header(PROCUREMENT_HEADER, self.procurement.clone())
            .body(Empty::<Bytes>::new())
            .map_err(|_| UNAVAILABLE)?;
        let socket = TcpStream::connect(("127.0.0.1", self.port))
            .await
            .map_err(|_| UNAVAILABLE)?;
        let (mut client, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
            .await
            .map_err(|_| UNAVAILABLE)?;
        let mut tasks = JoinSet::new();
        tasks.spawn(connection);
        let response = client
            .send_request(request)
            .await
            .map_err(|_| UNAVAILABLE)?;
        match response.status() {
            StatusCode::OK => {
                check_headers(response.headers())?;
                Limited::new(response.into_body(), MAX_REPLY_BYTES)
                    .collect()
                    .await
                    .map(|body| body.to_bytes())
                    .map_err(|_| UNAVAILABLE)
            }
            status @ (StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) => Err(status),
            _ => Err(UNAVAILABLE),
        }
    }

    pub(in crate::query) async fn register_buy(
        &self,
        store: &Store,
        caller: &HeaderValue,
        scope: Scope,
        target: Target,
    ) -> Result<(), StatusCode> {
        let allocation = self.read(caller, scope, target).await?;
        store.save_buy(scope, target, allocation).await
    }
}

fn check_headers(headers: &HeaderMap) -> Result<(), StatusCode> {
    for (name, expected) in [
        (header::CONTENT_TYPE, "application/json"),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        let mut values = headers.get_all(name).iter();
        if values.next().and_then(|value| value.to_str().ok()) != Some(expected)
            || values.next().is_some()
        {
            return Err(UNAVAILABLE);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, response::IntoResponse, routing::get};
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn exact_get_rejects_malformed_or_unavailable_owner_responses_without_fallback() {
        let scope = Scope {
            tenant_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
        };
        let target = Target {
            plan: Uuid::from_u128(3),
            allocation: Uuid::from_u128(4),
            order: Uuid::from_u128(5),
            line: Uuid::from_u128(6),
        };
        let document = crate::supplier_quotes::exact_order::tests::orders();
        let line = &document[0]["lines"][0];
        let good = json!({
            "schema_version": 1, "tenant_id": scope.tenant_id, "organization_id": scope.organization_id,
            "allocation": {
                "plan_id": target.plan, "allocation_id": target.allocation,
                "demand_id": line["demand_id"], "supplier_id": document[0]["supplier_id"],
                "sku": line["sku"], "revision": line["revision"],
                "ordered_purchase": line["ordered_purchase"], "ordered_stock": line["ordered_stock"],
                "conversion": line["conversion"],
            }
        });
        let mut wrong_scope = good.clone();
        wrong_scope["organization_id"] = json!(Uuid::from_u128(7));
        let good = Bytes::from(serde_json::to_vec(&good).unwrap());
        let wrong_scope = Bytes::from(serde_json::to_vec(&wrong_scope).unwrap());
        let caller = HeaderValue::from_static("Bearer synthetic-caller");
        let peer = HeaderValue::from_static("Bearer synthetic-peer");
        let json = |body, expected| {
            (
                StatusCode::OK,
                "application/json",
                "no-store",
                body,
                expected,
            )
        };
        let error = |status, expected| {
            (
                status,
                "application/json",
                "no-store",
                Bytes::new(),
                Some(expected),
            )
        };
        for (status, mime, cache, body, expected) in [
            json(good.clone(), None),
            json(wrong_scope, Some(UNAVAILABLE)),
            json(Bytes::from_static(b"{}"), Some(UNAVAILABLE)),
            json(
                Bytes::from(vec![b' '; MAX_REPLY_BYTES + 1]),
                Some(UNAVAILABLE),
            ),
            (
                StatusCode::OK,
                "text/html",
                "no-store",
                good.clone(),
                Some(UNAVAILABLE),
            ),
            (
                StatusCode::OK,
                "application/json",
                "public",
                good,
                Some(UNAVAILABLE),
            ),
            error(StatusCode::TEMPORARY_REDIRECT, UNAVAILABLE),
            error(StatusCode::FORBIDDEN, StatusCode::FORBIDDEN),
            error(StatusCode::NOT_FOUND, StatusCode::NOT_FOUND),
            error(UNAVAILABLE, UNAVAILABLE),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = InventoryPeer::new(listener.local_addr().unwrap().port(), peer.clone());
            let fallback_calls = Arc::new(AtomicUsize::new(0));
            let calls = fallback_calls.clone();
            let owner = Router::new()
                .route(
                    &target.path(),
                    get(move |headers: HeaderMap| async move {
                        assert_eq!(headers[header::AUTHORIZATION], "Bearer synthetic-caller");
                        assert_eq!(headers[PROCUREMENT_HEADER], "Bearer synthetic-peer");
                        (
                            status,
                            [
                                (header::CONTENT_TYPE, mime),
                                (header::CACHE_CONTROL, cache),
                                (header::LOCATION, "/v1/inventory/forbidden-fallback"),
                            ],
                            body,
                        )
                            .into_response()
                    }),
                )
                .fallback(move || async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    StatusCode::NOT_FOUND
                });
            let mut tasks = JoinSet::new();
            tasks.spawn(async move { axum::serve(listener, owner).await.unwrap() });
            let result = client.read(&caller, scope, target).await;
            assert_eq!(result.err(), expected);
            assert_eq!(fallback_calls.load(Ordering::Relaxed), 0);
            tasks.shutdown().await;
        }
    }
}
