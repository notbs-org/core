//! What to build and what to order for a number of pieces of an own assembly, net of stock and
//! open purchase orders, and the purchase orders for it. Reads never write; drafts are created
//! only by an explicit command.
use super::{
    Api, LOOKUP_TIMEOUT, SAVE_TIMEOUT, authorize, before, bounded,
    order_purchasing_http::{DRAFT_PERMISSION, bearer, body, reader, today},
    purchase_identity,
    stock_purchasing_http::{CreatedDrafts, created_status, optional_canonical_id, views},
};
use crate::{
    Scope,
    order_purchasing::{
        Amount, ArticleFacts, Inconsistent, OnOrder, Part, ProposedOrder, Unit, UnresolvedPart,
        buy,
        needs::{Element, Level, Needs, net},
        owners::{self, ArticleStock},
        pieces,
        store::{Basis, OpenDraft},
    },
    wire::{canonical_id, revision},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, Request, State, rejection::QueryRejection},
    http::{HeaderMap, HeaderValue, StatusCode},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use tokio::time::Instant;
use uuid::Uuid;

const BODY_LIMIT: usize = 2 * 1024;
const MAX_QUANTITY: i64 = 1_000_000;

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/v1/procurement/material-needs", get(read))
        .route(
            "/v1/procurement/material-needs/purchase-orders",
            post(create).layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asked {
    sku: String,
    product_revision: String,
    #[serde(default)]
    quantity: Option<String>,
}

/// What is built: article, revision and pieces.
struct Wanted {
    sku: String,
    product_revision: String,
    quantity: i64,
}

impl Wanted {
    fn new(sku: String, product_revision: String, quantity: i64) -> Result<Self, StatusCode> {
        (nabs_article_code::is_valid(&sku)
            && revision(&product_revision)
            && (1..=MAX_QUANTITY).contains(&quantity))
        .then_some(Self {
            sku,
            product_revision,
            quantity,
        })
        .ok_or(StatusCode::BAD_REQUEST)
    }
}

/// The net needs of a build and the stock they were computed from.
pub(super) struct Calculated {
    pub needs: Needs,
    /// Finished pieces of the asked article that are free, built from this revision or kept
    /// without one.
    pub finished: Amount,
    pub stocks: HashMap<Part, Option<ArticleStock>>,
    /// On draft and issued purchase orders, per SKU.
    pub on_order: HashMap<String, OnOrder>,
}

/// Pieces an earlier build of the same answer already uses.
pub(super) type Used = HashMap<Part, i64>;

fn available(
    stocks: &HashMap<Part, Option<ArticleStock>>,
    part: &Part,
    (revision, unit): (Option<&str>, Unit),
) -> i64 {
    let stock = owners::counted_in(stocks, part, unit);
    stock.map_or(0, |stock| {
        stock.warehouses.iter().map(|w| w.serving(revision)).sum()
    })
}

/// The net needs of a build; `drafts` says whether draft purchase orders cover a part of them.
pub(super) async fn calculate(
    api: &Api,
    bearer: &HeaderValue,
    scope: Scope,
    (sku, product_revision, quantity): (&str, &str, i64),
    used: &Used,
    drafts: bool,
    deadline: Instant,
) -> Result<Calculated, StatusCode> {
    let broken = |_: Inconsistent| StatusCode::SERVICE_UNAVAILABLE;
    let children = api
        .manufacturing
        .structure(bearer, scope, sku, product_revision)
        .await?;
    before(deadline)?;
    let root = Element {
        sku: sku.to_owned(),
        revision: Some(product_revision.to_owned()),
        name: children.0,
        quantity_per_parent: pieces(1),
        children: children.1,
    };
    let mut parts = BTreeMap::new();
    for child in &root.children {
        child.parts(&mut parts);
    }
    let mut finished = vec![
        Part {
            offered_version: None,
            sku: sku.to_owned(),
            product_revision: None,
        },
        root.part(),
    ];
    finished.dedup();
    let asked: Vec<Part> = parts.keys().chain(&finished).cloned().collect();
    let stocks =
        owners::article_stocks(&api.inventory, bearer, scope, asked.into_iter(), false).await?;
    before(deadline)?;
    let finished = pieces(
        finished
            .iter()
            .map(|part| available(&stocks, part, (Some(product_revision), Unit::count())))
            .sum(),
    );
    let mut skus: Vec<String> = parts.keys().map(|part| part.sku.clone()).collect();
    skus.dedup();
    let on_order = api.order_purchases.on_order_by_sku(scope, &skus).await?;
    // Purchase orders name an article; its pieces to come count once, for the first part of it.
    let mut left = on_order.clone();
    let mut levels = HashMap::with_capacity(parts.len());
    for (part, (revision, unit)) in parts {
        let warehouses =
            owners::counted_in(&stocks, &part, unit).map_or(&[][..], |stock| &stock.warehouses);
        let available = available(&stocks, &part, (revision.as_deref(), unit));
        let waiting: i64 = warehouses
            .iter()
            .flat_map(|w| &w.orders)
            .map(|line| line.outstanding.0)
            .sum();
        let used = used.get(&part).copied().unwrap_or_default();
        let coming = left.remove(&part.sku).unwrap_or_default().only(unit);
        // What comes first goes to the waiting orders first.
        let taken = waiting + (used - available).max(0);
        let ordered = coming.ordered.0 - taken;
        levels.insert(
            part,
            Level {
                available: (available - used).max(0),
                ordered: ordered.max(0),
                drafted: if drafts {
                    (coming.drafted.0 + ordered.min(0)).max(0)
                } else {
                    0
                },
            },
        );
    }
    Ok(Calculated {
        needs: net(&root, quantity, &levels).map_err(broken)?,
        finished,
        stocks,
        on_order,
    })
}

#[derive(Serialize)]
struct View {
    sku: String,
    product_revision: String,
    quantity: Amount,
    /// Finished pieces that are free now. The needs are those of further pieces.
    in_stock: Amount,
    #[serde(flatten)]
    needs: Needs,
    /// The missing bought parts as purchase orders, one per preferred supplier and currency.
    purchase_orders: Vec<ProposedOrder>,
    unresolved: Vec<UnresolvedPart>,
    /// The purchase orders the drafted parts are on; nobody has sent them yet.
    drafts: Vec<OpenDraft>,
}

async fn current(
    api: &Api,
    bearer: &HeaderValue,
    scope: Scope,
    wanted: Wanted,
    deadline: Instant,
) -> Result<(View, HashMap<String, OnOrder>), StatusCode> {
    let build = (
        wanted.sku.as_str(),
        wanted.product_revision.as_str(),
        wanted.quantity,
    );
    let calculated = calculate(api, bearer, scope, build, &Used::new(), true, deadline).await?;
    before(deadline)?;
    let missing: Vec<(Part, Amount)> = calculated
        .needs
        .purchases
        .iter()
        .filter(|need| need.missing.0 > 0)
        .map(|need| (need.part.clone(), need.missing))
        .collect();
    let mut skus: Vec<String> = missing.iter().map(|(part, _)| part.sku.clone()).collect();
    skus.dedup();
    let mut facts: HashMap<String, Option<ArticleFacts>> =
        owners::articles(bearer, scope, skus.iter().cloned()).await?;
    before(deadline)?;
    owners::add_purchase_units(bearer, scope, &mut facts, &skus).await?;
    let partners: Vec<Uuid> = facts
        .values()
        .flatten()
        .filter_map(|facts| facts.preferred_supplier.as_ref())
        .map(|supplier| supplier.partner_id)
        .collect();
    let suppliers = owners::suppliers(bearer, scope, partners.into_iter()).await?;
    let (purchase_orders, unresolved) = buy(&missing, &facts, &suppliers, today())
        .map_err(|_: Inconsistent| StatusCode::SERVICE_UNAVAILABLE)?;
    let needs = &calculated.needs;
    let mut drafted: Vec<String> = needs
        .builds
        .iter()
        .flat_map(|build| &build.parts)
        .chain(&needs.purchases)
        .filter(|need| need.drafted.0 > 0)
        .map(|need| need.part.sku.clone())
        .collect();
    drafted.sort();
    drafted.dedup();
    let drafts = api.order_purchases.drafts_of(scope, &drafted).await?;
    let basis = skus
        .into_iter()
        .map(|sku| {
            let open = calculated.on_order.get(&sku).copied().unwrap_or_default();
            (sku, open)
        })
        .collect();
    Ok((
        View {
            sku: wanted.sku,
            product_revision: wanted.product_revision,
            quantity: pieces(wanted.quantity),
            in_stock: calculated.finished,
            needs: calculated.needs,
            purchase_orders,
            unresolved,
            drafts,
        },
        basis,
    ))
}

async fn read(
    State(api): State<Api>,
    headers: HeaderMap,
    query: Result<Query<Asked>, QueryRejection>,
) -> Result<Json<View>, StatusCode> {
    let scope = reader(&api, &headers, true)?;
    let bearer = bearer(&headers)?;
    let Query(asked) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let quantity = match asked.quantity.as_deref() {
        None => 1,
        Some(text) => text
            .parse::<i64>()
            .ok()
            .filter(|n| n.to_string() == text)
            .ok_or(StatusCode::BAD_REQUEST)?,
    };
    let wanted = Wanted::new(asked.sku, asked.product_revision, quantity)?;
    let deadline = Instant::now() + LOOKUP_TIMEOUT;
    bounded(&api.operations.clone(), deadline, async move {
        Ok(Json(
            current(&api, &bearer, scope, wanted, deadline).await?.0,
        ))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    #[serde(with = "canonical_id")]
    command_id: Uuid,
    sku: String,
    product_revision: String,
    quantity: Amount,
    /// Draft only the purchase order of this supplier.
    #[serde(default, with = "optional_canonical_id")]
    supplier_id: Option<Uuid>,
}

/// Saves the missing parts as drafts, one per supplier. If what is on order for one of them
/// changed since it was computed, nothing is created (409).
async fn create(
    State(api): State<Api>,
    request: Request,
) -> Result<(StatusCode, Json<CreatedDrafts>), StatusCode> {
    let headers = request.headers().clone();
    let identity = purchase_identity(&api.auth, &headers, false)?;
    authorize(&api.auth, &headers, DRAFT_PERMISSION)?;
    let scope = reader(&api, &headers, true)?;
    let bearer = bearer(&headers)?;
    let command: Create = body(&api, request).await?;
    if !command.quantity.whole() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let wanted = Wanted::new(command.sku, command.product_revision, command.quantity.0)?;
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
                let (mut view, mut basis) = current(&api, &bearer, scope, wanted, deadline).await?;
                if let Some(supplier) = command.supplier_id {
                    view.purchase_orders
                        .retain(|order| order.supplier.id == supplier);
                    basis.retain(|sku, _| {
                        view.purchase_orders
                            .iter()
                            .flat_map(|order| &order.lines)
                            .any(|line| line.part.as_ref().is_some_and(|part| part.sku == *sku))
                    });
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
