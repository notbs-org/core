//! Assembly to order: build the article of a confirmed Sales order line from its released BOM.
//!
//! An assembly order names the Sales order line and how many pieces to build; the BOM revision
//! defaults to the released one that applies today. Its direct components times the quantity
//! are what the assembly consumes. Inventory owns every stock effect: it reserves the
//! components for the Sales order when the order is created, so they show up in what the order
//! is missing and in what purchasing buys, and a completion consumes them and books the
//! finished pieces to the Sales order line. Both calls carry the caller's own credentials and
//! are idempotent, so repeating a command after a failure books nothing twice.
use crate::{
    App,
    bom::{self, valid_sku},
    settings,
    structure::{self, Api, Reply, explosion, model},
};
use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri},
    routing::{get, post, put},
};
use mongodb::{
    Collection, Database, IndexModel,
    bson::{self, DateTime, Document, doc},
    error::{ErrorKind, WriteFailure},
    options::{CollectionOptions, IndexOptions, ReadConcern, ReturnDocument, WriteConcern},
};
use nabs_identity::Scope;
use nabs_owner_http::{
    Method, Request as OwnerRequest, ResponseWithMetadata, Scope as OwnerScope,
    hyper_transport::{Peer, check_no_store_json_response},
};
use nabs_record_file::{Entry, Link, RecordRef, Source, Timeline};
use nabs_values::Quantity;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeSet, HashMap},
    env,
    sync::OnceLock,
    time::Duration,
};
use uuid::Uuid;

const READ: &str = "manufacturing.assembly-order.read";
const CREATE: &str = "manufacturing.assembly-order.create";
const COMPLETE: &str = "manufacturing.assembly-order.complete";
const UNIT: &str = model::UNIT;
const SCHEMA: i32 = 1;
const MAX_PIECES: u32 = 1_000_000;
const MAX_SERIAL_NUMBERS: usize = 200;
const PAGE: i64 = 50;
const INVENTORY_LIMIT: usize = 4 * 1024 * 1024;
/// Characters of the reason for a take-back.
const MAX_REASON: usize = 200;
/// A BOM has at most this many direct components.
const MAX_MISSING: usize = 100;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/v1/manufacturing/assembly-orders", get(list).post(create))
        .route("/v1/manufacturing/assemblable-articles", get(assemblable))
        .route("/v1/manufacturing/assembly-orders/{id}", get(read))
        .route("/v1/manufacturing/timeline/sales-order/{id}", get(timeline))
        .route(
            "/v1/manufacturing/assembly-orders/{id}/completions",
            post(complete),
        )
        .route(
            "/v1/manufacturing/assembly-orders/{id}/take-backs",
            post(take_back),
        )
        .route(
            "/v1/manufacturing/assembly-orders/{id}/quantity",
            put(lower),
        )
}

#[derive(Clone)]
pub(crate) struct Records {
    orders: Collection<Saved>,
    numbers: Collection<Document>,
}

impl Records {
    pub(crate) fn new(db: &Database) -> Self {
        Self {
            orders: db.collection_with_options(
                "assembly_orders",
                CollectionOptions::builder()
                    .read_concern(ReadConcern::majority())
                    .write_concern(WriteConcern::majority())
                    .build(),
            ),
            numbers: db.collection("assembly_order_numbers"),
        }
    }

    pub(crate) async fn ensure_indexes(&self) -> mongodb::error::Result<()> {
        for (keys, name) in [
            (
                doc! {"_id.tenant_id": 1, "_id.organization_id": 1, "number": 1},
                "assembly_order_number_v1",
            ),
            (
                doc! {"_id.tenant_id": 1, "_id.organization_id": 1, "sales_order_id": 1},
                "assembly_order_sales_order_v1",
            ),
        ] {
            self.orders
                .create_index(
                    IndexModel::builder()
                        .keys(keys)
                        .options(IndexOptions::builder().name(name.to_owned()).build())
                        .build(),
                )
                .await?;
        }
        Ok(())
    }
}

/// Exact whole pieces on the wire: `{"value": "2", "unit": "EA"}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pieces(u32);

impl Serialize for Pieces {
    fn serialize<S: serde::Serializer>(&self, output: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            value: String,
            unit: &'a str,
        }
        Wire {
            value: self.0.to_string(),
            unit: UNIT,
        }
        .serialize(output)
    }
}

/// Stored steps of a component on the wire, as the amount they are in their unit.
struct Amount<'a>(u32, &'a str);

