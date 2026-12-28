//! Reads from the owners of the facts a purchase proposal needs: Inventory (what an order needs
//! and has reserved) and Master Data (article prices and preferred suppliers). Every call
//! forwards the caller's bearer and verified scope; nothing is read from another database.
use super::{
    Amount, ArticleFacts, ArticleVersion, Coverage, Part, PreferredSupplier, PriceBreak,
    PurchaseUnit, Unit, material_cost::UsedMaterial,
};
use crate::{Scope, master_data, owner_http, partners::Supplier, wire::canonical_id};
use axum::http::{HeaderValue, StatusCode};
use futures_util::{StreamExt, TryStreamExt, stream};
use nabs_owner_http::hyper_transport::Peer;
use nabs_values::{Quantity, UnitPrice};
use serde::Deserialize;
use serde_json::json;
use std::{collections::HashMap, env, io, sync::Arc};
use tokio::time::{Instant, timeout};
use uuid::Uuid;

const INVENTORY_SETTING: &str = "NABS_PROCUREMENT_INVENTORY_AUTHORITY";
const MANUFACTURING_SETTING: &str = "NABS_PROCUREMENT_MANUFACTURING_AUTHORITY";
const MAX_ASSEMBLABLE_BYTES: usize = 128 * 1024;
/// SKUs Manufacturing answers for in one read.
const ASSEMBLABLE_PAGE: usize = 50;
/// A structure has at most 1024 elements.
const MAX_STRUCTURE_BYTES: usize = 2 * 1024 * 1024;
/// An order of 50 lines with 100 assembled parts each stays below.
const MAX_COVERAGE_BYTES: usize = 4 * 1024 * 1024;
/// Up to 10 warehouses with 500 waiting lines and 500 purchase order lines each.
const MAX_ARTICLE_STOCK_BYTES: usize = 4 * 1024 * 1024;
const PARALLEL_LOOKUPS: usize = 8;

/// The Inventory owner, configured by operators. Absent: order availability answers `503`.
#[derive(Clone)]
pub(crate) struct Inventory(Option<Arc<Peer>>);

fn configured(setting: &str) -> io::Result<Option<Arc<Peer>>> {
    let invalid = || io::Error::other(format!("{setting} must be a private host:port"));
    match env::var(setting) {
        Err(env::VarError::NotPresent) => Ok(None),
        Ok(authority) if !authority.is_empty() && !authority.contains(['@', '/']) => {
            let peer = Peer::new(&authority, &authority, owner_http::OWNER_TIMEOUT)
                .map_err(|_| invalid())?;
            Ok(Some(Arc::new(peer)))
        }
        _ => Err(invalid()),
    }
}

/// The Manufacturing owner, configured by operators. Absent: nothing is assembled.
#[derive(Clone)]
pub(crate) struct Manufacturing(Option<Arc<Peer>>);

/// The revisions that apply of an article's bill of materials, the newest first.
pub(crate) type Revisions = Vec<String>;

/// The revision that builds `part`: the one it names, else the newest that replaces the version
/// it was promised as.
pub(crate) fn building<'a>(part: &'a Part, revisions: &'a Revisions) -> Option<&'a String> {
    let wanted = part
        .offered_version
        .as_ref()
        .and_then(|v| numbers(&v.label));
    part.product_revision.as_ref().or_else(|| {
        revisions
            .iter()
            .find(|revision| wanted.is_some() && major(revision) == wanted.map(|n| n.0))
            .or_else(|| revisions.first())
    })
}

/// The `1` of `v1.2`.
pub(crate) fn major(revision: &str) -> Option<u32> {
    numbers(revision).map(|number| number.0)
}

impl Manufacturing {
    pub(crate) fn from_env() -> io::Result<Self> {
        configured(MANUFACTURING_SETTING).map(Self)
    }

