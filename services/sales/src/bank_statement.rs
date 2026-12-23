//! Incoming payments of a bank statement, each with the invoice it names. Nothing is stored: a
//! person confirms a payment with the command of the invoice's payments.
use crate::{
    Sales,
    domain::{
        bank_statement::{self, MAX_BYTES},
        payment::{Item, RecordPayment},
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
use std::collections::HashMap;
use time::OffsetDateTime;
use uuid::Uuid;

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route("/v1/sales/bank-statements:read", post(read))
        .layer(DefaultBodyLimit::max(MAX_BYTES))
}

#[derive(Serialize)]
struct Statement {
    items: Vec<Entry>,
}

#[derive(Serialize)]
struct Entry {
    payment: RecordPayment,
    #[serde(skip_serializing_if = "Option::is_none")]
    payer: Option<String>,
    /// Where the payment is recorded, else the only invoice its text names.
    #[serde(skip_serializing_if = "Option::is_none")]
    invoice: Option<Item>,
    recorded: bool,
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
    let numbers = incoming.iter().flat_map(|entry| entry.numbers.iter());
    let commands = incoming.iter().map(|entry| entry.payment.command_id);
    let today = OffsetDateTime::now_utc().date();
    let mut by_number: HashMap<String, Item> = HashMap::new();
    let mut by_command: HashMap<Uuid, String> = HashMap::new();
    for saved in app
        .orders
        .invoices_paid_by(caller, numbers, commands)
        .await
        .map_err(storage)?
    {
        let item = saved.item(today);
        for paid in &saved.payments {
            by_command.insert(paid.entry.payment.command_id, item.invoice_number.clone());
        }
        by_number.insert(item.invoice_number.clone(), item);
    }
    let items = incoming
        .into_iter()
        .map(|entry| {
            let recorded = by_command.get(&entry.payment.command_id);
            let mut named = entry
                .numbers
                .iter()
                .filter_map(|number| by_number.get(number));
            let invoice = match recorded {
                Some(number) => by_number.get(number),
                // A text that names several invoices is a person's decision.
                None => named.next().filter(|_| named.next().is_none()),
            };
            Entry {
                invoice: invoice.cloned(),
                recorded: recorded.is_some(),
                payment: entry.payment,
                payer: entry.payer,
            }
        })
        .collect();
    Ok(Json(Statement { items }))
}
