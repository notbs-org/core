//! Resolve sales references through the owners' published, scoped HTTP APIs: customers and
//! articles from Master Data, product revisions from Manufacturing.
//!
//! Every line is priced from its Master Data article's sales price and quantity breaks. A line
//! that names a product revision also needs that released BOM revision in Manufacturing, so a
//! company that buys everything it sells needs no Manufacturing structures.
use crate::domain::{ArticleVersion, CreateDraft, Customer, PriceBreak, Product};
use crate::refusal::Refusal;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use futures_util::{StreamExt, TryStreamExt, stream};
use nabs_identity::Scope;
use nabs_owner_http::{
    Method, Request, Scope as OwnerScope,
    hyper_transport::{JsonResponseError, Peer, check_no_store_json_response},
};
use nabs_partner_catalog::{Partner, partner_path};
use nabs_values::{Decimal, UnitPrice};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;
use std::{collections::HashMap, time::Duration};
use uuid::Uuid;

const OWNER_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const PARALLEL_LOOKUPS: usize = 8;
const MASTER_DATA: (&str, &str) = ("master-data:8080", "master-data");
const MANUFACTURING: (&str, &str) = ("manufacturing:8090", "manufacturing");

/// An article a line names: its SKU and, for a Manufacturing product, the product revision.
pub(crate) type Wanted<'a> = (&'a str, Option<&'a str>);

pub(crate) async fn resolve(
    headers: &HeaderMap,
    scope: Scope,
    draft: &CreateDraft,
) -> Result<(Customer, Product), Refusal> {
    let wanted = [(draft.sku.as_str(), Some(draft.product_revision.as_str()))];
    let (customer, products) = snapshots(headers, scope, draft.customer_id, &wanted).await?;
    let product = products
        .into_iter()
        .find(|product| product.is(&draft.sku, Some(&draft.product_revision)))
        .ok_or(Refusal::from(StatusCode::UNPROCESSABLE_ENTITY))?;
    Ok((customer, product))
}

fn owner_scope(scope: Scope) -> OwnerScope {
    OwnerScope {
        tenant_id: scope.tenant,
        organization_id: scope.organization,
    }
}

fn bearer(headers: &HeaderMap) -> Result<&HeaderValue, StatusCode> {
    headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)
}

/// The customer and the sellable articles among `wanted`, with their current sales prices.
pub(crate) async fn snapshots(
    headers: &HeaderMap,
    scope: Scope,
    customer_id: Uuid,
    wanted: &[Wanted<'_>],
) -> Result<(Customer, Vec<Product>), Refusal> {
    let bearer = bearer(headers)?;
    let scope = owner_scope(scope);
    let (partner, products) = tokio::try_join!(
        get::<Partner>(MASTER_DATA, partner_path(customer_id), None, bearer, scope),
        sellable(bearer, scope, wanted),
    )?;
    if partner.tenant_id != scope.tenant_id
        || partner.organization_id != scope.organization_id
        || partner.schema_version != 1
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE.into());
    }
    let customer = Customer::from_partner(partner, customer_id)?;
    Ok((customer, products))
}

