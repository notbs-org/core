//! Resolve sales references through the owners' published, scoped HTTP APIs: customers and
//! articles from Master Data, product revisions from Manufacturing.
//!
//! A line that names a product revision is priced from the Manufacturing catalog. A line without
//! one names a Master Data article and is priced from its Master Data sales price and its
//! quantity breaks, so a company that buys everything it sells needs no Manufacturing products.
//! A line with its own price can name an article without a sales price.
use crate::domain::calculation::{CostInput, Source};
use crate::domain::{ArticleVersion, Customer, EACH, PriceBreak, Product, Prospect};
use crate::refusal::Refusal;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use futures_util::{StreamExt, TryStreamExt, stream};
use nabs_identity::Scope;
use nabs_owner_http::{
    Method, Request, Scope as OwnerScope,
    hyper_transport::{JsonResponseError, Peer, check_no_store_json_response},
};
use nabs_partner_catalog::{Partner, partner_path};
use nabs_values::{Currency, Decimal, Money, Quantity, UnitPrice};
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

/// The customer, when there is one yet, and the sellable articles among `wanted`, with their
/// current sales prices.
pub(crate) async fn snapshots(
    headers: &HeaderMap,
    scope: Scope,
    customer_id: Option<Uuid>,
    wanted: &[Wanted<'_>],
) -> Result<(Option<Prospect>, Vec<Product>), Refusal> {
    let of_customer = async {
        match customer_id {
            Some(id) => customer(headers, scope, id).await.map(Some),
            None => Ok(None),
        }
    };
    let of_articles = async { Ok(products(headers, scope, wanted).await?) };
    tokio::try_join!(of_customer, of_articles)
}

/// The customer as Sales can quote and sell to now.
pub(crate) async fn customer(
    headers: &HeaderMap,
    scope: Scope,
    customer_id: Uuid,
) -> Result<Prospect, Refusal> {
    let bearer = bearer(headers)?;
    let scope = owner_scope(scope);
    let path = partner_path(customer_id);
    let partner = get::<Partner>(MASTER_DATA, path, None, bearer, scope).await?;
    if partner.tenant_id != scope.tenant_id
        || partner.organization_id != scope.organization_id
        || partner.schema_version != 1
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE.into());
    }
    Ok(Prospect::from_partner(partner, customer_id)?)
}

/// The customer as Master Data has them now, with an address. The order says it when the caller may not
/// read the customer or the customer is gone.
pub(crate) async fn customer_now(
    headers: &HeaderMap,
    scope: Scope,
    customer_id: Uuid,
) -> Result<Option<Customer>, StatusCode> {
    let bearer = bearer(headers)?;
    let path = partner_path(customer_id);
    match get::<Partner>(MASTER_DATA, path, None, bearer, owner_scope(scope)).await {
        Ok(partner) => Ok(Prospect::from_partner(partner, customer_id)
            .ok()
            .and_then(|customer| customer.sold())),
        Err(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY) => {
            Ok(None)
        }
        Err(status) => Err(status),
    }
}

