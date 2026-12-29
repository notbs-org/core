//! One searchable Article catalog over text, management facts and class attributes.
//!
//! `POST /v1/articles:catalog` combines an optional text query with lifecycle,
//! standard-part, preference, image and replacement filters and an optional
//! classification constraint. It reuses the existing search, keyset paging and
//! classification stages, so a text query keeps exact SKU, token, prefix and
//! fuzzy ranking. Filters read the Article's own management facts: they are
//! scoped to the caller's company and treat missing facts as the defaults.
use crate::{
    article_images::primary_images,
    article_management::{Lifecycle, StandardKind},
    article_search::page::{Hit, InvalidPage, Page, PageQuery, Position, Sort, read_page},
    classification::{ClassFilter, class_lookup},
    domain::{Scope, validate_article_name, validate_sku},
    http::{authorize, problem, unavailable},
    store::Store,
};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::post,
};
use mongodb::{
    Collection, IndexModel,
    bson::{Bson, Document, doc},
    options::IndexOptions,
};
use nabs_identity::{Auth, Denial};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::time::timeout;
use uuid::Uuid;

const READ: &str = "master-data.article.read";
const CLASSIFICATION_READ: &str = "master-data.classification.read";
const DEADLINE: Duration = Duration::from_secs(5);
const MAX_VALUES: usize = 5;
/// Every assembly of a company, as Manufacturing names them.
const MAX_SKUS: usize = 5000;

pub(crate) async fn ensure_indexes(
    articles: &Collection<crate::domain::Article>,
) -> mongodb::error::Result<()> {
    for (field, name) in [
        ("management.lifecycle", "article_lifecycle_sku_v1"),
        ("management.preferred", "article_preferred_sku_v1"),
        ("management.standard_kind", "article_standard_kind_sku_v1"),
        (
            "management.standard_references",
            "article_standard_reference_sku_v1",
        ),
        ("management.image_count", "article_image_count_sku_v1"),
        (
            "management.replacement_count",
            "article_replacement_count_sku_v1",
        ),
    ] {
        articles
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "tenant_id": 1, "organization_id": 1, field: 1, "sku": 1 })
                    .options(IndexOptions::builder().name(name.to_owned()).build())
                    .build(),
            )
            .await?;
    }
    Ok(())
}

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    Router::new()
        .route(
            "/v1/articles:catalog",
            post(catalog)
                .layer(DefaultBodyLimit::max(MAX_SKUS * 40))
                .layer(middleware::from_fn_with_state(
                    (auth.clone(), READ),
                    authorize,
                )),
        )
        .layer(Extension(auth.clone()))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Filters {
    lifecycle: Option<Vec<Lifecycle>>,
    preferred: Option<bool>,
    standard_kind: Option<Vec<StandardKind>>,
    standard_reference: Option<String>,
    has_image: Option<bool>,
    has_replacement: Option<bool>,
    /// Only Articles carrying this tag (any case).
    tag: Option<String>,
    /// Only these Articles, such as the assemblies Manufacturing knows.
    skus: Option<Vec<String>>,
    /// Every Article but these.
    without_skus: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    query: Option<String>,
    #[serde(default)]
    filters: Filters,
    classification: Option<ClassFilter>,
    #[serde(default)]
    sort: Sort,
    limit: Option<u8>,
    after: Option<Position>,
}

/// Matches the listed values; a missing fact counts as `default`.
fn one_of<T: Copy>(
    values: &[T],
    name: impl Fn(T) -> &'static str,
    default: T,
    same: impl Fn(T, T) -> bool,
) -> Document {
    let mut list: Vec<Bson> = values
        .iter()
        .map(|value| Bson::from(name(*value)))
        .collect();
    if values.iter().any(|value| same(*value, default)) {
        list.push(Bson::Null);
    }
    doc! { "$in": list }
}