impl Serialize for Amount<'_> {
    fn serialize<S: serde::Serializer>(&self, output: S) -> Result<S::Ok, S::Error> {
        nabs_stock_steps::to_quantity(self.0.into(), self.1, UNIT)
            .ok_or_else(|| serde::ser::Error::custom("an amount is out of range"))?
            .serialize(output)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireQuantity {
    value: String,
    unit: String,
}

impl WireQuantity {
    /// Whole pieces from 1 to the bound, in canonical decimal text.
    fn pieces(&self) -> Option<u32> {
        let value = self.value.parse::<u32>().ok()?;
        (self.unit == UNIT && value.to_string() == self.value && (1..=MAX_PIECES).contains(&value))
            .then_some(value)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Key {
    tenant_id: String,
    organization_id: String,
    assembly_order_id: String,
}

impl Key {
    fn new(scope: Scope, id: Uuid) -> Self {
        Self {
            tenant_id: scope.tenant.to_string(),
            organization_id: scope.organization.to_string(),
            assembly_order_id: id.to_string(),
        }
    }

    fn selector(&self) -> Reply<Document> {
        Ok(doc! {"_id": bson::to_bson(self).map_err(|_| unavailable())?})
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Component {
    sku: String,
    revision: Option<String>,
    /// The lowest version the bill of materials takes; every later one of its major fits too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accepts: Option<bom::ArticleVersion>,
    /// Only that version fits.
    #[serde(default)]
    exact: bool,
    #[serde(default)]
    article_id: Option<String>,
    name: String,
    /// Both in steps of the unit.
    per_unit: u32,
    quantity: u32,
    #[serde(default = "pieces_unit", skip_serializing_if = "is_pieces")]
    unit: String,
}

fn pieces_unit() -> String {
    UNIT.to_owned()
}

fn is_pieces(unit: &str) -> bool {
    unit == UNIT
}

/// The steps in one finished piece and in all of them.
fn taken(per_piece: &Quantity, pieces: u32) -> Option<(u32, u32)> {
    let one = nabs_stock_steps::from_quantity(per_piece, UNIT)?;
    let all = i32::try_from(pieces).ok()?.checked_mul(one)?;
    (one > 0 && all <= nabs_stock_steps::limit(per_piece.unit.as_str(), UNIT))
        .then_some((u32::try_from(one).ok()?, u32::try_from(all).ok()?))
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Completion {
    command_id: String,
    quantity: u32,
    /// What the request named; empty when Inventory assigned the numbers.
    requested_serial_numbers: Vec<String>,
    serial_numbers: Vec<String>,
    completed_by: String,
    /// As the sign-in names the person or the connected program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completed_by_name: Option<String>,
    completed_at: String,
}

/// People decided to build fewer pieces; `to` is 0 when the order was dropped before its first one.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Lowered {
    from: u32,
    to: u32,
    by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    by_name: Option<String>,
    at: String,
}

/// A completion reported by mistake, taken back in whole or in part. The completion itself stays
/// as it was reported.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct TakeBack {
    command_id: String,
    completion_id: String,
    quantity: u32,
    serial_numbers: Vec<String>,
    reason: String,
    taken_back_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    taken_back_by_name: Option<String>,
    taken_back_at: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct Saved {
    #[serde(rename = "_id")]
    key: Key,
    schema_version: i32,
    number: i64,
    sales_order_id: String,
    /// `SO-…`, as Sales numbered the order when the assembly order was created.
    #[serde(default)]
    sales_order_number: Option<String>,
    line_id: String,
    sku: String,
    article_name: String,
    bom_revision: String,
    bom_version: i64,
    /// The article version it builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_version: Option<bom::ArticleVersion>,
    quantity: u32,
    completed: u32,
    components: Vec<Component>,
    completions: Vec<Completion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lowered: Vec<Lowered>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    take_backs: Vec<TakeBack>,
    created_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_by_name: Option<String>,
    created_at: String,
}

#[derive(Serialize)]
struct ComponentView<'a> {
    sku: &'a str,
    revision: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    article_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    accepts: Option<&'a bom::ArticleVersion>,
    name: &'a str,
    per_unit: Amount<'a>,
    quantity: Amount<'a>,
}

#[derive(Serialize)]
struct CompletionView<'a> {
    command_id: &'a str,
    quantity: Pieces,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    serial_numbers: &'a [String],
    completed_by: &'a str,
    completed_at: &'a str,
}

#[derive(Serialize)]
struct TakeBackView<'a> {
    command_id: &'a str,
    completion_id: &'a str,
    quantity: Pieces,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    serial_numbers: &'a [String],
    reason: &'a str,
    taken_back_by: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    taken_back_by_name: Option<&'a str>,
    taken_back_at: &'a str,
}

#[derive(Serialize)]
struct View<'a> {
    id: &'a str,
    assembly_order_number: String,
    state: &'static str,
    sales_order_id: &'a str,
    sales_order_number: Option<&'a str>,
    line_id: &'a str,
    sku: &'a str,
    article_name: &'a str,
    bom_revision: &'a str,
    bom_version: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    article_version: Option<&'a bom::ArticleVersion>,
    quantity: Pieces,
    completed: Pieces,
    open: Pieces,
    components: Vec<ComponentView<'a>>,
    completions: Vec<CompletionView<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    take_backs: Vec<TakeBackView<'a>>,
    created_by: &'a str,
    created_at: &'a str,
}

impl Saved {
    fn open(&self) -> u32 {
        self.quantity.saturating_sub(self.completed)
    }

    /// What it was created for.
    fn planned(&self) -> u32 {
        self.lowered
            .first()
            .map_or(self.quantity, |first| first.from)
    }

    /// The view; `cancelled` when Inventory released the order: with its cancelled Sales order, or
    /// because people dropped it before its first piece.
    fn view(&self, cancelled: bool) -> View<'_> {
        let open = if cancelled { 0 } else { self.open() };
        View {
            id: &self.key.assembly_order_id,
            assembly_order_number: number_text(self.number),
            state: match (cancelled, open) {
                (true, _) => "cancelled",
                (false, 0) => "completed",
                (false, _) => "open",
            },
            sales_order_id: &self.sales_order_id,
            sales_order_number: self.sales_order_number.as_deref(),
            line_id: &self.line_id,
            sku: &self.sku,
            article_name: &self.article_name,
            bom_revision: &self.bom_revision,
            bom_version: self.bom_version,
            article_version: self.article_version.as_ref(),
            quantity: Pieces(self.quantity),
            completed: Pieces(self.completed),
            open: Pieces(open),
            components: self
                .components
                .iter()
                .map(|component| ComponentView {
                    sku: &component.sku,
                    revision: component.revision.as_deref(),
                    article_id: component.article_id.as_deref(),
                    accepts: component.accepts.as_ref(),
                    name: &component.name,
                    per_unit: Amount(component.per_unit, &component.unit),
                    quantity: Amount(
                        component.per_unit.saturating_mul(self.quantity),
                        &component.unit,
                    ),
                })
                .collect(),
            completions: self
                .completions
                .iter()
                .map(|done| CompletionView {
                    command_id: &done.command_id,
                    quantity: Pieces(done.quantity),
                    serial_numbers: &done.serial_numbers,
                    completed_by: &done.completed_by,
                    completed_at: &done.completed_at,
                })
                .collect(),
            take_backs: self
                .take_backs
                .iter()
                .map(|back| TakeBackView {
                    command_id: &back.command_id,
                    completion_id: &back.completion_id,
                    quantity: Pieces(back.quantity),
                    serial_numbers: &back.serial_numbers,
                    reason: &back.reason,
                    taken_back_by: &back.taken_back_by,
                    taken_back_by_name: back.taken_back_by_name.as_deref(),
                    taken_back_at: &back.taken_back_at,
                })
                .collect(),
            created_by: &self.created_by,
            created_at: &self.created_at,
        }
    }
}

/// `AO-00000007`: the business number people say.
fn number_text(number: i64) -> String {
    format!("AO-{number:08}")
}

/// `AO-00000007`, `7` or `#7`.
fn parse_number(text: &str) -> Option<i64> {
    let text = text.trim().trim_start_matches('#');
    let digits = text
        .strip_prefix("AO-")
        .or_else(|| text.strip_prefix("ao-"))
        .unwrap_or(text);
    (!digits.is_empty() && digits.len() <= 18 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
        .filter(|n| *n > 0)
}

fn assembly_off() -> Api {
    Api::conflict(
        "assembly_off",
        "Own assembly is switched off for this company; an administrator switches it on under Administration, Companies",
    )
}

fn unavailable() -> Api {
    Api::from(StatusCode::SERVICE_UNAVAILABLE)
}

fn canonical_id(text: &str) -> Option<Uuid> {
    Uuid::try_parse(text)
        .ok()
        .filter(|id| !id.is_nil() && id.hyphenated().to_string() == text)
}

fn path_id(text: &str) -> Reply<Uuid> {
    canonical_id(text).ok_or_else(|| {
        Api::new(
            StatusCode::BAD_REQUEST,
            "invalid_id",
            "Expected a canonical, non-nil UUID",
        )
    })
}

fn now() -> Reply<String> {
    DateTime::now()
        .try_to_rfc3339_string()
        .map_err(|_| unavailable())
}

pub(crate) fn duplicate(error: &mongodb::error::Error) -> bool {
    matches!(&*error.kind, ErrorKind::Write(WriteFailure::WriteError(write)) if write.code == 11000)
}

/// Where Manufacturing reaches Inventory; override it for a standalone run.
fn inventory() -> Option<&'static Peer> {
    static PEER: OnceLock<Option<Peer>> = OnceLock::new();
    PEER.get_or_init(|| {
        let configured = env::var("MANUFACTURING_INVENTORY_ADDR").unwrap_or_default();
        let (host, port) = configured
            .rsplit_once(':')
            .and_then(|(host, port)| Some((host, port.parse::<u16>().ok()?)))
            .filter(|(host, _)| !host.is_empty())
            .unwrap_or(("inventory", 8093));
        Peer::new(&format!("{host}:{port}"), host, Duration::from_secs(8)).ok()
    })
    .as_ref()
}

/// Where Manufacturing reaches Sales for the order's number; override it for a standalone run.
fn sales() -> Option<&'static Peer> {
    static PEER: OnceLock<Option<Peer>> = OnceLock::new();
    PEER.get_or_init(|| {
        let configured = env::var("MANUFACTURING_SALES_ADDR").unwrap_or_default();
        let (host, port) = configured
            .rsplit_once(':')
            .and_then(|(host, port)| Some((host, port.parse::<u16>().ok()?)))
            .filter(|(host, _)| !host.is_empty())
            .unwrap_or(("sales", 8092));
        Peer::new(&format!("{host}:{port}"), host, Duration::from_secs(8)).ok()
    })
    .as_ref()
}

/// The business number of a confirmed Sales order, read once with the caller's credentials so
/// the assembly order names it.
async fn sales_order_number(bearer: &HeaderValue, scope: Scope, order: Uuid) -> Reply<String> {
    #[derive(Deserialize)]
    struct Order {
        order_number: Option<String>,
    }
    let peer = sales().ok_or_else(unavailable)?;
    let request = OwnerRequest {
        method: Method::Get,
        path: format!("/v1/sales/orders/{order}"),
        query: None,
        body: None,
    };
    let scope = OwnerScope {
        tenant_id: scope.tenant,
        organization_id: scope.organization,
    };
    let reply = peer
        .send(bearer, scope, request, INVENTORY_LIMIT, &[200, 404])
        .await
        .map_err(|error| {
            tracing::warn!(?error, "Manufacturing could not reach Sales");
            unavailable()
        })?;
    match reply.response.status {
        200 => reply
            .decode_no_store_json::<Order>(INVENTORY_LIMIT)
            .map_err(|error| {
                tracing::warn!(?error, "Manufacturing could not read the Sales order");
                unavailable()
            })?
            .order_number
            .filter(|number| !number.is_empty() && number.len() <= 64)
            .ok_or_else(|| {
                Api::new(
                    StatusCode::NOT_FOUND,
                    "sales_order_line_not_found",
                    "The Sales order is not confirmed",
                )
            }),
        401 => Err(StatusCode::UNAUTHORIZED.into()),
        403 => Err(StatusCode::FORBIDDEN.into()),
        404 => Err(Api::new(
            StatusCode::NOT_FOUND,
            "sales_order_line_not_found",
            "Sales has no such order",
        )),
        status => {
            tracing::warn!(status, "Sales answered unexpectedly");
            Err(unavailable())
        }
    }
}

