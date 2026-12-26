//! Orders the company places with itself, such as a development project. They collect working
//! time, purchases and their costs like any order and are never shipped to a customer or billed.
use crate::{
    CONFIRM, CREATE, Sales, command_rejection,
    domain::{Draft, OrderView},
    letterhead, named_scope,
    refusal::Refusal,
    scope, storage,
    store::Mutation,
};
use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use nabs_identity::NamedScope;
use serde::Deserialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

pub(crate) fn router() -> Router<Sales> {
    Router::new().route("/v1/sales/internal-orders", post(create))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InternalOrder {
    command_id: Uuid,
    title: String,
}

async fn create(
    State(app): State<Sales>,
    headers: HeaderMap,
    input: Result<Json<InternalOrder>, JsonRejection>,
) -> Result<(StatusCode, Json<OrderView>), Refusal> {
    scope(&app.auth, &headers, CREATE)?;
    let by: NamedScope = named_scope(&app.auth, &headers, CONFIRM)?;
    let Json(input) = input.map_err(command_rejection)?;
    if input.command_id.is_nil() {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let issuing = crate::invoice::issuing(&app, &headers, by.scope).await?;
    let company = letterhead::own_customer(&headers, by.scope)
        .await?
        .ok_or_else(Refusal::company_missing)?;
    let at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let draft = Draft::for_itself(input.command_id, input.title, company, at)?;
    let trace = crate::traceparent(&headers).map(str::to_owned);
    let saved = app
        .orders
        .create_internal(by.scope, &draft, issuing.revision, trace)
        .await
        .map_err(storage)?;
    match saved {
        Mutation::Saved(order) => Ok((StatusCode::CREATED, Json(*order))),
        _ => Err(StatusCode::CONFLICT.into()),
    }
}
