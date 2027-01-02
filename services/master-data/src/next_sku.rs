//! `GET /v1/articles:next-sku?prefix=MB-` proposes the next free article number of a series: one
//! after its highest. Nothing is reserved; who registers it first has it.
use crate::{
    http::{authorize, problem, unavailable},
    store::Store,
};
use axum::{
    Extension, Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::get,
};
use mongodb::bson::{Document, doc};
use nabs_identity::{Auth, Scope};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

const MAX_SKU: usize = 32;
/// Digits of the first number of a series.
const FIRST_WIDTH: usize = 3;
/// More digits are no counted series.
const MAX_DIGITS: usize = 15;
const DEADLINE: Duration = Duration::from_secs(2);

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    Router::new().route(
        "/v1/articles:next-sku",
        get(next).layer(middleware::from_fn_with_state(
            (auth.clone(), "master-data.article.read"),
            authorize,
        )),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Series {
    /// What all numbers of the series begin with; empty for numbers of digits only.
    prefix: String,
}

/// The number after `highest` (value and digits), with as many digits or one more.
pub(crate) fn after(prefix: &str, highest: Option<(i64, usize)>) -> Option<String> {
    let (number, width) = match highest {
        Some((number, width)) => (number.checked_add(1)?, width),
        None => (1, FIRST_WIDTH.min(MAX_SKU.checked_sub(prefix.len())?)),
    };
    let sku = format!("{prefix}{number:0width$}");
    (sku.len() <= MAX_SKU).then_some(sku)
}

/// The pipeline that finds the highest number of a series. `prefix` holds A-Z, 0-9 and hyphens,
/// none of which means anything else in a pattern.
fn highest(scope: Scope, prefix: &str) -> Vec<Document> {
    let mut series = Store::scope_selector(scope);
    series.insert(
        "sku",
        doc! {"$regex": format!("^{prefix}[0-9]{{1,{MAX_DIGITS}}}$")},
    );
    let length = i32::try_from(prefix.len()).unwrap_or(i32::MAX);
    vec![
        doc! {"$match": series},
        doc! {"$project": {"_id": 0, "digits": {"$substrBytes": ["$sku", length, -1]}}},
        doc! {"$project": {
            "number": {"$toLong": "$digits"},
            "width": {"$strLenBytes": "$digits"},
        }},
        doc! {"$sort": {"number": -1, "width": -1}},
        doc! {"$limit": 1},
    ]
}

async fn next(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    query: Result<Query<Series>, QueryRejection>,
) -> Response {
    let Ok(Query(Series { prefix })) = query else {
        return problem(
            StatusCode::BAD_REQUEST,
            "Provide exactly one prefix parameter",
        );
    };
    if prefix.len() >= MAX_SKU
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
    {
        return problem(
            StatusCode::BAD_REQUEST,
            "A prefix has at most 31 characters: A-Z, 0-9 and hyphens",
        );
    }
    let found = match store.first_article(highest(scope, &prefix), DEADLINE).await {
        Ok(found) => found.and_then(|row| {
            let width = usize::try_from(row.get_i32("width").ok()?).ok()?;
            Some((row.get_i64("number").ok()?, width))
        }),
        Err(error) => return unavailable("next_article_sku", error),
    };
    match after(&prefix, found) {
        Some(sku) if nabs_article_code::is_valid(&sku) => {
            Json(json!({ "sku": sku })).into_response()
        }
        _ => problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "There is no article number left with this prefix",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_number_keeps_its_digits() {
        assert_eq!(after("MB-", Some((11, 3))).as_deref(), Some("MB-012"));
        assert_eq!(after("MB-", Some((999, 3))).as_deref(), Some("MB-1000"));
        assert_eq!(after("", Some((100_234, 6))).as_deref(), Some("100235"));
        assert_eq!(after("MB-", None).as_deref(), Some("MB-001"));
        let long = "A".repeat(31);
        assert_eq!(after(&long, None), Some(format!("{long}1")));
        assert_eq!(after(&long, Some((9, 1))), None);
    }
}
