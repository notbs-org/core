//! Change and cancel an order before anything ships, cancel its open rest after, mark its
//! service lines done, and its
//! printable order confirmation.
use crate::{
    READ, Sales, catalog, command_rejection,
    domain::{AmendOrder, CancelOrder, ChangeOrder, OrderView, ReduceOrder, price_new_lines},
    named_scope,
    quotation::{pdf_headers, printed},
    refusal::Refusal,
    scope, storage,
    store::{MarkedDone, Mutation, OrderMutation, issued::Paper},
    traceparent,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use nabs_identity::NamedScope;
use uuid::Uuid;

const CHANGE: &str = "sales.order.change";
const CANCEL: &str = "sales.order.cancel";
pub(crate) const SERVICE_DONE: &str = "sales.order.service-done";

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route("/v1/sales/orders/{id}/change", post(change))
        .route("/v1/sales/orders/{id}/details", post(amend))
        .route("/v1/sales/orders/{id}/cancellation", post(cancel))
        .route(
            "/v1/sales/orders/{id}/remainder-cancellation",
            post(cancel_remainder),
        )
        .route(
            "/v1/sales/orders/{id}/service-lines/{line_id}/done",
            post(service_done),
        )
        .route("/v1/sales/orders/{id}/pdf", get(pdf))
        .route(
            "/v1/sales/orders/{id}/revisions/{revision}/pdf",
            get(revision_pdf),
        )
        // A change can name up to 50 lines.
        .layer(DefaultBodyLimit::max(crate::LINES_BODY_LIMIT))
}

fn reply(mutation: Mutation) -> Result<Json<OrderView>, StatusCode> {
    match mutation {
        Mutation::Saved(order) => Ok(Json(*order)),
        Mutation::Missing => Err(StatusCode::NOT_FOUND),
        Mutation::Conflict => Err(StatusCode::CONFLICT),
        Mutation::Rejected => Err(StatusCode::UNPROCESSABLE_ENTITY),
    }
}

async fn change(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<ChangeOrder>, JsonRejection>,
) -> Result<Json<OrderView>, Refusal> {
    let NamedScope { scope, actor_name } = named_scope(&app.auth, &headers, CHANGE)?;
    let Json(input) = input.map_err(command_rejection)?;
    if id.is_nil() || !input.well_formed() {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    // New lines are priced from the catalog before the transaction, and so are the Master
    // Data articles of kept catalog-priced lines whose quantity changes (quantity breaks); the
    // order is read again inside it.
    let new_lines = input.new_lines();
    let kept = input
        .lines
        .iter()
        .flatten()
        .filter_map(|line| Some((line.id?, &line.quantity)));
    let (priced, current) = if new_lines.is_empty() && kept.clone().next().is_none() {
        (Vec::new(), Vec::new())
    } else {
        let Some(saved) = app.orders.get(scope, id).await.map_err(storage)? else {
            return Err(StatusCode::NOT_FOUND.into());
        };
        let gross = saved.draft.offer().prices_include_vat();
        let requantified: Vec<String> = kept
            .filter_map(|(id, quantity)| {
                let line = saved
                    .draft
                    .offer()
                    .lines()
                    .iter()
                    .find(|line| line.id == id)?;
                (line.quantity() != quantity
                    && !line.manual_price()
                    && line.product_revision().is_none())
                .then(|| line.sku().to_owned())
            })
            .collect();
        let wanted: Vec<catalog::Wanted> = new_lines
            .iter()
            .filter(|line| !line.sku.is_empty())
            .map(|line| (line.sku.as_str(), line.product_revision.as_deref()))
            .chain(requantified.iter().map(|sku| (sku.as_str(), None)))
            .collect();
        if wanted.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let products = catalog::products(&headers, scope, &wanted).await?;
            let priced = price_new_lines(&new_lines, &products, gross)?;
            (priced, products)
        }
    };
    let command = OrderMutation::Change {
        input: &input,
        priced: &priced,
        current: &current,
    };
    let trace = traceparent(&headers).map(str::to_owned);
    Ok(reply(
        app.orders
            .mutate((scope, actor_name.as_deref()), id, command, trace)
            .await
            .map_err(storage)?,
    )?)
}

