use crate::{
    READ, Sales,
    domain::valid_sku,
    scope, storage,
    store::directory::{CombinedEntry, CombinedRead, Cursor, Entry, Filter},
};
use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Search<C> {
    order_number: Option<String>,
    order_id: Option<Uuid>,
    customer_id: Option<Uuid>,
    customer_code: Option<String>,
    sku: Option<String>,
    after: Option<C>,
    limit: Option<u8>,
}

#[derive(Serialize)]
pub(crate) struct Page {
    items: Vec<Entry>,
    next_after: Option<Uuid>,
}

#[derive(Serialize)]
struct CombinedPage {
    items: Vec<CombinedEntry>,
    next_after: Option<String>,
}

impl<C> Search<C> {
    fn limit(&self) -> Result<usize, StatusCode> {
        let limit = self.limit.unwrap_or(25);
        if !(1..=50).contains(&limit) {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(usize::from(limit))
    }

    fn filter(self) -> Result<Option<Filter>, StatusCode> {
        let malformed = self
            .order_number
            .as_deref()
            .is_some_and(|number| !valid_number(number))
            || self.order_id.is_some_and(|id| id.is_nil())
            || self.customer_id.is_some_and(|id| id.is_nil())
            || self
                .customer_code
                .as_deref()
                .is_some_and(|code| code.len() > 32 || !valid_sku(code))
            || self.sku.as_deref().is_some_and(|sku| !valid_sku(sku));
        if malformed {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut filters = [
            self.order_number.map(Filter::Number),
            self.order_id.map(Filter::OrderId),
            self.customer_id.map(Filter::CustomerId),
            self.customer_code.map(Filter::CustomerCode),
            self.sku.map(Filter::Sku),
        ]
        .into_iter()
        .flatten();
        let filter = filters.next();
        if filters.next().is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(filter)
    }
}

pub(crate) fn valid_number(number: &str) -> bool {
    number.strip_prefix("SO-").is_some_and(|digits| {
        (8..=19).contains(&digits.len())
            && digits.bytes().all(|byte| byte.is_ascii_digit())
            && digits != "00000000"
            && (digits.len() == 8 || !digits.starts_with('0'))
    })
}

pub(crate) async fn list(
    State(app): State<Sales>,
    headers: HeaderMap,
    query: Result<Query<Search<Uuid>>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Page>, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let limit = query.limit()?;
    let after = query.after;
    if after.is_some_and(|id| id.is_nil()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let (items, next_after) = app
        .orders
        .directory(scope, query.filter()?, after, limit)
        .await
        .map_err(storage)?;
    Ok(Json(Page { items, next_after }))
}

pub(crate) async fn combined(
    State(app): State<Sales>,
    headers: HeaderMap,
    query: Result<Query<Search<String>>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, StatusCode> {
    let scope = scope(&app.auth, &headers, READ)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let limit = query.limit()?;
    let after = query
        .after
        .as_deref()
        .map(|value| Cursor::parse(value).ok_or(StatusCode::BAD_REQUEST))
        .transpose()?;
    let filter = query.filter()?;
    if after.is_some() && matches!(filter, Some(Filter::Number(_))) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let read = app
        .orders
        .combined_directory(
            scope,
            filter.as_ref(),
            after,
            limit,
            app.partial_orders_enabled,
        )
        .await
        .map_err(storage)?;
    match read {
        CombinedRead::Page { items, next } => Ok(Json(CombinedPage {
            items,
            next_after: next.map(|cursor| cursor.to_string()),
        })
        .into_response()),
        CombinedRead::AmbiguousNumber => Ok((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"code": "ambiguous_order_number"})),
        )
            .into_response()),
    }
}