fn distinct<T: Copy + PartialEq>(values: &[T]) -> Option<Vec<T>> {
    if values.is_empty() || values.len() > MAX_VALUES {
        return None;
    }
    let mut seen: Vec<T> = Vec::new();
    for value in values {
        if !seen.contains(value) {
            seen.push(*value);
        }
    }
    Some(seen)
}

fn count_condition(wanted: bool) -> Bson {
    if wanted {
        Bson::Document(doc! { "$gt": 0 })
    } else {
        Bson::Document(doc! { "$in": [0, Bson::Null] })
    }
}

fn filter_document(filters: &Filters) -> Result<Document, &'static str> {
    let mut filter = Document::new();
    if let Some(values) = &filters.lifecycle {
        let values = distinct(values).ok_or("lifecycle needs 1 to 5 values")?;
        filter.insert(
            "management.lifecycle",
            one_of(&values, Lifecycle::as_str, Lifecycle::Active, |a, b| a == b),
        );
    }
    if let Some(preferred) = filters.preferred {
        filter.insert(
            "management.preferred",
            if preferred {
                Bson::Boolean(true)
            } else {
                Bson::Document(doc! { "$in": [false, Bson::Null] })
            },
        );
    }
    if let Some(values) = &filters.standard_kind {
        let values = distinct(values).ok_or("standard_kind needs 1 to 5 values")?;
        filter.insert(
            "management.standard_kind",
            one_of(
                &values,
                StandardKind::as_str,
                StandardKind::Regular,
                |a, b| a == b,
            ),
        );
    }
    if let Some(reference) = &filters.standard_reference {
        let reference = crate::article_management::normalize_reference(reference)?;
        filter.insert("management.standard_references", reference);
    }
    if let Some(wanted) = filters.has_image {
        filter.insert("management.image_count", count_condition(wanted));
    }
    if let Some(wanted) = filters.has_replacement {
        filter.insert("management.replacement_count", count_condition(wanted));
    }
    for (skus, matching) in [(&filters.skus, "$and"), (&filters.without_skus, "$nor")] {
        let Some(skus) = skus else { continue };
        if skus.len() > MAX_SKUS || skus.iter().any(|sku| validate_sku(sku).is_err()) {
            return Err("skus and without_skus list up to 5000 Article SKUs each");
        }
        // Paging has its own condition on the SKU.
        filter.insert(matching, vec![doc! { "sku": { "$in": skus } }]);
    }
    Ok(filter)
}

#[derive(Serialize)]
struct Item {
    id: Uuid,
    sku: String,
    name: String,
    revision: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<crate::article_commercial::Kind>,
    management: crate::article_management::Summary,
    primary_image: Option<crate::article_images::PrimaryImage>,
    tags: Vec<String>,
    /// Only for an export, which holds what an import can read back.
    #[serde(skip_serializing_if = "Option::is_none")]
    commercial: Option<crate::http::CommercialView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supplier_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attributes: Option<String>,
}

fn invalid(detail: &'static str) -> Response {
    problem(StatusCode::UNPROCESSABLE_ENTITY, detail)
}

