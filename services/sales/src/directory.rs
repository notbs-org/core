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
use nabs_identity::Scope;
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
    /// The order a delivery note belongs to.
    delivery_note_number: Option<String>,
    /// Orders carrying this tag (any case); like the other filters, alone.
    tag: Option<String>,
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

    /// The filter, with a tag read as the IDs of the orders carrying it.
    async fn resolve(mut self, app: &Sales, scope: Scope) -> Result<Option<Filter>, StatusCode> {
        let tag = self.tag.take();
        let filter = self.filter()?;
        let Some(tag) = tag else {
            return Ok(filter);
        };
        if filter.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let ids = app
            .orders
            .order_tags()
            .tagged(scope.tenant, scope.organization, &tag)
            .await
            .map_err(storage)?;
        Ok(Some(Filter::Ids(ids)))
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
            || self.sku.as_deref().is_some_and(|sku| !valid_sku(sku))
            || self
                .delivery_note_number
                .as_deref()
                .is_some_and(|number| !valid_note(number));
        if malformed {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut filters = [
            self.order_number.map(Filter::Number),
            self.order_id.map(Filter::OrderId),
            self.customer_id.map(Filter::CustomerId),
            self.customer_code.map(Filter::CustomerCode),
            self.sku.map(Filter::Sku),
            self.delivery_note_number.map(Filter::DeliveryNote),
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
    numbered(number, "SO-")
}

fn valid_note(number: &str) -> bool {
    numbered(number, "DN-")
}

fn numbered(number: &str, prefix: &str) -> bool {
    number.strip_prefix(prefix).is_some_and(|digits| {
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
    let filter = query.resolve(&app, scope).await?;
    let (mut items, next_after) = app
        .orders
        .directory(scope, filter, after, limit)
        .await
        .map_err(storage)?;
    let mut tags = app
        .orders
        .order_tags()
        .of(
            scope.tenant,
            scope.organization,
            items.iter().map(|item| item.order.id().to_string()),
        )
        .await
        .map_err(storage)?;
    for item in &mut items {
        let id = item.order.id().to_string();
        item.order.set_tags(tags.remove(&id).unwrap_or_default());
        item.order.drop_texts();
    }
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
    let filter = query.resolve(&app, scope).await?;
    if after.is_some() && matches!(filter, Some(Filter::Number(_))) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let read = app
        .orders
        .combined_directory(scope, filter.as_ref(), after, limit, &today)
        .await
        .map_err(storage)?;
    match read {
        CombinedRead::Page { mut items, next } => {
            let mut tags = app
                .orders
                .order_tags()
                .of(
                    scope.tenant,
                    scope.organization,
                    items.iter().map(|item| item.id().to_string()),
                )
                .await
                .map_err(storage)?;
            for item in &mut items {
                let id = item.id().to_string();
                item.set_tags(tags.remove(&id).unwrap_or_default());
            }
            Ok(Json(CombinedPage {
                items,
                next_after: next.map(|cursor| cursor.to_string()),
            })
            .into_response())
        }
        CombinedRead::AmbiguousNumber => Ok((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"code": "ambiguous_order_number"})),
        )
            .into_response()),
    }
}