/// What Inventory says about an open assembly order.
#[derive(Deserialize)]
struct StockState {
    assembly_order_id: String,
    state: String,
    /// The open pieces that the reserved components suffice for.
    #[serde(default)]
    buildable: Option<u32>,
}

/// The state of the open ones among up to 50 `orders`, by ID.
async fn states(
    bearer: &HeaderValue,
    scope: Scope,
    orders: &[Saved],
) -> Reply<HashMap<String, StockState>> {
    #[derive(Deserialize)]
    struct States {
        items: Vec<StockState>,
    }
    let open: Vec<&str> = orders
        .iter()
        .filter(|saved| saved.open() > 0)
        .map(|saved| saved.key.assembly_order_id.as_str())
        .collect();
    if open.is_empty() {
        return Ok(HashMap::new());
    }
    let states: States = ask_inventory(
        bearer,
        scope,
        Method::Get,
        format!("/v1/inventory/assembly-orders?{}", open.join(",")),
        None,
    )
    .await?;
    Ok((states.items.into_iter())
        .map(|item| (item.assembly_order_id.clone(), item))
        .collect())
}

/// The IDs among `orders` whose Sales order was cancelled: Inventory released their components
/// and keeps them cancelled. Completed orders are not asked about.
async fn cancelled(
    bearer: &HeaderValue,
    scope: Scope,
    orders: &[Saved],
) -> Reply<BTreeSet<String>> {
    Ok((states(bearer, scope, orders).await?.into_values())
        .filter(|item| item.state == "cancelled")
        .map(|item| item.assembly_order_id)
        .collect())
}

/// The delivery dates of the open Sales orders, by order.
async fn delivery_dates(bearer: &HeaderValue, scope: Scope) -> Reply<HashMap<String, String>> {
    #[derive(Deserialize)]
    struct Due {
        order_id: String,
        delivery_date: String,
    }
    #[derive(Deserialize)]
    struct Dates {
        items: Vec<Due>,
    }
    let request = OwnerRequest {
        method: Method::Get,
        path: "/v1/sales/orders:delivery-dates".into(),
        query: None,
        body: None,
    };
    let reply = sales()
        .ok_or_else(unavailable)?
        .send(
            bearer,
            bom::article::owner_scope(scope),
            request,
            INVENTORY_LIMIT,
            &[200],
        )
        .await;
    let dates: Dates =
        check_no_store_json_response(reply, INVENTORY_LIMIT, &[200]).map_err(|error| {
            tracing::warn!(?error, "Manufacturing could not read the delivery dates");
            unavailable()
        })?;
    Ok((dates.items.into_iter())
        .map(|due| (due.order_id, due.delivery_date))
        .collect())
}

#[derive(Deserialize)]
struct InventoryProblem {
    #[serde(default)]
    detail: Option<String>,
    /// Components too few are reserved for a completion.
    #[serde(default)]
    missing: Vec<MissingComponent>,
    /// Pieces left to assemble on the line, or to complete on the order.
    #[serde(default)]
    pieces_left: Option<u32>,
    /// A stable code of any other refusal, so that a program can say it in its own language.
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
struct MissingComponent {
    sku: String,
    quantity: Missing,
}

/// Inventory names pieces as their number and a measure with its unit.
#[derive(Deserialize)]
#[serde(untagged)]
enum Missing {
    Pieces(u32),
    Measure(Quantity),
}

impl Serialize for Missing {
    fn serialize<S: serde::Serializer>(&self, output: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Pieces(pieces) => Pieces(*pieces).serialize(output),
            Self::Measure(quantity) => quantity.serialize(output),
        }
    }
}

impl InventoryProblem {
    /// Inventory's structured facts in this API's piece shape.
    fn facts(self, mut refusal: Api) -> Api {
        if !self.missing.is_empty() {
            let missing = self
                .missing
                .into_iter()
                .take(MAX_MISSING)
                .map(|component| {
                    serde_json::json!({"sku": component.sku, "quantity": component.quantity})
                })
                .collect::<Vec<_>>();
            refusal = refusal.with_fact("missing", missing.into());
        }
        if let Some(reason) = self.reason {
            refusal = refusal.with_fact("reason", reason.into());
        }
        match self.pieces_left {
            Some(left) => refusal.with_fact("pieces_left", serde_json::json!(Pieces(left))),
            None => refusal,
        }
    }
}

/// One call to Inventory with the caller's credentials. Inventory's refusals keep their
/// status and reason; anything else is a dependency failure the caller may retry exactly.
async fn ask_inventory<T: DeserializeOwned>(
    bearer: &HeaderValue,
    scope: Scope,
    method: Method,
    path: String,
    body: Option<serde_json::Value>,
) -> Reply<T> {
    let peer = inventory().ok_or_else(unavailable)?;
    let (path, query) = match path.split_once('?') {
        Some((path, ids)) => (path.to_owned(), Some(serde_json::json!({"ids": ids}))),
        None => (path, None),
    };
    let request = OwnerRequest {
        method,
        path,
        query,
        body,
    };
    let scope = OwnerScope {
        tenant_id: scope.tenant,
        organization_id: scope.organization,
    };
    let reply: ResponseWithMetadata = peer
        .send(
            bearer,
            scope,
            request,
            INVENTORY_LIMIT,
            &[200, 201, 404, 409, 422],
        )
        .await
        .map_err(|error| {
            tracing::warn!(?error, "Manufacturing could not reach Inventory");
            unavailable()
        })?;
    let response = &reply.response;
    let refused = |status: StatusCode, code: &'static str, fallback: &str| {
        let Ok(mut problem) = serde_json::from_slice::<InventoryProblem>(&response.body) else {
            return Api::new(status, code, fallback);
        };
        let detail = problem
            .detail
            .take()
            .filter(|detail| detail.chars().count() <= 500)
            .unwrap_or_else(|| fallback.to_owned());
        problem.facts(Api::new(status, code, detail))
    };
    match response.status {
        200 | 201 => reply
            .decode_no_store_json(INVENTORY_LIMIT)
            .map_err(|error| {
                tracing::warn!(?error, "Manufacturing could not read Inventory's answer");
                unavailable()
            }),
        401 => Err(StatusCode::UNAUTHORIZED.into()),
        403 => Err(StatusCode::FORBIDDEN.into()),
        404 => Err(refused(
            StatusCode::NOT_FOUND,
            "sales_order_line_not_found",
            "Inventory has no such confirmed Sales order line",
        )),
        409 => Err(refused(
            StatusCode::CONFLICT,
            "inventory_refused",
            "Inventory refused the stock change",
        )),
        422 => Err(refused(
            StatusCode::UNPROCESSABLE_ENTITY,
            "inventory_refused",
            "Inventory refused the stock change",
        )),
        status => {
            tracing::warn!(status, "Inventory answered unexpectedly");
            Err(unavailable())
        }
    }
}

/// The Sales order line as Inventory covers it.
#[derive(Deserialize)]
struct CoverageLine {
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    #[serde(default)]
    offered_version: Option<Offered>,
}

/// The article version Sales promised.
#[derive(Deserialize)]
struct Offered {
    version_id: Uuid,
    label: String,
}

#[derive(Deserialize)]
struct Coverage {
    lines: Vec<CoverageLine>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    id: String,
    sales_order_id: String,
    line_id: String,
    quantity: WireQuantity,
}