async fn catalog(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Extension(auth): Extension<Auth>,
    Extension(sees): Extension<crate::http::SeesPurchasePrices>,
    exporting: Option<Extension<nabs_table_export::Exporting>>,
    headers: HeaderMap,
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
            return problem(status, "Invalid Article catalog request");
        }
    };
    let mut filter = match filter_document(&request.filters) {
        Ok(filter) => filter,
        Err(detail) => return invalid(detail),
    };
    if let Some(tag) = &request.filters.tag {
        match store
            .article_tags()
            .tagged(scope.tenant, scope.organization, tag)
            .await
        {
            Ok(ids) => filter.insert("_id", doc! { "$in": ids }),
            Err(error) => return unavailable("article_catalog", error),
        };
    }
    let Request {
        query,
        classification,
        sort,
        limit,
        after,
        ..
    } = request;
    let lookup = match classification {
        None => None,
        Some(class) => {
            // Class attributes are a separate permission from Article reads.
            match auth.authorize(&headers, CLASSIFICATION_READ) {
                Ok(_) => {}
                Err(Denial::Forbidden) => {
                    return problem(
                        StatusCode::FORBIDDEN,
                        "Operation not permitted in the requested scope",
                    );
                }
                Err(_) => return problem(StatusCode::UNAUTHORIZED, "Not authenticated"),
            }
            match class_lookup(&store, scope, class, &headers).await {
                Ok(lookup) => Some(lookup),
                Err(response) => return *response,
            }
        }
    };
    let classified = auth.authorize(&headers, CLASSIFICATION_READ).is_ok();
    let text = query
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let result = timeout(DEADLINE, async {
        let page = match text {
            Some(text) => {
                let query = PageQuery::new(text, sort, limit, after).map_err(|error| match error {
                    InvalidPage::Query => "Invalid Article search query",
                    InvalidPage::PositionOrLimit => "Invalid Article search position or limit",
                });
                match query {
                    Ok(query) => read_page(&store, scope, query.with_filter(filter), lookup)
                        .await
                        .map(|page| page.map_err(|_| "Invalid Article search position or limit")),
                    Err(detail) => Ok(Err(detail)),
                }
            }
            None => browse(&store, scope, sort, limit, after.as_ref(), filter, lookup).await,
        }?;
        let mut page = with_primary_images(&store, scope, page).await?;
        if let (Ok(page), true) = (&mut page, exporting.is_some()) {
            with_commercial(&store, scope, sees, &mut page.items).await?;
            if classified {
                with_classes(&store, scope, &mut page.items).await?;
            }
        }
        Ok(page)
    })
    .await
    .unwrap_or_else(|error| Err(mongodb::error::Error::custom(error)));
    match result {
        Ok(Ok(page)) => Json(page).into_response(),
        Ok(Err(detail)) => invalid(detail),
        Err(error) => unavailable("article_catalog", error),
    }
}

/// Adds the commercial facts and the code of the preferred supplier with two extra queries.
async fn with_commercial(
    store: &Store,
    scope: Scope,
    sees: crate::http::SeesPurchasePrices,
    items: &mut [Item],
) -> mongodb::error::Result<()> {
    let ids: Vec<String> = items.iter().map(|item| item.id.to_string()).collect();
    let mut filter = Store::scope_selector(scope);
    filter.insert("_id", doc! { "$in": ids });
    let mut cursor = store.articles().find(filter).await?;
    let mut found = std::collections::BTreeMap::new();
    while cursor.advance().await? {
        let article = cursor.deserialize_current()?;
        if let Some(commercial) = article.commercial {
            found.insert(article.id, commercial);
        }
    }
    let suppliers: Vec<Uuid> = found
        .values()
        .filter_map(|commercial| Some(commercial.facts.preferred_supplier.as_ref()?.partner_id))
        .collect();
    let codes = crate::partners::codes(store, scope, &suppliers).await?;
    let includes_vat = crate::company_profile::prices_include_vat(store, scope).await?;
    for item in items {
        if let Some(commercial) = found.remove(&item.id) {
            item.supplier_code = commercial
                .facts
                .preferred_supplier
                .as_ref()
                .and_then(|supplier| codes.get(&supplier.partner_id).cloned());
            item.commercial = Some(crate::http::CommercialView::new(
                commercial,
                sees,
                includes_vat,
            ));
        }
    }
    Ok(())
}

/// Adds the class and the attributes, as the import reads them back.
async fn with_classes(
    store: &Store,
    scope: Scope,
    items: &mut [Item],
) -> mongodb::error::Result<()> {
    let ids = items.iter().map(|item| item.id);
    let mut found = crate::classification::described(store, scope, ids).await?;
    for item in items {
        if let Some((class, attributes)) = found.remove(&item.id) {
            item.class = Some(class);
            item.attributes = Some(attributes);
        }
    }
    Ok(())
}

