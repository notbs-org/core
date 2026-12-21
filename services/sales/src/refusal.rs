//! Why a command of the order flow was refused, in words a screen can show. A refusal the
//! handler answered with a bare status gets a problem whose `type` ends in a stable code and
//! whose `detail` says what to change; every other response passes unchanged.
use crate::domain::{NotQuotable, OfferError};
use axum::{
    Json,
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

/// A refused command: a bare status that [`explain`] words, or a problem that names the
/// records it is about.
pub(crate) struct Refusal(Box<Response>);

impl From<StatusCode> for Refusal {
    fn from(status: StatusCode) -> Self {
        Self(Box::new(status.into_response()))
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        *self.0
    }
}

impl From<NotQuotable> for Refusal {
    fn from(reason: NotQuotable) -> Self {
        match reason {
            NotQuotable::Customer => StatusCode::UNPROCESSABLE_ENTITY.into(),
            NotQuotable::Currency { customer, currency } => customer_currency(&customer, &currency),
        }
    }
}

/// A line cannot be quoted; `sku` names its article for a client that words the refusal itself.
impl From<OfferError> for Refusal {
    fn from(error: OfferError) -> Self {
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        let (code, title, detail, sku) = match error {
            OfferError::NoPrice { sku } => (
                LINE_PRICE_MISSING,
                "Article without a sales price",
                format!("{sku} has no sales price in EUR. Enter a price on the line."),
                sku,
            ),
            OfferError::Unit { sku } => (
                LINE_UNIT,
                "Unit does not fit the article",
                format!(
                    "{sku} is sold in another unit. Goods are sold per EA, services per H or LS, \
                     and the price uses the unit of the quantity."
                ),
                sku,
            ),
            OfferError::UnknownArticle { sku } => (
                LINE_ARTICLE_UNKNOWN,
                "Article not for sale",
                format!("{sku} is not an article of this company or is discontinued."),
                sku,
            ),
            OfferError::Line | OfferError::Value(_) => return status.into(),
        };
        let body = serde_json::json!({
            "type": format!("{PROBLEMS}{code}"),
            "title": title,
            "status": status.as_u16(),
            "detail": detail,
            "sku": sku,
        });
        Self(Box::new(
            (
                status,
                [(header::CONTENT_TYPE, "application/problem+json")],
                Json(body),
            )
                .into_response(),
        ))
    }
}

/// The customer bills in a currency Sales does not sell in; `customer` and `currency` name it
/// for a client that words the refusal itself.
fn customer_currency(customer: &str, currency: &str) -> Refusal {
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    let body = serde_json::json!({
        "type": format!("{PROBLEMS}{CUSTOMER_CURRENCY}"),
        "title": "Customer currency not supported",
        "status": status.as_u16(),
        "detail": format!("{customer} bills in {currency}. Quotations and orders are only \
            possible for customers billing in EUR; change the customer's currency to EUR."),
        "customer": customer,
        "currency": currency,
    });
    Refusal(Box::new(
        (
            status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            Json(body),
        )
            .into_response(),
    ))
}

/// The code of a refusal for a customer whose profile currency is not EUR.
const CUSTOMER_CURRENCY: &str = "sales-customer-currency-unsupported";
const LINE_PRICE_MISSING: &str = "sales-line-price-missing";
const LINE_UNIT: &str = "sales-line-unit";
const LINE_ARTICLE_UNKNOWN: &str = "sales-line-article-unknown";

#[cfg(test)]
const CONTRACT: &str = include_str!("../../../contracts/openapi/sales-v1.yaml");

const CONFLICT: StatusCode = StatusCode::CONFLICT;
const INVALID: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;

const QUOTATION_LINES: &str = "The customer, an article, a quantity or the requested delivery \
    date cannot be quoted. The customer must be an active customer, every quantity more than 0 \
    and at most 1000 (whole EA or LS, hours to the hundredth), and the delivery date today or later.";
const DECISION: &str = "Only an issued quotation that is still valid can be accepted or \
    declined, at its current revision. Reload the quotation to see its status.";

#[rustfmt::skip]
const REASONS: &[Reason] = &[
    ("POST", "/v1/sales/quotations", CONFLICT, "sales-quotation-id-in-use", "Quotation ID in use",
     "This quotation ID already belongs to another quotation. Create the quotation with a new ID."),
    ("POST", "/v1/sales/quotations", INVALID, "sales-quotation-lines", "Lines cannot be quoted", QUOTATION_LINES),
    ("PUT", "/v1/sales/quotations/{id}", CONFLICT, "sales-quotation-not-editable", "Quotation not editable",
     "Only a draft quotation can be changed, and only at its current revision. Reload it; an issued quotation is not changed."),
    ("PUT", "/v1/sales/quotations/{id}", INVALID, "sales-quotation-lines", "Lines cannot be quoted", QUOTATION_LINES),
    ("POST", "/v1/sales/quotations/{id}/issue", CONFLICT, "sales-quotation-not-issuable", "Quotation not issuable",
     "The quotation is no longer a draft or was changed meanwhile. Reload it and issue its current revision."),
    ("POST", "/v1/sales/quotations/{id}/issue", INVALID, "sales-quotation-valid-until", "Validity in the past",
     "valid_until must be a date and time in the future."),
    ("POST", "/v1/sales/quotations/{id}/accept", CONFLICT, "sales-quotation-not-open", "Quotation not open", DECISION),
    ("POST", "/v1/sales/quotations/{id}/accept", INVALID, "sales-quotation-expired", "Quotation expired",
     "The quotation has expired. Issue a new quotation to the customer."),
    ("POST", "/v1/sales/quotations/{id}/decline", CONFLICT, "sales-quotation-not-open", "Quotation not open", DECISION),
    ("POST", "/v1/sales/quotations/{id}/decline", INVALID, "sales-quotation-expired", "Quotation expired",
     "The quotation has expired; it needs no decision."),
    ("POST", "/v1/sales/quotations/{id}/conversion", CONFLICT, "sales-quotation-not-convertible", "Quotation not convertible",
     "Only an accepted quotation converts into an order, once, at its current revision. Reload it: it may already have an order."),
    ("POST", "/v1/sales/quotations/{id}/conversion", INVALID, "sales-delivery-date-past", "Delivery date in the past",
     "The delivery date lies in the past. Choose today or a later date."),
    ("POST", "/v1/sales/orders/{id}/confirmation", CONFLICT, "sales-order-not-confirmable", "Order not confirmable",
     "The order was changed meanwhile or is already confirmed or cancelled. Reload it and confirm its current revision."),
    ("POST", "/v1/sales/orders/{id}/change", CONFLICT, "sales-order-changed", "Order changed meanwhile",
     "The order was changed meanwhile, or this command ID was used for another change. Reload the order and change its current revision."),
    ("POST", "/v1/sales/orders/{id}/change", INVALID, "sales-order-not-changeable", "Order cannot change",
     "The change cannot be applied: goods have shipped, a service is invoiced, a line of a service already done would change, the order is cancelled, the delivery date lies in the past, or a line or quantity is not valid. After shipping, cancel the open rest instead."),
    ("POST", "/v1/sales/orders/{id}/cancellation", CONFLICT, "sales-order-changed", "Order changed meanwhile",
     "The order was changed meanwhile, or this command ID was used for another change. Reload the order and cancel its current revision."),
    ("POST", "/v1/sales/orders/{id}/cancellation", INVALID, "sales-order-not-cancellable", "Order cannot be cancelled",
     "Goods of this order have shipped, a service is invoiced or it is already cancelled. Cancel the open rest instead."),
    ("POST", "/v1/sales/orders/{id}/remainder-cancellation", CONFLICT, "sales-order-changed", "Order changed meanwhile",
     "The order was changed meanwhile, or this command ID was used for another change. Reload the order and try again."),
    ("POST", "/v1/sales/orders/{id}/remainder-cancellation", INVALID, "sales-order-no-open-rest", "No open rest to cancel",
     "Only a confirmed order with an open rest can shrink, each line to at least what shipped. If nothing shipped yet, cancel the order."),
    ("POST", "/v1/sales/orders/{id}/invoices", CONFLICT, "sales-invoice-not-issuable", "Invoice not issuable",
     "The order is not confirmed, was changed meanwhile, or a delivery note or service is already billed. Reload the order and bill what is not yet invoiced."),
    ("POST", "/v1/sales/orders/{id}/invoices", INVALID, "sales-invoice-invalid", "Invoice cannot be issued",
     "Nothing is left to bill, a delivery note is not one of this order's shipments, a service is not done yet, a VAT rate names a line the invoice does not bill, or payment days are out of range."),
    ("POST", "/v1/sales/invoices/{id}/payments", CONFLICT, "sales-payment-exceeds-balance", "Payment not recorded",
     "The payment is more than the open balance of the invoice, or this command ID was used for another payment. Reload the invoice and record at most its balance."),
    ("POST", "/v1/sales/invoices/{id}/payments", INVALID, "sales-payment-invalid", "Payment not valid",
     "A payment needs an amount in the invoice currency other than zero, a payment date no later than today and a reference."),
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

    #[tokio::test]
    async fn a_foreign_currency_customer_is_named_with_the_currency() {
        let refused = Refusal::from(NotQuotable::Currency {
            customer: "K-10002".into(),
            currency: "CHF".into(),
        })
        .into_response();
        assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let problem: serde_json::Value = serde_json::from_slice(&body(refused).await).unwrap();
        assert_eq!(problem["type"], format!("{PROBLEMS}{CUSTOMER_CURRENCY}"));
        assert_eq!(
            (&problem["customer"], &problem["currency"]),
            (&"K-10002".into(), &"CHF".into())
        );
        assert!(
            problem["detail"]
                .as_str()
                .unwrap()
                .starts_with("K-10002 bills in CHF.")
        );
        assert!(CONTRACT.contains(CUSTOMER_CURRENCY));
        for code in [LINE_PRICE_MISSING, LINE_UNIT, LINE_ARTICLE_UNKNOWN] {
            assert!(CONTRACT.contains(code), "{code}");
        }
        let sku = "LE-B-001".to_owned();
        let unpriced = Refusal::from(OfferError::NoPrice { sku }).into_response();
        let problem: serde_json::Value = serde_json::from_slice(&body(unpriced).await).unwrap();
        assert_eq!(problem["sku"], "LE-B-001");
        assert_eq!(problem["type"], format!("{PROBLEMS}{LINE_PRICE_MISSING}"));
        let other = Refusal::from(NotQuotable::Customer).into_response();
        assert!(body(other).await.is_empty());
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
