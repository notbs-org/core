//! Goods receipt for purchase orders and stock per article. Reads never write; a receipt is an
//! explicit, idempotent command.
use super::{
    Allocation, Command, ExpectedOrder, MAX_PARTS, NotAccepted, NotAcceptedLine, OrderState,
    OtherUnit, Reason, Receipt, ReceivedQuantity, Rejected, delivery_dates, order_key, orders,
    priority, receipts, waiting_filter,
};
use crate::{
    exact_stock, preview,
    query::{Inventory, authorize, authorize_named},
    refusal,
    shipment::articles,
    stock_admission,
    values::{amount, past_day, steps, unit_of, valid_unit},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::TryStreamExt;
use mongodb::{
    Database,
    bson::{Bson, Document, doc},
};
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

const READ: &str = "inventory.reservation.read";
const RECEIVE: &str = "inventory.purchase-receipt.write";
const MAX_RECEIPTS: i64 = 100;
const MAX_BALANCES: i64 = 10;
/// Product revisions of one article listed together.
const MAX_REVISIONS: i64 = 10;
/// A receipt names up to 100 parts of lines.
const BODY_LIMIT: usize = 32 * 1024;
const DB_TIME: Duration = Duration::from_secs(8);

pub(crate) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    router
        .route(
            "/v1/inventory/purchase-orders/{purchase_order_id}/receipts",
            get(read_order)
                .post(receive)
                .layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route(
            "/v1/inventory/timeline/{kind}/{id}",
            get(super::timeline::read),
        )
        .route("/v1/inventory/article-stock", get(article_stock))
        .route(
            "/v1/inventory/article-stock/revisions",
            get(article_stock_revisions),
        )
}

pub(super) fn id(value: &str) -> Result<Uuid, StatusCode> {
    Uuid::try_parse(value)
        .ok()
        .filter(|id| !id.is_nil() && id.hyphenated().to_string() == value)
        .ok_or(StatusCode::BAD_REQUEST)
}

fn count(steps: i32, unit: &str) -> Result<Quantity, StatusCode> {
    amount(steps, unit).ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

fn status(error: &mongodb::error::Error) -> StatusCode {
    if error
        .get_custom::<crate::warehouse::shelf::ShelfRefused>()
        .is_some()
    {
        return StatusCode::UNPROCESSABLE_ENTITY;
    }
    match error.get_custom::<Rejected>() {
        Some(Rejected::NotFound) => StatusCode::NOT_FOUND,
        Some(Rejected::Conflict) => StatusCode::CONFLICT,
        Some(Rejected::OverReceipt) => StatusCode::UNPROCESSABLE_ENTITY,
        Some(Rejected::Inconsistent) | None => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn bounded<T>(
    operation: impl Future<Output = mongodb::error::Result<T>>,
) -> Result<T, StatusCode> {
    tokio::time::timeout(DB_TIME, operation)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|error| status(&error))
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct VersionView {
    article_id: Uuid,
    version_id: Uuid,
    label: String,
}

impl From<&super::ArticleVersion> for VersionView {
    fn from(version: &super::ArticleVersion) -> Self {
        Self {
            article_id: version.article_id,
            version_id: version.version_id,
            label: version.label.clone(),
        }
    }
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct ReceiptLineView {
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    article_version: Option<VersionView>,
    quantity: Quantity,
    received_total: Quantity,
    ordered: Quantity,
    #[serde(skip_serializing_if = "Option::is_none")]
    lot: Option<String>,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct AllocationView {
    sales_order_id: Uuid,
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    quantity: Quantity,
    delivery_date: Option<String>,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct NotAcceptedView {
    line_id: Uuid,
    sku: String,
    quantity: Quantity,
    reason: Reason,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

/// A recorded receipt: what was booked and which waiting order lines got it.
#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct ReceiptView {
    receipt_id: Uuid,
    purchase_order_id: Uuid,
    purchase_order_number: Option<String>,
    recorded_at: String,
    recorded_by: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    recorded_by_name: Option<String>,
    lines: Vec<ReceiptLineView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    not_accepted: Vec<NotAcceptedView>,
    allocations: Vec<AllocationView>,
}

impl ReceiptView {
    pub(super) fn of(receipt: &Receipt, number: Option<String>) -> Option<Self> {
        Some(Self {
            receipt_id: receipt.key.receipt_id,
            purchase_order_id: receipt.purchase_order_id,
            purchase_order_number: number,
            recorded_at: receipt
                .recorded_at
                .try_to_rfc3339_string()
                .unwrap_or_default(),
            recorded_by: receipt.actor_id,
            recorded_by_name: receipt.actor_name.clone(),
            lines: receipt
                .lines
                .iter()
                .map(|line| {
                    Some(ReceiptLineView {
                        article_version: line.article_version.as_ref().map(VersionView::from),
                        line_id: line.line_id,
                        sku: line.sku.clone(),
                        product_revision: line.product_revision.clone(),
                        quantity: amount(line.quantity, &line.unit)?,
                        received_total: amount(line.received_total, &line.unit)?,
                        ordered: amount(line.ordered, &line.unit)?,
                        lot: line.lot.clone(),
                    })
                })
                .collect::<Option<_>>()?,
            not_accepted: receipt
                .not_accepted
                .iter()
                .map(not_accepted)
                .collect::<Option<_>>()?,
            allocations: receipt
                .allocations
                .iter()
                .map(allocation)
                .collect::<Option<_>>()?,
        })
    }
}

fn not_accepted(line: &NotAcceptedLine) -> Option<NotAcceptedView> {
    let goods = &line.goods;
    Some(NotAcceptedView {
        line_id: goods.line_id,
        sku: line.sku.clone(),
        quantity: amount(goods.quantity, &goods.unit)?,
        reason: goods.reason,
        note: goods.note.clone(),
    })
}

fn allocation(allocation: &Allocation) -> Option<AllocationView> {
    Some(AllocationView {
        sales_order_id: allocation.sales_order_id,
        line_id: allocation.line_id,
        sku: allocation.sku.clone(),
        product_revision: allocation.product_revision.clone(),
        quantity: amount(allocation.quantity, &allocation.unit)?,
        delivery_date: allocation.delivery_date.clone(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiveLine {
    line_id: String,
    version_id: Option<String>,
    quantity: Quantity,
    #[serde(default)]
    location_id: Option<String>,
    #[serde(default)]
    lot: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotAcceptedGoods {
    line_id: String,
    quantity: Quantity,
    reason: Reason,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receive {
    command_id: String,
    /// The day the goods arrived, when they are booked later.
    #[serde(default)]
    received_on: Option<String>,
    lines: Vec<ReceiveLine>,
    /// Delivered and not accepted.
    #[serde(default)]
    not_accepted: Vec<NotAcceptedGoods>,
}

impl Receive {
    fn lines(&self) -> Result<Vec<ReceivedQuantity>, StatusCode> {
        if self.lines.len() > MAX_PARTS || self.lines.is_empty() && self.not_accepted.is_empty() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut lines: Vec<ReceivedQuantity> = Vec::with_capacity(self.lines.len());
        for line in &self.lines {
            let part = ReceivedQuantity {
                line_id: id(&line.line_id)?,
                version_id: line.version_id.as_deref().map(id).transpose()?,
                quantity: steps(&line.quantity).ok_or(StatusCode::BAD_REQUEST)?,
                unit: line.quantity.unit.to_string(),
                location_id: line.location_id.as_deref().map(id).transpose()?,
                lot: line
                    .lot
                    .as_deref()
                    .map(|lot| crate::shipment::serial_number(lot).ok_or(StatusCode::BAD_REQUEST))
                    .transpose()?,
            };
            // One line may go onto several shelves or arrive in several lots.
            if lines.iter().any(|other| {
                (
                    other.line_id,
                    other.version_id,
                    other.location_id,
                    &other.lot,
                ) == (part.line_id, part.version_id, part.location_id, &part.lot)
            }) {
                return Err(StatusCode::BAD_REQUEST);
            }
            lines.push(part);
        }
        Ok(lines)
    }

    fn not_accepted(&self) -> Result<Vec<NotAccepted>, StatusCode> {
        if self.not_accepted.len() > MAX_PARTS {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut found: Vec<NotAccepted> = Vec::with_capacity(self.not_accepted.len());
        for goods in &self.not_accepted {
            let goods = NotAccepted {
                line_id: id(&goods.line_id)?,
                quantity: steps(&goods.quantity).ok_or(StatusCode::BAD_REQUEST)?,
                unit: goods.quantity.unit.to_string(),
                reason: goods.reason,
                note: goods.note.as_deref().map(note).transpose()?,
            };
            if found
                .iter()
                .any(|other| (other.line_id, other.reason) == (goods.line_id, goods.reason))
            {
                return Err(StatusCode::BAD_REQUEST);
            }
            found.push(goods);
        }
        Ok(found)
    }
}

/// One line of text.
fn note(text: &str) -> Result<String, StatusCode> {
    let valid = (1..=200).contains(&text.chars().count())
        && text.trim() == text
        && !text.chars().any(char::is_control);
    valid
        .then(|| text.to_owned())
        .ok_or(StatusCode::BAD_REQUEST)
}

async fn receive(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(purchase_order_id): Path<String>,
    payload: Result<Json<Receive>, JsonRejection>,
) -> Result<(StatusCode, Json<ReceiptView>), Refused> {
    receive_checked(state, headers, purchase_order_id, payload).await
}

/// A refused receipt: a status, a unit the article is not kept in, or a shelf that does not take
/// the goods.
enum Refused {
    Status(StatusCode),
    Unit(String),
    Shelf(crate::warehouse::shelf::ShelfRefused),
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        match self {
            Self::Status(status) => status.into_response(),
            Self::Unit(detail) => refusal::other_unit(&detail),
            Self::Shelf(rule) => rule.problem(),
        }
    }
}

async fn receive_checked(
    state: Inventory,
    headers: HeaderMap,
    purchase_order_id: String,
    payload: Result<Json<Receive>, JsonRejection>,
) -> Result<(StatusCode, Json<ReceiptView>), Refused> {
    let refuse = Refused::Status;
    let (scope, actor_name) = authorize_named(&state.auth, &headers, RECEIVE).map_err(refuse)?;
    if scope.actor.is_nil() {
        return Err(refuse(StatusCode::FORBIDDEN));
    }
    let purchase_order_id = id(&purchase_order_id).map_err(refuse)?;
    let Json(request) = payload.map_err(|_| refuse(StatusCode::BAD_REQUEST))?;
    let mut command = Command {
        scope,
        purchase_order_id,
        receipt_id: id(&request.command_id).map_err(refuse)?,
        lines: request.lines().map_err(refuse)?,
        not_accepted: request.not_accepted().map_err(refuse)?,
        received_on: request
            .received_on
            .as_deref()
            .map(past_day)
            .transpose()
            .map_err(refuse)?,
        verified: Default::default(),
        initial: Default::default(),
        actor_name,
    };
    if command.lines.iter().any(|line| line.version_id.is_some()) {
        tokio::time::timeout(
            DB_TIME,
            super::releases::verify(&state.db, &headers, &mut command),
        )
        .await
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE))?
        .map_err(refuse)?;
    }
    tokio::time::timeout(
        DB_TIME,
        super::releases::initials(&state.db, &headers, &mut command),
    )
    .await
    .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE))?
    .map_err(refuse)?;
    let (receipt, created) =
        match tokio::time::timeout(DB_TIME, super::receive(&state.db, &command)).await {
            Err(_) => return Err(refuse(StatusCode::SERVICE_UNAVAILABLE)),
            Ok(Err(error)) => {
                let unit = error
                    .get_custom::<OtherUnit>()
                    .map(ToString::to_string)
                    .or_else(|| stock_admission::refusal(&error).map(str::to_owned));
                let shelf = error.get_custom::<crate::warehouse::shelf::ShelfRefused>();
                return Err(match (unit, shelf) {
                    (Some(detail), _) => Refused::Unit(detail),
                    (None, Some(rule)) => Refused::Shelf(rule.clone()),
                    (None, None) => refuse(status(&error)),
                });
            }
            Ok(Ok(booked)) => booked,
        };
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(receipt)))
}

#[derive(Debug, PartialEq, Serialize)]
struct ExpectedLineView {
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    article_version: Option<VersionView>,
    ordered: Quantity,
    received: Quantity,
    open: Quantity,
    /// The article is tracked by lot, so a receipt asks for it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    lot_tracked: bool,
}

/// What Inventory expects of a purchase order and what it received.
#[derive(Debug, PartialEq, Serialize)]
struct OrderReceipts {
    purchase_order_id: Uuid,
    purchase_order_number: Option<String>,
    sales_order_id: Option<Uuid>,
    state: OrderState,
    expected_date: Option<String>,
    lines: Vec<ExpectedLineView>,
    receipts: Vec<ReceiptView>,
}

fn expected_lines(order: &ExpectedOrder) -> Result<Vec<ExpectedLineView>, StatusCode> {
    order
        .lines
        .iter()
        .map(|line| {
            let unit = unit_of(&line.stock).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let open = if order.state == OrderState::Cancelled {
                0
            } else {
                line.ordered - line.received
            };
            Ok(ExpectedLineView {
                article_version: line.article_version.as_ref().map(VersionView::from),
                line_id: line.line_id,
                sku: line.sku.clone(),
                product_revision: line.product_revision.clone(),
                ordered: count(line.ordered, unit)?,
                received: count(line.received, unit)?,
                open: count(open, unit)?,
                lot_tracked: false,
            })
        })
        .collect()
}

/// Marks the articles tracked by lot. Without an answer from Master Data nobody is asked for one.
async fn mark_lots(headers: &HeaderMap, scope: nabs_identity::Scope, receipts: &mut OrderReceipts) {
    if receipts.state == OrderState::Cancelled {
        return;
    }
    let skus = receipts.lines.iter().map(|line| line.sku.clone()).collect();
    let known = articles::known(headers, scope, skus)
        .await
        .unwrap_or_default();
    for line in &mut receipts.lines {
        line.lot_tracked = known
            .get(&line.sku)
            .is_some_and(|article| article.lot_tracked);
    }
}

async fn read_order(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(purchase_order_id): Path<String>,
) -> Result<Json<OrderReceipts>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let purchase_order_id = id(&purchase_order_id)?;
    let db = &state.db;
    let mut found = bounded(async {
        let Some(order) = orders(db)
            .find_one(doc! {"_id": order_key(scope.tenant, scope.organization, purchase_order_id)?})
            .await?
            .filter(|order| !order.lines.is_empty())
        else {
            return Ok(Err(StatusCode::NOT_FOUND));
        };
        if !order.consistent() {
            return Ok(Err(StatusCode::SERVICE_UNAVAILABLE));
        }
        let recorded: Vec<Receipt> = receipts(db)
            .find(doc! {
                "_id.tenantId": scope.tenant.to_string(),
                "_id.organizationId": scope.organization.to_string(),
                "purchaseOrderId": purchase_order_id.to_string(),
            })
            .sort(doc! {"recordedAt": 1})
            .limit(MAX_RECEIPTS)
            .await?
            .try_collect()
            .await?;
        let lines = match expected_lines(&order) {
            Ok(lines) => lines,
            Err(status) => return Ok(Err(status)),
        };
        let Some(views) = recorded
            .iter()
            .map(|receipt| ReceiptView::of(receipt, order.purchase_order_number.clone()))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(Err(StatusCode::SERVICE_UNAVAILABLE));
        };
        Ok(Ok(OrderReceipts {
            purchase_order_id,
            purchase_order_number: order.purchase_order_number.clone(),
            sales_order_id: order.sales_order_id,
            state: order.state,
            expected_date: order.expected_date.clone(),
            lines,
            receipts: views,
        }))
    })
    .await??;
    mark_lots(&headers, scope, &mut found).await;
    Ok(Json(found))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArticleQuery {
    sku: String,
    product_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkuQuery {
    sku: String,
}

#[derive(Debug, PartialEq, Serialize)]
struct WaitingOrder {
    sales_order_id: Uuid,
    line_id: Uuid,
    delivery_date: Option<String>,
    needed: Quantity,
    reserved: Quantity,
    outstanding: Quantity,
}

#[derive(Debug, PartialEq, Serialize)]
struct ExpectedReceipt {
    purchase_order_id: Uuid,
    purchase_order_number: Option<String>,
    line_id: Uuid,
    expected_date: Option<String>,
    ordered: Quantity,
    received: Quantity,
    open: Quantity,
}

#[derive(Debug, PartialEq, Serialize)]
struct VersionBalance {
    article_version: VersionView,
    in_stock: Option<Quantity>,
    available: Quantity,
}

#[derive(Debug, PartialEq, Serialize)]
struct WarehouseStock {
    warehouse_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    warehouse_name: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    versions: Vec<VersionBalance>,
    /// Physical stock; `null` where the pool does not track it.
    in_stock: Option<Quantity>,
    /// Stock nobody has reserved.
    available: Quantity,
    /// Reserved for Sales order lines.
    reserved: Quantity,
    /// Needed by Sales order lines and not reserved yet.
    outstanding: Quantity,
    /// Still open on issued purchase orders.
    on_order: Quantity,
    /// Open Sales order lines in the order received stock is allocated to them.
    orders: Vec<WaitingOrder>,
    purchase_orders: Vec<ExpectedReceipt>,
    /// Where the physical stock lies: each shelf with pieces, in location code order.
    shelves: Vec<crate::warehouse::shelf_http::ShelfView>,
    /// Physical pieces on no shelf.
    unshelved: Quantity,
}

#[derive(Debug, PartialEq, Serialize)]
struct ArticleStock {
    sku: String,
    product_revision: Option<String>,
    warehouses: Vec<WarehouseStock>,
}

/// The stock of one article in every product revision Inventory keeps a pool for.
#[derive(Debug, PartialEq, Serialize)]
struct ArticleRevisions {
    sku: String,
    revisions: Vec<ArticleStock>,
}

pub(crate) fn valid_revision(revision: &str) -> bool {
    (1..=32).contains(&revision.len())
        && revision
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

async fn article_stock(
    State(state): State<Inventory>,
    headers: HeaderMap,
    query: Result<Query<ArticleQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<ArticleStock>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    if !nabs_article_code::is_valid(&query.sku)
        || query
            .product_revision
            .as_deref()
            .is_some_and(|revision| !valid_revision(revision))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let db = &state.db;
    let warehouses = bounded(stock_of(db, scope, &query)).await??;
    if warehouses.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(ArticleStock {
        sku: query.sku,
        product_revision: query.product_revision,
        warehouses,
    }))
}

async fn stock_of(
    db: &Database,
    scope: nabs_identity::Scope,
    query: &ArticleQuery,
) -> mongodb::error::Result<Result<Vec<WarehouseStock>, StatusCode>> {
    let revision = query
        .product_revision
        .clone()
        .map_or(Bson::Null, Bson::String);
    let balances = balances_of(db, scope, &query.sku, Some(revision)).await?;
    warehouses_of(db, scope, &balances).await
}

/// Balances of one article; `None` reads every product revision. Pools of measured runs are
/// read elsewhere.
async fn balances_of(
    db: &Database,
    scope: nabs_identity::Scope,
    sku: &str,
    revision: Option<Bson>,
) -> mongodb::error::Result<Vec<Document>> {
    let mut filter = doc! {
        "_id.tenantId": scope.tenant.to_string(),
        "_id.organizationId": scope.organization.to_string(),
        "_id.catalogSku": sku,
        "$nor": [exact_stock::pool_shape()],
    };
    let limit = match &revision {
        Some(revision) => {
            filter.insert("_id.productRevision", revision.clone());
            MAX_BALANCES
        }
        None => MAX_REVISIONS * MAX_BALANCES,
    };
    let balances: Vec<Document> = db
        .collection::<Document>("balances")
        .find(filter)
        .sort(doc! {"_id.productRevision": 1, "_id.warehouseId": 1})
        .limit(limit)
        .await?
        .try_collect()
        .await?;
    if !balances.is_empty() {
        return Ok(balances);
    }
    unstocked(db, scope, sku, revision, limit).await
}

/// Pools nobody has stocked yet but an order line waits for or an issued purchase order
/// brings, read as empty balances: a part bought for an assembly order has none before its
/// first receipt.
async fn unstocked(
    db: &Database,
    scope: nabs_identity::Scope,
    sku: &str,
    revision: Option<Bson>,
    limit: i64,
) -> mongodb::error::Result<Vec<Document>> {
    let wanted = |stock: &Document| {
        stock.get_str("tenantId") == Ok(scope.tenant.to_string().as_str())
            && stock.get_str("organizationId") == Ok(scope.organization.to_string().as_str())
            && stock.get_str("catalogSku") == Ok(sku)
            && stock.get_str("unit").is_ok_and(valid_unit)
            && revision.as_ref().is_none_or(|revision| {
                stock.get("productRevision").unwrap_or(&Bson::Null) == revision
            })
    };
    let mut stocks: Vec<Document> = Vec::new();
    let rows: Vec<Document> = preview::reservations(db)
        .find(doc! {
            "stock.tenantId": scope.tenant.to_string(),
            "stock.organizationId": scope.organization.to_string(),
            "stock.catalogSku": sku,
            "sourceEventId": {"$exists": true}, "cancellation": {"$exists": false},
            "outstanding": {"$gt": 0},
        })
        .projection(doc! {"stock": 1})
        .await?
        .try_collect()
        .await?;
    let expected: Vec<ExpectedOrder> = orders(db)
        .find(doc! {
            "_id.tenantId": scope.tenant.to_string(),
            "_id.organizationId": scope.organization.to_string(),
            "lines.stock.catalogSku": sku,
            "state": "open",
        })
        .await?
        .try_collect()
        .await?;
    let found = rows
        .iter()
        .filter_map(|row| row.get_document("stock").ok())
        .chain(
            expected
                .iter()
                .flat_map(|order| order.lines.iter().map(|line| &line.stock)),
        );
    for stock in found {
        if wanted(stock) && !stocks.contains(stock) {
            stocks.push(stock.clone());
        }
    }
    let key = |stock: &Document| {
        (
            stock.get_str("productRevision").ok().map(str::to_owned),
            stock.get_str("warehouseId").ok().map(str::to_owned),
        )
    };
    stocks.sort_by_key(key);
    Ok(stocks
        .into_iter()
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .map(|stock| doc! {"_id": stock, "available": 0, "schemaVersion": 1})
        .collect())
}

async fn warehouses_of(
    db: &Database,
    scope: nabs_identity::Scope,
    balances: &[Document],
) -> mongodb::error::Result<Result<Vec<WarehouseStock>, StatusCode>> {
    let mut warehouses = Vec::with_capacity(balances.len());
    for balance in balances {
        match warehouse_stock(db, scope, balance).await? {
            Ok(stock) => warehouses.push(stock),
            Err(status) => return Ok(Err(status)),
        }
    }
    let ids: Vec<Uuid> = warehouses.iter().map(|own| own.warehouse_id).collect();
    let mut names = crate::warehouse::names(db, scope, &ids).await?;
    for own in &mut warehouses {
        own.warehouse_name = names.remove(&own.warehouse_id);
    }
    Ok(Ok(warehouses))
}

async fn article_stock_revisions(
    State(state): State<Inventory>,
    headers: HeaderMap,
    query: Result<Query<SkuQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<ArticleRevisions>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    if !nabs_article_code::is_valid(&query.sku) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let db = &state.db;
    let balances = bounded(balances_of(db, scope, &query.sku, None)).await?;
    let mut revisions: Vec<(Option<String>, Vec<Document>)> = Vec::new();
    for balance in balances {
        let revision = match balance
            .get_document("_id")
            .ok()
            .and_then(|key| key.get("productRevision"))
        {
            Some(Bson::String(revision)) if valid_revision(revision) => Some(revision.clone()),
            Some(Bson::Null) => None,
            _ => return Err(StatusCode::SERVICE_UNAVAILABLE),
        };
        match revisions.last_mut() {
            Some((last, group)) if *last == revision => group.push(balance),
            _ => revisions.push((revision, vec![balance])),
        }
    }
    if revisions.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut views = Vec::with_capacity(revisions.len());
    for (product_revision, balances) in revisions.into_iter().take(MAX_REVISIONS as usize) {
        views.push(ArticleStock {
            sku: query.sku.clone(),
            product_revision,
            warehouses: bounded(warehouses_of(db, scope, &balances)).await??,
        });
    }
    Ok(Json(ArticleRevisions {
        sku: query.sku,
        revisions: views,
    }))
}

async fn warehouse_stock(
    db: &Database,
    scope: nabs_identity::Scope,
    balance: &Document,
) -> mongodb::error::Result<Result<WarehouseStock, StatusCode>> {
    const BROKEN: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
    let Ok(stock) = balance.get_document("_id") else {
        return Ok(Err(BROKEN));
    };
    let unit = unit_of(stock)?;
    let Some(warehouse_id) = stock
        .get_str("warehouseId")
        .ok()
        .and_then(|id| Uuid::parse_str(id).ok())
    else {
        return Ok(Err(BROKEN));
    };
    let pool = super::stock::Pool::read(balance)?;
    let (in_stock, available) = pool.totals();
    let (shelves, unshelved) = crate::warehouse::shelf::of_pool(db, stock).await?;
    let Some(shelves) = crate::warehouse::shelf_http::views(shelves, unit) else {
        return Ok(Err(BROKEN));
    };
    let rows: Vec<Document> = preview::reservations(db)
        .find(waiting_filter(stock, false))
        .await?
        .try_collect()
        .await?;
    let order_ids: Vec<Uuid> = rows
        .iter()
        .filter_map(|row| super::row_ids(row).map(|ids| ids.0))
        .collect();
    let dates = delivery_dates(
        db,
        scope.tenant,
        scope.organization,
        order_ids.into_iter(),
        None,
    )
    .await?;
    let mut orders_view = Vec::with_capacity(rows.len());
    let (mut reserved, mut outstanding) = (0_i64, 0_i64);
    let mut waiting = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        let (Some((order_id, line_id)), Ok(needed), Ok(held), Ok(short)) = (
            super::row_ids(row),
            row.get_i32("requested"),
            row.get_i32("reserved"),
            row.get_i32("outstanding"),
        ) else {
            return Ok(Err(BROKEN));
        };
        reserved = reserved.saturating_add(held.into());
        outstanding = outstanding.saturating_add(short.into());
        waiting.push((
            super::Waiting {
                row: index,
                order_id,
                line_id,
                delivery_date: dates.get(&order_id).cloned().flatten(),
                reserved_since: row
                    .get_datetime("createdAt")
                    .map(|at| at.timestamp_millis())
                    .unwrap_or(i64::MAX),
                outstanding: short,
            },
            needed,
            held,
        ));
    }
    let mut ordered: Vec<super::Waiting> =
        waiting.iter().map(|(line, _, _)| line.clone()).collect();
    priority(&mut ordered);
    for line in ordered {
        let (_, needed, held) = waiting[line.row].clone();
        let (Some(needed), Some(held), Some(short)) = (
            amount(needed, unit),
            amount(held, unit),
            amount(line.outstanding, unit),
        ) else {
            return Ok(Err(BROKEN));
        };
        orders_view.push(WaitingOrder {
            sales_order_id: line.order_id,
            line_id: line.line_id,
            delivery_date: line.delivery_date,
            needed,
            reserved: held,
            outstanding: short,
        });
    }
    let expected: Vec<ExpectedOrder> = orders(db)
        .find(doc! {
            "_id.tenantId": scope.tenant.to_string(),
            "_id.organizationId": scope.organization.to_string(),
            "lines.stock": stock,
            "state": "open",
        })
        .await?
        .try_collect()
        .await?;
    let mut on_order = 0_i64;
    let mut purchase_orders = Vec::new();
    for order in &expected {
        for line in order.lines.iter().filter(|line| &line.stock == stock) {
            let open = line.ordered - line.received;
            on_order = on_order.saturating_add(open.into());
            let (Some(ordered), Some(received), Some(open)) = (
                amount(line.ordered, unit),
                amount(line.received, unit),
                amount(open, unit),
            ) else {
                return Ok(Err(BROKEN));
            };
            purchase_orders.push(ExpectedReceipt {
                purchase_order_id: order.key.purchase_order_id,
                purchase_order_number: order.purchase_order_number.clone(),
                line_id: line.line_id,
                expected_date: order.expected_date.clone(),
                ordered,
                received,
                open,
            });
        }
    }
    purchase_orders.sort_by(|a, b| {
        (&a.expected_date, a.purchase_order_id).cmp(&(&b.expected_date, b.purchase_order_id))
    });
    let quantity = |steps: i64| amount(steps, unit).ok_or(BROKEN);
    let view = (|| {
        Ok(WarehouseStock {
            warehouse_id,
            warehouse_name: None,
            versions: pool
                .layers()
                .iter()
                .filter_map(|layer| {
                    layer.version.as_ref().map(|version| {
                        Ok(VersionBalance {
                            article_version: version.into(),
                            in_stock: layer.on_hand.map(i64::from).map(quantity).transpose()?,
                            available: quantity(layer.available.into())?,
                        })
                    })
                })
                .collect::<Result<_, StatusCode>>()?,
            in_stock: in_stock.map(i64::from).map(quantity).transpose()?,
            available: quantity(available.into())?,
            reserved: quantity(reserved)?,
            outstanding: quantity(outstanding)?,
            on_order: quantity(on_order)?,
            orders: orders_view,
            purchase_orders,
            shelves,
            unshelved: quantity(unshelved.into())?,
        })
    })();
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_receipt_names_each_part_once_in_whole_pieces() {
        let parse = |value: serde_json::Value| {
            serde_json::from_value::<Receive>(value)
                .map_err(|_| StatusCode::BAD_REQUEST)
                .and_then(|receive| receive.lines())
        };
        let line = |quantity: &str| serde_json::json!({"line_id": Uuid::from_u128(6), "quantity": {"value": quantity, "unit": "EA"}});
        let command = |lines| serde_json::json!({"command_id": Uuid::from_u128(1), "lines": lines});
        assert_eq!(
            parse(command(serde_json::json!([line("2")]))).unwrap(),
            [ReceivedQuantity {
                line_id: Uuid::from_u128(6),
                version_id: None,
                quantity: 2,
                unit: "EA".into(),
                location_id: None,
                lot: None,
            }]
        );
        let onto = |shelf: u128| {
            let mut part = line("1");
            part["location_id"] = serde_json::json!(Uuid::from_u128(shelf));
            part
        };
        let split = parse(command(serde_json::json!([onto(7), onto(8), line("1")]))).unwrap();
        assert_eq!(split.len(), 3);
        let mut metres = line("2.35");
        metres["quantity"]["unit"] = "M".into();
        let measured = parse(command(serde_json::json!([metres.clone()]))).unwrap();
        assert_eq!((measured[0].quantity, &*measured[0].unit), (2350, "M"));
        metres["quantity"]["value"] = "2.3505".into();
        for bad in [
            command(serde_json::json!([metres])),
            command(serde_json::json!([])),
            command(serde_json::json!([onto(7), onto(7)])),
            command(serde_json::json!([line("0")])),
            command(serde_json::json!([line("1.5")])),
            command(serde_json::json!([line("2"), line("1")])),
            serde_json::json!({"command_id": Uuid::from_u128(1), "lines": [line("1")], "tenant_id": "x"}),
        ] {
            assert_eq!(
                parse(bad.clone()).err(),
                Some(StatusCode::BAD_REQUEST),
                "{bad}"
            );
        }
    }
}
