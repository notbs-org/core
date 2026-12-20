use super::{
    Rejection, Result,
    catalog::{Criterion, Match, criteria_filter, validate_filters},
    exact_path,
    model::Object,
    repository::assignment_lookup,
};
use crate::{
    article_search::page::{InvalidPage, Page, PageQuery, Position, Sort, read_page},
    domain::Scope,
    store::Store,
};
use axum::{
    Extension, Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Search {
    query: String,
    #[serde(default)]
    criteria: Vec<Object<Criterion>>,
    #[serde(default)]
    sort: Sort,
    limit: Option<u8>,
    after: Option<Object<Position>>,
}

pub(super) async fn search(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(path): Path<(String, String)>,
    headers: HeaderMap,
    body: std::result::Result<Json<Object<Search>>, JsonRejection>,
) -> Result<Json<Page<Match>>> {
    let class = exact_path(path)?;
    let Json(Object(request)) = body.map_err(|error| {
        Rejection::Body(match error.status() {
            status @ (StatusCode::PAYLOAD_TOO_LARGE | StatusCode::UNSUPPORTED_MEDIA_TYPE) => status,
            _ => StatusCode::BAD_REQUEST,
        })
    })?;
    let query = PageQuery::new(
        &request.query,
        request.sort,
        request.limit,
        request.after.map(|Object(after)| after),
    )
    .map_err(|error| match error {
        InvalidPage::Query => Rejection::Invalid("Invalid Article search query"),
        InvalidPage::PositionOrLimit => Rejection::BadQuery,
    })?;
    let filters = criteria_filter(
        request
            .criteria
            .into_iter()
            .map(|Object(item)| item)
            .collect(),
    )?;
    validate_filters(&store, scope, class, &filters, &headers).await?;

    let lookup = assignment_lookup(scope, class, &filters)?;
    let page = read_page(&store, scope, query, Some(lookup))
        .await?
        .map_err(|_| Rejection::BadQuery)?;
    let items = page
        .items
        .into_iter()
        .map(|hit| {
            let assignment = hit
                .assignment
                .ok_or_else(|| mongodb::error::Error::custom("Missing classification result"))?;
            Ok(Match {
                article: hit.article,
                assignment_revision: assignment.supported_revision()?,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Json(Page {
        items,
        next_after: page.next_after,
        truncated: page.truncated,
    }))
}

/// Class constraint a combined Article catalog query may add to its filters.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClassFilter {
    class_id: String,
    class_revision: i32,
    #[serde(default)]
    criteria: Vec<Object<Criterion>>,
}

/// Validates the class filter against this scope and returns the assignment
/// lookup stage that restricts Articles to the class and its attribute criteria.
pub(crate) async fn class_lookup(
    store: &Store,
    scope: Scope,
    filter: ClassFilter,
    headers: &HeaderMap,
) -> std::result::Result<mongodb::bson::Document, Box<axum::response::Response>> {
    use axum::response::IntoResponse;
    async {
        if filter.class_revision <= 0 {
            return Err(Rejection::BadPath);
        }
        let class = (super::id(&filter.class_id)?, filter.class_revision);
        let filters = criteria_filter(
            filter
                .criteria
                .into_iter()
                .map(|Object(item)| item)
                .collect(),
        )?;
        validate_filters(store, scope, class, &filters, headers).await?;
        Ok(assignment_lookup(scope, class, &filters)?)
    }
    .await
    .map_err(|rejection| Box::new(rejection.into_response()))
}