struct Create {
    id: Uuid,
    sales_order_id: Uuid,
    line_id: Uuid,
    quantity: u32,
}

impl CreateBody {
    fn validate(self) -> Reply<Create> {
        let invalid = |detail: &'static str| Api::invalid("invalid_assembly_order", detail);
        let (Some(id), Some(sales_order_id), Some(line_id)) = (
            canonical_id(&self.id),
            canonical_id(&self.sales_order_id),
            canonical_id(&self.line_id),
        ) else {
            return Err(invalid(
                "id, sales_order_id and line_id are canonical, non-nil UUIDs",
            ));
        };
        let quantity = self
            .quantity
            .pieces()
            .ok_or_else(|| invalid("The quantity is whole EA from 1 to 1000000"))?;
        Ok(Create {
            id,
            sales_order_id,
            line_id,
            quantity,
        })
    }
}

impl Saved {
    fn same_intent(&self, create: &Create, scope: Scope) -> bool {
        self.sales_order_id == create.sales_order_id.to_string()
            && self.line_id == create.line_id.to_string()
            && self.planned() == create.quantity
            && self.created_by == scope.actor.to_string()
    }
}

fn replay_create(saved: Saved, create: &Create, scope: Scope) -> Reply<Saved> {
    if !saved.same_intent(create, scope) || saved.schema_version != SCHEMA {
        return Err(Api::conflict(
            "assembly_order_exists",
            "This assembly order ID is already used for another order line, quantity or actor",
        ));
    }
    Ok(saved)
}

async fn next_number(app: &App, scope: Scope) -> Reply<i64> {
    let counter = app
        .assembly
        .numbers
        .find_one_and_update(
            doc! {"_id": {"tenant_id": scope.tenant.to_string(), "organization_id": scope.organization.to_string()}},
            doc! {"$inc": {"last": 1_i64}},
        )
        .upsert(true)
        .return_document(ReturnDocument::After)
        .await?
        .ok_or_else(unavailable)?;
    counter
        .get_i64("last")
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(unavailable)
}

/// An article version as Inventory takes it.
fn wire_version(
    article: Option<&str>,
    version: Option<&bom::ArticleVersion>,
) -> Option<serde_json::Value> {
    let (article, version) = article.zip(version)?;
    Some(serde_json::json!({
        "article_id": article, "version_id": version.version_id, "label": version.label,
    }))
}

/// Today as `YYYY-MM-DD`, for the BOM revision that applies now.
fn today() -> Reply<String> {
    let mut text = now()?;
    text.truncate(10);
    Ok(text)
}

/// What builds the line: the bill of materials of the version it was sold as, or the newest that
/// replaces that version. A line from before versions was sold as the first one; one sold at a
/// product revision is built from exactly that.
async fn bill_of(
    app: &App,
    scope: Scope,
    line: &CoverageLine,
    today: &str,
) -> Reply<structure::model::BomDoc> {
    let sku = &line.sku;
    if let Some(revision) = &line.product_revision {
        return explosion::released(app, scope, sku, Some(revision), Some(today)).await;
    }
    let sold = line.offered_version.as_ref();
    match explosion::building(app, scope, sku, sold.map_or("v1.0", |v| &v.label), today).await {
        Err(error) if sold.is_none() && error.status() == StatusCode::NOT_FOUND => {
            explosion::released(app, scope, sku, None, Some(today)).await
        }
        found => found,
    }
}

async fn create(
    State(app): State<App>,
    request: Request,
) -> Reply<(StatusCode, Json<serde_json::Value>)> {
    structure::require(&app, request.headers(), READ)?;
    let named = structure::require_named(&app, request.headers(), CREATE)?;
    let scope = named.scope;
    let bearer = structure::bearer(request.headers())?;
    let body: CreateBody = structure::body(request).await?;
    let create = body.validate()?;
    let key = Key::new(scope, create.id);
    structure::within(async {
        let orders = &app.assembly.orders;
        if let Some(saved) = orders.find_one(key.selector()?).await? {
            let saved = replay_create(saved, &create, scope)?;
            return Ok((StatusCode::OK, Json(json(&saved)?)));
        }
        if !settings::assembly(&app, scope).await? {
            return Err(assembly_off());
        }
        let sales_order_number =
            sales_order_number(&bearer, scope, create.sales_order_id).await?;
        let coverage: Coverage = ask_inventory(
            &bearer,
            scope,
            Method::Get,
            format!(
                "/v1/inventory/sales-orders/{}/stock-coverage",
                create.sales_order_id
            ),
            None,
        )
        .await?;
        let line = coverage
            .lines
            .into_iter()
            .find(|line| line.line_id == create.line_id)
            .ok_or_else(|| {
                Api::new(
                    StatusCode::NOT_FOUND,
                    "sales_order_line_not_found",
                    "The Sales order has no such open line",
                )
            })?;
        if !valid_sku(&line.sku) {
            return Err(unavailable());
        }
        let today = today()?;
        let bom = bill_of(&app, scope, &line, &today)
            .await
            .map_err(|error| {
                if error.status() == StatusCode::NOT_FOUND {
                    Api::invalid(
                        "no_released_bom",
                        format!(
                            "{} has no released bill of materials to assemble from; it is bought, not assembled",
                            line.sku
                        ),
                    )
                } else {
                    error
                }
            })?;
        let components = bom
            .lines
            .iter()
            .map(|component| {
                let (per_unit, quantity) =
                    taken(&component.quantity, create.quantity).ok_or_else(|| {
                        Api::invalid("quantity_too_large", "Too many components for one order")
                    })?;
                Ok(Component {
                    sku: component.sku.clone(),
                    revision: component.revision.clone(),
                    accepts: component.accepts.clone(),
                    exact: component.requirement.is_some_and(|r| r.is_exact()),
                    article_id: component
                        .article_id
                        .map(|id| Uuid::from_bytes(id.bytes()).to_string()),
                    name: component.name.clone(),
                    per_unit,
                    quantity,
                    unit: component.quantity.unit.to_string(),
                })
            })
            .collect::<Reply<Vec<_>>>()?;
        if components.is_empty() {
            return Err(Api::invalid(
                "no_released_bom",
                "The released bill of materials has no components",
            ));
        }
        // What is built counts as the sold version when the parts did not change with it.
        let version = bom
            .version_id
            .map(|id| bom::ArticleVersion {
                version_id: Uuid::from_bytes(id.bytes()),
                label: bom.revision.clone(),
            })
            .map(|built| match &line.offered_version {
                Some(sold) if !bom::serves(&sold.label, &built.label) => bom::ArticleVersion {
                    version_id: sold.version_id,
                    label: sold.label.clone(),
                },
                _ => built,
            });
        let article = bom
            .article_id
            .map(|id| Uuid::from_bytes(id.bytes()).to_string());
        // Inventory reserves the components first; the same ID makes a retry safe.
        let reserve = serde_json::json!({
            "sales_order_id": create.sales_order_id,
            "line_id": create.line_id,
            "quantity": Pieces(create.quantity),
            "article_version": wire_version(article.as_deref(), version.as_ref()),
            "components": components.iter().map(|component| {
                // Stock is kept per article version; other revisions name their own stock.
                let version = wire_version(component.article_id.as_deref(), component.accepts.as_ref());
                serde_json::json!({
                    "sku": component.sku,
                    "product_revision": component
                        .revision
                        .as_ref()
                        .filter(|revision| bom::numbers(revision).is_none()),
                    "article_version": version,
                    "exact_version": component.exact,
                    "assembled": component.revision.is_some(),
                    "quantity": Amount(component.quantity, &component.unit),
                })
            }).collect::<Vec<_>>(),
        });
        let _: serde_json::Value = ask_inventory(
            &bearer,
            scope,
            Method::Put,
            format!("/v1/inventory/assembly-orders/{}", create.id),
            Some(reserve),
        )
        .await?;
        let saved = Saved {
            key: key.clone(),
            schema_version: SCHEMA,
            number: next_number(&app, scope).await?,
            sales_order_id: create.sales_order_id.to_string(),
            sales_order_number: Some(sales_order_number),
            line_id: create.line_id.to_string(),
            sku: bom.sku.clone(),
            article_name: bom.name.clone(),
            bom_revision: bom.revision.clone(),
            bom_version: bom.version,
            article_version: version,
            quantity: create.quantity,
            completed: 0,
            components,
            completions: Vec::new(),
            lowered: Vec::new(),
            take_backs: Vec::new(),
            created_by: scope.actor.to_string(),
            created_by_name: named.actor_name,
            created_at: now()?,
        };
        match orders.insert_one(&saved).await {
            Ok(_) => Ok((StatusCode::CREATED, Json(json(&saved)?))),
            Err(error) if duplicate(&error) => {
                let prior = orders
                    .find_one(key.selector()?)
                    .await?
                    .ok_or_else(unavailable)?;
                let prior = replay_create(prior, &create, scope)?;
                Ok((StatusCode::OK, Json(json(&prior)?)))
            }
            Err(error) => Err(error.into()),
        }
    })
    .await
}

