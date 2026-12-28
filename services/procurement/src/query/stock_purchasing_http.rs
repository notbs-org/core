//! Buying for stock, without a Sales order (#681): what to reorder because articles are below
//! their minimum stock, and a purchase order a person states line by line. Reads never write;
//! drafts are created only by an explicit command and issued like any other purchase order.
use super::{
    Api, LOOKUP_TIMEOUT, READ_PARTNERS_PERMISSION, SAVE_TIMEOUT, authorize, before, bounded,
    order_purchasing_http::{
        ARTICLE_READ_PERMISSION, DRAFT_PERMISSION, bearer, body, reader, today,
    },
    purchase_identity,
};
use crate::{
    Scope,
    order_purchasing::{
        Amount, ArticleFacts, BelowMinimum, Inconsistent, OnOrder, Part, ProposedOrder, Refused,
        StockLevel, UnresolvedPart, Wanted, owners, reorder, stated,
        store::{Basis, Created, PurchaseOrder},
    },
    wire::{canonical_id, revision},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    routing::{get, post},
};
use nabs_values::UnitPrice;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tokio::time::Instant;
use uuid::Uuid;

const BODY_LIMIT: usize = 2 * 1024;
/// Up to 50 lines with text and a price each.
pub(super) const STATED_BODY_LIMIT: usize = 32 * 1024;
const MAX_LINES: usize = 50;
const MAX_TEXT: usize = 200;
/// Articles are checked in batches of this many, until as many are proposed.
const REORDER_BATCH: usize = 200;

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/v1/procurement/reorder-proposal", get(read_reorder))
        .route(
            "/v1/procurement/reorder-purchase-orders",
            post(create_reorder).layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
}

#[derive(Serialize)]
struct ReorderView {
    /// False when there are more articles with a minimum stock to check.
    complete: bool,
    articles: Vec<BelowMinimum>,
    purchase_orders: Vec<ProposedOrder>,
    unresolved: Vec<UnresolvedPart>,
}

/// What one batch of articles has, waits for and still gets.
struct Checked {
    facts: HashMap<String, Option<ArticleFacts>>,
    on_order: HashMap<String, OnOrder>,
    levels: Vec<StockLevel>,
}

async fn check_stock(
    api: &Api,
    bearer: &HeaderValue,
    scope: Scope,
    deadline: Instant,
    skus: &[String],
) -> Result<Checked, StatusCode> {
    let facts = owners::articles(bearer, scope, skus.iter().cloned()).await?;
    before(deadline)?;
    let parts: Vec<Part> = skus
        .iter()
        .map(|sku| Part {
            offered_version: None,
            sku: sku.clone(),
            product_revision: None,
        })
        .collect();
    let stocks =
        owners::article_stocks(&api.inventory, bearer, scope, parts.into_iter(), true).await?;
    before(deadline)?;
    let on_order = api.order_purchases.on_order_by_sku(scope, skus).await?;
    let mut levels = Vec::with_capacity(skus.len());
    for sku in skus {
        // An article removed or changed since the list was read is skipped, not guessed.
        let Some(minimum_stock) = facts
            .get(sku)
            .and_then(Option::as_ref)
            .and_then(|facts| facts.minimum_stock)
        else {
            continue;
        };
        let stock = stocks
            .get(&Part {
                offered_version: None,
                sku: sku.clone(),
                product_revision: None,
            })
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
            .as_ref();
        // What is counted in another unit than the minimum covers nothing of it.
        let unit = minimum_stock.1;
        let (mut available, mut waiting) = (Amount(0, unit), Amount(0, unit));
        for warehouse in stock.iter().flat_map(|stock| &stock.warehouses) {
            available = available
                .checked_add(warehouse.available.only(unit))
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            for line in &warehouse.orders {
                waiting = waiting
                    .checked_add(line.outstanding.only(unit))
                    .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            }
        }
        levels.push(StockLevel {
            part: Part {
                offered_version: None,
                sku: sku.clone(),
                product_revision: stock.and_then(|stock| stock.product_revision.clone()),
            },
            minimum_stock,
            available,
            coming: on_order.get(sku).copied().unwrap_or_default().only(unit),
            waiting,
        });
    }
    Ok(Checked {
        facts,
        on_order,
        levels,
    })
}

