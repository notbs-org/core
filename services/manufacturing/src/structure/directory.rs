//! The BOM directory and the revision detail view.
use super::{
    ARTICLE_READ, Api, ArticleView, Detail, LineView, Reply, Summary, bearer, may_draft,
    model::{BomDoc, Status},
    parse_as_of, path_key, query, require, store, within,
};
use crate::{
    App, PLAN_READ,
    bom::{article, numbers, valid_revision, valid_sku},
};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri},
};
use mongodb::bson::{Bson, Document, doc};
use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, collections::BTreeSet};

const DEFAULT_LIMIT: usize = 25;
const MAX_LIMIT: usize = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ArticlesQuery {
    skus: String,
}

/// At most the rows of one page of the article list.
const MAX_ARTICLES: usize = 100;
/// As many as Master Data takes in one catalog filter.
const MAX_ASSEMBLIES: usize = 5000;

/// Which of these articles have a bill of materials and in which revisions, so an article list
/// marks its assemblies and an article page opens its tree with one request.
pub(super) async fn articles(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
) -> Reply<Json<serde_json::Value>> {
    let scope = require(&app, &headers, PLAN_READ)?;
    let params: ArticlesQuery = query(&uri)?;
    let invalid = |detail: &'static str| Api::new(StatusCode::BAD_REQUEST, "invalid_query", detail);
    let mut skus: Vec<&str> = params.skus.split(',').collect();
    if !skus.iter().all(|sku| valid_sku(sku)) {
        return Err(invalid("skus lists article SKUs, separated by commas"));
    }
    skus.sort_unstable();
    skus.dedup();
    if skus.len() > MAX_ARTICLES {
        return Err(invalid("At most 100 SKUs at a time"));
    }
    let today = super::today();
    let drafts = may_draft(&app, &headers);
    within(async {
        let mut found = store::revisions(&app.boms, scope, &skus, drafts).await?;
        // Released before drafts, what applies today before the rest, then the newest.
        let rank = |document: &BomDoc| {
            (
                document.status == Status::Released,
                document.applicable(Some(&today)),
                document.released_at.or(document.updated_at),
            )
        };
        found.sort_by(|a, b| (&a.sku, rank(b), &b.revision).cmp(&(&b.sku, rank(a), &a.revision)));
        let items: Vec<_> = found
            .chunk_by(|a, b| a.sku == b.sku)
            .map(|revisions| {
                serde_json::json!({
                    "sku": revisions[0].sku,
                    "revisions": revisions
                        .iter()
                        .map(|document| serde_json::json!({
                            "revision": document.revision,
                            "status": document.status,
                            "effective": document.applicable(Some(&today)),
                        }))
                        .collect::<Vec<_>>(),
                })
            })
            .collect();
        Ok(Json(serde_json::json!({ "items": items })))
    })
    .await
}

