use super::{Query, Rank};
use crate::{
    domain::{ArticleSummary, Scope, validate_article_name, validate_sku},
    http::{problem, unavailable},
    store::{
        ARTICLE_SKU_INDEX, ATTRIBUTE_TEXT, SEARCH_INDEX, SEARCH_KEYS, SEARCH_NAME_INDEX, Store,
    },
};
use axum::{
    Extension, Json,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use mongodb::{
    bson::{Document, doc},
    error,
    options::Hint,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::time::timeout;

const RELEVANCE: [Rank; 6] = [
    Rank::BinaryExact,
    Rank::NormalizedExact,
    Rank::Token,
    Rank::Prefix,
    Rank::Inside,
    Rank::Fuzzy,
];

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Sort {
    #[default]
    Relevance,
    Name,
    Sku,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Position {
    pub(crate) sku: String,
    pub(crate) name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    query: String,
    #[serde(default)]
    sort: Sort,
    limit: Option<u8>,
    after: Option<Position>,
}

pub(crate) struct PageQuery {
    query: Query,
    sort: Sort,
    limit: u8,
    after: Option<(Rank, Position)>,
    /// A position whose SKU and name do not match: found through a text attribute value.
    unranked: Option<Position>,
    filter: Document,
}

pub(crate) enum InvalidPage {
    Query,
    PositionOrLimit,
}

impl PageQuery {
    pub(crate) fn new(
        text: &str,
        sort: Sort,
        limit: Option<u8>,
        after: Option<Position>,
    ) -> Result<Self, InvalidPage> {
        let query = Query::pageable(text).ok_or(InvalidPage::Query)?;
        let limit = limit.unwrap_or(25);
        if !(1..=50).contains(&limit) {
            return Err(InvalidPage::PositionOrLimit);
        }
        let mut unranked = None;
        let after = match after {
            None => None,
            Some(position) => {
                validate_sku(&position.sku).map_err(|_| InvalidPage::PositionOrLimit)?;
                validate_article_name(&position.name).map_err(|_| InvalidPage::PositionOrLimit)?;
                match query.rank_fields(&position.sku, &position.name) {
                    Some(rank) => Some((rank, position)),
                    None => {
                        unranked = Some(position);
                        None
                    }
                }
            }
        };
        Ok(Self {
            query,
            sort,
            limit,
            after,
            unranked,
            filter: Document::new(),
        })
    }

    /// Adds field conditions (no top-level operators) that every lane must meet.
    pub(crate) fn with_filter(mut self, filter: Document) -> Self {
        self.filter = filter;
        self
    }

    fn lanes(&self) -> impl Iterator<Item = Option<Rank>> {
        let exact = self
            .query
            .exact_sku()
            .filter(|_| self.after.is_none())
            .map(|_| Some(Rank::ExactSku));
        let ordered = match self.sort {
            Sort::Relevance => RELEVANCE.as_slice(),
            Sort::Name | Sort::Sku => &[],
        };
        let after_rank = self.after.as_ref().map(|(rank, _)| *rank);
        exact
            .into_iter()
            .chain(
                ordered
                    .iter()
                    .copied()
                    .filter(move |rank| Some(*rank) >= after_rank)
                    .map(Some),
            )
            .chain(matches!(self.sort, Sort::Name | Sort::Sku).then_some(None))
    }

    fn text_selector(&self, rank: Option<Rank>, scope: Scope) -> Document {
        let mut selector = Store::scope_selector(scope);
        selector.extend(self.filter.clone());
        let exact_sku = self.query.exact_sku();
        if rank == Some(Rank::ExactSku) {
            selector.insert("sku", exact_sku);
            return selector;
        }
        let keys = self.query.page_keys(rank);
        let mut key_filter = doc! { "$in": keys };
        if rank == Some(Rank::Fuzzy) {
            let exclusions = self.query.fuzzy_exclusions();
            if !exclusions.is_empty() {
                key_filter.insert("$nin", exclusions);
            }
        }
        selector.insert(SEARCH_KEYS, key_filter);
        let mut sku_filter = Document::new();
        if let Some(sku) = exact_sku {
            sku_filter.insert("$ne", sku);
        }
        if let Some((after_rank, after)) = &self.after
            && *after_rank != Rank::ExactSku
            && (rank.is_none() || rank == Some(*after_rank))
        {
            match self.sort {
                Sort::Name => {
                    selector.insert(
                        "$or",
                        vec![
                            doc! { "name": &after.name, "sku": { "$gt": &after.sku } },
                            doc! { "name": { "$gt": &after.name } },
                        ],
                    );
                }
                Sort::Sku | Sort::Relevance => {
                    sku_filter.insert("$gt", &after.sku);
                }
            }
        }
        if !sku_filter.is_empty() {
            selector.insert("sku", sku_filter);
        }
        selector
    }
}

#[derive(Serialize)]
pub(crate) struct Page<T> {
    pub(crate) items: Vec<T>,
    pub(crate) next_after: Option<Position>,
    pub(crate) truncated: bool,
}

#[derive(Deserialize)]
pub(crate) struct Hit {
    pub(crate) article: ArticleSummary,
    pub(crate) assignment: Option<crate::classification::AssignedRevision>,
    #[serde(default)]
    pub(crate) management: Option<crate::article_management::Management>,
    #[serde(default)]
    pub(crate) texts: Vec<String>,
}

/// Ranks a position found through a text attribute value with the Article's stored values.
/// A position that no longer matches at all is refused like any other invalid position.
async fn rank_position(
    store: &Store,
    scope: Scope,
    search: &mut PageQuery,
) -> error::Result<Result<(), InvalidPage>> {
    let Some(position) = search.unranked.take() else {
        return Ok(Ok(()));
    };
    let mut selector = Store::scope_selector(scope);
    selector.insert("sku", &position.sku);
    let texts = store
        .articles()
        .clone_with_type::<Document>()
        .find_one(selector)
        .projection(doc! { ATTRIBUTE_TEXT: 1 })
        .await?
        .map(|row| crate::store::attribute_texts(&row))
        .unwrap_or_default();
    let Some(rank) = search
        .query
        .rank_with(&position.sku, &position.name, &texts)
    else {
        return Ok(Err(InvalidPage::PositionOrLimit));
    };
    search.after = Some((rank, position));
    Ok(Ok(()))
}

pub(crate) async fn read_page(
    store: &Store,
    scope: Scope,
    mut search: PageQuery,
    assignment_lookup: Option<Document>,
) -> error::Result<Result<Page<Hit>, InvalidPage>> {
    if let Err(invalid) = rank_position(store, scope, &mut search).await? {
        return Ok(Err(invalid));
    }
    // Rank lanes and joins observe a single snapshot within this page. The
    // next HTTP request takes its own snapshot and needs no server state.
    let mut session = store
        .database()
        .client()
        .start_session()
        .snapshot(true)
        .await?;
    let limit = usize::from(search.limit);
    let mut items = Vec::with_capacity(limit);
    for rank in search.lanes() {
        let mut pipeline = vec![doc! { "$match": search.text_selector(rank, scope) }];
        let index = match (rank, search.sort) {
            (Some(Rank::ExactSku), _) => ARTICLE_SKU_INDEX,
            (_, Sort::Name) => {
                pipeline.push(doc! { "$sort": { "name": 1, "sku": 1 } });
                SEARCH_NAME_INDEX
            }
            _ => {
                pipeline.push(doc! { "$sort": { "sku": 1 } });
                SEARCH_INDEX
            }
        };
        if let Some(lookup) = &assignment_lookup {
            pipeline.push(lookup.clone());
            pipeline.push(doc! { "$unwind": "$assignment" });
        }
        pipeline.push(doc! { "$project": {
            "_id": 0,
            "article": { "_id": "$_id", "sku": "$sku", "name": "$name", "revision": "$revision", "kind": "$commercial.kind" },
            "assignment": 1,
            "management": "$management",
            "texts": { "$ifNull": [format!("${ATTRIBUTE_TEXT}"), []] },
        }});
        let mut cursor = store
            .articles()
            .aggregate(pipeline)
            .with_type::<Hit>()
            .collation(Store::binary_collation())
            .hint(Hint::Name(index.to_owned()))
            .allow_disk_use(false)
            .batch_size(u32::from(search.limit) + 1)
            .max_time(Duration::from_secs(2))
            .session(&mut session)
            .await?;
        while cursor.advance(&mut session).await? {
            let hit = cursor.deserialize_current()?;
            let Some(actual) =
                search
                    .query
                    .rank_with(&hit.article.sku, &hit.article.name, &hit.texts)
            else {
                continue;
            };
            if rank.is_some_and(|rank| rank != actual) {
                continue;
            }
            if items.len() == limit {
                let next_after = items.last().map(|last: &Hit| Position {
                    sku: last.article.sku.clone(),
                    name: last.article.name.clone(),
                });
                return Ok(Ok(Page {
                    items,
                    next_after,
                    truncated: false,
                }));
            }
            items.push(hit);
        }
    }
    Ok(Ok(Page {
        items,
        next_after: None,
        truncated: false,
    }))
}

pub(crate) async fn search(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    body: Result<Json<Request>, JsonRejection>,
) -> Response {
    let Json(request) = match body {
        Ok(request) => request,
        Err(error) => {
            let status = match error.status() {
                status @ (StatusCode::PAYLOAD_TOO_LARGE | StatusCode::UNSUPPORTED_MEDIA_TYPE) => {
                    status
                }
                _ => StatusCode::BAD_REQUEST,
            };
            return problem(status, "Invalid Article search request");
        }
    };
    let query = match PageQuery::new(&request.query, request.sort, request.limit, request.after) {
        Ok(query) => query,
        Err(InvalidPage::Query) => {
            return problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid Article search query",
            );
        }
        Err(InvalidPage::PositionOrLimit) => {
            return problem(
                StatusCode::BAD_REQUEST,
                "Invalid Article search position or limit",
            );
        }
    };
    match timeout(
        Duration::from_secs(5),
        read_page(&store, scope, query, None),
    )
    .await
    {
        Ok(Ok(Ok(page))) => Json(Page {
            items: page.items.into_iter().map(|hit| hit.article).collect(),
            next_after: page.next_after,
            truncated: page.truncated,
        })
        .into_response(),
        Ok(Ok(Err(_))) => problem(
            StatusCode::BAD_REQUEST,
            "Invalid Article search position or limit",
        ),
        Ok(Err(error)) => unavailable("page_article_search", error),
        Err(error) => unavailable("page_article_search", error::Error::custom(error)),
    }
}
