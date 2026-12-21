use super::ConfirmedLine;
use crate::{item, owner_http};
use axum::http::{HeaderValue, StatusCode, uri::Authority};
use nabs_identity::Scope;
use nabs_owner_http::{
    Method, Request, Scope as OwnerScope,
    hyper_transport::{JsonResponseError, check_no_store_json_response},
};
use nabs_sales::{Pieces, Unit};
use nabs_service_runtime::config::{self, ConfigError};
use nabs_values::Quantity;
use serde::Deserialize;
use std::io;
use uuid::Uuid;

const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

pub(crate) fn sales_peer() -> io::Result<Option<Authority>> {
    match config::parse::<Authority>("INVENTORY_SALES_ADMISSION_PEER") {
        Ok(peer)
            if !peer.host().is_empty()
                && peer.port_u16().is_some_and(|port| port > 0)
                && !peer.as_str().contains('@') =>
        {
            Ok(Some(peer))
        }
        Err(ConfigError::Missing(_)) => Ok(None),
        _ => Err(io::Error::other(
            "Inventory Sales admission requires a trusted host:port",
        )),
    }
}

/// The Sales order fields admission needs. Sales lines carry an exact quantity. Orders read
/// before multi-line orders had one `line`.
#[derive(Deserialize)]
struct OrderSnapshot {
    id: Uuid,
    status: String,
    revision: u32,
    #[serde(default)]
    confirmation_event_id: Option<Uuid>,
    #[serde(default)]
    lines: Vec<OrderLine>,
    #[serde(default)]
    line: Option<OrderLine>,
}

#[derive(Deserialize)]
struct OrderLine {
    id: Uuid,
    sku: String,
    product_revision: String,
    quantity: Quantity,
    #[serde(default)]
    shipment_terms: Option<String>,
}

/// An order of up to 50 lines with their texts.
const ORDER_READ_MAX_BYTES: usize = 256 * 1024;

fn eligible(
    snapshot: OrderSnapshot,
    order: Uuid,
    line: Uuid,
    revision: u32,
) -> Result<ConfirmedLine, StatusCode> {
    if snapshot.id != order {
        return Err(UNAVAILABLE);
    }
    let lines = if snapshot.lines.is_empty() {
        snapshot.line.into_iter().collect()
    } else {
        snapshot.lines
    };
    let found = lines
        .into_iter()
        .find(|saved| saved.id == line)
        .ok_or(StatusCode::NOT_FOUND)?;
    let confirmation_event_id = match (
        snapshot.status.as_str(),
        snapshot.revision,
        snapshot.confirmation_event_id,
    ) {
        ("confirmed", 2.., Some(event)) if !event.is_nil() => event,
        ("draft" | "cancelled", _, _) => return Err(StatusCode::CONFLICT),
        _ => return Err(UNAVAILABLE),
    };
    if snapshot.revision != revision || found.shipment_terms.is_some() {
        return Err(StatusCode::CONFLICT);
    }
    let item = item::Item {
        sku: found.sku,
        revision: Some(found.product_revision),
    };
    let quantity = found.quantity;
    let requested = crate::values::counted(&quantity, 1000).ok_or(UNAVAILABLE)?;
    if !item.valid() {
        return Err(UNAVAILABLE);
    }
    Ok(ConfirmedLine {
        order_id: order,
        line_id: line,
        order_revision: revision,
        confirmation_event_id,
        item,
        requested,
    })
}

pub(crate) async fn read_confirmed(
    peer: &Authority,
    scope: Scope,
    bearer: HeaderValue,
    order: Uuid,
    line: Uuid,
    revision: u32,
) -> Result<ConfirmedLine, StatusCode> {
    let peer = owner_http::peer(peer.as_str(), peer.as_str())?;
    let request = Request {
        method: Method::Get,
        path: format!("/v1/sales/orders/{order}"),
        query: None,
        body: None,
    };
    let reply = peer
        .send(
            &bearer,
            OwnerScope {
                tenant_id: scope.tenant,
                organization_id: scope.organization,
            },
            request,
            ORDER_READ_MAX_BYTES,
            &[200],
        )
        .await;
    let snapshot: OrderSnapshot = check_no_store_json_response(reply, ORDER_READ_MAX_BYTES, &[200])
        .map_err(|error| match error {
            JsonResponseError::Status(403) => StatusCode::FORBIDDEN,
            JsonResponseError::Status(404) => StatusCode::NOT_FOUND,
            _ => UNAVAILABLE,
        })?;
    eligible(snapshot, order, line, revision)
}