/// The sellable articles among `wanted`, with their current sales prices.
pub(crate) async fn products(
    headers: &HeaderMap,
    scope: Scope,
    wanted: &[Wanted<'_>],
) -> Result<Vec<Product>, StatusCode> {
    sellable(bearer(headers)?, owner_scope(scope), wanted).await
}

/// The Manufacturing catalog as it publishes product revisions.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogProduct {
    sku: String,
    revision: String,
    name: String,
    price_eur: String,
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

#[derive(Default, Deserialize)]
struct Commercial {
    /// `service` (sold per hour or as a flat rate, never stocked) or a kind of goods.
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    sales_price: Option<UnitPrice>,
    /// Quantity breaks of the sales price, ascending.
    #[serde(default)]
    sales_price_breaks: Vec<PriceBreak>,
    /// The sales price and its breaks include VAT.
    #[serde(default)]
    sales_price_includes_vat: bool,
    #[serde(default)]
    vat_percent: Option<Decimal>,
}

/// The article as Sales can sell it, unless it is discontinued. Without a sales price Sales can
/// use, a line needs its own price.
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
    let facts = article.commercial.unwrap_or_default();
    let service = facts.kind.as_deref() == Some("service");
    let mut product = Product::article(article.sku, article.name, facts.sales_price, service)
        .with_breaks(facts.sales_price_breaks)
        .with_vat(
            facts.vat_percent.filter(known_rate),
            facts.sales_price_includes_vat,
        );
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

#[derive(Deserialize)]
struct Counted {
    #[serde(with = "uuid::serde::hyphenated")]
    article_id: Uuid,
    stock: CountedIn,
}

#[derive(Deserialize)]
struct CountedIn {
    unit: String,
}

/// Master Data answers the stock unit together with the versions of an article.
const MAX_VERSIONS_BYTES: usize = 1024 * 1024;

/// The unit an article is counted in, unless that is pieces. It needs no other right than
/// reading the article.
async fn measured_in(
    article: Uuid,
    bearer: &HeaderValue,
    scope: OwnerScope,
) -> Result<Option<String>, StatusCode> {
    let counted = get_within::<Counted>(
        MASTER_DATA,
        format!("/v1/articles/{article}/versions"),
        None,
        bearer,
        scope,
        MAX_VERSIONS_BYTES,
    )
    .await?;
    if counted.article_id != article {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok(Some(counted.stock.unit).filter(|unit| unit != EACH))
}

async fn sellable(
    bearer: &HeaderValue,
    scope: OwnerScope,
    wanted: &[Wanted<'_>],
) -> Result<Vec<Product>, StatusCode> {
    let mut articles: Vec<String> = wanted
        .iter()
        .filter(|(_, revision)| revision.is_none())
        .map(|(sku, _)| (*sku).to_owned())
        .collect();
    articles.sort_unstable();
    articles.dedup();
    let catalog = async {
        if wanted.iter().all(|(_, revision)| revision.is_none()) {
            return Ok(Vec::new());
        }
        let products = get::<Vec<CatalogProduct>>(
            MANUFACTURING,
            "/v1/manufacturing/products".into(),
            None,
            bearer,
            scope,
        )
        .await?;
        Ok(products
            .into_iter()
            .filter_map(|product| {
                Product::revision_of(
                    product.sku,
                    product.revision,
                    product.name,
                    &product.price_eur,
                )
            })
            .collect::<Vec<_>>())
    };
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
                Ok(article) => {
                    let mut product = sellable_article(article, scope, &sku)?;
                    if let Some(product) = &mut product
                        && let Some(version) = &product.article_version
                    {
                        product.measured_in =
                            measured_in(version.article_id, bearer, scope).await?;
                    }
                    Ok(product)
                }
                // No Article with this SKU: the line names an unknown article.
                Err(StatusCode::UNPROCESSABLE_ENTITY) => Ok(None),
                Err(status) => Err(status),
            }
        })
        .buffer_unordered(PARALLEL_LOOKUPS)
        .try_collect::<Vec<_>>();
    let (mut products, articles) = tokio::try_join!(catalog, master_data)?;
    products.extend(articles.into_iter().flatten());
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

/// The rates Master Data knows.
fn known_rate(percent: &Decimal) -> bool {
    percent.scale() == 0 && matches!(percent.units(), 0 | 7 | 19)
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
        .filter(known_rate)
        .map(|percent| (article.sku, percent)))
}

/// The parts of a Master Data Article a calculation reads: what it is bought and sold for.
#[derive(Deserialize)]
struct Costed {
    sku: String,
    name: String,
    #[serde(default)]
    commercial: Option<CostedCommercial>,
}

#[derive(Deserialize)]
struct CostedCommercial {
    #[serde(default)]
    purchase_price: Option<UnitPrice>,
    /// The person may not see purchase prices, so what the article costs is not known here.
    #[serde(default)]
    purchase_price_withheld: bool,
    #[serde(default)]
    sales_price: Option<UnitPrice>,
    /// The sales price includes VAT.
    #[serde(default)]
    sales_price_includes_vat: bool,
    #[serde(default)]
    vat_percent: Option<Decimal>,
}