/// Every article with a bill of materials the caller may read, so the article list can be filtered
/// by assemblies.
pub(super) async fn assembly_skus(
    State(app): State<App>,
    headers: HeaderMap,
) -> Reply<Json<serde_json::Value>> {
    let scope = require(&app, &headers, PLAN_READ)?;
    let drafts = may_draft(&app, &headers);
    within(async {
        let mut skus = store::assembly_skus(&app.boms, scope, drafts).await?;
        let truncated = skus.len() > MAX_ASSEMBLIES;
        skus.truncate(MAX_ASSEMBLIES);
        Ok(Json(
            serde_json::json!({ "skus": skus, "truncated": truncated }),
        ))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListQuery {
    q: Option<String>,
    sku: Option<String>,
    revision: Option<String>,
    status: Option<String>,
    as_of: Option<String>,
    sort: Option<String>,
    order: Option<String>,
    limit: Option<usize>,
    after_key: Option<String>,
    after_sku: Option<String>,
    after_revision: Option<String>,
    /// Only products carrying this tag (any case).
    tag: Option<String>,
}

#[derive(Serialize)]
struct Item {
    #[serde(flatten)]
    summary: Summary,
    usage: &'static str,
    tags: Vec<String>,
}

#[derive(Serialize, Clone)]
struct Cursor {
    key: String,
    sku: String,
    revision: String,
}

#[derive(Serialize)]
pub(super) struct Listing {
    items: Vec<Item>,
    next_after: Option<Cursor>,
}

/// What the free-text search looks for; `SKU/REVISION` searches both parts.
struct Needle {
    sku: Option<String>,
    revision: Option<String>,
    any: Option<String>,
}

impl Needle {
    fn parse(text: &str) -> Reply<Self> {
        let text = text.trim().to_lowercase();
        if text.is_empty() || text.chars().count() > 64 || text.chars().any(char::is_control) {
            return Err(Api::new(
                StatusCode::BAD_REQUEST,
                "invalid_query",
                "q has 1 to 64 printable characters",
            ));
        }
        Ok(match text.split_once('/') {
            Some((sku, revision)) => Self {
                sku: Some(sku.to_owned()).filter(|part| !part.is_empty()),
                revision: Some(revision.to_owned()).filter(|part| !part.is_empty()),
                any: None,
            },
            None => Self {
                sku: None,
                revision: None,
                any: Some(text),
            },
        })
    }

    fn clauses(&self) -> Vec<Document> {
        let contains = |field: &str, part: &str| {
            doc! { field: { "$regex": escape(part), "$options": "i" } }
        };
        let mut clauses = Vec::new();
        if let Some(part) = &self.sku {
            clauses.push(contains("sku", part));
        }
        if let Some(part) = &self.revision {
            clauses.push(contains("revision", part));
        }
        if let Some(part) = &self.any {
            clauses.push(doc! { "$or": [contains("sku", part), contains("revision", part), contains("name", part)] });
        }
        clauses
    }
}

fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if !ch.is_alphanumeric() && ch != ' ' {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

struct Order {
    by_name: bool,
    descending: bool,
}

fn rank(document: &BomDoc, order: &Order) -> (String, String, String) {
    let key = if order.by_name {
        document.name.clone()
    } else {
        document.sku.clone()
    };
    (key, document.sku.clone(), document.revision.clone())
}

fn compare(a: &BomDoc, b: &BomDoc, order: &Order) -> Ordering {
    let ordering = rank(a, order).cmp(&rank(b, order));
    if order.descending {
        ordering.reverse()
    } else {
        ordering
    }
}

pub(super) async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
) -> Reply<Json<Listing>> {
    let scope = require(&app, &headers, PLAN_READ)?;
    let params: ListQuery = query(&uri)?;
    let as_of = parse_as_of(params.as_of.as_deref())?;
    let invalid = |detail: &'static str| Api::new(StatusCode::BAD_REQUEST, "invalid_query", detail);
    let needle = params.q.as_deref().map(Needle::parse).transpose()?;
    if params.sku.as_deref().is_some_and(|sku| !valid_sku(sku))
        || params
            .revision
            .as_deref()
            .is_some_and(|revision| !valid_revision(revision))
    {
        return Err(invalid("Invalid sku or revision filter"));
    }
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(invalid("limit must be between 1 and 100"));
    }
    let order = Order {
        by_name: match params.sort.as_deref() {
            None | Some("sku") => false,
            Some("name") => true,
            _ => return Err(invalid("sort must be sku or name")),
        },
        descending: match params.order.as_deref() {
            None | Some("asc") => false,
            Some("desc") => true,
            _ => return Err(invalid("order must be asc or desc")),
        },
    };
    let (want_released, want_draft) = match params.status.as_deref() {
        None | Some("released") => (true, false),
        Some("draft") => (false, true),
        Some("all") => (true, true),
        _ => return Err(invalid("status must be released, draft or all")),
    };
    if want_draft && !may_draft(&app, &headers) {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let after = match (&params.after_sku, &params.after_revision) {
        (Some(sku), Some(revision)) => Some(Cursor {
            key: params.after_key.clone().unwrap_or_else(|| sku.clone()),
            sku: sku.clone(),
            revision: revision.clone(),
        }),
        (None, None) if params.after_key.is_none() => None,
        _ => return Err(invalid("after_sku and after_revision go together")),
    };
    within(async {
        let tagged = match &params.tag {
            Some(tag) => Some(super::tags::tagged(&app, scope, tag).await?),
            None => None,
        };
        let search = Search {
            params: &params,
            needle: needle.as_ref(),
            as_of,
            released: want_released,
            draft: want_draft,
            order: &order,
            after: after.as_ref(),
            limit: limit + 1,
            tagged: tagged.as_deref(),
        };
        let mut merged = directory_page(&app, scope, &search).await?;
        merged.sort_by(|a, b| compare(a, b, &order));
        let next_after = (merged.len() > limit).then(|| {
            let last = &merged[limit - 1];
            let (key, sku, revision) = rank(last, &order);
            Cursor { key, sku, revision }
        });
        merged.truncate(limit);
        let skus: Vec<String> = merged
            .iter()
            .map(|document| document.sku.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let pinned = store::pinned_skus(&app.boms, scope, &skus).await?;
        let tags = super::tags::of(&app, scope, skus.iter().cloned()).await?;
        let items = merged
            .iter()
            .map(|document| Item {
                tags: tags.get(&document.sku).cloned().unwrap_or_default(),
                summary: Summary::new(document, as_of),
                usage: if pinned.contains(&document.sku) {
                    "subassembly"
                } else {
                    "top_level"
                },
            })
            .collect();
        Ok(Json(Listing { items, next_after }))
    })
    .await
}

struct Search<'a> {
    params: &'a ListQuery,
    needle: Option<&'a Needle>,
    as_of: Option<&'a str>,
    released: bool,
    draft: bool,
    order: &'a Order,
    after: Option<&'a Cursor>,
    limit: usize,
    tagged: Option<&'a [String]>,
}

async fn directory_page(
    app: &App,
    scope: nabs_identity::Scope,
    search: &Search<'_>,
) -> Reply<Vec<BomDoc>> {
    let Search {
        params,
        needle,
        as_of,
        released,
        draft,
        order,
        after,
        limit,
        tagged,
    } = *search;
    let statuses: Vec<&str> = [(released, Status::Released), (draft, Status::Draft)]
        .into_iter()
        .filter_map(|(wanted, status)| wanted.then_some(status.name()))
        .collect();
    let mut filter = store::base(scope);
    filter.insert("status", doc! { "$in": statuses });
    let mut clauses: Vec<Document> = Vec::new();
    if let Some(sku) = &params.sku {
        filter.insert("sku", sku);
    }
    if let Some(revision) = &params.revision {
        filter.insert("revision", revision);
    }
    if let Some(needle) = needle {
        clauses.extend(needle.clauses());
    }
    if let Some(skus) = tagged {
        clauses.push(doc! { "sku": { "$in": skus } });
    }
    if let Some(date) = as_of {
        clauses.push(
            doc! { "$or": [{ "valid_from": Bson::Null }, { "valid_from": { "$lte": date } }] },
        );
        clauses
            .push(doc! { "$or": [{ "valid_to": Bson::Null }, { "valid_to": { "$gte": date } }] });
    }
    let (past, field) = if order.descending {
        ("$lt", -1)
    } else {
        ("$gt", 1)
    };
    if let Some(cursor) = after {
        let key = if order.by_name { "name" } else { "sku" };
        clauses.push(if order.by_name {
            doc! { "$or": [
                { key: { past: &cursor.key } },
                { key: &cursor.key, "sku": { past: &cursor.sku } },
                { key: &cursor.key, "sku": &cursor.sku, "revision": { past: &cursor.revision } },
            ]}
        } else {
            doc! { "$or": [
                { "sku": { past: &cursor.sku } },
                { "sku": &cursor.sku, "revision": { past: &cursor.revision } },
            ]}
        });
    }
    if !clauses.is_empty() {
        filter.insert("$and", clauses);
    }
    let sort = if order.by_name {
        doc! { "name": field, "sku": field, "revision": field }
    } else {
        doc! { "sku": field, "revision": field }
    };
    let mut cursor = app
        .boms
        .find(filter)
        .sort(sort)
        .limit(i64::try_from(limit).unwrap_or(i64::MAX))
        .projection(doc! { "lines": 0 })
        .await?;
    let mut found = Vec::new();
    while cursor.advance().await? {
        found.push(cursor.deserialize_current()?);
    }
    Ok(found)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DetailQuery {
    include: Option<String>,
}

pub(super) async fn detail(
    State(app): State<App>,
    Path((sku, revision)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
) -> Reply<Json<Detail>> {
    let scope = require(&app, &headers, PLAN_READ)?;
    let key = path_key(&sku, &revision)?;
    let params: DetailQuery = query(&uri)?;
    let with_status = match params.include.as_deref() {
        None => false,
        Some("article-status") => {
            require(&app, &headers, ARTICLE_READ)?;
            true
        }
        Some(_) => {
            return Err(Api::new(
                StatusCode::BAD_REQUEST,
                "invalid_query",
                "include must be article-status",
            ));
        }
    };
    let drafts = may_draft(&app, &headers);
    let document =
        within(async { Ok(store::get(&app.boms, scope, &key.0, &key.1).await?) }).await?;
    let document = document
        .filter(|document| document.status == Status::Released || drafts)
        .ok_or_else(|| Api::not_found("No such BOM revision"))?;
    let (revisions, pinned) = within(async {
        let mut revisions: Vec<BomDoc> = Vec::new();
        let mut filter = store::base(scope);
        filter.insert("sku", &document.sku);
        if !drafts {
            filter.insert("status", Status::Released.name());
        }
        let mut cursor = app
            .boms
            .find(filter)
            .projection(doc! { "lines": 0 })
            .await?;
        while cursor.advance().await? {
            revisions.push(cursor.deserialize_current()?);
        }
        revisions.sort_by_cached_key(|bom| {
            (
                bom.status == Status::Draft,
                numbers(&bom.revision),
                bom.revision.clone(),
            )
        });
        let pinned =
            store::pinned_skus(&app.boms, scope, std::slice::from_ref(&document.sku)).await?;
        Ok((revisions, pinned))
    })
    .await?;
    let mut article_status = None;
    let mut facts = std::collections::BTreeMap::new();
    let mut versions = std::collections::BTreeMap::new();
    if with_status {
        let skus: Vec<String> = document.lines.iter().map(|line| line.sku.clone()).collect();
        match within(async {
            let token = bearer(&headers)?;
            let found = article::facts_many(&token, scope, &skus).await?;
            let releases =
                crate::bom::versions::batch(&token, scope, found.values().flatten().map(|f| f.id))
                    .await?;
            Ok((found, releases))
        })
        .await
        {
            Ok(found) => (facts, versions) = found,
            Err(_) => article_status = Some("unavailable"),
        }
    }
    let lines = document
        .lines
        .iter()
        .map(|line| {
            let view = facts.get(&line.sku).and_then(Option::as_ref).map(|f| {
                ArticleView::from_facts(
                    f,
                    versions
                        .get(&f.id)
                        .map(|v| v.matching(line.requirement))
                        .unwrap_or_default(),
                )
            });
            LineView::new(line, view)
        })
        .collect();
    let history = revisions
        .iter()
        .map(|other| Summary::new(other, None))
        .collect();
    let usage = if pinned.contains(&document.sku) {
        "subassembly"
    } else {
        "top_level"
    };
    let tags = super::tags::of(&app, scope, [document.sku.clone()])
        .await?
        .remove(&document.sku)
        .unwrap_or_default();
    let mut detail = Detail::new(&document, Some(usage), lines, Some(history)).with_tags(tags);
    if with_status {
        detail = detail.article_status(article_status.unwrap_or("included"));
    }
    if let Some(origin) = &document.origin {
        let report = within(super::import::report_of(&app, scope, &origin.import_id)).await?;
        let sees = super::sees_purchase_prices(&app, &headers);
        detail = detail.with_report(report.map(|report| super::import::shown(report, sees)));
    }
    Ok(Json(detail))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_escape_neutralizes_operators() {
        assert_eq!(escape("a.b*(c)"), "a\\.b\\*\\(c\\)");
        assert_eq!(escape("m8 screw-1"), "m8 screw\\-1");
    }

    #[test]
    fn identifier_search_matches_both_parts() {
        let needle = Needle::parse("Mach/b").unwrap();
        assert_eq!(needle.sku.as_deref(), Some("mach"));
        assert_eq!(needle.revision.as_deref(), Some("b"));
        assert_eq!(needle.clauses().len(), 2);
        assert!(Needle::parse("   ").is_err());
    }
}