#[derive(Deserialize)]
struct PartialLine {
    order_id: Uuid,
    line_id: Uuid,
    order_revision: u32,
    confirmation_event_id: Uuid,
    sku: String,
    product_revision: String,
    pieces: Pieces,
    unit: Unit,
    shipment_terms: String,
}

pub(crate) async fn read_partial(
    peer: &Authority,
    scope: Scope,
    bearer: HeaderValue,
    order: Uuid,
    line: Uuid,
    revision: u32,
) -> Result<ConfirmedLine, StatusCode> {
    let peer = owner_http::peer(peer.as_str(), peer.as_str())?;
    let request = Request {
        method: Method::Get,
        path: format!("/v1/sales/partial-orders/{order}/lines/{line}"),
        query: None,
        body: None,
    };
    let limit = 2048;
    let reply = peer
        .send(
            &bearer,
            OwnerScope {
                tenant_id: scope.tenant,
                organization_id: scope.organization,
            },
            request,
            limit,
            &[200],
        )
        .await;
    let saved: PartialLine =
        check_no_store_json_response(reply, limit, &[200]).map_err(|error| match error {
            JsonResponseError::Status(401) => StatusCode::UNAUTHORIZED,
            JsonResponseError::Status(403) => StatusCode::FORBIDDEN,
            JsonResponseError::Status(404) => StatusCode::NOT_FOUND,
            JsonResponseError::Status(409) => StatusCode::CONFLICT,
            _ => UNAVAILABLE,
        })?;
    if saved.order_id != order
        || saved.line_id != line
        || saved.confirmation_event_id.is_nil()
        || saved.unit != Unit::Each
        || saved.shipment_terms != "partial-delivery"
    {
        return Err(UNAVAILABLE);
    }
    if saved.order_revision != revision {
        return Err(StatusCode::CONFLICT);
    }
    let item = item::Item {
        sku: saved.sku,
        revision: Some(saved.product_revision),
    };
    let requested = saved.pieces.as_str().parse().map_err(|_| UNAVAILABLE)?;
    if !item.valid() {
        return Err(UNAVAILABLE);
    }
    Ok(ConfirmedLine {
        order_id: order,
        line_id: line,
        order_revision: revision,
        confirmation_event_id: saved.confirmation_event_id,
        item,
        requested,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        http::{HeaderMap, header},
        routing::get,
    };
    use nabs_identity::{ORGANIZATION_HEADER, TENANT_HEADER};
    use serde_json::json;
    use tokio::{net::TcpListener, task::JoinSet};

    #[test]
    fn confirmed_order_line_uses_the_exact_sales_quantity() {
        let (order, line, event) = (Uuid::from_u128(4), Uuid::from_u128(5), Uuid::from_u128(6));
        let snapshot = json!({
            "id": order, "status": "confirmed", "revision": 2,
            "confirmed_at": "2026-12-01T09:00:00Z", "confirmation_event_id": event,
            "line": {
                "id": line, "sku": "PART-1", "product_revision": "A", "name": "Part",
                "quantity": {"value": "10", "unit": "EA"},
                "unit_price": {"amount": "1.5", "currency": "EUR", "per": {"value": "1", "unit": "EA"}},
                "net": {"amount": "15.00", "currency": "EUR"},
            },
            "currency": "EUR", "total": {"amount": "15.00", "currency": "EUR"},
        });
        let read = |value: &serde_json::Value| {
            eligible(
                serde_json::from_value(value.clone()).unwrap(),
                order,
                line,
                2,
            )
        };
        let confirmed = read(&snapshot).unwrap();
        assert_eq!(
            (confirmed.requested, confirmed.confirmation_event_id),
            (10, event)
        );
        for (field, value, expected) in [
            (
                "quantity",
                json!({"value": "1001", "unit": "EA"}),
                UNAVAILABLE,
            ),
            (
                "quantity",
                json!({"value": "10", "unit": "KG"}),
                UNAVAILABLE,
            ),
            (
                "shipment_terms",
                json!("ship-complete"),
                StatusCode::CONFLICT,
            ),
        ] {
            let mut changed = snapshot.clone();
            changed["line"][field] = value;
            assert_eq!(read(&changed).err(), Some(expected), "{field}");
        }
        let mut draft = snapshot.clone();
        draft["status"] = "draft".into();
        draft["revision"] = 1.into();
        draft
            .as_object_mut()
            .unwrap()
            .remove("confirmation_event_id");
        assert_eq!(read(&draft).err(), Some(StatusCode::CONFLICT));

        // A multi-line order: the admitted line is found by ID at the current revision.
        let other = Uuid::from_u128(7);
        let mut order_lines = snapshot.clone();
        let first = order_lines.as_object_mut().unwrap().remove("line").unwrap();
        let mut second = first.clone();
        second["id"] = json!(other);
        second["quantity"] = json!({"value": "3", "unit": "EA"});
        order_lines["lines"] = json!([second, first]);
        order_lines["revision"] = 4.into();
        let at = |value: &serde_json::Value, wanted: Uuid, revision: u32| {
            eligible(
                serde_json::from_value(value.clone()).unwrap(),
                order,
                wanted,
                revision,
            )
        };
        assert_eq!(at(&order_lines, line, 4).unwrap().requested, 10);
        assert_eq!(at(&order_lines, other, 4).unwrap().requested, 3);
        assert_eq!(
            at(&order_lines, Uuid::from_u128(8), 4).err(),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(at(&order_lines, line, 2).err(), Some(StatusCode::CONFLICT));
        order_lines["status"] = "cancelled".into();
        assert_eq!(at(&order_lines, line, 4).err(), Some(StatusCode::CONFLICT));
    }

    #[tokio::test]
    async fn partial_line_read_preserves_scope_status_mapping_and_response_bounds() {
        let scope = Scope {
            tenant: Uuid::from_u128(1),
            organization: Uuid::from_u128(2),
            actor: Uuid::from_u128(3),
        };
        let order = Uuid::from_u128(4);
        let line = Uuid::from_u128(5);
        let event = Uuid::from_u128(6);
        let bearer = HeaderValue::from_static("Bearer synthetic-caller");
        let path = format!("/v1/sales/partial-orders/{order}/lines/{line}");
        let snapshot = json!({
            "order_id": order,
            "line_id": line,
            "order_revision": 2,
            "confirmation_event_id": event,
            "sku": "PART-1",
            "product_revision": "A",
            "pieces": "3",
            "unit": "EA",
            "shipment_terms": "partial-delivery",
        })
        .to_string();
        for (case, status, expected) in [
            ("at limit", StatusCode::OK, Ok(3)),
            ("duplicate cache control", StatusCode::OK, Err(UNAVAILABLE)),
            ("non-JSON content type", StatusCode::OK, Err(UNAVAILABLE)),
            ("invalid JSON", StatusCode::OK, Err(UNAVAILABLE)),
            ("oversize", StatusCode::OK, Err(UNAVAILABLE)),
            (
                "unauthenticated",
                StatusCode::UNAUTHORIZED,
                Err(StatusCode::UNAUTHORIZED),
            ),
            ("denied", StatusCode::FORBIDDEN, Err(StatusCode::FORBIDDEN)),
            ("missing", StatusCode::NOT_FOUND, Err(StatusCode::NOT_FOUND)),
            ("conflict", StatusCode::CONFLICT, Err(StatusCode::CONFLICT)),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let peer = listener.local_addr().unwrap().to_string().parse().unwrap();
            let snapshot = snapshot.clone();
            let app = Router::new().route(
                &path,
                get(move |headers: HeaderMap| async move {
                    assert_eq!(headers[header::AUTHORIZATION], "Bearer synthetic-caller");
                    assert_eq!(headers[TENANT_HEADER], scope.tenant.to_string());
                    assert_eq!(headers[ORGANIZATION_HEADER], scope.organization.to_string());
                    if status != StatusCode::OK {
                        return (status, HeaderMap::new(), " ".repeat(2049));
                    }
                    let mut metadata = HeaderMap::new();
                    metadata.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    metadata.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    let body = match case {
                        "at limit" => format!("{snapshot:<2048}"),
                        "oversize" => format!("{snapshot:<2049}"),
                        "invalid JSON" => "{".into(),
                        "duplicate cache control" => {
                            metadata.append(
                                header::CACHE_CONTROL,
                                HeaderValue::from_static("no-store"),
                            );
                            snapshot
                        }
                        "non-JSON content type" => {
                            metadata.insert(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("text/plain"),
                            );
                            snapshot
                        }
                        _ => unreachable!(),
                    };
                    (status, metadata, body)
                }),
            );
            let mut tasks = JoinSet::new();
            tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
            let result = read_partial(&peer, scope, bearer.clone(), order, line, 2)
                .await
                .map(|saved| {
                    assert_eq!(saved.order_id, order);
                    assert_eq!(saved.line_id, line);
                    assert_eq!(saved.order_revision, 2);
                    assert_eq!(saved.confirmation_event_id, event);
                    assert_eq!(saved.item.sku, "PART-1");
                    assert_eq!(saved.item.revision.as_deref(), Some("A"));
                    saved.requested
                });
            assert_eq!(result, expected, "{case}");
            tasks.shutdown().await;
        }
    }
}