/// The current reorder proposal and, per proposed SKU, what it counted as on order.
async fn current_reorder(
    api: &Api,
    bearer: &HeaderValue,
    scope: Scope,
    deadline: Instant,
) -> Result<(ReorderView, HashMap<String, OnOrder>), StatusCode> {
    // A slow installation proposes what it could check in time and says that there is more.
    let started = Instant::now();
    let time = deadline.saturating_duration_since(started);
    let (skus, all) = owners::stocked_articles(bearer, scope, started + time / 4).await?;
    before(deadline)?;
    let broken = |_: Inconsistent| StatusCode::SERVICE_UNAVAILABLE;
    let (mut facts, mut on_order) = (HashMap::new(), HashMap::new());
    let (mut levels, mut below) = (Vec::new(), Vec::new());
    let (mut complete, mut checked) = (all, false);
    for batch in skus.chunks(REORDER_BATCH) {
        if below.len() == REORDER_BATCH || checked && Instant::now() >= started + time / 2 {
            complete = false;
            break;
        }
        checked = true;
        let read = check_stock(api, bearer, scope, deadline, batch).await?;
        for level in read.levels {
            if level.reorder().map_err(broken)?.is_none() {
                continue;
            }
            if below.len() == REORDER_BATCH {
                complete = false;
                break;
            }
            below.push(level.part.sku.clone());
            levels.push(level);
        }
        facts.extend(read.facts);
        on_order.extend(read.on_order);
    }
    api.manufacturing
        .mark_assembled(bearer, scope, &mut facts, &below, &[])
        .await?;
    owners::add_purchase_units(bearer, scope, &mut facts, &below).await?;
    let partners: Vec<Uuid> = below
        .iter()
        .filter_map(|sku| facts.get(sku)?.as_ref()?.preferred_supplier.as_ref())
        .map(|supplier| supplier.partner_id)
        .collect();
    let suppliers = owners::suppliers(bearer, scope, partners.into_iter()).await?;
    let proposal = reorder(&levels, &facts, &suppliers, today()).map_err(broken)?;
    let basis = below
        .into_iter()
        .map(|sku| {
            let open = on_order.get(&sku).copied().unwrap_or_default();
            (sku, open)
        })
        .collect();
    Ok((
        ReorderView {
            complete,
            articles: proposal.articles,
            purchase_orders: proposal.purchase_orders,
            unresolved: proposal.unresolved,
        },
        basis,
    ))
}