/// The sellable articles among `wanted`, with their current sales prices.
pub(crate) async fn products(
    headers: &HeaderMap,
    scope: Scope,
    wanted: &[Wanted<'_>],
) -> Result<Vec<Product>, StatusCode> {
    sellable(bearer(headers)?, owner_scope(scope), wanted).await
}

/// The released BOM revisions Manufacturing lists for one SKU and revision.
#[derive(Deserialize)]
struct Released {
    items: Vec<ReleasedRevision>,
}

#[derive(Deserialize)]
struct ReleasedRevision {
    sku: String,
    revision: String,
    status: String,
}

/// The parts of a Master Data Article Sales reads.
#[derive(Deserialize)]
struct Article {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    current_version: Option<Release>,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    sku: String,
    name: String,
    #[serde(default)]
    commercial: Option<Commercial>,
}

#[derive(Deserialize)]
struct Release {
    state: Option<String>,
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    line: u32,
    order: u32,
    label: String,
}

#[derive(Deserialize)]
struct Commercial {
    /// `service` (sold per hour, never stocked) or a kind of goods.
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    sales_price: Option<UnitPrice>,
    /// Quantity breaks of the sales price, ascending.
    #[serde(default)]
    sales_price_breaks: Vec<PriceBreak>,
}

/// An article is sellable when Master Data keeps a sales price for it that Sales can use.
fn sellable_article(
    article: Article,
    scope: OwnerScope,
    sku: &str,
) -> Result<Option<Product>, StatusCode> {
    if (article.tenant_id, article.organization_id) != (scope.tenant_id, scope.organization_id)
        || article.sku != sku
        || article.name.trim().is_empty()
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    match article
        .current_version
        .as_ref()
        .and_then(|v| v.state.as_deref())
    {
        None | Some("released" | "spare_parts_only") => {}
        Some("discontinued") => return Ok(None),
        Some(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
    }
    let Some(commercial) = article.commercial else {
        return Ok(None);
    };
    let service = commercial.kind.as_deref() == Some("service");
    let Some(mut product) = commercial
        .sales_price
        .and_then(|price| Product::article(article.sku, article.name, price, service))
    else {
        return Ok(None);
    };
    product = product.with_breaks(commercial.sales_price_breaks);
    if !service {
        let release = article
            .current_version
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        if article.id.is_nil()
            || release.id.is_nil()
            || release.line == 0
            || release.label != format!("v{}.{}", release.line, release.order)
        {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        product.article_version = Some(ArticleVersion {
            article_id: article.id,
            version_id: release.id,
            label: release.label,
        });
    }
    Ok(Some(product))
}

async fn sellable(
    bearer: &HeaderValue,
    scope: OwnerScope,
    wanted: &[Wanted<'_>],
) -> Result<Vec<Product>, StatusCode> {
    let mut articles: Vec<String> = wanted.iter().map(|(sku, _)| (*sku).to_owned()).collect();
    articles.sort_unstable();
    articles.dedup();
    let mut revisions: Vec<(String, String)> = wanted
        .iter()
        .filter_map(|(sku, revision)| Some(((*sku).to_owned(), (*revision)?.to_owned())))
        .collect();
    revisions.sort_unstable();
    revisions.dedup();
    let released = stream::iter(revisions)
        .map(|(sku, revision)| async move {
            let found = get::<Released>(
                MANUFACTURING,
                "/v1/manufacturing/boms".into(),
                Some(json!({"sku": &sku, "revision": &revision, "status": "released"})),
                bearer,
                scope,
            )
            .await?;
            let is_released = found.items.iter().any(|item| {
                item.sku == sku && item.revision == revision && item.status == "released"
            });
            Ok::<_, StatusCode>(is_released.then_some((sku, revision)))
        })
        .buffer_unordered(PARALLEL_LOOKUPS)
        .try_collect::<Vec<_>>();
    let master_data = stream::iter(articles)
        .map(|sku| async move {
            let found = get::<Article>(
                MASTER_DATA,
                "/v1/articles:find-by-sku".into(),
                Some(json!({"sku": &sku})),
                bearer,
                scope,
            )
            .await;
            match found {
                Ok(article) => sellable_article(article, scope, &sku),
                // No Article with this SKU: the line names an unknown article.
                Err(StatusCode::UNPROCESSABLE_ENTITY) => Ok(None),
                Err(status) => Err(status),
            }
        })
        .buffer_unordered(PARALLEL_LOOKUPS)
        .try_collect::<Vec<_>>();
    let (released, articles) = tokio::try_join!(released, master_data)?;
    let articles: Vec<Product> = articles.into_iter().flatten().collect();
    let mut products: Vec<Product> = released
        .into_iter()
        .flatten()
        .filter_map(|(sku, revision)| {
            articles
                .iter()
                .find(|article| article.sku == sku)
                .and_then(|article| article.clone().as_revision(revision))
        })
        .collect();
    products.extend(articles);
    Ok(products)
}

/// The parts of a Master Data Article an invoice reads: its VAT rate.
#[derive(Deserialize)]
struct Taxed {
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    sku: String,
    #[serde(default)]
    commercial: Option<TaxedCommercial>,
}

#[derive(Deserialize)]
struct TaxedCommercial {
    #[serde(default)]
    vat_percent: Option<Decimal>,
}

/// The VAT rate Master Data keeps for each of `skus`. An article without one, or no longer
/// found, is left out and invoiced at the standard rate.
pub(crate) async fn vat_rates(
    headers: &HeaderMap,
    scope: Scope,
    skus: &[String],
) -> Result<HashMap<String, Decimal>, StatusCode> {
    if skus.is_empty() {
        return Ok(HashMap::new());
    }
    let bearer = bearer(headers)?;
    let scope = owner_scope(scope);
    let found = stream::iter(skus.to_vec())
        .map(|sku| async move {
            let article = get::<Taxed>(
                MASTER_DATA,
                "/v1/articles:find-by-sku".into(),
                Some(json!({"sku": &sku})),
                bearer,
                scope,
            )
            .await;
            match article {
                Ok(article) => taxed(article, scope, &sku),
                Err(StatusCode::UNPROCESSABLE_ENTITY) => Ok(None),
                Err(status) => Err(status),
            }
        })
        .buffer_unordered(PARALLEL_LOOKUPS)
        .try_collect::<Vec<_>>()
        .await?;
    Ok(found.into_iter().flatten().collect())
}

fn taxed(
    article: Taxed,
    scope: OwnerScope,
    sku: &str,
) -> Result<Option<(String, Decimal)>, StatusCode> {
    if (article.tenant_id, article.organization_id) != (scope.tenant_id, scope.organization_id)
        || article.sku != sku
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok(article
        .commercial
        .and_then(|commercial| commercial.vat_percent)
        .filter(|percent| percent.scale() == 0 && matches!(percent.units(), 0 | 7 | 19))
        .map(|percent| (article.sku, percent)))
}

async fn get<T: DeserializeOwned>(
    (address, host): (&str, &str),
    path: String,
    query: Option<serde_json::Value>,
    bearer: &HeaderValue,
    scope: OwnerScope,
) -> Result<T, StatusCode> {
    let peer =
        Peer::new(address, host, OWNER_TIMEOUT).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let request = Request {
        method: Method::Get,
        path,
        query,
        body: None,
    };
    let result = peer
        .send(bearer, scope, request, MAX_RESPONSE_BYTES, &[200])
        .await;
    check_no_store_json_response(result, MAX_RESPONSE_BYTES, &[200]).map_err(|error| match error {
        JsonResponseError::Status(401) => StatusCode::UNAUTHORIZED,
        JsonResponseError::Status(403) => StatusCode::FORBIDDEN,
        JsonResponseError::Status(404) => StatusCode::UNPROCESSABLE_ENTITY,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing};
    use nabs_identity::{ORGANIZATION_HEADER, TENANT_HEADER};
    use tokio::{net::TcpListener, task::JoinSet};
    use uuid::Uuid;

    #[test]
    fn an_article_vat_rate_is_read_only_when_valid_and_in_scope() {
        let scope = OwnerScope {
            tenant_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
        };
        let article = |vat: serde_json::Value| {
            serde_json::from_value::<Taxed>(serde_json::json!({
                "tenant_id": Uuid::from_u128(1), "organization_id": Uuid::from_u128(2),
                "sku": "SP-1", "commercial": {"kind": "spare_part", "vat_percent": vat},
            }))
            .unwrap()
        };
        let reduced = taxed(article("7".into()), scope, "SP-1").unwrap().unwrap();
        assert_eq!(reduced, ("SP-1".to_owned(), "7".parse().unwrap()));
        assert_eq!(taxed(article("16".into()), scope, "SP-1"), Ok(None));
        assert_eq!(
            taxed(article(serde_json::Value::Null), scope, "SP-1"),
            Ok(None)
        );
        assert_eq!(
            taxed(article("7".into()), scope, "SP-2"),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
    }

    #[test]
    fn master_data_articles_with_a_sales_price_are_sellable() {
        let scope = OwnerScope {
            tenant_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
        };
        let article = serde_json::json!({
            "id": Uuid::from_u128(3), "tenant_id": scope.tenant_id,
            "current_version": {"id": Uuid::from_u128(6), "line": 1, "order": 2, "label": "v1.2"},
            "organization_id": scope.organization_id, "sku": "MCH-1001",
            "name": "Synthetic conveyor line", "revision": 2, "commercial": {
                "kind": "machine", "updated_at": "2026-12-01T10:00:00Z",
                "updated_by": Uuid::from_u128(4),
                "sales_price": {"amount": "20100", "currency": "EUR",
                                "per": {"value": "1", "unit": "EA"}},
                "purchase_price": {"amount": "15000", "currency": "EUR",
                                   "per": {"value": "1", "unit": "EA"}},
            },
        });
        let decode = |value: &serde_json::Value, sku: &str| {
            sellable_article(serde_json::from_value(value.clone()).unwrap(), scope, sku)
        };
        let product = decode(&article, "MCH-1001").unwrap().unwrap();
        assert!(product.is("MCH-1001", None) && !product.is("MCH-1001", Some("A")));
        assert_eq!(
            product.article_version,
            Some(ArticleVersion {
                article_id: Uuid::from_u128(3),
                version_id: Uuid::from_u128(6),
                label: "v1.2".into(),
            })
        );
        let mut retired = article.clone();
        retired["current_version"]["state"] = "spare_parts_only".into();
        assert_eq!(
            decode(&retired, "MCH-1001").unwrap().as_ref(),
            Some(&product)
        );
        retired["current_version"]["state"] = "discontinued".into();
        assert_eq!(decode(&retired, "MCH-1001"), Ok(None));
        let mut inconsistent = article.clone();
        inconsistent["current_version"]["label"] = "v2.0".into();
        assert_eq!(
            decode(&inconsistent, "MCH-1001"),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );

        let mut tiered = article.clone();
        tiered["commercial"]["sales_price_breaks"] = serde_json::json!([{
            "from": {"value": "2", "unit": "EA"},
            "price": {"amount": "19500", "currency": "EUR", "per": {"value": "1", "unit": "EA"}},
        }]);
        assert!(!product.has_breaks());
        assert!(decode(&tiered, "MCH-1001").unwrap().unwrap().has_breaks());

        let mut unpriced = article.clone();
        unpriced["commercial"]
            .as_object_mut()
            .unwrap()
            .remove("sales_price");
        assert_eq!(decode(&unpriced, "MCH-1001"), Ok(None));
        let mut bare = article.clone();
        bare.as_object_mut().unwrap().remove("commercial");
        assert_eq!(decode(&bare, "MCH-1001"), Ok(None));
        let mut per_hundred = article.clone();
        per_hundred["commercial"]["sales_price"]["per"]["value"] = "100".into();
        let priced = decode(&per_hundred, "MCH-1001").unwrap().unwrap();
        assert_eq!(priced.article_version, product.article_version);
        let line =
            crate::domain::Line::priced(priced, nabs_values::Quantity::parse("250", "EA").unwrap())
                .unwrap();
        assert_eq!(line.unit_price().per.value.to_string(), "100");
        // A service sells per hour; an hourly price on goods, or a service per EA, does not.
        let mut service = article.clone();
        service["commercial"]["kind"] = "service".into();
        assert_eq!(decode(&service, "MCH-1001"), Ok(None));
        service["commercial"]["sales_price"]["per"]["unit"] = "H".into();
        assert!(
            decode(&service, "MCH-1001")
                .unwrap()
                .unwrap()
                .article_version
                .is_none()
        );
        service["commercial"]["kind"] = "machine".into();
        assert_eq!(decode(&service, "MCH-1001"), Ok(None));
        let mut fractional = article.clone();
        fractional["commercial"]["sales_price"]["per"]["value"] = "0.5".into();
        assert_eq!(decode(&fractional, "MCH-1001"), Ok(None));
        let mut dollars = article.clone();
        dollars["commercial"]["sales_price"]["currency"] = "USD".into();
        assert_eq!(decode(&dollars, "MCH-1001"), Ok(None));

        let mut foreign = article.clone();
        foreign["organization_id"] = serde_json::json!(Uuid::from_u128(5));
        assert_eq!(
            decode(&foreign, "MCH-1001"),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(
            decode(&article, "MCH-1002"),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
    }

    #[tokio::test]
    async fn catalog_get_preserves_scope_status_mapping_and_response_bounds() {
        let scope = OwnerScope {
            tenant_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
        };
        let bearer = HeaderValue::from_static("Bearer synthetic-caller");
        let path = "/v1/manufacturing/products";
        let unavailable = Err(StatusCode::SERVICE_UNAVAILABLE);
        for (case, status, expected) in [
            ("at limit", StatusCode::OK, Ok(true)),
            ("duplicate content type", StatusCode::OK, unavailable),
            ("cacheable", StatusCode::OK, unavailable),
            ("invalid JSON", StatusCode::OK, unavailable),
            ("oversize", StatusCode::OK, unavailable),
            (
                "unauthenticated",
                StatusCode::UNAUTHORIZED,
                Err(StatusCode::UNAUTHORIZED),
            ),
            ("denied", StatusCode::FORBIDDEN, Err(StatusCode::FORBIDDEN)),
            (
                "missing",
                StatusCode::NOT_FOUND,
                Err(StatusCode::UNPROCESSABLE_ENTITY),
            ),
            ("conflict", StatusCode::CONFLICT, unavailable),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let app = Router::new().route(
                path,
                routing::get(move |headers: HeaderMap| async move {
                    assert_eq!(headers[header::AUTHORIZATION], "Bearer synthetic-caller");
                    assert_eq!(headers[TENANT_HEADER], scope.tenant_id.to_string());
                    assert_eq!(
                        headers[ORGANIZATION_HEADER],
                        scope.organization_id.to_string()
                    );
                    // Non-200 replies have no JSON metadata and exceed the body cap.
                    if status != StatusCode::OK {
                        return (status, HeaderMap::new(), " ".repeat(64 * 1024 + 1));
                    }
                    let mut metadata = HeaderMap::new();
                    metadata.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    metadata.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    let body = match case {
                        "at limit" => format!("true{}", " ".repeat(64 * 1024 - 4)),
                        "oversize" => format!("true{}", " ".repeat(64 * 1024 - 3)),
                        "invalid JSON" => "{".into(),
                        "duplicate content type" => {
                            metadata.append(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("application/json"),
                            );
                            "true".into()
                        }
                        "cacheable" => {
                            metadata
                                .insert(header::CACHE_CONTROL, HeaderValue::from_static("public"));
                            "true".into()
                        }
                        _ => unreachable!(),
                    };
                    (status, metadata, body)
                }),
            );
            let mut tasks = JoinSet::new();
            tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
            assert_eq!(
                get((&address, &address), path.into(), None, &bearer, scope).await,
                expected,
                "{case}"
            );
            tasks.shutdown().await;
        }
    }
}
