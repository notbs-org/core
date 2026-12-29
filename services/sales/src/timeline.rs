//! Timelines of Sales records and the order file.
//!
//! `GET /v1/sales/timeline/{kind}/{id}` serves the own timeline of an order, quotation or
//! invoice. `GET /v1/sales/orders/{id}/file` is the order file: the order's timeline merged
//! with its quotation and invoices (Sales' own records), Procurement's part (the purchase orders
//! raised for it), Inventory's part (the goods received for it), Manufacturing's part (its
//! assembly orders) and Documents' part (the mail and the documents at each of these records). Other owners are read
//! through their published timeline APIs with the caller's own token, so each part needs the
//! caller's read permission there; a part that cannot be read is named in `incomplete`.
use crate::{
    READ, Sales, invoice, quotation, scope, storage,
    store::timeline::{INVOICE, ORDER, QUOTATION},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    routing::get,
};
use futures_util::future::join_all;
use nabs_identity::Scope;
use nabs_owner_http::{
    Method, Request, Scope as OwnerScope,
    hyper_transport::{Peer, check_no_store_json_response},
};
use nabs_record_file::{RecordRef, Timeline};
use std::time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

const OWNER_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const PROCUREMENT: (&str, &str) = ("procurement:8094", "procurement");
const DOCUMENTS: (&str, &str) = ("documents:8100", "documents");
const INVENTORY: (&str, &str) = ("inventory:8093", "inventory");
const MANUFACTURING: (&str, &str) = ("manufacturing:8090", "manufacturing");
/// The records whose mail an order file shows at most.
const MAX_MAIL_RECORDS: usize = 20;

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route("/v1/sales/timeline/{kind}/{id}", get(own))
        .route("/v1/sales/orders/{id}/file", get(file))
}

fn readable(app: &Sales, headers: &HeaderMap, permission: &str) -> bool {
    scope(&app.auth, headers, permission).is_ok()
}

/// The own timeline of a Sales record, with links to the records next to it.
async fn own(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, Uuid)>,
) -> Result<Json<Timeline>, StatusCode> {
    if id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let now = OffsetDateTime::now_utc();
    let timeline = match kind.as_str() {
        ORDER => {
            let scope = scope(&app.auth, &headers, READ)?;
            order_part(&app, &headers, scope, id, now, false).await?
        }
        QUOTATION => {
            let scope = scope(&app.auth, &headers, quotation::READ)?;
            quotation::readable(&app, &headers, scope, id)
                .await?
                .timeline()
        }
        INVOICE => {
            let scope = scope(&app.auth, &headers, invoice::VIEW)?;
            let saved = app
                .orders
                .invoice(scope, id)
                .await
                .map_err(storage)?
                .ok_or(StatusCode::NOT_FOUND)?;
            saved.timeline()
        }
        _ => return Err(StatusCode::NOT_FOUND),
    };
    Ok(Json(timeline.finish()))
}

/// The order's timeline with its quotation and invoices as links, and with their entries too
/// when `entries` is set (the order file). Parts the caller may not read are `incomplete`.
async fn order_part(
    app: &Sales,
    headers: &HeaderMap,
    scope: Scope,
    id: Uuid,
    now: OffsetDateTime,
    entries: bool,
) -> Result<Timeline, StatusCode> {
    let order = app
        .orders
        .get(scope, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let kept = app
        .orders
        .confirmed_revisions(scope, id)
        .await
        .map_err(storage)?;
    let mut timeline = order.timeline(&kept);
    let quotation = timeline
        .links
        .iter()
        .find(|link| link.record.kind == QUOTATION)
        .map(|link| link.record.id);
    if let Some(quotation) = quotation {
        if readable(app, headers, quotation::READ) {
            if let Some(saved) = app
                .orders
                .get_quotation(scope, quotation)
                .await
                .map_err(storage)?
            {
                let state = saved.state(now).to_owned();
                if let Some(link) = timeline
                    .links
                    .iter_mut()
                    .find(|link| link.record.id == quotation)
                {
                    link.state = Some(state);
                }
                if entries {
                    timeline.entries.extend(saved.timeline().entries);
                }
            }
        } else if entries {
            timeline.missing(QUOTATION);
        }
    }
    if readable(app, headers, invoice::VIEW) {
        let invoices = app
            .orders
            .saved_order_invoices(scope, id)
            .await
            .map_err(storage)?;
        for saved in invoices {
            timeline.links.push(saved.link(now.date()));
            if entries {
                timeline.entries.extend(saved.timeline().entries);
            }
        }
    } else if !order.billed_shipments().is_empty() || !order.billed_services().is_empty() {
        timeline.missing(INVOICE);
    }
    Ok(timeline)
}

/// The order file: everything that happened to the order and the records that belong to it.
async fn file(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Timeline>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    if id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(Json(order_file(&app, &headers, scope, id).await?))
}

pub(crate) async fn order_file(
    app: &Sales,
    headers: &HeaderMap,
    scope: Scope,
    id: Uuid,
) -> Result<Timeline, StatusCode> {
    let now = OffsetDateTime::now_utc();
    let mut file = order_part(app, headers, scope, id, now, true).await?;
    let bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let owner = OwnerScope {
        tenant_id: scope.tenant,
        organization_id: scope.organization,
    };
    let (procurement, inventory, manufacturing) = tokio::join!(
        fetch(
            PROCUREMENT,
            format!("/v1/procurement/timeline/{ORDER}/{id}"),
            None,
            bearer,
            owner,
        ),
        fetch(
            INVENTORY,
            format!("/v1/inventory/timeline/{ORDER}/{id}"),
            None,
            bearer,
            owner,
        ),
        fetch(
            MANUFACTURING,
            format!("/v1/manufacturing/timeline/{ORDER}/{id}"),
            None,
            bearer,
            owner,
        ),
    );
    for (part, name) in [
        (procurement, "procurement"),
        (inventory, "inventory"),
        (manufacturing, "manufacturing"),
    ] {
        match part {
            Some(part) => file.merge(part),
            None => file.missing(name),
        }
    }
    let records: Vec<RecordRef> = std::iter::once(file.record.clone())
        .chain(file.links.iter().map(|link| link.record.clone()))
        .take(MAX_MAIL_RECORDS)
        .collect();
    let mail = join_all(records.iter().map(|record| {
        fetch(
            DOCUMENTS,
            format!("/v1/documents/timeline/{}/{}", record.kind, record.id),
            record
                .number
                .as_deref()
                .map(|number| serde_json::json!({ "number": number })),
            bearer,
            owner,
        )
    }))
    .await;
    for part in mail {
        match part {
            Some(part) => {
                file.entries.extend(part.entries);
                for owner in part.incomplete {
                    file.missing(&owner);
                }
            }
            None => file.missing("documents"),
        }
    }
    Ok(file.finish())
}

/// Another owner's timeline, read with the caller's token; `None` when it cannot be read (not
/// reachable, not permitted, not there).
async fn fetch(
    (address, host): (&str, &str),
    path: String,
    query: Option<serde_json::Value>,
    bearer: &HeaderValue,
    scope: OwnerScope,
) -> Option<Timeline> {
    let peer = Peer::new(address, host, OWNER_TIMEOUT).ok()?;
    let request = Request {
        method: Method::Get,
        path,
        query,
        body: None,
    };
    let result = peer
        .send(bearer, scope, request, MAX_RESPONSE_BYTES, &[200])
        .await;
    check_no_store_json_response(result, MAX_RESPONSE_BYTES, &[200]).ok()
}