/// Adds each item's primary image with one extra query for the whole page.
async fn with_primary_images(
    store: &Store,
    scope: Scope,
    page: Result<Page<Hit>, &'static str>,
) -> mongodb::error::Result<Result<Page<Item>, &'static str>> {
    let page = match page {
        Ok(page) => page,
        Err(detail) => return Ok(Err(detail)),
    };
    let wanted: Vec<String> = page
        .items
        .iter()
        .filter_map(|hit| hit.management.as_ref()?.primary_image_id.clone())
        .collect();
    let mut images = primary_images(store, scope, &wanted).await?;
    let mut tags = store
        .article_tags()
        .of(
            scope.tenant,
            scope.organization,
            page.items.iter().map(|hit| hit.article.id.to_string()),
        )
        .await?;
    let items = page
        .items
        .into_iter()
        .map(|hit| Item {
            primary_image: images.remove(&hit.article.id),
            tags: tags.remove(&hit.article.id.to_string()).unwrap_or_default(),
            id: hit.article.id,
            sku: hit.article.sku,
            name: hit.article.name,
            revision: hit.article.revision,
            kind: hit.article.kind,
            management: hit.management.unwrap_or_default().summary(),
            commercial: None,
            supplier_code: None,
            class: None,
            attributes: None,
        })
        .collect();
    Ok(Ok(Page {
        items,
        next_after: page.next_after,
        truncated: page.truncated,
    }))
}

/// Lists filtered Articles by SKU or name without a text query.
async fn browse(
    store: &Store,
    scope: Scope,
    sort: Sort,
    limit: Option<u8>,
    after: Option<&Position>,
    filter: Document,
    lookup: Option<Document>,
) -> mongodb::error::Result<Result<Page<Hit>, &'static str>> {
    let limit = limit.unwrap_or(25);
    if !(1..=50).contains(&limit) {
        return Ok(Err("Invalid Article search position or limit"));
    }
    let by_name = matches!(sort, Sort::Name);
    let mut selector = Store::scope_selector(scope);
    selector.extend(filter);
    if let Some(after) = after {
        if validate_sku(&after.sku).is_err() || validate_article_name(&after.name).is_err() {
            return Ok(Err("Invalid Article search position or limit"));
        }
        if by_name {
            selector.insert(
                "$or",
                vec![
                    doc! { "name": &after.name, "sku": { "$gt": &after.sku } },
                    doc! { "name": { "$gt": &after.name } },
                ],
            );
        } else {
            selector.insert("sku", doc! { "$gt": &after.sku });
        }
    }
    let mut pipeline = vec![
        doc! { "$match": selector },
        doc! { "$sort": if by_name { doc! { "name": 1, "sku": 1 } } else { doc! { "sku": 1 } } },
    ];
    if let Some(lookup) = lookup {
        pipeline.push(lookup);
        pipeline.push(doc! { "$unwind": "$assignment" });
    }
    pipeline.push(doc! { "$limit": i64::from(limit) + 1 });
    pipeline.push(doc! { "$project": {
        "_id": 0,
        "article": { "_id": "$_id", "sku": "$sku", "name": "$name", "revision": "$revision", "kind": "$commercial.kind" },
        "assignment": 1,
        "management": "$management",
    }});
    let mut session = store
        .database()
        .client()
        .start_session()
        .snapshot(true)
        .await?;
    let mut cursor = store
        .articles()
        .aggregate(pipeline)
        .with_type::<Hit>()
        .collation(Store::binary_collation())
        .allow_disk_use(false)
        .batch_size(u32::from(limit) + 1)
        .max_time(Duration::from_secs(3))
        .session(&mut session)
        .await?;
    let mut items = Vec::with_capacity(usize::from(limit) + 1);
    while cursor.advance(&mut session).await? {
        items.push(cursor.deserialize_current()?);
    }
    let next_after = if items.len() > usize::from(limit) {
        items.truncate(usize::from(limit));
        items.last().map(|last| Position {
            sku: last.article.sku.clone(),
            name: last.article.name.clone(),
        })
    } else {
        None
    };
    Ok(Ok(Page {
        items,
        next_after,
        truncated: false,
    }))
}
