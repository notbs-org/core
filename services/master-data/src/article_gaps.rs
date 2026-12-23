//! What is missing on Articles in use, so a person can complete it: a class, a sales price or a
//! preferred supplier. Nothing is changed here. Only what the kind of article needs is missed:
//! a bought-in part has no sales price to miss, a machine no supplier.
use crate::{
    article_commercial::Kind,
    classification::CURRENT_ASSIGNMENTS,
    domain::Scope,
    http::{authorize, unavailable},
    store::Store,
};
use axum::{
    Extension, Json, Router,
    extract::State,
    middleware,
    response::{IntoResponse, Response},
    routing::get,
};
use mongodb::bson::{Bson, Document, doc, to_bson};
use nabs_identity::Auth;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

/// Articles named per gap; the count says how many there are.
const MAX_NAMED: i64 = 50;
const DB_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Missing {
    Class,
    SalesPrice,
    Supplier,
}

#[derive(Deserialize, Serialize)]
struct Named {
    #[serde(alias = "_id", with = "uuid::serde::hyphenated")]
    id: Uuid,
    sku: String,
    name: String,
}

#[derive(Serialize)]
struct Gap {
    missing: Missing,
    count: u64,
    /// The first ones by SKU.
    articles: Vec<Named>,
}

#[derive(Serialize)]
struct Gaps {
    items: Vec<Gap>,
}

fn kinds(kinds: &[Kind]) -> Bson {
    kinds
        .iter()
        .filter_map(|kind| to_bson(kind).ok())
        .collect::<Vec<_>>()
        .into()
}

impl Missing {
    /// The stages after the scope and lifecycle match that leave the Articles with this gap.
    fn stages(self, scope: Scope) -> Vec<Document> {
        match self {
            Self::Class => vec![
                doc! {"$lookup": {
                    "from": CURRENT_ASSIGNMENTS,
                    "localField": "_id",
                    "foreignField": "id",
                    "pipeline": [
                        {"$match": Store::scope_selector(scope)},
                        {"$project": {"_id": 1}},
                    ],
                    "as": "class",
                }},
                doc! {"$match": {"class": []}},
            ],
            // Without commercial facts nobody has said yet whether it is sold.
            Self::SalesPrice => vec![doc! {"$match": {
                "commercial.sales_price": null,
                "commercial.kind": {"$in": kinds(&[
                    Kind::Goods, Kind::Machine, Kind::SparePart, Kind::Service,
                ])},
            }}],
            Self::Supplier => vec![doc! {"$match": {
                "commercial.preferred_supplier": null,
                "commercial.kind": {"$in": kinds(&[Kind::Goods, Kind::BoughtInPart])},
            }}],
        }
    }
}

async fn gap(store: &Store, scope: Scope, missing: Missing) -> mongodb::error::Result<Gap> {
    #[derive(Deserialize)]
    struct Found {
        count: Option<i64>,
        articles: Vec<Named>,
    }
    let mut selector = Store::scope_selector(scope);
    selector.insert("management.lifecycle", doc! {"$in": ["active", null]});
    let mut pipeline = vec![doc! {"$match": selector}];
    pipeline.extend(missing.stages(scope));
    pipeline.push(doc! {"$facet": {
        "total": [{"$count": "count"}],
        "articles": [
            {"$sort": {"sku": 1}},
            {"$limit": MAX_NAMED},
            {"$project": {"sku": 1, "name": 1}},
        ],
    }});
    pipeline.push(doc! {"$project": {
        "count": {"$convert": {"input": {"$first": "$total.count"}, "to": "long"}},
        "articles": 1,
    }});
    let mut cursor = store
        .articles()
        .aggregate(pipeline)
        .max_time(DB_TIMEOUT)
        .with_type::<Found>()
        .await?;
    let found = if cursor.advance().await? {
        cursor.deserialize_current()?
    } else {
        Found {
            count: None,
            articles: Vec::new(),
        }
    };
    Ok(Gap {
        missing,
        count: found.count.unwrap_or(0).unsigned_abs(),
        articles: found.articles,
    })
}

async fn list(State(store): State<Store>, Extension(scope): Extension<Scope>) -> Response {
    let found = tokio::try_join!(
        gap(&store, scope, Missing::Class),
        gap(&store, scope, Missing::SalesPrice),
        gap(&store, scope, Missing::Supplier),
    );
    match found {
        Ok((class, price, supplier)) => Json(Gaps {
            items: vec![class, price, supplier],
        })
        .into_response(),
        Err(error) => unavailable("article_gaps", error),
    }
}

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    Router::new().route(
        "/v1/articles:gaps",
        get(list).layer(middleware::from_fn_with_state(
            (auth.clone(), "master-data.article.read"),
            authorize,
        )),
    )
}
