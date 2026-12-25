//! Purchase prices in answers about purchase orders and proposals.
//!
//! A purchase order shows its prices to whoever may see purchase prices
//! (`master-data.purchase-price.read`) and to whoever writes purchase orders, who agrees on them with the supplier.
//! Everyone else who may read the order, such as the warehouse and sales, gets it without them:
//! the fields are left out, the order says `prices_withheld`, and there is no printed order and
//! no price history. One layer does it for every route, so a new route cannot forget it.
use super::{
    ISSUE_PURCHASE_PERMISSION,
    order_purchasing_http::{CONFIRMATION_PERMISSION, DRAFT_PERMISSION},
};
use axum::{
    body::{Body, to_bytes},
    extract::{MatchedPath, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use nabs_identity::Auth;
use nabs_owner_http::problem::Problem;
use serde_json::Value;

const PURCHASE_PRICE_READ: &str = "master-data.purchase-price.read";
pub(super) const PDF: &str = "/v1/procurement/order-purchase-orders/{id}/pdf";
pub(super) const ISSUED_PDF: &str = "/v1/procurement/order-purchase-orders/{id}/issued/pdf";
pub(super) const PRICE_HISTORY: &str = "/v1/procurement/price-history";
pub(super) const MATERIAL_COST: &str = "/v1/procurement/sales-orders/{order_id}/material-cost";
const PRINTED: &str = "The printed purchase order shows purchase prices, which needs the permission master-data.purchase-price.read";
/// Routes that say nothing without the prices, and why the answer is refused.
const REFUSED: [(&str, &str); 4] = [
    (PDF, PRINTED),
    (ISSUED_PDF, PRINTED),
    (
        PRICE_HISTORY,
        "The price history shows purchase prices, which needs the permission master-data.purchase-price.read",
    ),
    (
        MATERIAL_COST,
        "The material cost shows purchase prices, which needs the permission master-data.purchase-price.read",
    ),
];
/// Every field that is a price or tells one.
const FIELDS: [&str; 5] = [
    "unit_price",
    "net",
    "total",
    "price_break_from",
    "cheaper_break",
];
/// More than a full page of orders with 50 lines each.
const MAX_BODY: usize = 16 * 1024 * 1024;

fn sees(auth: &Auth, headers: &HeaderMap) -> bool {
    [
        PURCHASE_PRICE_READ,
        DRAFT_PERMISSION,
        ISSUE_PURCHASE_PERMISSION,
        CONFIRMATION_PERMISSION,
    ]
    .into_iter()
    .any(|permission| auth.authorize(headers, permission).is_ok())
}

/// Leaves the prices out, at any depth; what has lines is an order and says so.
fn withhold(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(withhold),
        Value::Object(fields) => {
            fields.retain(|name, _| !FIELDS.contains(&name.as_str()));
            // A timeline links the printed order, which shows the prices.
            if let Some(Value::Array(attachments)) = fields.get_mut("attachments") {
                attachments.retain(|a| a["href"].as_str().is_none_or(|at| !at.ends_with("/pdf")));
            }
            fields.values_mut().for_each(withhold);
            if fields.contains_key("lines") && fields.contains_key("supplier") {
                fields.insert("prices_withheld".to_owned(), Value::Bool(true));
            }
        }
        _ => {}
    }
}

pub(super) async fn layer(State(auth): State<Auth>, request: Request, next: Next) -> Response {
    if sees(&auth, request.headers()) {
        return next.run(request).await;
    }
    let refused = request.extensions().get::<MatchedPath>().and_then(|path| {
        REFUSED
            .into_iter()
            .find(|(refused, _)| *refused == path.as_str())
    });
    let response = next.run(request).await;
    if !response.status().is_success() {
        return response;
    }
    if let Some((_, reason)) = refused {
        return Problem::new(StatusCode::FORBIDDEN)
            .with_detail(reason)
            .into_response();
    }
    let (mut parts, body) = response.into_parts();
    let priced = to_bytes(body, MAX_BODY).await.ok().and_then(|bytes| {
        if bytes.is_empty() {
            return Some(Body::empty());
        }
        let mut value = serde_json::from_slice(&bytes).ok()?;
        withhold(&mut value);
        serde_json::to_vec(&value).ok().map(Body::from)
    });
    parts.headers.remove(header::CONTENT_LENGTH);
    match priced {
        Some(body) => Response::from_parts(parts, body),
        // Never an answer that could not be checked.
        None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_order_keeps_everything_but_its_prices() {
        let mut page = json!({"items": [{
            "purchase_order_id": "1", "supplier": {"name": "S"}, "currency": "EUR",
            "total": {"amount": "10.00", "currency": "EUR"},
            "lines": [{"sku": "A", "quantity": {"value": "2", "unit": "EA"},
                "unit_price": {"amount": "5"}, "net": {"amount": "10.00"},
                "price_break_from": {"value": "2"}, "cheaper_break": {"net": {"amount": "9"}}}],
        }], "next_cursor": null});
        withhold(&mut page);
        assert_eq!(
            page,
            json!({"items": [{
                "purchase_order_id": "1", "supplier": {"name": "S"}, "currency": "EUR",
                "lines": [{"sku": "A", "quantity": {"value": "2", "unit": "EA"}}],
                "prices_withheld": true,
            }], "next_cursor": null})
        );
    }

    #[test]
    fn a_timeline_loses_the_order_total_and_the_printed_order() {
        let mut timeline = json!({"entries": [{"params": {"number": "PO-1", "total": "10.00 EUR"},
            "attachments": [{"name": "PO-1.pdf", "href": "/v1/procurement/order-purchase-orders/1/pdf"}]}]});
        withhold(&mut timeline);
        assert_eq!(
            timeline,
            json!({"entries": [{"params": {"number": "PO-1"}, "attachments": []}]})
        );
    }
}