impl CostedCommercial {
    /// The sales price without VAT: a calculation works in net.
    fn net_sales_price(&self) -> Option<UnitPrice> {
        let price = self.sales_price.as_ref()?;
        if !self.sales_price_includes_vat {
            return Some(price.clone());
        }
        let percent = self
            .vat_percent
            .filter(known_rate)
            .or_else(crate::domain::invoice::standard_vat)?;
        crate::domain::vat::net_price(price, &percent)
    }
}

/// The parts of a Manufacturing explosion with costs a calculation reads.
#[derive(Deserialize)]
struct Exploded {
    root: ExplodedRoot,
    /// Left out for someone who may not see purchase prices.
    #[serde(default)]
    cost: Option<ExplodedCost>,
}

#[derive(Deserialize)]
struct ExplodedRoot {
    sku: String,
    name: String,
    #[serde(default)]
    draft: bool,
}

#[derive(Deserialize)]
struct ExplodedCost {
    #[serde(default)]
    total: Option<Money>,
    unpriced: u32,
    without_supplier: u32,
}

/// An explosion lists every part of the structure next to its cost.
const MAX_EXPLOSION_BYTES: usize = 4 * 1024 * 1024;

/// What the articles and bills of materials behind these cost lines are bought and sold for
/// now, by line. The first one nobody knows is the error.
pub(crate) async fn cost_sources(
    headers: &HeaderMap,
    scope: Scope,
    lines: Vec<&CostInput>,
    taken_at: &str,
) -> Result<HashMap<Uuid, Source>, Refusal> {
    if lines.is_empty() {
        return Ok(HashMap::new());
    }
    let bearer = bearer(headers)?;
    let scope = owner_scope(scope);
    let lines: Vec<(Uuid, String, Option<String>, Decimal)> = lines
        .into_iter()
        .filter_map(|line| {
            let (sku, revision) = line.reference()?;
            let one = Decimal::new(1, 0).ok()?;
            let quantity = line
                .quantity
                .as_ref()
                .map_or(one, |quantity| quantity.value);
            Some((line.id, sku, revision, quantity))
        })
        .collect();
    let found = stream::iter(lines)
        .map(|(id, sku, revision, quantity)| async move {
            let source = match &revision {
                Some(revision) => exploded(&sku, revision, quantity, bearer, scope).await,
                None => article_costs(&sku, bearer, scope).await,
            };
            match source {
                Ok(source) => Ok((
                    id,
                    Source {
                        taken_at: taken_at.to_owned(),
                        ..source
                    },
                )),
                Err(StatusCode::UNPROCESSABLE_ENTITY) => {
                    Err(Refusal::unknown_source(&sku, revision.as_deref()))
                }
                Err(StatusCode::FORBIDDEN) => Err(Refusal::unreadable_source(&sku)),
                Err(status) => Err(status.into()),
            }
        })
        .buffer_unordered(PARALLEL_LOOKUPS)
        .try_collect::<Vec<_>>()
        .await?;
    Ok(found.into_iter().collect())
}

/// Calculations are in EUR: a price in another currency counts as none.
fn euros(price: Option<UnitPrice>) -> Option<UnitPrice> {
    price.filter(|price| price.currency == Currency::EUR)
}