async fn read_reorder(
    State(api): State<Api>,
    headers: HeaderMap,
) -> Result<Json<ReorderView>, StatusCode> {
    let scope = reader(&api, &headers, true)?;
    let bearer = bearer(&headers)?;
    let deadline = Instant::now() + LOOKUP_TIMEOUT;
    bounded(&api.operations.clone(), deadline, async move {
        Ok(Json(
            current_reorder(&api, &bearer, scope, deadline).await?.0,
        ))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateReorder {
    #[serde(with = "canonical_id")]
    command_id: Uuid,
    /// Draft only the proposed purchase order of this supplier; the others stay proposals.
    #[serde(default, with = "optional_canonical_id")]
    supplier_id: Option<Uuid>,
}

pub(super) mod optional_canonical_id {
    use serde::{Deserialize, Deserializer, de};
    use uuid::Uuid;

    pub(in crate::query) fn deserialize<'de, D: Deserializer<'de>>(
        input: D,
    ) -> Result<Option<Uuid>, D::Error> {
        Option::<String>::deserialize(input)?
            .map(|text| {
                crate::wire::canonical_uuid(&text)
                    .ok_or_else(|| de::Error::custom("expected a nonzero canonical UUID"))
            })
            .transpose()
    }
}

#[derive(Serialize)]
pub(super) struct CreatedDrafts {
    pub command_id: Uuid,
    pub purchase_orders: Vec<PurchaseOrder>,
    pub unresolved: Vec<UnresolvedPart>,
}

pub(super) async fn views(
    api: &Api,
    scope: Scope,
    created: &Created,
) -> Result<Vec<PurchaseOrder>, StatusCode> {
    let today = today();
    let mut orders = Vec::with_capacity(created.purchase_order_ids.len());
    for id in &created.purchase_order_ids {
        orders.push(api.order_purchases.get(scope, *id, today).await?);
    }
    Ok(orders)
}

pub(super) fn created_status(created: &Created) -> StatusCode {
    if created.replay {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    }
}

/// Saves the current reorder proposal as drafts, one per supplier. If what is on order for a
/// proposed article changed since it was computed, nothing is created (409).
async fn create_reorder(
    State(api): State<Api>,
    request: Request,
) -> Result<(StatusCode, Json<CreatedDrafts>), StatusCode> {
    let headers = request.headers().clone();
    let identity = purchase_identity(&api.auth, &headers, false)?;
    authorize(&api.auth, &headers, DRAFT_PERMISSION)?;
    let scope = reader(&api, &headers, true)?;
    let bearer = bearer(&headers)?;
    let command: CreateReorder = body(&api, request).await?;
    let actor = identity.actor;
    let deadline = Instant::now() + SAVE_TIMEOUT;
    bounded(&api.operations.clone(), deadline, async move {
        let created = match api
            .order_purchases
            .created(scope, actor, None, command.command_id)
            .await?
        {
            Some(created) => created,
            None => {
                let (mut view, mut basis) = current_reorder(&api, &bearer, scope, deadline).await?;
                if let Some(supplier) = command.supplier_id {
                    view.purchase_orders
                        .retain(|order| order.supplier.id == supplier);
                    let ordered: std::collections::HashSet<&str> = view
                        .purchase_orders
                        .iter()
                        .flat_map(|order| &order.lines)
                        .filter_map(|line| line.part.as_ref().map(|part| part.sku.as_str()))
                        .collect();
                    basis.retain(|sku, _| ordered.contains(sku.as_str()));
                    view.unresolved.clear();
                }
                before(deadline)?;
                api.order_purchases
                    .create_drafts(
                        &api.guard,
                        (scope, actor, command.command_id),
                        Basis::Stock(basis),
                        (view.purchase_orders, view.unresolved),
                        deadline,
                    )
                    .await?
            }
        };
        Ok((
            created_status(&created),
            Json(CreatedDrafts {
                command_id: command.command_id,
                purchase_orders: views(&api, scope, &created).await?,
                unresolved: created.unresolved,
            }),
        ))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateStated {
    #[serde(with = "canonical_id")]
    command_id: Uuid,
    #[serde(with = "canonical_id")]
    supplier_id: Uuid,
    /// The Sales order the purchase counts for, without being a part of its lines.
    #[serde(default)]
    for_sales_order_id: Option<Uuid>,
    lines: Vec<StatedLine>,
}

/// An article line (`sku`) or a text line (`text`, with a price).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatedLine {
    #[serde(default)]
    sku: Option<String>,
    #[serde(default)]
    product_revision: Option<String>,
    #[serde(default)]
    text: Option<String>,
    quantity: Amount,
    #[serde(default)]
    unit_price: Option<UnitPrice>,
}

fn valid_text(text: &str) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= MAX_TEXT
        && !text.chars().any(char::is_control)
}

impl StatedLine {
    fn wanted(self) -> Option<Wanted> {
        if !self.quantity.orderable()
            || self
                .unit_price
                .as_ref()
                .is_some_and(|price| price.amount.is_negative())
        {
            return None;
        }
        match (self.sku, self.text) {
            (Some(sku), None)
                if nabs_article_code::is_valid(&sku)
                    && self.product_revision.as_deref().is_none_or(revision) =>
            {
                Some(Wanted::Article {
                    part: Part {
                        offered_version: None,
                        sku,
                        product_revision: self.product_revision,
                    },
                    quantity: self.quantity,
                    unit_price: self.unit_price,
                })
            }
            (None, Some(text)) if valid_text(&text) && self.product_revision.is_none() => {
                Some(Wanted::Text {
                    text: text.trim().to_owned(),
                    quantity: self.quantity,
                    unit_price: self.unit_price?,
                })
            }
            _ => None,
        }
    }
}

/// Drafts one purchase order for stock with exactly the stated lines. An article line is priced
/// at the article's purchase price unless a price is given; a text line needs its price and is
/// never stocked. An unknown article, a missing price, a price not per piece, mixed currencies
/// or a partner that is not a supplier is a conflict (409).
pub(super) async fn create_stated(
    State(api): State<Api>,
    request: Request,
) -> Result<(StatusCode, Json<PurchaseOrder>), StatusCode> {
    let headers = request.headers().clone();
    let identity = purchase_identity(&api.auth, &headers, false)?;
    authorize(&api.auth, &headers, DRAFT_PERMISSION)?;
    authorize(&api.auth, &headers, ARTICLE_READ_PERMISSION)?;
    authorize(&api.auth, &headers, READ_PARTNERS_PERMISSION)?;
    let scope: Scope = identity.into();
    let bearer = bearer(&headers)?;
    let command: CreateStated = body(&api, request).await?;
    if !(1..=MAX_LINES).contains(&command.lines.len())
        || command.for_sales_order_id.is_some_and(|id| id.is_nil())
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let wanted: Vec<Wanted> = command
        .lines
        .into_iter()
        .map(StatedLine::wanted)
        .collect::<Option<_>>()
        .ok_or(StatusCode::BAD_REQUEST)?;
    let actor = identity.actor;
    let deadline = Instant::now() + SAVE_TIMEOUT;
    bounded(&api.operations.clone(), deadline, async move {
        let created = match api
            .order_purchases
            .created(scope, actor, None, command.command_id)
            .await?
        {
            Some(created) => created,
            None => {
                let mut skus: Vec<String> = wanted
                    .iter()
                    .filter_map(|line| match line {
                        Wanted::Article { part, .. } => Some(part.sku.clone()),
                        Wanted::Text { .. } => None,
                    })
                    .collect();
                skus.sort();
                skus.dedup();
                let facts = owners::articles(&bearer, scope, skus.into_iter()).await?;
                before(deadline)?;
                let units = owners::stock_units(&bearer, scope, &facts).await?;
                before(deadline)?;
                let counted = wanted.iter().all(|line| match line {
                    Wanted::Article { part, quantity, .. } => units
                        .get(&part.sku)
                        .is_none_or(|unit| unit == quantity.1.as_str()),
                    Wanted::Text { .. } => true,
                });
                if !counted {
                    return Err(StatusCode::CONFLICT);
                }
                let supplier = owners::suppliers(&bearer, scope, [command.supplier_id].into_iter())
                    .await?
                    .remove(&command.supplier_id)
                    .ok_or(StatusCode::CONFLICT)?;
                let order =
                    stated(supplier, &wanted, &facts, today()).map_err(
                        |refused| match refused {
                            Refused::UnknownArticle(_)
                            | Refused::Discontinued(_)
                            | Refused::NoPurchasePrice(_)
                            | Refused::PriceUnit
                            | Refused::Currencies => StatusCode::CONFLICT,
                        },
                    )?;
                before(deadline)?;
                api.order_purchases
                    .create_drafts(
                        &api.guard,
                        (scope, actor, command.command_id),
                        Basis::Stated(command.for_sales_order_id),
                        (vec![order], Vec::new()),
                        deadline,
                    )
                    .await?
            }
        };
        let order = views(&api, scope, &created)
            .await?
            .into_iter()
            .next()
            .ok_or(StatusCode::CONFLICT)?;
        Ok((created_status(&created), Json(order)))
    })
    .await
}