#[derive(Deserialize)]
struct AssemblableQuery {
    skus: String,
}

/// At most the lines of one Sales order.
const MAX_ASSEMBLABLE: usize = 50;

/// Which articles are assembled from a released BOM, so a Sales order screen can offer an
/// assembly order per line without reading the BOMs themselves.
async fn assemblable(
    State(app): State<App>,
    uri: Uri,
    headers: HeaderMap,
) -> Reply<Json<serde_json::Value>> {
    let scope = structure::require(&app, &headers, READ)?;
    let query: AssemblableQuery = structure::query(&uri)?;
    let mut skus: Vec<String> = Vec::new();
    for sku in query.skus.split(',') {
        if !valid_sku(sku) {
            return Err(Api::new(
                StatusCode::BAD_REQUEST,
                "invalid_query",
                "skus lists article SKUs, separated by commas",
            ));
        }
        if !skus.iter().any(|known| known == sku) {
            skus.push(sku.to_owned());
        }
    }
    if skus.len() > MAX_ASSEMBLABLE {
        return Err(Api::new(
            StatusCode::BAD_REQUEST,
            "invalid_query",
            "At most 50 SKUs at a time",
        ));
    }
    structure::within(async {
        // A company that does not assemble buys every article.
        let found = if settings::assembly(&app, scope).await? {
            explosion::assemblable(&app, scope, &skus, &today()?).await?
        } else {
            Default::default()
        };
        let items = skus
            .iter()
            .map(|sku| {
                let revisions = found.get(sku);
                serde_json::json!({
                    "sku": sku,
                    "assemblable": revisions.is_some(),
                    "revisions": revisions.cloned().unwrap_or_default(),
                })
            })
            .collect::<Vec<_>>();
        Ok(Json(serde_json::json!({"items": items})))
    })
    .await
}

/// How far an assembly order is, for the workload.
pub(crate) struct Built {
    pub id: Uuid,
    pub number: String,
    pub sales_order_id: String,
    pub line_id: Uuid,
    pub article_name: String,
    pub quantity: u32,
    pub completed: u32,
}

/// The assembly orders of these Sales orders, without the ones that were dropped.
pub(crate) async fn built(app: &App, scope: Scope, orders: &[String]) -> Reply<Vec<Built>> {
    let filter = doc! {
        "_id.tenant_id": scope.tenant.to_string(),
        "_id.organization_id": scope.organization.to_string(),
        "sales_order_id": {"$in": orders},
    };
    let mut cursor = (app.assembly.orders.find(filter))
        .sort(doc! {"number": 1})
        .await?;
    let mut found = Vec::new();
    while cursor.advance().await? {
        let saved = cursor.deserialize_current()?;
        if saved.lowered.last().is_some_and(|lowered| lowered.to == 0) {
            continue;
        }
        found.push(Built {
            id: canonical_id(&saved.key.assembly_order_id).ok_or_else(unavailable)?,
            number: number_text(saved.number),
            line_id: canonical_id(&saved.line_id).ok_or_else(unavailable)?,
            sales_order_id: saved.sales_order_id,
            article_name: saved.article_name,
            quantity: saved.quantity,
            completed: saved.completed,
        });
    }
    Ok(found)
}

fn json(saved: &Saved) -> Reply<serde_json::Value> {
    view_json(saved, false)
}

fn view_json(saved: &Saved, cancelled: bool) -> Reply<serde_json::Value> {
    serde_json::to_value(saved.view(cancelled)).map_err(|_| unavailable())
}

async fn load(app: &App, scope: Scope, id: Uuid) -> Reply<Saved> {
    let saved = app
        .assembly
        .orders
        .find_one(Key::new(scope, id).selector()?)
        .await?
        .ok_or_else(|| Api::not_found("No assembly order in this scope"))?;
    if saved.schema_version != SCHEMA {
        return Err(unavailable());
    }
    Ok(saved)
}