    /// The gross structure below one piece of a revision, and its name; `404` without one.
    pub(crate) async fn structure(
        &self,
        bearer: &HeaderValue,
        scope: Scope,
        sku: &str,
        revision: &str,
    ) -> Result<(String, Vec<super::needs::Element>), StatusCode> {
        #[derive(Deserialize)]
        struct Answer {
            root: Root,
            tree: Vec<super::needs::Element>,
        }
        #[derive(Deserialize)]
        struct Root {
            sku: String,
            revision: String,
            name: String,
        }
        let peer = self.0.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let body = owner_http::get_from(
            peer,
            bearer,
            scope,
            "/v1/manufacturing/explosions".into(),
            Some(json!({"sku": sku, "revision": revision, "view": "tree"})),
            MAX_STRUCTURE_BYTES,
        )
        .await
        .map_err(status)?
        .ok_or(StatusCode::NOT_FOUND)?;
        let answer: Answer =
            serde_json::from_slice(&body).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if (answer.root.sku.as_str(), answer.root.revision.as_str()) != (sku, revision) {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        Ok((answer.root.name, answer.tree))
    }

    /// Marks which of the missing `skus` the company builds itself, and returns them with their
    /// revisions: those in `own` whenever they can be built, any other only if nobody chose a supplier to buy it from.
    pub(crate) async fn mark_assembled(
        &self,
        bearer: &HeaderValue,
        scope: Scope,
        facts: &mut HashMap<String, Option<ArticleFacts>>,
        skus: &[String],
        own: &[String],
    ) -> Result<HashMap<String, Revisions>, StatusCode> {
        let asked: Vec<String> = skus
            .iter()
            .filter(|sku| {
                own.contains(sku)
                    || matches!(facts.get(*sku), Some(Some(article)) if article.preferred_supplier.is_none())
            })
            .cloned()
            .collect();
        let built = self.assembled(bearer, scope, &asked).await?;
        for sku in built.keys() {
            if let Some(Some(article)) = facts.get_mut(sku) {
                article.assembled = true;
            }
        }
        Ok(built)
    }

    /// The articles among `skus` the company builds from a released bill of materials, each
    /// with its revisions that apply. None
    /// for someone who may not read assembly orders and while Manufacturing does not answer (an
    /// installation may run without it): then they are proposed like any other part, and the
    /// person reviews the proposal.
    async fn assembled(
        &self,
        bearer: &HeaderValue,
        scope: Scope,
        skus: &[String],
    ) -> Result<HashMap<String, Revisions>, StatusCode> {
        #[derive(Deserialize)]
        struct Answer {
            items: Vec<Row>,
        }
        #[derive(Deserialize)]
        struct Row {
            sku: String,
            assemblable: bool,
            revisions: Revisions,
        }
        let mut found = HashMap::new();
        let Some(peer) = &self.0 else {
            return Ok(found);
        };
        for page in skus.chunks(ASSEMBLABLE_PAGE) {
            let read = owner_http::get_from(
                peer,
                bearer,
                scope,
                "/v1/manufacturing/assemblable-articles".into(),
                Some(json!({"skus": page.join(",")})),
                MAX_ASSEMBLABLE_BYTES,
            )
            .await;
            let body = match read {
                Err(owner_http::Failure::Forbidden) => return Ok(HashMap::new()),
                Err(owner_http::Failure::Unavailable) => {
                    tracing::warn!("Manufacturing did not say which articles are assembled");
                    return Ok(HashMap::new());
                }
                read => read
                    .map_err(status)?
                    .ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
            };
            let answer: Answer =
                serde_json::from_slice(&body).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            found.extend(
                answer
                    .items
                    .into_iter()
                    .filter(|row| row.assemblable && !row.revisions.is_empty())
                    .map(|row| (row.sku, row.revisions)),
            );
        }
        Ok(found)
    }
}

impl Inventory {
    pub(crate) fn from_env() -> io::Result<Self> {
        configured(INVENTORY_SETTING).map(Self)
    }

    /// The order's stock coverage, or `404` if Inventory has no confirmed lines for it.
    pub(crate) async fn coverage(
        &self,
        bearer: &HeaderValue,
        scope: Scope,
        order_id: Uuid,
    ) -> Result<Coverage, StatusCode> {
        let peer = self.0.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let body = owner_http::get_from(
            peer,
            bearer,
            scope,
            format!("/v1/inventory/sales-orders/{order_id}/stock-coverage"),
            None,
            MAX_COVERAGE_BYTES,
        )
        .await
        .map_err(status)?
        .ok_or(StatusCode::NOT_FOUND)?;
        let coverage: Coverage =
            serde_json::from_slice(&body).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if coverage.order_id != order_id {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        Ok(coverage)
    }
}

impl Inventory {
    /// The material the order used so far.
    pub(crate) async fn used_material(
        &self,
        bearer: &HeaderValue,
        scope: Scope,
        order_id: Uuid,
    ) -> Result<UsedMaterial, StatusCode> {
        let peer = self.0.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let body = owner_http::get_from(
            peer,
            bearer,
            scope,
            format!("/v1/inventory/sales-orders/{order_id}/used-material"),
            None,
            MAX_COVERAGE_BYTES,
        )
        .await
        .map_err(status)?
        .ok_or(StatusCode::NOT_FOUND)?;
        serde_json::from_slice::<UsedMaterial>(&body)
            .ok()
            .filter(|used| used.order_id == order_id)
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)
    }