/// Corrects the customer's order number, the place of delivery and prices not yet billed, also
/// after shipping. The customer gets a new order confirmation; what already left keeps its papers.
async fn amend(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<AmendOrder>, JsonRejection>,
) -> Result<Json<OrderView>, StatusCode> {
    let NamedScope { scope, actor_name } = named_scope(&app.auth, &headers, CHANGE)?;
    let Json(input) = input.map_err(command_rejection)?;
    if id.is_nil() || !input.well_formed() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let trace = traceparent(&headers).map(str::to_owned);
    reply(
        app.orders
            .mutate(
                (scope, actor_name.as_deref()),
                id,
                OrderMutation::Amend(&input),
                trace,
            )
            .await
            .map_err(storage)?,
    )
}

async fn cancel(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<CancelOrder>, JsonRejection>,
) -> Result<Json<OrderView>, StatusCode> {
    let NamedScope { scope, actor_name } = named_scope(&app.auth, &headers, CANCEL)?;
    let Json(input) = input.map_err(command_rejection)?;
    if id.is_nil() || !input.well_formed() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let trace = traceparent(&headers).map(str::to_owned);
    reply(
        app.orders
            .mutate(
                (scope, actor_name.as_deref()),
                id,
                OrderMutation::Cancel(&input),
                trace,
            )
            .await
            .map_err(storage)?,
    )
}

/// Cancels the open rest of a confirmed, partly shipped order (the customer no longer wants
/// it): named lines shrink to a quantity not below what shipped, or every line to what shipped.
/// The change event lets Inventory release the reservations to waiting orders.
async fn cancel_remainder(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    input: Result<Json<ReduceOrder>, JsonRejection>,
) -> Result<Json<OrderView>, StatusCode> {
    let NamedScope { scope, actor_name } = named_scope(&app.auth, &headers, CANCEL)?;
    let Json(input) = input.map_err(command_rejection)?;
    if id.is_nil() || !input.well_formed() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let trace = traceparent(&headers).map(str::to_owned);
    reply(
        app.orders
            .mutate(
                (scope, actor_name.as_deref()),
                id,
                OrderMutation::Reduce(&input),
                trace,
            )
            .await
            .map_err(storage)?,
    )
}

/// Marks a service line of a confirmed order done: no stock, no delivery note. Repeating it
/// returns the order unchanged.
async fn service_done(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path((id, line_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<OrderView>, StatusCode> {
    let NamedScope { scope, actor_name } = named_scope(&app.auth, &headers, SERVICE_DONE)?;
    if id.is_nil() || line_id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    match app
        .orders
        .mark_service_done((scope, actor_name.as_deref()), id, line_id)
        .await
        .map_err(storage)?
    {
        MarkedDone::Saved(order) => Ok(Json(*order)),
        MarkedDone::Missing => Err(StatusCode::NOT_FOUND),
        MarkedDone::Rejected => Err(StatusCode::UNPROCESSABLE_ENTITY),
    }
}

/// The order confirmation of a confirmed order at its current revision. Drafts have none.
async fn pdf(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    confirmation(&app, &headers, id, None).await
}

/// The order confirmation as it was issued at this revision.
async fn revision_pdf(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path((id, revision)): Path<(Uuid, u32)>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    confirmation(&app, &headers, id, Some(revision)).await
}

async fn confirmation(
    app: &Sales,
    headers: &HeaderMap,
    id: Uuid,
    revision: Option<u32>,
) -> Result<(HeaderMap, Vec<u8>), StatusCode> {
    let scope = scope(&app.auth, headers, READ)?;
    if id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let saved = app
        .orders
        .get(scope, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let number = saved.document_number().ok_or(StatusCode::CONFLICT)?;
    let current = saved.current().revision();
    let revision = revision.unwrap_or(current);
    let document = if revision == current {
        printed(app, scope, Paper::Order(&saved)).await?
    } else {
        app.orders
            .order_confirmation(scope, id, revision)
            .await
            .map_err(storage)?
            .ok_or(StatusCode::NOT_FOUND)?
    };
    Ok((pdf_headers(&format!("{number}-r{revision}"))?, document))
}
