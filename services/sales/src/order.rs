//! Change and cancel an order before anything ships, cancel its open rest after, mark its
//! service lines done, and its
//! printable order confirmation.
use crate::{
    READ, Sales, catalog, command_rejection,
    domain::{
        CancelOrder, ChangeOrder, Heading, OrderView, ReduceOrder, Status, price_new_lines,
        render_document,
    },
    named_scope,
    refusal::Refusal,
    scope, storage,
    store::{MarkedDone, Mutation, OrderMutation},
    traceparent,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    routing::{get, post},
};
use nabs_identity::NamedScope;
use uuid::Uuid;

const CHANGE: &str = "sales.order.change";
const CANCEL: &str = "sales.order.cancel";
const SERVICE_DONE: &str = "sales.order.service-done";

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route("/v1/sales/orders/{id}/change", post(change))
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
            let priced = price_new_lines(&new_lines, &products)?;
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
    let scope = scope(&app.auth, &headers, READ)?;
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
    let order = saved.current();
    if order.status() == Status::Draft {
        return Err(StatusCode::CONFLICT);
    }
    let letterhead = app
        .orders
        .printed_letterhead(scope, saved.letterhead_revision())
        .await
        .map_err(storage)?;
    let document = render_document(
        &Heading::order_confirmation(&number, &order),
        order.offer(),
        letterhead.as_ref(),
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/pdf"),
    );
    let disposition = HeaderValue::try_from(format!(
        "inline; filename=\"{number}-r{}.pdf\"",
        order.revision()
    ))
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    Ok((headers, document))
}
