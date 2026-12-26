//! Incoming payments of a bank statement, each with the invoice it names or may be for. Nothing is stored: a
//! person confirms a payment with the command of the invoice's payments.
use crate::{
    Sales,
    domain::{
        bank_match::{Entry, Known, matched},
        bank_statement::{self, MAX_BYTES},
    },
    invoice::VIEW,
    refusal::Refusal,
    scope, storage,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header},
    routing::post,
};
use serde::Serialize;

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route("/v1/sales/bank-statements:read", post(read))
        .layer(DefaultBodyLimit::max(MAX_BYTES))
}

#[derive(Serialize)]
struct Statement {
    items: Vec<Entry>,
}

async fn read(
    State(app): State<Sales>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Statement>, Refusal> {
    let caller = scope(&app.auth, &headers, "sales.payment.record")?;
    scope(&app.auth, &headers, VIEW)?;
    let media_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_ascii_lowercase());
    if !matches!(media_type.as_deref(), Some("application/xml" | "text/xml")) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE.into());
    }
    let incoming = bank_statement::read(&body, caller.organization)
        .map_err(|reason| Refusal::bank_statement(reason.detail()))?;
    let today = app
        .orders
        .company_now(caller)
        .await
        .map_err(storage)?
        .date();
    let orders = app
        .orders
        .orders_for_statement(caller, &incoming)
        .await
        .map_err(storage)?;
    let known: Vec<Known> = app
        .orders
        .invoices_for_statement(caller, today, &incoming)
        .await
        .map_err(storage)?
        .into_iter()
        .map(|saved| Known {
            item: saved.item(today),
            payments: saved
                .payments
                .into_iter()
                .map(|p| p.entry.payment)
                // Money that went back never came in.
                .filter(|payment| !payment.refund)
                .collect(),
        })
        .collect();
    Ok(Json(Statement {
        items: matched(incoming, &known, &orders, today),
    }))
}