async fn article_costs(
    sku: &str,
    bearer: &HeaderValue,
    scope: OwnerScope,
) -> Result<Source, StatusCode> {
    let article = get::<Costed>(
        MASTER_DATA,
        "/v1/articles:find-by-sku".into(),
        Some(json!({"sku": sku})),
        bearer,
        scope,
    )
    .await?;
    if article.sku != sku {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    // Not "no price": the line would silently cost nothing.
    if article
        .commercial
        .as_ref()
        .is_some_and(|facts| facts.purchase_price_withheld)
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let (cost, charge) = article
        .commercial
        .map(|facts| {
            let charge = facts.net_sales_price();
            (facts.purchase_price, charge)
        })
        .unwrap_or_default();
    Ok(Source {
        name: article.name,
        cost_rate: euros(cost),
        charge_rate: euros(charge),
        draft: false,
        without_supplier: 0,
        without_price: 0,
        taken_at: String::new(),
    })
}

async fn exploded(
    sku: &str,
    revision: &str,
    quantity: Decimal,
    bearer: &HeaderValue,
    scope: OwnerScope,
) -> Result<Source, StatusCode> {
    let quantity = Quantity::new(quantity, EACH.parse().map_err(|_| StatusCode::BAD_REQUEST)?);
    let found = get_within::<Exploded>(
        MANUFACTURING,
        "/v1/manufacturing/explosions".into(),
        Some(json!({
            "sku": sku, "revision": revision, "quantity": quantity.value.to_string(),
            "view": "summary", "include": "costs",
        })),
        bearer,
        scope,
        MAX_EXPLOSION_BYTES,
    )
    .await?;
    if found.root.sku != sku {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let cost = found.cost.ok_or(StatusCode::FORBIDDEN)?;
    // The cost of exactly this many pieces, so parts bought per 100 are not rounded per piece.
    let cost_rate = cost.total.and_then(|total| {
        UnitPrice::new(
            Decimal::new(total.minor_units(), 2).ok()?,
            total.currency(),
            quantity,
        )
        .ok()
    });
    Ok(Source {
        name: found.root.name,
        cost_rate: euros(cost_rate),
        charge_rate: None,
        draft: found.root.draft,
        without_supplier: cost.without_supplier,
        without_price: cost.unpriced,
        taken_at: String::new(),
    })
}

async fn get<T: DeserializeOwned>(
    peer: (&str, &str),
    path: String,
    query: Option<serde_json::Value>,
    bearer: &HeaderValue,
    scope: OwnerScope,
) -> Result<T, StatusCode> {
    get_within(peer, path, query, bearer, scope, MAX_RESPONSE_BYTES).await
}

async fn get_within<T: DeserializeOwned>(
    (address, host): (&str, &str),
    path: String,
    query: Option<serde_json::Value>,
    bearer: &HeaderValue,
    scope: OwnerScope,
    max_bytes: usize,
) -> Result<T, StatusCode> {
    let peer =
        Peer::new(address, host, OWNER_TIMEOUT).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let request = Request {
        method: Method::Get,
        path,
        query,
        body: None,
    };
    let result = peer.send(bearer, scope, request, max_bytes, &[200]).await;
    check_no_store_json_response(result, max_bytes, &[200]).map_err(|error| match error {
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
    fn master_data_articles_are_sellable_with_or_without_a_sales_price() {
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
        let one = |unit: &str| nabs_values::Quantity::parse("1", unit).unwrap();
        let price = |article: &serde_json::Value, unit: &str| {
            let product = decode(article, "MCH-1001").unwrap().unwrap();
            assert!(product.sold_in(unit), "{unit}");
            product.price_for(&one(unit))
        };
        assert_eq!(price(&unpriced, "EA"), None);
        let mut bare = article.clone();
        bare.as_object_mut().unwrap().remove("commercial");
        assert_eq!(price(&bare, "EA"), None);
        let mut per_hundred = article.clone();
        per_hundred["commercial"]["sales_price"]["per"]["value"] = "100".into();
        let priced = decode(&per_hundred, "MCH-1001").unwrap().unwrap();
        assert_eq!(priced.article_version, product.article_version);
        let line =
            crate::domain::Line::priced(priced, nabs_values::Quantity::parse("250", "EA").unwrap())
                .unwrap();
        assert_eq!(line.unit_price().per.value.to_string(), "100");
        // A service sells per hour or as a flat rate. A price in a unit the article is not sold
        // in, per part of a unit or in another currency counts as none.
        let mut service = article.clone();
        service["commercial"]["kind"] = "service".into();
        assert_eq!(price(&service, "H"), None);
        for unit in ["H", "LS"] {
            service["commercial"]["sales_price"]["per"]["unit"] = unit.into();
            assert!(price(&service, unit).is_some());
            let product = decode(&service, "MCH-1001").unwrap().unwrap();
            assert!(product.article_version.is_none() && !product.sold_in("EA"));
        }
        service["commercial"]["kind"] = "machine".into();
        assert_eq!(price(&service, "EA"), None);
        let mut fractional = article.clone();
        fractional["commercial"]["sales_price"]["per"]["value"] = "0.5".into();
        assert_eq!(price(&fractional, "EA"), None);
        let mut dollars = article.clone();
        dollars["commercial"]["sales_price"]["currency"] = "USD".into();
        assert_eq!(price(&dollars, "EA"), None);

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