async fn read(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Reply<Json<serde_json::Value>> {
    let scope = structure::require(&app, &headers, READ)?;
    let bearer = structure::bearer(&headers)?;
    let id = path_id(&id)?;
    structure::within(async {
        let saved = load(&app, scope, id).await?;
        let gone = cancelled(&bearer, scope, std::slice::from_ref(&saved)).await?;
        Ok(Json(view_json(&saved, !gone.is_empty())?))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    #[serde(default)]
    sales_order_id: Option<String>,
    #[serde(default)]
    number: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    after: Option<i64>,
    /// Part of the article's name or number, or of the Sales order's number.
    #[serde(default)]
    q: Option<String>,
    /// `delivery_date`: every open order at once, what is due first comes first.
    #[serde(default)]
    sort: Option<String>,
}

/// The most open orders listed by delivery date at once.
const MAX_DUE: usize = 500;

/// Every character stands for itself.
fn regex_escape(text: &str) -> String {
    (text.chars())
        .flat_map(|letter| {
            let special = !letter.is_alphanumeric() && letter.is_ascii();
            special.then_some('\\').into_iter().chain([letter])
        })
        .collect()
}

/// The view with what the list adds to it.
fn listed(
    saved: &Saved,
    state: Option<&StockState>,
    due: Option<&String>,
) -> Reply<serde_json::Value> {
    let cancelled = state.is_some_and(|state| state.state == "cancelled");
    let mut view = view_json(saved, cancelled)?;
    if let Some(pieces) = state
        .filter(|_| !cancelled)
        .and_then(|state| state.buildable)
    {
        view["buildable"] = pieces.into();
    }
    if let Some(due) = due {
        view["delivery_date"] = due.as_str().into();
    }
    Ok(view)
}

async fn due_first(
    app: &App,
    bearer: &HeaderValue,
    scope: Scope,
    filter: Document,
) -> Reply<serde_json::Value> {
    let mut found: Vec<Saved> = Vec::new();
    let mut cursor = (app.assembly.orders.find(filter))
        .sort(doc! {"number": 1})
        .limit(MAX_DUE as i64 + 1)
        .await?;
    while cursor.advance().await? {
        found.push(cursor.deserialize_current()?);
    }
    let truncated = found.len() > MAX_DUE;
    found.truncate(MAX_DUE);
    let mut open = HashMap::new();
    for page in found.chunks(PAGE as usize) {
        open.extend(states(bearer, scope, page).await?);
    }
    let dates = if found.is_empty() {
        HashMap::new()
    } else {
        delivery_dates(bearer, scope).await?
    };
    found.retain(|saved| {
        (open.get(&saved.key.assembly_order_id)).is_none_or(|state| state.state != "cancelled")
    });
    let due = |saved: &Saved| dates.get(&saved.sales_order_id);
    // What is due first comes first; without a delivery date last.
    found.sort_by(|a, b| {
        let key = |saved: &Saved| (due(saved).is_none(), due(saved).cloned(), saved.number);
        key(a).cmp(&key(b))
    });
    let items = (found.iter())
        .map(|saved| listed(saved, open.get(&saved.key.assembly_order_id), due(saved)))
        .collect::<Reply<Vec<_>>>()?;
    Ok(serde_json::json!({"items": items, "next_after": null, "truncated": truncated}))
}

async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
) -> Reply<Json<serde_json::Value>> {
    let scope = structure::require(&app, &headers, READ)?;
    let bearer = structure::bearer(&headers)?;
    let query: ListQuery = structure::query(&uri)?;
    let invalid = |detail: &'static str| Api::new(StatusCode::BAD_REQUEST, "invalid_query", detail);
    let mut filter = doc! {
        "_id.tenant_id": scope.tenant.to_string(),
        "_id.organization_id": scope.organization.to_string(),
    };
    if let Some(order) = &query.sales_order_id {
        let order = canonical_id(order).ok_or_else(|| invalid("Invalid sales_order_id"))?;
        filter.insert("sales_order_id", order.to_string());
    }
    if let Some(number) = &query.number {
        let number = parse_number(number).ok_or_else(|| invalid("Invalid number"))?;
        filter.insert("number", number);
    }
    match query.state.as_deref() {
        None => {}
        // Open in Manufacturing; whether its Sales order was cancelled Inventory says below.
        Some("open" | "cancelled") => {
            filter.insert("$expr", doc! {"$lt": ["$completed", "$quantity"]});
        }
        Some("completed") => {
            filter.insert("$expr", doc! {"$gte": ["$completed", "$quantity"]});
        }
        Some(_) => return Err(invalid("state is open, completed or cancelled")),
    }
    if let Some(text) = &query.q {
        let text = said(text, 100).ok_or_else(|| invalid("q has 1 to 100 characters"))?;
        let part = doc! {"$regex": regex_escape(&text), "$options": "i"};
        filter.insert(
            "$or",
            ["article_name", "sku", "sales_order_number"]
                .map(|field| doc! {field: &part})
                .to_vec(),
        );
    }
    if let Some(sort) = &query.sort {
        if sort != "delivery_date"
            || query.state.as_deref() != Some("open")
            || query.after.is_some()
        {
            return Err(invalid("sort=delivery_date lists state=open without after"));
        }
        return structure::within(async {
            Ok(Json(due_first(&app, &bearer, scope, filter).await?))
        })
        .await;
    }
    if let Some(after) = query.after {
        filter.insert("number", doc! {"$gt": after});
        if query.number.is_some() {
            return Err(invalid("Use number or after, not both"));
        }
    }
    structure::within(async {
        let mut cursor = app
            .assembly
            .orders
            .find(filter)
            .sort(doc! {"number": 1})
            .limit(PAGE + 1)
            .await?;
        let mut items = Vec::new();
        while cursor.advance().await? {
            items.push(cursor.deserialize_current()?);
        }
        let more = items.len() > usize::try_from(PAGE).unwrap_or(usize::MAX);
        items.truncate(usize::try_from(PAGE).unwrap_or(usize::MAX));
        let next_after = more.then(|| items.last().map(|saved: &Saved| saved.number));
        let open = states(&bearer, scope, &items).await?;
        let items = items
            .iter()
            .map(|saved| (saved, open.get(&saved.key.assembly_order_id)))
            .filter(|(_, state)| {
                let cancelled = state.is_some_and(|state| state.state == "cancelled");
                match query.state.as_deref() {
                    Some("open") => !cancelled,
                    Some("cancelled") => cancelled,
                    _ => true,
                }
            })
            .map(|(saved, state)| listed(saved, state, None))
            .collect::<Reply<Vec<_>>>()?;
        Ok(Json(
            serde_json::json!({"items": items, "next_after": next_after.flatten()}),
        ))
    })
    .await
}

/// A text of 1 to `most` characters, trimmed.
fn said(text: &str, most: usize) -> Option<String> {
    let text = text.trim();
    (!text.is_empty() && text.chars().count() <= most).then(|| text.to_owned())
}

const RECORD: &str = "assembly-order";

/// What happened to one assembly order: created, each completion, what was taken back of it, and
/// fewer pieces to build.
fn entries(saved: &Saved, record: &RecordRef) -> Vec<Entry> {
    let number = number_text(saved.number);
    let pieces = |quantity: u32| format!("{quantity} x {}", saved.sku);
    let created = Entry::new(
        record,
        "created",
        &saved.created_at,
        Source::User,
        "assembly-order.created",
        format!("Assembly order {number}: {}", pieces(saved.planned())),
    )
    .by(Some(&saved.created_by), saved.created_by_name.as_deref())
    .param("number", &number)
    .param("lines", pieces(saved.planned()));
    let lowered = saved.lowered.iter().map(|less| {
        Entry::new(
            record,
            &format!("lowered:{}", less.to),
            &less.at,
            Source::User,
            "assembly-order.lowered",
            format!(
                "Assembly order {number}: builds {} instead of {}",
                less.to,
                pieces(less.from)
            ),
        )
        .by(Some(&less.by), less.by_name.as_deref())
        .param("number", &number)
        .param("quantity", less.to.to_string())
        .param("lines", pieces(less.from))
    });
    let completions = saved.completions.iter().map(|done| {
        Entry::new(
            record,
            &format!("completed:{}", done.command_id),
            &done.completed_at,
            Source::User,
            "assembly-order.completed",
            format!(
                "Assembly order {number}: finished {}",
                pieces(done.quantity)
            ),
        )
        .by(Some(&done.completed_by), done.completed_by_name.as_deref())
        .param("number", &number)
        .param("lines", pieces(done.quantity))
    });
    let taken_back = saved.take_backs.iter().map(|back| {
        Entry::new(
            record,
            &format!("taken-back:{}", back.command_id),
            &back.taken_back_at,
            Source::User,
            "assembly-order.taken-back",
            format!(
                "Assembly order {number}: {} taken back as not finished. {}",
                pieces(back.quantity),
                back.reason
            ),
        )
        .by(
            Some(&back.taken_back_by),
            back.taken_back_by_name.as_deref(),
        )
        .param("number", &number)
        .param("lines", pieces(back.quantity))
        .param("reason", &back.reason)
    });
    std::iter::once(created)
        .chain(completions)
        .chain(taken_back)
        .chain(lowered)
        .collect()
}

/// Manufacturing's part of a Sales order's file: its assembly orders.
async fn timeline(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Reply<Json<Timeline>> {
    let scope = structure::require(&app, &headers, READ)?;
    let id = path_id(&id)?;
    let bearer = structure::bearer(&headers)?;
    structure::within(async {
        let mut cursor = app
            .assembly
            .orders
            .find(doc! {
                "_id.tenant_id": scope.tenant.to_string(),
                "_id.organization_id": scope.organization.to_string(),
                "sales_order_id": id.to_string(),
            })
            .sort(doc! {"number": 1})
            .limit(PAGE)
            .await?;
        let mut orders: Vec<Saved> = Vec::new();
        while cursor.advance().await? {
            orders.push(cursor.deserialize_current()?);
        }
        let gone = cancelled(&bearer, scope, &orders).await?;
        let mut timeline = Timeline::new(RecordRef::new("sales-order", id, None));
        for saved in &orders {
            let order = canonical_id(&saved.key.assembly_order_id).ok_or_else(unavailable)?;
            let record = RecordRef::new(RECORD, order, Some(&number_text(saved.number)));
            timeline.entries.extend(entries(saved, &record));
            let state = saved
                .view(gone.contains(&saved.key.assembly_order_id))
                .state;
            timeline.links.push(Link {
                record,
                state: Some(state.to_owned()),
                timeline: format!("/v1/manufacturing/timeline/sales-order/{id}"),
            });
        }
        Ok(Json(timeline.finish()))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompleteBody {
    command_id: String,
    quantity: WireQuantity,
    #[serde(default)]
    serial_numbers: Vec<String>,
    /// Finished although components are missing; they are fitted later.
    #[serde(default)]
    parts_later: bool,
}

#[derive(Deserialize)]
struct InventoryCompletion {
    command_id: Uuid,
    #[serde(default)]
    serial_numbers: Vec<String>,
    completed_at: String,
}

#[derive(Deserialize)]
struct InventoryAssembly {
    completions: Vec<InventoryCompletion>,
}

async fn complete(
    State(app): State<App>,
    Path(id): Path<String>,
    request: Request,
) -> Reply<(StatusCode, Json<serde_json::Value>)> {
    structure::require(&app, request.headers(), READ)?;
    let named = structure::require_named(&app, request.headers(), COMPLETE)?;
    let scope = named.scope;
    let bearer = structure::bearer(request.headers())?;
    let id = path_id(&id)?;
    let body: CompleteBody = structure::body(request).await?;
    let invalid = |detail: &'static str| Api::invalid("invalid_completion", detail);
    let command_id = canonical_id(&body.command_id)
        .ok_or_else(|| invalid("command_id is a canonical, non-nil UUID"))?;
    let quantity = body
        .quantity
        .pieces()
        .ok_or_else(|| invalid("The quantity is whole EA from 1 to 1000000"))?;
    let serial_numbers: Vec<String> = body
        .serial_numbers
        .iter()
        .map(|serial| serial.trim().to_owned())
        .collect();
    if serial_numbers.len() > MAX_SERIAL_NUMBERS
        || serial_numbers
            .iter()
            .any(|serial| serial.is_empty() || serial.chars().count() > 64)
    {
        return Err(invalid("A serial number is 1 to 64 characters"));
    }
    structure::within(async {
        let saved = load(&app, scope, id).await?;
        if let Some(done) = saved
            .completions
            .iter()
            .find(|done| done.command_id == command_id.to_string())
        {
            if done.quantity != quantity
                || done.requested_serial_numbers != serial_numbers
                || done.completed_by != scope.actor.to_string()
            {
                return Err(Api::conflict(
                    "completion_exists",
                    "This completion was already recorded with other facts",
                ));
            }
            return Ok((StatusCode::OK, Json(json(&saved)?)));
        }
        if quantity > saved.open() {
            return Err(Api::conflict(
                "over_completion",
                format!(
                    "Only {} of {} pieces are left to complete",
                    saved.open(),
                    saved.quantity
                ),
            )
            .with_fact("pieces_left", serde_json::json!(Pieces(saved.open()))));
        }
        let booked: InventoryAssembly = ask_inventory(
            &bearer,
            scope,
            Method::Post,
            format!("/v1/inventory/assembly-orders/{id}/completions"),
            Some(serde_json::json!({
                "command_id": command_id,
                "quantity": Pieces(quantity),
                "serial_numbers": serial_numbers,
                "parts_later": body.parts_later,
            })),
        )
        .await?;
        let booked = booked
            .completions
            .into_iter()
            .find(|done| done.command_id == command_id)
            .ok_or_else(unavailable)?;
        let completion = Completion {
            command_id: command_id.to_string(),
            quantity,
            requested_serial_numbers: serial_numbers,
            serial_numbers: booked.serial_numbers,
            completed_by: scope.actor.to_string(),
            completed_by_name: named.actor_name,
            completed_at: booked.completed_at,
        };
        let mut selector = Key::new(scope, id).selector()?;
        selector.insert(
            "completions.command_id",
            doc! {"$ne": command_id.to_string()},
        );
        let recorded = app
            .assembly
            .orders
            .update_one(
                selector,
                doc! {
                    "$inc": {"completed": i64::from(quantity)},
                    "$push": {"completions": bson::to_bson(&completion).map_err(|_| unavailable())?},
                },
            )
            .await?;
        let saved = load(&app, scope, id).await?;
        let status = if recorded.modified_count == 1 {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        };
        Ok((status, Json(json(&saved)?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TakeBackBody {
    command_id: String,
    completion_id: String,
    quantity: WireQuantity,
    #[serde(default)]
    serial_numbers: Vec<String>,
    reason: String,
}

#[derive(Deserialize)]
struct InventoryTakeBack {
    command_id: Uuid,
    #[serde(default)]
    serial_numbers: Vec<String>,
    taken_back_at: String,
}

#[derive(Deserialize)]
struct InventoryTakeBacks {
    #[serde(default)]
    take_backs: Vec<InventoryTakeBack>,
}

/// Takes back pieces somebody reported by mistake. Inventory books first and refuses what cannot
/// be taken back; repeating the command after a failure books nothing twice. It needs the right to
/// plan as well as the one to report, so a program that only reports cannot do it.
async fn take_back(
    State(app): State<App>,
    Path(id): Path<String>,
    request: Request,
) -> Reply<(StatusCode, Json<serde_json::Value>)> {
    structure::require(&app, request.headers(), READ)?;
    structure::require(&app, request.headers(), CREATE)?;
    let named = structure::require_named(&app, request.headers(), COMPLETE)?;
    let scope = named.scope;
    let bearer = structure::bearer(request.headers())?;
    let id = path_id(&id)?;
    let body: TakeBackBody = structure::body(request).await?;
    let invalid = |detail: &'static str| Api::invalid("invalid_take_back", detail);
    let command_id = canonical_id(&body.command_id)
        .ok_or_else(|| invalid("command_id is a canonical, non-nil UUID"))?;
    let completion_id = canonical_id(&body.completion_id)
        .ok_or_else(|| invalid("completion_id is the command_id of the completion"))?;
    let quantity = body
        .quantity
        .pieces()
        .ok_or_else(|| invalid("The quantity is whole EA from 1 to 1000000"))?;
    let reason =
        said(&body.reason, MAX_REASON).ok_or_else(|| invalid("Say why in 1 to 200 characters"))?;
    structure::within(async {
        load(&app, scope, id).await?;
        let booked: InventoryTakeBacks = ask_inventory(
            &bearer,
            scope,
            Method::Post,
            format!("/v1/inventory/assembly-orders/{id}/take-backs"),
            Some(serde_json::json!({
                "command_id": command_id,
                "completion_id": completion_id,
                "quantity": Pieces(quantity),
                "serial_numbers": body.serial_numbers,
                "reason": reason,
            })),
        )
        .await?;
        let booked = booked
            .take_backs
            .into_iter()
            .find(|back| back.command_id == command_id)
            .ok_or_else(unavailable)?;
        let back = TakeBack {
            command_id: command_id.to_string(),
            completion_id: completion_id.to_string(),
            quantity,
            serial_numbers: booked.serial_numbers,
            reason,
            taken_back_by: scope.actor.to_string(),
            taken_back_by_name: named.actor_name,
            taken_back_at: booked.taken_back_at,
        };
        let mut selector = Key::new(scope, id).selector()?;
        selector.insert("take_backs.command_id", doc! {"$ne": &back.command_id});
        let recorded = app
            .assembly
            .orders
            .update_one(
                selector,
                doc! {
                    "$inc": {"completed": -i64::from(quantity)},
                    "$push": {"take_backs": bson::to_bson(&back).map_err(|_| unavailable())?},
                },
            )
            .await?;
        let saved = load(&app, scope, id).await?;
        let status = if recorded.modified_count == 1 {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        };
        Ok((status, Json(json(&saved)?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LowerBody {
    quantity: WireQuantity,
}

#[derive(Deserialize)]
struct InventoryState {
    state: String,
}

/// Builds fewer pieces in all. Inventory gives the parts of the others back first; repeating the
/// same number after a failure changes nothing twice.
async fn lower(
    State(app): State<App>,
    Path(id): Path<String>,
    request: Request,
) -> Reply<Json<serde_json::Value>> {
    structure::require(&app, request.headers(), READ)?;
    let named = structure::require_named(&app, request.headers(), CREATE)?;
    let scope = named.scope;
    let bearer = structure::bearer(request.headers())?;
    let id = path_id(&id)?;
    let body: LowerBody = structure::body(request).await?;
    let none = body.quantity.value == "0" && body.quantity.unit == UNIT;
    let quantity = if none {
        Some(0)
    } else {
        body.quantity.pieces()
    }
    .ok_or_else(|| {
        Api::invalid(
            "invalid_quantity",
            "The quantity is whole EA from 0 to 1000000",
        )
    })?;
    structure::within(async {
        let saved = load(&app, scope, id).await?;
        let stock: InventoryState = ask_inventory(
            &bearer,
            scope,
            Method::Put,
            format!("/v1/inventory/assembly-orders/{id}/quantity"),
            Some(serde_json::json!({"quantity": Pieces(quantity)})),
        )
        .await?;
        let mut selector = Key::new(scope, id).selector()?;
        // Another call may have gone lower meanwhile; the lowest one counts.
        selector.insert("quantity", doc! {"$gt": i64::from(quantity)});
        selector.insert("lowered.to", doc! {"$ne": i64::from(quantity)});
        let less = Lowered {
            from: saved.quantity,
            to: quantity,
            by: scope.actor.to_string(),
            by_name: named.actor_name,
            at: now()?,
        };
        let mut change =
            doc! {"$push": {"lowered": bson::to_bson(&less).map_err(|_| unavailable())?}};
        // Dropped before its first piece, it keeps what it was for and Inventory has it cancelled.
        if quantity > 0 {
            change.insert("$set", doc! {"quantity": i64::from(quantity)});
        }
        app.assembly.orders.update_one(selector, change).await?;
        let saved = load(&app, scope, id).await?;
        Ok(Json(view_json(&saved, stock.state == "cancelled")?))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn business_numbers_read_as_people_say_them() {
        assert_eq!(number_text(7), "AO-00000007");
        for (text, number) in [("AO-00000007", 7), ("7", 7), ("#7", 7), ("ao-12", 12)] {
            assert_eq!(parse_number(text), Some(number), "{text}");
        }
        for bad in [
            "",
            "AO-",
            "0",
            "-1",
            "AO-x",
            "SO-00000007",
            "1234567890123456789",
        ] {
            assert_eq!(parse_number(bad), None, "{bad}");
        }
    }

    #[test]
    fn quantities_are_whole_pieces() {
        let quantity = |value: &str, unit: &str| WireQuantity {
            value: value.into(),
            unit: unit.into(),
        };
        assert_eq!(quantity("2", "EA").pieces(), Some(2));
        for (value, unit) in [
            ("0", "EA"),
            ("1.5", "EA"),
            ("02", "EA"),
            ("2", "KG"),
            ("1000001", "EA"),
        ] {
            assert_eq!(quantity(value, unit).pieces(), None, "{value} {unit}");
        }
    }

    #[test]
    fn a_replay_needs_the_same_line_quantity_and_actor() {
        let scope = Scope {
            actor: Uuid::from_u128(1),
            tenant: Uuid::from_u128(2),
            organization: Uuid::from_u128(3),
        };
        let create = Create {
            id: Uuid::from_u128(4),
            sales_order_id: Uuid::from_u128(5),
            line_id: Uuid::from_u128(6),
            quantity: 2,
        };
        let saved = Saved {
            key: Key::new(scope, create.id),
            schema_version: SCHEMA,
            number: 1,
            sales_order_id: create.sales_order_id.to_string(),
            sales_order_number: Some("SO-00000001".into()),
            line_id: create.line_id.to_string(),
            sku: "MCH-1".into(),
            article_name: "Machine".into(),
            bom_revision: "A".into(),
            bom_version: 2,
            article_version: None,
            quantity: 2,
            completed: 0,
            components: Vec::new(),
            completions: Vec::new(),
            lowered: Vec::new(),
            take_backs: Vec::new(),
            created_by: scope.actor.to_string(),
            created_by_name: None,
            created_at: "2026-01-01T00:00:00Z".into(),
        };
        assert!(replay_create(saved.clone(), &create, scope).is_ok());
        let other = Create {
            quantity: 3,
            ..create
        };
        assert!(replay_create(saved.clone(), &other, scope).is_err());
        let someone = Scope {
            actor: Uuid::from_u128(9),
            ..scope
        };
        assert!(replay_create(saved, &create, someone).is_err());
    }

    #[test]
    fn a_finished_piece_says_who_reported_it() {
        let done = serde_json::json!({
            "command_id": Uuid::from_u128(7), "quantity": 1, "requested_serial_numbers": [],
            "serial_numbers": [], "completed_by": Uuid::from_u128(1),
            "completed_at": "2026-01-01T00:00:00Z",
        });
        let mut named = done.clone();
        named["completed_by_name"] = "service-account-api-1".into();
        let saved: Saved = serde_json::from_value(serde_json::json!({
            "_id": {
                "tenant_id": Uuid::from_u128(2), "organization_id": Uuid::from_u128(3),
                "assembly_order_id": Uuid::from_u128(4),
            },
            "schema_version": SCHEMA, "number": 1, "sales_order_id": Uuid::from_u128(5),
            "line_id": Uuid::from_u128(6), "sku": "MCH-1", "article_name": "Machine",
            "bom_revision": "A", "bom_version": 1, "quantity": 2, "completed": 2,
            "components": [], "completions": [done, named],
            "take_backs": [{
                "command_id": Uuid::from_u128(8), "completion_id": Uuid::from_u128(7), "quantity": 1,
                "serial_numbers": [], "reason": "Counted twice", "taken_back_by": Uuid::from_u128(1),
                "taken_back_by_name": "Anna", "taken_back_at": "2026-01-02T00:00:00Z",
            }],
            "created_by": Uuid::from_u128(1), "created_at": "2026-01-01T00:00:00Z",
        }))
        .unwrap();
        let record = RecordRef::new(RECORD, Uuid::from_u128(4), Some("AO-00000001"));
        let entries = serde_json::to_value(entries(&saved, &record)).unwrap();
        // Bookings from before keep their entry without a name.
        assert!(entries[1]["actor"]["name"].is_null(), "{entries}");
        assert_eq!(entries[2]["actor"]["name"], "service-account-api-1");
        assert_eq!(entries[3]["title"]["key"], "assembly-order.taken-back");
        assert_eq!(entries[3]["title"]["params"]["reason"], "Counted twice");
    }

    #[test]
    fn components_are_stored_in_steps_and_said_in_their_unit() {
        let cable = Quantity::parse("2.35", "M").unwrap();
        assert_eq!(taken(&cable, 3), Some((2350, 7050)));
        assert_eq!(
            taken(&Quantity::parse("4", "EA").unwrap(), 3),
            Some((4, 12))
        );
        assert_eq!(taken(&Quantity::parse("500", "KG").unwrap(), 3000), None);
        let said = serde_json::to_value(Amount(7050, "M")).unwrap();
        assert_eq!(said, serde_json::json!({"value": "7.05", "unit": "M"}));
        // Orders from before have no unit and count pieces.
        let old = serde_json::json!({"sku": "PRT-1", "revision": null, "name": "Screw", "per_unit": 4, "quantity": 12});
        let component: Component = serde_json::from_value(old).unwrap();
        assert_eq!(component.unit, "EA");
        assert!(
            serde_json::to_value(&component)
                .unwrap()
                .get("unit")
                .is_none()
        );
    }

    #[tokio::test]
    async fn inventory_refusals_keep_what_is_missing_and_left_as_facts() {
        use http_body_util::BodyExt;
        let body = br#"{"type":"about:blank","title":"Conflict","status":409,"detail":"Not enough components reserved for 2 pieces: missing 3 SCREW-1, 2.35 M CABLE-1","missing":[{"sku":"SCREW-1","quantity":3},{"sku":"CABLE-1","quantity":{"value":"2.35","unit":"M"}}]}"#;
        let problem: InventoryProblem = serde_json::from_slice(body).unwrap();
        let refusal = problem.facts(Api::conflict("inventory_refused", "missing"));
        let response = axum::response::IntoResponse::into_response(refusal);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["code"], "inventory_refused");
        assert_eq!(
            json["missing"],
            serde_json::json!([
                {"sku": "SCREW-1", "quantity": {"value": "3", "unit": "EA"}},
                {"sku": "CABLE-1", "quantity": {"value": "2.35", "unit": "M"}},
            ])
        );
        assert!(json.get("pieces_left").is_none());
        let left: InventoryProblem =
            serde_json::from_str(r#"{"detail":"x","pieces_left":1,"reason":"order_cancelled"}"#)
                .unwrap();
        let response = axum::response::IntoResponse::into_response(
            left.facts(Api::conflict("inventory_refused", "x")),
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            json["pieces_left"],
            serde_json::json!({"value": "1", "unit": "EA"})
        );
        assert!(json.get("missing").is_none());
        assert_eq!(json["reason"], "order_cancelled");
    }
}
