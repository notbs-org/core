//! Why a command of the order flow was refused, in words a screen can show. A refusal the
//! handler answered with a bare status gets a problem whose `type` ends in a stable code and
//! whose `detail` says what to change; every other response passes unchanged.
use axum::{
    body::HttpBody,
    extract::{MatchedPath, Request},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use nabs_owner_http::problem::Problem;

/// Where the stable codes live: the problem `type` is this followed by the code.
const PROBLEMS: &str = "https://notbs.org/problems/";

/// One refusal: method, route, status, then the code, a title and what to change.
type Reason = (
    &'static str,
    &'static str,
    StatusCode,
    &'static str,
    &'static str,
    &'static str,
);

pub(crate) async fn explain(request: Request, next: Next) -> Response {
    let method = request.method().as_str().to_owned();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned());
    explained(&method, route.as_deref(), next.run(request).await)
}

/// The response, with a problem body that says why when it is a known refusal without one.
fn explained(method: &str, route: Option<&str>, response: Response) -> Response {
    let status = response.status();
    if !(status.is_client_error() || status.is_server_error())
        || response.body().size_hint().exact() != Some(0)
    {
        return response;
    }
    let Some((_, _, _, code, title, detail)) = route.and_then(|route| {
        REASONS
            .iter()
            .find(|reason| reason.0 == method && reason.1 == route && reason.2 == status)
    }) else {
        return response;
    };
    let (mut parts, _) = response.into_parts();
    let (problem, body) = Problem::new(status)
        .with_type(format!("{PROBLEMS}{code}"), *title)
        .with_detail(*detail)
        .into_response()
        .into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.extend(problem.headers);
    Response::from_parts(parts, body)
}

/// A command names an article in another unit than its stock is kept in: 409 with the unit to
/// use.
pub(crate) fn other_unit(detail: &str) -> Response {
    Problem::new(CONFLICT)
        .with_type(
            format!("{PROBLEMS}inventory-other-unit"),
            "Kept in another unit",
        )
        .with_detail(detail)
        .into_response()
}

/// A count names a version neither the stock nor a waiting order has.
pub(crate) fn unknown_version() -> Response {
    Problem::new(CONFLICT)
        .with_type(
            format!("{PROBLEMS}inventory-unknown-version"),
            "No such version in stock",
        )
        .with_detail(
            "Neither the stock nor a waiting order has this version; count without version_id",
        )
        .into_response()
}

/// A refusal with a bare status, or one that says why itself; boxed, so results stay small.
#[derive(Debug)]
pub(crate) struct Refused(Box<Response>);

impl From<StatusCode> for Refused {
    fn from(status: StatusCode) -> Self {
        Self(Box::new(status.into_response()))
    }
}

impl From<Response> for Refused {
    fn from(response: Response) -> Self {
        Self(Box::new(response))
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        *self.0
    }
}

#[cfg(test)]
const CONTRACT: &str = include_str!("../../../contracts/openapi/inventory-v1.yaml");

const CONFLICT: StatusCode = StatusCode::CONFLICT;
const INVALID: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;

#[rustfmt::skip]
const REASONS: &[Reason] = &[
    ("POST", "/v1/inventory/purchase-orders/{purchase_order_id}/receipts", CONFLICT, "inventory-receipt-refused", "Receipt not booked",
     "The purchase order is cancelled, an article version is not verified, the stock is ambiguous, or this command ID was used for other lines. Reload the purchase order and book the receipt with a new command ID."),
    ("POST", "/v1/inventory/purchase-orders/{purchase_order_id}/receipts", INVALID, "inventory-over-receipt", "More than is open",
     "A line receives more than is still open on it, or is not on the purchase order. Book at most the open quantity of each line."),
    ("POST", "/v1/inventory/sales-orders/{order_id}/shipments", CONFLICT, "inventory-shipment-refused", "Shipment not booked",
     "The order is cancelled or waits for a change Inventory has not applied yet, a line is held by warehouse work, or this command ID was used for other lines. Reload the order and try again."),
    ("POST", "/v1/inventory/sales-orders/{order_id}/shipments", INVALID, "inventory-over-shipment", "More than is reserved",
     "A line ships more than is reserved for it, or is not (or no longer) on the order. Ship at most the reserved quantity; goods still missing must be received first."),
];

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, Bytes, to_bytes};

    async fn body(response: Response) -> Bytes {
        to_bytes(response.into_body(), 4096).await.unwrap()
    }

    #[tokio::test]
    async fn a_bare_refusal_says_why_and_other_responses_pass() {
        let (method, route, status, code, _, detail) = REASONS[0];
        let refused = explained(method, Some(route), status.into_response());
        assert_eq!(refused.status(), status);
        assert_eq!(
            refused.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
        let problem: serde_json::Value = serde_json::from_slice(&body(refused).await).unwrap();
        assert_eq!(problem["type"], format!("{PROBLEMS}{code}"));
        assert_eq!(problem["detail"], detail);
        assert!(
            body(explained(method, Some("/unknown"), status.into_response()))
                .await
                .is_empty()
        );
        assert!(
            body(explained("GET", Some(route), status.into_response()))
                .await
                .is_empty()
        );
        let own = (status, Body::from("own")).into_response();
        assert_eq!(body(explained(method, Some(route), own)).await, "own");
    }

    #[test]
    fn every_reason_names_a_published_route_once() {
        for (index, (method, route, status, code, title, detail)) in REASONS.iter().enumerate() {
            assert!(CONTRACT.contains(&format!("\n  {route}:")), "{route}");
            assert!(status.is_client_error() && !code.is_empty() && !title.is_empty());
            assert!(detail.ends_with('.'), "{code}");
            assert!(
                REASONS[..index]
                    .iter()
                    .all(|other| (other.0, other.1, other.2) != (*method, *route, *status)),
                "{method} {route} {status}"
            );
        }
    }
}