    /// The stock of one article: free stock, the order lines waiting for it in the order
    /// received goods go to them, and the issued purchase orders still bringing it. `None`
    /// where Inventory keeps no stock of it. A part without a revision and `any_revision`
    /// reads every product revision Inventory keeps, as one.
    pub(crate) async fn article_stock(
        &self,
        bearer: &HeaderValue,
        scope: Scope,
        part: &Part,
        any_revision: bool,
    ) -> Result<Option<ArticleStock>, StatusCode> {
        let peer = self.0.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let mut query = json!({"sku": part.sku});
        let every = any_revision && part.product_revision.is_none();
        let path = if every {
            "/v1/inventory/article-stock/revisions"
        } else {
            if let Some(revision) = &part.product_revision {
                query["product_revision"] = json!(revision);
            }
            "/v1/inventory/article-stock"
        };
        let Some(body) = owner_http::get_from(
            peer,
            bearer,
            scope,
            path.into(),
            Some(query),
            MAX_ARTICLE_STOCK_BYTES,
        )
        .await
        .map_err(status)?
        else {
            return Ok(None);
        };
        let broken = |_| StatusCode::SERVICE_UNAVAILABLE;
        let stock = if every {
            let revisions: RevisionStock = serde_json::from_slice(&body).map_err(broken)?;
            if revisions.sku != part.sku
                || revisions
                    .revisions
                    .iter()
                    .any(|stock| stock.sku != part.sku)
            {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            // The revision is named only where Inventory knows exactly one.
            let mut named = revisions
                .revisions
                .iter()
                .map(|stock| stock.product_revision.clone());
            let single = named.next().filter(|_| named.next().is_none()).flatten();
            ArticleStock {
                sku: revisions.sku,
                product_revision: single,
                warehouses: revisions
                    .revisions
                    .into_iter()
                    .flat_map(|stock| stock.warehouses)
                    .collect(),
            }
        } else {
            let stock: ArticleStock = serde_json::from_slice(&body).map_err(broken)?;
            if stock.sku != part.sku || stock.product_revision != part.product_revision {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            stock
        };
        Ok(Some(stock))
    }
}

#[derive(Deserialize)]
struct RevisionStock {
    sku: String,
    revisions: Vec<ArticleStock>,
}

/// Inventory's stock of each part, read in parallel.
pub(crate) async fn article_stocks(
    inventory: &Inventory,
    bearer: &HeaderValue,
    scope: Scope,
    parts: impl Iterator<Item = Part>,
    any_revision: bool,
) -> Result<HashMap<Part, Option<ArticleStock>>, StatusCode> {
    timeout(
        master_data::OWNER_DEADLINE,
        stream::iter(parts)
            .map(|part| async move {
                let stock = inventory
                    .article_stock(bearer, scope, &part, any_revision)
                    .await?;
                Ok::<_, StatusCode>((part, stock))
            })
            .buffer_unordered(PARALLEL_LOOKUPS)
            .try_collect(),
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
}

/// Inventory's stock of one article, as far as a delivery date needs it.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct ArticleStock {
    pub sku: String,
    pub product_revision: Option<String>,
    pub warehouses: Vec<WarehouseStock>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct WarehouseStock {
    pub available: Amount,
    /// The same pieces by article version, where stock records it.
    #[serde(default)]
    pub versions: Vec<VersionStock>,
    pub orders: Vec<WaitingLine>,
    pub purchase_orders: Vec<ExpectedReceipt>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct VersionStock {
    pub article_version: super::ArticleVersion,
    pub available: Amount,
}

impl WarehouseStock {
    /// Free pieces that serve where `revision` is built in: a version of the same major.
    pub(crate) fn serving(&self, revision: Option<&str>) -> i64 {
        let Some(wanted) = revision
            .and_then(major)
            .filter(|_| !self.versions.is_empty())
        else {
            return self.available.0;
        };
        self.versions
            .iter()
            .filter(|version| major(&version.article_version.label) == Some(wanted))
            .map(|version| version.available.0)
            .sum()
    }
}

/// The stock of `part`, if it is counted in `unit`: an amount in another unit covers nothing.
pub(crate) fn counted_in<'a>(
    stocks: &'a HashMap<Part, Option<ArticleStock>>,
    part: &Part,
    unit: Unit,
) -> Option<&'a ArticleStock> {
    let fits = |amount: Amount| amount.0 == 0 || amount.1 == unit;
    stocks.get(part)?.as_ref().filter(|stock| {
        stock.warehouses.iter().all(|warehouse| {
            fits(warehouse.available)
                && warehouse.orders.iter().all(|line| fits(line.outstanding))
                && warehouse.purchase_orders.iter().all(|line| fits(line.open))
        })
    })
}

/// An open order line waiting for the article, in the order received goods go to them.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct WaitingLine {
    #[serde(with = "canonical_id")]
    pub sales_order_id: Uuid,
    #[serde(with = "canonical_id")]
    pub line_id: Uuid,
    pub outstanding: Amount,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct ExpectedReceipt {
    #[serde(with = "canonical_id")]
    pub purchase_order_id: Uuid,
    pub purchase_order_number: Option<String>,
    #[serde(with = "canonical_id")]
    pub line_id: Uuid,
    pub expected_date: Option<String>,
    pub open: Amount,
}

fn status(failure: owner_http::Failure) -> StatusCode {
    match failure {
        owner_http::Failure::Invalid => StatusCode::BAD_REQUEST,
        owner_http::Failure::Unauthenticated => StatusCode::UNAUTHORIZED,
        owner_http::Failure::Forbidden => StatusCode::FORBIDDEN,
        owner_http::Failure::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    }
}

#[derive(Deserialize)]
struct Article {
    #[serde(with = "canonical_id")]
    id: Uuid,
    #[serde(with = "canonical_id")]
    tenant_id: Uuid,
    #[serde(with = "canonical_id")]
    organization_id: Uuid,
    sku: String,
    name: String,
    #[serde(default)]
    commercial: Option<Commercial>,
    /// Master Data's highest released version; older owners send none.
    #[serde(default)]
    current_version: Option<CurrentVersion>,
}

#[derive(Deserialize)]
struct CurrentVersion {
    state: Option<String>,
    #[serde(with = "canonical_id")]
    id: Uuid,
    label: String,
}

/// `v1.1`: a short label Procurement can print.
pub(super) fn valid_label(label: &str) -> bool {
    numbers(label).is_some()
}

pub(super) fn numbers(label: &str) -> Option<(u32, u32)> {
    let (line, order) = label.strip_prefix('v')?.split_once('.')?;
    let (line, order) = (line.parse::<u32>().ok()?, order.parse::<u32>().ok()?);
    (label.len() <= 16 && line > 0 && label == format!("v{line}.{order}")).then_some((line, order))
}

#[derive(Deserialize)]
struct Commercial {
    #[serde(default)]
    purchase_price: Option<UnitPrice>,
    #[serde(default)]
    purchase_price_withheld: bool,
    #[serde(default)]
    purchase_price_breaks: Vec<PriceBreak>,
    #[serde(default)]
    preferred_supplier: Option<PreferredSupplier>,
    #[serde(default)]
    minimum_stock: Option<Quantity>,
}

fn decode_article(body: &[u8], scope: Scope, sku: &str) -> Result<ArticleFacts, StatusCode> {
    let article: Article =
        serde_json::from_slice(body).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if (article.tenant_id, article.organization_id) != (scope.tenant_id, scope.organization_id)
        || article.sku != sku
        || article.name.trim().is_empty()
        || article.name.chars().count() > 200
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    if article
        .current_version
        .as_ref()
        .is_some_and(|version| !valid_label(&version.label))
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let commercial = article.commercial;
    let purchase_price = commercial
        .as_ref()
        .and_then(|facts| facts.purchase_price.clone())
        .filter(|price| !price.amount.is_negative());
    // Breaks Procurement cannot use (another currency or unit, negative, not ascending) end
    // the list; the price before them applies.
    let mut previous: Option<Quantity> = None;
    let purchase_price_breaks = match (&purchase_price, &commercial) {
        (Some(single), Some(facts)) => facts
            .purchase_price_breaks
            .iter()
            .take_while(|step| {
                let usable = !step.price.amount.is_negative()
                    && step.price.currency == single.currency
                    && step.price.per.unit == single.per.unit
                    && step.from.unit == single.per.unit
                    && previous
                        .as_ref()
                        .is_none_or(|before| step.from.value.cmp(&before.value).is_gt());
                if usable {
                    previous = Some(step.from.clone());
                }
                usable
            })
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    Ok(ArticleFacts {
        article_id: article.id,
        discontinued: match article
            .current_version
            .as_ref()
            .and_then(|v| v.state.as_deref())
        {
            None | Some("released" | "spare_parts_only") => false,
            Some("discontinued") => true,
            Some(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
        },
        version: article.current_version.map(|version| ArticleVersion {
            article_id: article.id,
            version_id: version.id,
            label: version.label,
        }),
        name: article.name,
        purchase_price,
        price_withheld: commercial
            .as_ref()
            .is_some_and(|facts| facts.purchase_price_withheld),
        purchase_price_breaks,
        preferred_supplier: commercial
            .as_ref()
            .and_then(|facts| facts.preferred_supplier.clone()),
        // Master Data keeps it in the unit the article is counted in.
        minimum_stock: commercial
            .and_then(|facts| facts.minimum_stock)
            .and_then(|quantity| Amount::counted(&quantity))
            .filter(|pieces| pieces.0 > 0),
        assembled: false,
        purchase_unit: None,
    })
}

#[derive(Deserialize)]
struct UnitRoles {
    #[serde(with = "canonical_id")]
    article_id: Uuid,
    stock: StockUnit,
    purchase: TradeUnit,
}

#[derive(Deserialize)]
struct StockUnit {
    unit: String,
}

#[derive(Deserialize)]
struct TradeUnit {
    unit: String,
    increment: String,
    stock_per_unit: String,
}

impl UnitRoles {
    /// The purchase unit, unless the article is bought in the unit it is counted in or one piece
    /// at a time.
    fn purchase_unit(self) -> Option<PurchaseUnit> {
        let Self {
            stock, purchase, ..
        } = self;
        if purchase.unit == stock.unit {
            return None;
        }
        let held = Quantity::parse(&purchase.stock_per_unit, &stock.unit).ok();
        let Some(pieces) = held.as_ref().and_then(Amount::counted) else {
            tracing::warn!(
                unit = purchase.unit,
                "A purchase unit does not hold whole steps of the stock unit"
            );
            return None;
        };
        (pieces.0 > 1).then(|| PurchaseUnit {
            pieces,
            increment: purchase
                .increment
                .parse()
                .ok()
                .filter(|increment| (1..=1000).contains(increment))
                .unwrap_or(1),
            unit: purchase.unit,
        })
    }
}

/// Adds the purchase unit of each of these articles. Without the permission to read units, or
/// where none is configured, the article is ordered by the piece.
pub(crate) async fn add_purchase_units(
    bearer: &HeaderValue,
    scope: Scope,
    facts: &mut HashMap<String, Option<ArticleFacts>>,
    skus: &[String],
) -> Result<(), StatusCode> {
    let wanted: Vec<(String, Uuid)> = skus
        .iter()
        .filter_map(|sku| Some((sku.clone(), facts.get(sku)?.as_ref()?.article_id)))
        .collect();
    let found: Vec<(String, Option<PurchaseUnit>)> = timeout(
        master_data::OWNER_DEADLINE,
        stream::iter(wanted)
            .map(|(sku, id)| async move {
                let path = format!("/v1/articles/{id}/unit-roles");
                let body = match master_data::get(bearer, scope, path, None).await {
                    Err(owner_http::Failure::Forbidden) => None,
                    read => read.map_err(status)?,
                };
                let unit = body
                    .map(|body| {
                        serde_json::from_slice::<UnitRoles>(&body)
                            .ok()
                            .filter(|roles| roles.article_id == id)
                            .ok_or(StatusCode::SERVICE_UNAVAILABLE)
                    })
                    .transpose()?
                    .and_then(UnitRoles::purchase_unit);
                Ok::<_, StatusCode>((sku, unit))
            })
            .buffer_unordered(PARALLEL_LOOKUPS)
            .try_collect(),
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??;
    for (sku, unit) in found {
        if let Some(Some(article)) = facts.get_mut(&sku) {
            article.purchase_unit = unit;
        }
    }
    Ok(())
}

/// The unit each of these articles is counted in; an article Master Data no longer has is left
/// out. Read from its versions, which every reader of articles may see.
pub(crate) async fn stock_units(
    bearer: &HeaderValue,
    scope: Scope,
    facts: &HashMap<String, Option<ArticleFacts>>,
) -> Result<HashMap<String, String>, StatusCode> {
    #[derive(Deserialize)]
    struct Versions {
        stock: StockUnit,
    }
    let wanted: Vec<(String, Uuid)> = facts
        .iter()
        .filter_map(|(sku, article)| Some((sku.clone(), article.as_ref()?.article_id)))
        .collect();
    let found: Vec<Option<(String, String)>> = timeout(
        master_data::OWNER_DEADLINE,
        stream::iter(wanted)
            .map(|(sku, id)| async move {
                let path = format!("/v1/articles/{id}/versions");
                let body = master_data::get(bearer, scope, path, None)
                    .await
                    .map_err(status)?;
                body.map(|body| {
                    serde_json::from_slice::<Versions>(&body)
                        .map(|versions| (sku, versions.stock.unit))
                        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
                })
                .transpose()
            })
            .buffer_unordered(PARALLEL_LOOKUPS)
            .try_collect(),
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??;
    Ok(found.into_iter().flatten().collect())
}

/// Article facts per SKU; `None` where Master Data has no article with that SKU.
pub(crate) async fn articles(
    bearer: &HeaderValue,
    scope: Scope,
    skus: impl Iterator<Item = String>,
) -> Result<HashMap<String, Option<ArticleFacts>>, StatusCode> {
    timeout(
        master_data::OWNER_DEADLINE,
        stream::iter(skus)
            .map(|sku| async move {
                let body = master_data::get(
                    bearer,
                    scope,
                    "/v1/articles:find-by-sku".into(),
                    Some(json!({"sku": sku})),
                )
                .await
                .map_err(status)?;
                let facts = body
                    .map(|body| decode_article(&body, scope, &sku))
                    .transpose()?;
                Ok::<_, StatusCode>((sku, facts))
            })
            .buffer_unordered(PARALLEL_LOOKUPS)
            .try_collect(),
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
}

/// At most this many articles with a minimum stock are checked in one reorder proposal.
const MAX_STOCKED_ARTICLES: usize = 1_000;
const ARTICLE_PAGE: usize = 50;

#[derive(Deserialize)]
struct ArticlePage {
    items: Vec<ArticleSummary>,
    next_after: Option<String>,
}

#[derive(Deserialize)]
struct ArticleSummary {
    sku: String,
}

/// The SKUs of the articles that have a minimum stock, in SKU order, and whether that is all
/// of them. It stops early at `until`.
pub(crate) async fn stocked_articles(
    bearer: &HeaderValue,
    scope: Scope,
    until: Instant,
) -> Result<(Vec<String>, bool), StatusCode> {
    let mut skus = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let mut query = json!({"minimum_stock": true, "limit": ARTICLE_PAGE});
        if let Some(sku) = &after {
            query["after"] = json!(sku);
        }
        let body = master_data::get(bearer, scope, "/v1/articles".into(), Some(query))
            .await
            .map_err(status)?
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let page: ArticlePage =
            serde_json::from_slice(&body).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if page.items.len() > ARTICLE_PAGE
            || page
                .items
                .iter()
                .any(|item| after.as_ref().is_some_and(|after| item.sku <= *after))
        {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        skus.extend(page.items.into_iter().map(|item| item.sku));
        match page.next_after {
            Some(next) if skus.len() < MAX_STOCKED_ARTICLES && Instant::now() < until => {
                after = Some(next)
            }
            Some(_) => {
                skus.truncate(MAX_STOCKED_ARTICLES);
                return Ok((skus, false));
            }
            None => return Ok((skus, true)),
        }
    }
}

/// The suppliers Master Data still confirms as suppliers of this company. A partner that is
/// gone or no longer a supplier is left out; the proposal lists its parts as unresolved.
pub(crate) async fn suppliers(
    bearer: &HeaderValue,
    scope: Scope,
    ids: impl Iterator<Item = Uuid>,
) -> Result<HashMap<Uuid, Supplier>, StatusCode> {
    let mut unique: Vec<Uuid> = ids.collect();
    unique.sort_unstable();
    unique.dedup();
    let found: Vec<Option<Supplier>> = timeout(
        master_data::OWNER_DEADLINE,
        stream::iter(unique)
            .map(|id| async move { crate::partners::lookup(bearer, scope, id).await })
            .buffer_unordered(PARALLEL_LOOKUPS)
            .try_collect(),
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    .map_err(StatusCode::from)?;
    Ok(found
        .into_iter()
        .flatten()
        .map(|supplier| (supplier.id, supplier))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ring_of_metres_is_a_purchase_unit() {
        let roles = |stock: &str, unit: &str, holds: &str| {
            serde_json::from_value::<UnitRoles>(json!({
                "article_id": Uuid::from_u128(3), "stock": {"unit": stock},
                "purchase": {"unit": unit, "increment": "1", "stock_per_unit": holds},
            }))
            .unwrap()
            .purchase_unit()
        };
        let ring = roles("M", "RING", "100").unwrap();
        assert_eq!(ring.pieces.to_string(), "100 M");
        assert_eq!(
            roles("KG", "BAG", "0.75").unwrap().pieces.to_string(),
            "0.75 KG"
        );
        assert_eq!(
            roles("EA", "BOX", "12").unwrap().pieces,
            super::super::pieces(12)
        );
        assert_eq!(roles("EA", "BOX", "1"), None);
        assert_eq!(roles("M", "M", "1"), None);
    }

    #[test]
    fn article_facts_are_read_only_from_the_callers_scope() {
        let scope = Scope {
            tenant_id: Uuid::from_u128(1),
            organization_id: Uuid::from_u128(2),
        };
        let supplier = Uuid::from_u128(9);
        let article = json!({
            "id": Uuid::from_u128(3), "tenant_id": scope.tenant_id,
            "organization_id": scope.organization_id, "sku": "MB-GUIDE", "name": "Guide",
            "revision": 2, "commercial": {
                "kind": "bought_in_part", "updated_at": "2026-12-01T10:00:00Z",
                "updated_by": Uuid::from_u128(4),
                "purchase_price": {"amount": "7.25", "currency": "EUR",
                                   "per": {"value": "1", "unit": "EA"}},
                "preferred_supplier": {"partner_id": supplier, "lead_time_days": 14,
                                       "supplier_article_number": "LG-20/7"},
            },
        });
        let decode = |value: &serde_json::Value, sku| {
            decode_article(&serde_json::to_vec(value).unwrap(), scope, sku)
        };
        let facts = decode(&article, "MB-GUIDE").unwrap();
        let preferred = facts.preferred_supplier.unwrap();
        assert_eq!(preferred.partner_id, supplier);
        assert_eq!(
            preferred.supplier_article_number.as_deref(),
            Some("LG-20/7")
        );
        assert_eq!(facts.purchase_price.unwrap().amount.to_string(), "7.25");
        let mut bare = article.clone();
        bare.as_object_mut().unwrap().remove("commercial");
        let facts = decode(&bare, "MB-GUIDE").unwrap();
        assert!(facts.preferred_supplier.is_none() && facts.purchase_price.is_none());
        let mut foreign = article.clone();
        foreign["organization_id"] = json!(Uuid::from_u128(5));
        assert_eq!(
            decode(&foreign, "MB-GUIDE"),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(
            decode(&article, "MB-OTHER"),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(decode(&article, "MB-GUIDE").unwrap().version, None);
        let mut versioned = article.clone();
        versioned["current_version"] =
            json!({"id": Uuid::from_u128(6), "line": 1, "order": 1, "label": "v1.1"});
        assert_eq!(
            decode(&versioned, "MB-GUIDE").unwrap().version,
            Some(ArticleVersion {
                article_id: Uuid::from_u128(3),
                version_id: Uuid::from_u128(6),
                label: "v1.1".into(),
            })
        );
        versioned["current_version"]["state"] = json!("spare_parts_only");
        assert!(!decode(&versioned, "MB-GUIDE").unwrap().discontinued);
        versioned["current_version"]["state"] = json!("discontinued");
        assert!(decode(&versioned, "MB-GUIDE").unwrap().discontinued);
        versioned["current_version"]["label"] = json!("rev. <b>");
        assert_eq!(
            decode(&versioned, "MB-GUIDE"),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
    }
}
