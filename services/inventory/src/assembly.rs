//! Assembly to order in the warehouse. Manufacturing decides what is built from which released
//! BOM; Inventory keeps the stock effects. Reserving an assembly order adds one reservation row
//! per component to the Sales order, so the components show up in the order's stock coverage
//! and in what Procurement proposes to buy, and goods receipts serve them like any waiting line.
//! A completion consumes the reserved components and books the finished article into the
//! stock of its Sales order line, reserved for that line. Both are idempotent commands.
use crate::warehouse::journal;
use crate::{
    order_receipt::{
        self, ArticleVersion, MAX_PIECES, pieces, releases,
        stock::{INITIAL, Pool, adopt_holds},
    },
    order_usage::Taken,
    preview,
    query::{Inventory, authorize},
    sales_order,
    shipment::{self, OpenLine, Pick, building},
    stock_admission,
    stock_identity::CatalogStock,
    values::{
        amount, count_unit, counted, is_pieces, most, of_article, pieces_unit, steps, unit_of,
    },
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use futures_util::{FutureExt, TryStreamExt};
use mongodb::{
    ClientSession, Collection, Database,
    bson::{self, DateTime, Document, doc},
    error::{Error, Result},
    options::ReturnDocument,
};
use nabs_identity::Scope;
use nabs_owner_http::problem::Problem;
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    time::Duration,
};
use uuid::Uuid;

mod take_back;

pub(crate) const PATH: &str = "/v1/inventory/assembly-orders/{assembly_order_id}";
const LIST: &str = "/v1/inventory/assembly-orders";
/// Manufacturing reads the state of the assembly orders it lists with this permission.
const ASSEMBLY_READ: &str = "manufacturing.assembly-order.read";
/// The assembly orders of one Manufacturing page.
const MAX_STATES: usize = 50;
const COMPLETIONS: &str = "/v1/inventory/assembly-orders/{assembly_order_id}/completions";
/// The product files of the units people build now.
const UNITS: &str = "/v1/inventory/assembly-orders/{assembly_order_id}/units";
/// How many pieces it builds in all; people build fewer when the customer needs fewer.
const QUANTITY: &str = "/v1/inventory/assembly-orders/{assembly_order_id}/quantity";
const LATE_PARTS: &str = "/v1/inventory/assembly-orders/{assembly_order_id}/late-parts";
const READ: &str = "inventory.reservation.read";
const CREATE: &str = "manufacturing.assembly-order.create";
const COMPLETE: &str = "manufacturing.assembly-order.complete";
pub(crate) const RECORDS: &str = "assembly_orders";
const SEQUENCES: &str = "serial_number_sequences";
const MAX_COMPONENTS: usize = 100;
const SCHEMA_VERSION: i32 = 1;
const ACTOR: &str = "inventory.assembly-order";
/// Up to 100 components or 200 serial numbers.
const BODY_LIMIT: usize = 32 * 1024;
const DB_TIME: Duration = Duration::from_secs(8);
/// A Sales order line has at most this many open assembly orders.
const MAX_PER_LINE: i64 = 50;

#[derive(Debug)]
pub(crate) enum Rejected {
    NotFound,
    /// A stable code next to the words, so that a program can say it in its own language.
    Conflict(&'static str, String),
    /// Too few reserved components: what is still missing of each.
    Short(String, Vec<(String, Quantity)>),
    /// More pieces than are left: how many are.
    Left(String, i64),
    Invalid(&'static str, String),
    Inconsistent,
}

fn reject(rule: Rejected) -> Error {
    Error::custom(rule)
}

fn inconsistent() -> Error {
    reject(Rejected::Inconsistent)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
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

    fn bson(&self) -> Result<bson::Bson> {
        bson::to_bson(self).map_err(Error::custom)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Component {
    #[serde(with = "uuid::serde::hyphenated")]
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    /// The version it takes, or a later one that replaces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_version: Option<ArticleVersion>,
    /// In steps of the unit.
    per_unit: i32,
    #[serde(default = "pieces_unit", skip_serializing_if = "is_pieces")]
    unit: String,
    /// The versions built in so far, as far as they are known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    used: Vec<Pick>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Completion {
    #[serde(with = "uuid::serde::hyphenated")]
    command_id: Uuid,
    quantity: i32,
    /// What the request named; empty when Inventory assigned the numbers.
    requested_serial_numbers: Vec<String>,
    serial_numbers: Vec<String>,
    #[serde(with = "uuid::serde::hyphenated")]
    actor_id: Uuid,
    completed_at: DateTime,
    /// The parts its pieces were finished without, per component.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    missing: Vec<take_back::Missing>,
    /// How many of its pieces people took back.
    #[serde(default, skip_serializing_if = "take_back::none")]
    taken_back: i32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(rename = "_id")]
    key: Key,
    schema_version: i32,
    #[serde(with = "uuid::serde::hyphenated")]
    sales_order_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    /// The version it builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_version: Option<ArticleVersion>,
    quantity: i32,
    completed: i32,
    components: Vec<Component>,
    completions: Vec<Completion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    take_backs: Vec<take_back::TakeBack>,
    #[serde(with = "uuid::serde::hyphenated")]
    actor_id: Uuid,
    created_at: DateTime,
    /// When the Sales order was cancelled, or people dropped the assembly before its first piece:
    /// the components still reserved were released and nothing more is assembled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cancelled_at: Option<DateTime>,
}

impl Record {
    fn open(&self) -> i32 {
        if self.cancelled_at.is_some() {
            0
        } else {
            self.quantity - self.completed
        }
    }

    fn state(&self) -> &'static str {
        match (self.cancelled_at, self.open()) {
            (Some(_), _) => "cancelled",
            (None, 0) => "completed",
            (None, _) => "open",
        }
    }

    fn same_material(&self, reserve: &Reserve) -> bool {
        self.sales_order_id == reserve.sales_order_id
            && self.line_id == reserve.line_id
            && self.quantity == reserve.quantity
            && self.components.len() == reserve.components.len()
            && self
                .components
                .iter()
                .zip(&reserve.components)
                .all(|(a, b)| {
                    a.sku == b.sku
                        && a.product_revision == b.product_revision
                        && a.article_version == b.article_version
                        && a.per_unit == b.per_unit
                        && a.unit == b.unit
                })
    }
}

fn records(db: &Database) -> Collection<Record> {
    db.collection(RECORDS)
}

/// A part the bill of materials of an assembly order asks for.
pub(crate) struct Planned {
    pub(crate) sku: String,
    /// The lowest version that fits.
    pub(crate) version: Option<ArticleVersion>,
    pub(crate) per_unit: i32,
    pub(crate) unit: String,
    row: Document,
}

impl Planned {
    /// Whether this version fits the line.
    pub(crate) fn takes(&self, version: &ArticleVersion) -> Result<bool> {
        Ok(ArticleVersion::taken_by(&self.row)?(Some(version)))
    }
}

pub(crate) async fn planned(db: &Database, scope: Scope, order: &str) -> Result<Vec<Planned>> {
    let key = Key {
        tenant_id: scope.tenant.to_string(),
        organization_id: scope.organization.to_string(),
        assembly_order_id: order.to_owned(),
    };
    let Some(record) = records(db).find_one(doc! {"_id": key.bson()?}).await? else {
        return Ok(Vec::new());
    };
    let mut planned = Vec::with_capacity(record.components.len());
    for component in &record.components {
        planned.push(Planned {
            sku: component.sku.clone(),
            version: component.article_version.clone(),
            per_unit: component.per_unit,
            unit: component.unit.clone(),
            row: preview::reservations(db)
                .find_one(doc! {"_id": component_row_key(scope, &record, component.line_id)})
                .await?
                .ok_or_else(inconsistent)?,
        });
    }
    Ok(planned)
}

/// One component as the reservation request names it, validated.
#[derive(Debug, PartialEq)]
struct Wanted {
    sku: String,
    product_revision: Option<String>,
    article_version: Option<ArticleVersion>,
    exact_version: bool,
    assembled: bool,
    per_unit: i32,
    unit: String,
}

#[derive(Debug, PartialEq)]
struct Reserve {
    sales_order_id: Uuid,
    line_id: Uuid,
    quantity: i32,
    article_version: Option<ArticleVersion>,
    components: Vec<Wanted>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReserveBody {
    sales_order_id: Uuid,
    line_id: Uuid,
    quantity: Quantity,
    /// The version the assembly builds.
    #[serde(default)]
    article_version: Option<VersionBody>,
    components: Vec<ComponentBody>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VersionBody {
    article_id: Uuid,
    version_id: Uuid,
    label: String,
}

impl VersionBody {
    fn validate(self) -> std::result::Result<ArticleVersion, String> {
        Some(ArticleVersion {
            article_id: self.article_id,
            version_id: self.version_id,
            label: self.label,
        })
        .filter(ArticleVersion::valid)
        .ok_or_else(|| "An article version has its IDs and a label such as v1.0".into())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ComponentBody {
    sku: String,
    #[serde(default)]
    product_revision: Option<String>,
    /// The lowest version that fits.
    #[serde(default)]
    article_version: Option<VersionBody>,
    /// No later version fits either.
    #[serde(default)]
    exact_version: bool,
    /// The company builds it itself.
    #[serde(default)]
    assembled: bool,
    quantity: Quantity,
}

fn valid_revision(revision: &str) -> bool {
    (1..=32).contains(&revision.len())
        && revision
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl ReserveBody {
    fn validate(self) -> std::result::Result<Reserve, String> {
        let quantity = counted(&self.quantity, MAX_PIECES)
            .ok_or("The quantity must be whole pieces in the count unit")?;
        if self.sales_order_id.is_nil() || self.line_id.is_nil() {
            return Err("Name the Sales order and its line".into());
        }
        if !(1..=MAX_COMPONENTS).contains(&self.components.len()) {
            return Err(format!(
                "An assembly needs 1 to {MAX_COMPONENTS} components"
            ));
        }
        let mut seen = BTreeSet::new();
        let mut components = Vec::with_capacity(self.components.len());
        for component in self.components {
            if !nabs_article_code::is_valid(&component.sku)
                || component
                    .product_revision
                    .as_deref()
                    .is_some_and(|revision| !valid_revision(revision))
                || !seen.insert((component.sku.clone(), component.product_revision.clone()))
            {
                return Err("Each component is one valid SKU and revision".into());
            }
            let unit = component.quantity.unit.as_str();
            if !is_pieces(unit) && (component.product_revision.is_some() || component.assembled) {
                return Err(format!(
                    "{} is built here and counted in {}, not in {unit}",
                    component.sku,
                    count_unit()
                ));
            }
            let total = steps(&component.quantity)
                .filter(|total| total % quantity == 0)
                .ok_or_else(|| {
                    if is_pieces(unit) {
                        format!(
                            "{} needs whole pieces per assembled unit in the count unit",
                            component.sku
                        )
                    } else {
                        format!(
                            "{} needs at most three decimals of {unit} per assembled unit",
                            component.sku
                        )
                    }
                })?;
            components.push(Wanted {
                sku: component.sku,
                product_revision: component.product_revision,
                article_version: component
                    .article_version
                    .map(VersionBody::validate)
                    .transpose()?,
                exact_version: component.exact_version,
                assembled: component.assembled,
                per_unit: total / quantity,
                unit: component.quantity.unit.to_string(),
            });
        }
        Ok(Reserve {
            sales_order_id: self.sales_order_id,
            line_id: self.line_id,
            quantity,
            article_version: self
                .article_version
                .map(VersionBody::validate)
                .transpose()?,
            components,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompleteBody {
    command_id: Uuid,
    quantity: Quantity,
    #[serde(default)]
    serial_numbers: Vec<String>,
    #[serde(default)]
    parts_later: bool,
}

struct Complete {
    command_id: Uuid,
    quantity: i32,
    serial_numbers: Vec<String>,
    /// Finished although components are missing: they stay needed and are fitted later.
    parts_later: bool,
}

impl CompleteBody {
    fn validate(self) -> std::result::Result<Complete, String> {
        let quantity = counted(&self.quantity, MAX_PIECES)
            .ok_or("The quantity must be whole pieces in the count unit")?;
        if self.command_id.is_nil() {
            return Err("A completion needs a command ID".into());
        }
        let serial_numbers: Vec<String> = self
            .serial_numbers
            .iter()
            .map(|value| shipment::serial_number(value))
            .collect::<Option<_>>()
            .ok_or("A serial number is 1 to 64 characters")?;
        if serial_numbers.iter().collect::<BTreeSet<_>>().len() != serial_numbers.len()
            || serial_numbers.len() > shipment::MAX_SERIAL_NUMBERS
        {
            return Err("Each serial number once".into());
        }
        Ok(Complete {
            command_id: self.command_id,
            quantity,
            serial_numbers,
            parts_later: self.parts_later,
        })
    }
}

/// The Sales order line an assembly order builds for: a confirmed line of the order.
struct OrderLine {
    row: Document,
    stock: Document,
    warehouse: Uuid,
    sku: String,
    product_revision: Option<String>,
}

/// The line an assembly order builds for, also when its Sales order dropped it since: a line of
/// the Sales order, or a part of another assembly order that the company builds beforehand.
async fn order_line(
    session: &mut ClientSession,
    db: &Database,
    scope: Scope,
    order: Uuid,
    line: Uuid,
) -> Result<OrderLine> {
    let key = crate::line_key(
        &preview::scoped(scope.tenant, scope.organization),
        order,
        line,
    );
    let row = preview::reservations(db)
        .find_one(doc! {"_id": key, "sourceEventId": {"$exists": true}})
        .session(&mut *session)
        .await?
        .ok_or_else(|| reject(Rejected::NotFound))?;
    let stock = row
        .get_document("stock")
        .map_err(|_| inconsistent())?
        .clone();
    let warehouse = stock
        .get_str("warehouseId")
        .ok()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(inconsistent)?;
    let sku = stock
        .get_str("catalogSku")
        .map_err(|_| inconsistent())?
        .to_owned();
    let product_revision = stock.get_str("productRevision").ok().map(str::to_owned);
    Ok(OrderLine {
        row,
        stock,
        warehouse,
        sku,
        product_revision,
    })
}

/// What other assembly orders still have to build for the line.
async fn in_assembly(
    session: &mut ClientSession,
    db: &Database,
    scope: Scope,
    order: Uuid,
    line: Uuid,
) -> Result<i32> {
    let open: Vec<Record> = records(db)
        .find(doc! {
            "_id.tenantId": scope.tenant.to_string(),
            "_id.organizationId": scope.organization.to_string(),
            "salesOrderId": order.to_string(), "lineId": line.to_string(),
        })
        .limit(MAX_PER_LINE)
        .session(&mut *session)
        .await?
        .stream(&mut *session)
        .try_collect()
        .await?;
    open.iter()
        .try_fold(0_i32, |sum, record| sum.checked_add(record.open()))
        .ok_or_else(inconsistent)
}

/// Reserve what the pool has free for a new demand row and write the row.
async fn demand_row(
    session: &mut ClientSession,
    db: &Database,
    mut record: Document,
    stock: &Document,
    requested: i32,
) -> Result<()> {
    stock_admission::legacy(db, stock, session).await?;
    let balance = db
        .collection::<Document>("balances")
        .find_one(doc! {"_id": stock})
        .session(&mut *session)
        .await?;
    // A new row holds nothing yet; the pool reads that before it picks pieces.
    record.insert("reserved", 0);
    let mut reserved = 0;
    if let Some(balance) = balance {
        let mut pool = Pool::read(&balance)?;
        if let Some(offered) = ArticleVersion::read(&record, "offeredVersion")?
            && pool.adopt(&offered)
        {
            adopt_holds(db, stock, &offered.document(), session).await?;
        }
        let hold = pool.resize(&record, requested)?;
        reserved = hold.reserved;
        if reserved > 0 {
            pool.save(session, db, &balance).await?;
        }
        hold.write(&mut record)?;
    }
    record.insert("outstanding", requested - reserved);
    preview::reservations(db)
        .insert_one(record)
        .session(session)
        .await
        .map_err(stock_admission::retry_first_write)?;
    Ok(())
}

async fn reserve_once(
    session: &mut ClientSession,
    db: &Database,
    (scope, id, reserve): (Scope, Uuid, &Reserve),
) -> Result<(Record, bool)> {
    let key = Key::new(scope, id);
    if let Some(record) = records(db)
        .find_one(doc! {"_id": key.bson()?})
        .session(&mut *session)
        .await?
    {
        if !record.same_material(reserve) {
            return Err(reject(Rejected::Conflict(
                "command_reused",
                "This assembly order ID already reserved other material".into(),
            )));
        }
        return Ok((record, false));
    }
    let line = order_line(session, db, scope, reserve.sales_order_id, reserve.line_id).await?;
    if line.row.contains_key("cancellation") {
        return Err(reject(Rejected::NotFound));
    }
    let unit = unit_of(&line.stock)?;
    if !is_pieces(unit) {
        return Err(reject(Rejected::Invalid(
            "not_kept_in_pieces",
            format!("{} is kept in {unit}; only pieces are assembled", line.sku),
        )));
    }
    if reserve
        .components
        .iter()
        .any(|component| component.sku == line.sku)
    {
        return Err(reject(Rejected::Invalid(
            "own_component",
            "An article cannot be its own component".into(),
        )));
    }
    let outstanding = line
        .row
        .get_i32("outstanding")
        .map_err(|_| inconsistent())?;
    let building = in_assembly(session, db, scope, reserve.sales_order_id, reserve.line_id).await?;
    let left = (outstanding - building).max(0);
    if reserve.quantity > left {
        return Err(reject(Rejected::Left(
            format!(
                "The order line has {left} pieces left to assemble; the rest is reserved or already in assembly"
            ),
            i64::from(left),
        )));
    }
    let scope_key = preview::scoped(scope.tenant, scope.organization);
    let now = DateTime::now();
    let mut components = Vec::with_capacity(reserve.components.len());
    for wanted in &reserve.components {
        let line_id = Uuid::new_v4();
        let stock = CatalogStock {
            tenant: scope.tenant,
            organization: scope.organization,
            warehouse: line.warehouse,
            sku: &wanted.sku,
            revision: wanted.product_revision.as_deref(),
            unit: &wanted.unit,
        }
        .balance_id();
        let requested = wanted
            .per_unit
            .checked_mul(reserve.quantity)
            .filter(|n| *n <= most(&wanted.unit))
            .ok_or_else(|| {
                reject(Rejected::Invalid(
                    "too_many_components",
                    "Too many components".into(),
                ))
            })?;
        let mut row = doc! {
            "_id": crate::line_key(&scope_key, reserve.sales_order_id, line_id),
            "stock": &stock, "requested": requested, "schemaVersion": 1,
            "createdAt": now, "actor": ACTOR, "sourceEventId": id.to_string(),
            "assemblyOrderId": id.to_string(),
        };
        if let Some(version) = &wanted.article_version {
            row.insert("offeredVersion", version.document());
            if wanted.exact_version {
                row.insert("exactVersion", true);
            }
        }
        if wanted.assembled {
            row.insert("assembled", true);
        }
        demand_row(session, db, row, &stock, requested).await?;
        components.push(Component {
            line_id,
            sku: wanted.sku.clone(),
            product_revision: wanted.product_revision.clone(),
            article_version: wanted.article_version.clone(),
            per_unit: wanted.per_unit,
            unit: wanted.unit.clone(),
            used: Vec::new(),
        });
    }
    let record = Record {
        key,
        schema_version: SCHEMA_VERSION,
        sales_order_id: reserve.sales_order_id,
        line_id: reserve.line_id,
        sku: line.sku,
        product_revision: line.product_revision,
        article_version: reserve.article_version.clone(),
        quantity: reserve.quantity,
        completed: 0,
        components,
        completions: Vec::new(),
        take_backs: Vec::new(),
        actor_id: scope.actor,
        created_at: now,
        cancelled_at: None,
    };
    records(db)
        .insert_one(&record)
        .session(session)
        .await
        .map_err(stock_admission::retry_first_write)?;
    Ok((record, true))
}

fn component_row_key(scope: Scope, record: &Record, line: Uuid) -> Document {
    crate::line_key(
        &preview::scoped(scope.tenant, scope.organization),
        record.sales_order_id,
        line,
    )
}

fn order_of(scope: Scope, record: &Record) -> building::Order<'_> {
    building::Order {
        scope,
        id: &record.key.assembly_order_id,
        sales_order: record.sales_order_id,
        line: record.line_id,
        sku: &record.sku,
        version: record.article_version.as_ref(),
    }
}

fn in_use(serial: &str) -> Error {
    reject(Rejected::Conflict(
        "serial_number_used",
        format!("Serial number {serial} is already used for this article"),
    ))
}

/// Serial numbers for `quantity` units: the ones named, else the units people started, oldest
/// first, and the next ones of the article. Each unit has its product file from then on.
async fn serial_numbers(
    session: &mut ClientSession,
    db: &Database,
    scope: Scope,
    record: &Record,
    complete: &Complete,
    numbered: bool,
    at: DateTime,
) -> Result<Vec<String>> {
    if !numbered {
        if !complete.serial_numbers.is_empty() {
            return Err(reject(Rejected::Invalid(
                "no_serial_numbers",
                "This article has no serial numbers".into(),
            )));
        }
        return Ok(Vec::new());
    }
    let wanted = usize::try_from(complete.quantity).map_err(|_| inconsistent())?;
    let mut started =
        building::unfinished(session, db, scope, &record.key.assembly_order_id).await?;
    let numbers = if complete.serial_numbers.is_empty() {
        started.truncate(wanted);
        let missing = i32::try_from(wanted - started.len()).map_err(|_| inconsistent())?;
        started.extend(next_numbers(session, db, scope, &record.sku, missing).await?);
        started
    } else if wanted == complete.serial_numbers.len() {
        started.retain(|number| !complete.serial_numbers.contains(number));
        let left = usize::try_from(record.open()).map_err(|_| inconsistent())? - wanted;
        if let Some(number) = started.get(left) {
            return Err(reject(Rejected::Conflict(
                "product_file_started",
                format!("The product file of {number} is started; finish that unit"),
            )));
        }
        complete.serial_numbers.clone()
    } else {
        return Err(reject(Rejected::Invalid(
            "serial_number_count",
            "Enter one serial number per unit, or none to have them assigned".into(),
        )));
    };
    let order = order_of(scope, record);
    for serial in &numbers {
        if !building::finish(session, db, &order, serial, at).await? {
            return Err(in_use(serial));
        }
    }
    Ok(numbers)
}

struct Start {
    instance: Uuid,
    serial: Option<String>,
}

/// Starts the product file of the next unit while it is being built.
async fn start_once(
    session: &mut ClientSession,
    db: &Database,
    (scope, id, start): (Scope, Uuid, &Start),
) -> Result<(Record, bool)> {
    let record = records(db)
        .find_one(doc! {"_id": Key::new(scope, id).bson()?})
        .session(&mut *session)
        .await?
        .ok_or_else(|| reject(Rejected::NotFound))?;
    let order = &record.key.assembly_order_id;
    match building::started(session, db, scope, order, start.instance).await? {
        Some(true) => return Ok((record, false)),
        Some(false) => {
            return Err(reject(Rejected::Conflict(
                "command_reused",
                "This unit ID is already used".into(),
            )));
        }
        None => {}
    }
    let started = building::unfinished(session, db, scope, order).await?.len();
    let open = usize::try_from(record.open()).map_err(|_| inconsistent())?;
    if started >= open {
        return Err(reject(Rejected::Left(
            "Every unit still to build has its product file".into(),
            0,
        )));
    }
    let serial = match &start.serial {
        Some(serial) => serial.clone(),
        None => next_numbers(session, db, scope, &record.sku, 1)
            .await?
            .pop()
            .ok_or_else(inconsistent)?,
    };
    let unit = (start.instance, serial.as_str());
    if !building::start(session, db, &order_of(scope, &record), unit, None).await? {
        return Err(in_use(&serial));
    }
    Ok((record, true))
}

/// The next free numbers of the article. A number somebody entered by hand is left out.
async fn next_numbers(
    session: &mut ClientSession,
    db: &Database,
    scope: Scope,
    sku: &str,
    quantity: i32,
) -> Result<Vec<String>> {
    let wanted = usize::try_from(quantity).map_err(|_| inconsistent())?;
    let mut numbers = Vec::with_capacity(wanted);
    while numbers.len() < wanted {
        let missing = i64::try_from(wanted - numbers.len()).map_err(|_| inconsistent())?;
        let sequence = db
            .collection::<Document>(SEQUENCES)
            .find_one_and_update(
                doc! {"_id": sequence_key(scope, sku), "last": {"$gte": 0_i64}},
                doc! {"$inc": {"last": missing}},
            )
            .return_document(ReturnDocument::After)
            .session(&mut *session)
            .await?
            .ok_or_else(inconsistent)?;
        let last = sequence.get_i64("last").map_err(|_| inconsistent())?;
        for n in last - missing + 1..=last {
            let number = format!("{sku}-{n:06}");
            if !used(session, db, shipment::serial_key(scope, sku, &number)).await? {
                numbers.push(number);
            }
        }
    }
    Ok(numbers)
}

/// Whether a unit has this serial number.
async fn used(session: &mut ClientSession, db: &Database, key: Document) -> Result<bool> {
    let found = db
        .collection::<Document>(shipment::SERIAL_NUMBERS)
        .find_one(doc! {"_id": &key})
        .session(&mut *session)
        .await?;
    Ok(found.is_some())
}

fn sequence_key(scope: Scope, sku: &str) -> Document {
    let mut key = preview::scoped(scope.tenant, scope.organization);
    key.insert("sku", sku);
    key
}

/// Book the finished units into the stock of the Sales order line and reserve them for it;
/// what the line no longer needs goes to the next waiting orders, as after a goods receipt. A
/// line removed from its order needs nothing: people finish what they build, it goes to stock.
async fn book_finished(
    session: &mut ClientSession,
    db: &Database,
    scope: Scope,
    line: &OrderLine,
    quantity: i32,
    (built, initial): (Option<&ArticleVersion>, Option<&ArticleVersion>),
) -> Result<()> {
    let stock = &line.stock;
    let balance = crate::warehouse::pool_row(db, session, stock, true)
        .await?
        .ok_or_else(inconsistent)?;
    let mut pool = Pool::read(&balance)?;
    let offered = ArticleVersion::read(&line.row, "offeredVersion")?;
    let (_, adopted) = pool.receive(built.or(offered.as_ref()), quantity, initial)?;
    if let Some(first) = adopted {
        adopt_holds(db, stock, &first.document(), session).await?;
    }
    let row = &line.row;
    if sales_order::plain_or_shipped(row) {
        let (requested, reserved, outstanding) = (
            row.get_i32("requested").map_err(|_| inconsistent())?,
            row.get_i32("reserved").map_err(|_| inconsistent())?,
            row.get_i32("outstanding").map_err(|_| inconsistent())?,
        );
        let hold = pool.resize(row, requested)?;
        let mut filter = doc! {"_id": row.get("_id")};
        for (field, value) in [
            ("requested", requested),
            ("reserved", reserved),
            ("outstanding", outstanding),
        ] {
            filter.insert(field, value);
        }
        let set = doc! {"outstanding": requested - hold.reserved, "updatedAt": DateTime::now()};
        let result = preview::reservations(db)
            .update_one(filter, hold.update(set)?)
            .session(&mut *session)
            .await?;
        if result.matched_count != 1 {
            return Err(Error::custom("reservation changed during the completion"));
        }
    }
    order_receipt::serve(
        session,
        db,
        (scope.tenant, scope.organization),
        &balance,
        pool,
    )
    .await?;
    Ok(())
}

async fn complete_once(
    session: &mut ClientSession,
    db: &Database,
    (scope, id, complete, numbered): (Scope, Uuid, &Complete, bool),
    initial: Option<&ArticleVersion>,
) -> Result<(Record, bool)> {
    let key = Key::new(scope, id);
    let mut record = records(db)
        .find_one(doc! {"_id": key.bson()?})
        .session(&mut *session)
        .await?
        .ok_or_else(|| reject(Rejected::NotFound))?;
    if let Some(done) = record
        .completions
        .iter()
        .find(|done| done.command_id == complete.command_id)
    {
        if done.quantity != complete.quantity
            || done.requested_serial_numbers != complete.serial_numbers
            || done.actor_id != scope.actor
        {
            return Err(reject(Rejected::Conflict(
                "command_reused",
                "This completion was already recorded with other facts".into(),
            )));
        }
        return Ok((record, false));
    }
    if record.cancelled_at.is_some() {
        return Err(reject(Rejected::Conflict(
            "order_cancelled",
            "This assembly order was cancelled; it builds nothing more".into(),
        )));
    }
    let open = record.open();
    if complete.quantity > open {
        return Err(reject(Rejected::Left(
            format!(
                "Only {open} of {} pieces are left to complete",
                record.quantity
            ),
            i64::from(open),
        )));
    }
    // Every component first: a shortage refuses the completion before anything is booked,
    // unless the missing parts are to follow.
    let mut rows = Vec::with_capacity(record.components.len());
    let mut missing = Vec::new();
    for (index, component) in record.components.iter().enumerate() {
        let row = preview::reservations(db)
            .find_one(doc! {"_id": component_row_key(scope, &record, component.line_id)})
            .session(&mut *session)
            .await?
            .ok_or_else(inconsistent)?;
        let line = OpenLine::of(&row).ok_or_else(inconsistent)?;
        let needed = component
            .per_unit
            .checked_mul(complete.quantity)
            .ok_or_else(inconsistent)?;
        if line.reserved < needed {
            missing.push((component, needed - line.reserved));
        }
        let used = needed.min(line.reserved);
        if used > 0 {
            rows.push((index, row, line, used));
        }
    }
    if !missing.is_empty() && !complete.parts_later {
        let listed = missing
            .iter()
            .map(|(part, steps)| of_article(*steps, &part.unit, &part.sku))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(reject(Rejected::Short(
            format!(
                "Not enough components reserved for {} pieces: missing {listed}",
                complete.quantity
            ),
            missing
                .into_iter()
                .map(|(part, steps)| Some((part.sku.clone(), amount(steps, &part.unit)?)))
                .collect::<Option<_>>()
                .ok_or_else(inconsistent)?,
        )));
    }
    let missing: Vec<_> = (missing.iter())
        .map(|(part, steps)| take_back::Missing {
            line_id: part.line_id,
            steps: *steps,
        })
        .collect();
    for (index, row, line, used) in &rows {
        let picks = shipment::book_out(session, db, scope, row, line, *used).await?;
        take_back::note_used(&mut record.components[*index], picks);
    }
    let line = order_line(session, db, scope, record.sales_order_id, record.line_id).await?;
    if line.sku != record.sku {
        return Err(inconsistent());
    }
    let version = (record.article_version.as_ref(), initial);
    book_finished(session, db, scope, &line, complete.quantity, version).await?;
    let completed_at = DateTime::now();
    let serials = serial_numbers(
        session,
        db,
        scope,
        &record,
        complete,
        numbered,
        completed_at,
    )
    .await?;
    let mut moved = vec![(&line.stock, complete.quantity)];
    for (_, row, _, used) in &rows {
        moved.push((
            row.get_document("stock").map_err(|_| inconsistent())?,
            -used,
        ));
    }
    for (index, (stock, delta)) in moved.into_iter().enumerate() {
        journal::book(
            session,
            db,
            journal::Booked {
                kind: journal::ASSEMBLY,
                id: complete.command_id,
                line: index,
                stock,
                location: None,
                delta,
                actor: scope.actor,
                at: completed_at,
                number: None,
                reason: None,
            },
        )
        .await?;
    }
    let completion = Completion {
        command_id: complete.command_id,
        quantity: complete.quantity,
        requested_serial_numbers: complete.serial_numbers.clone(),
        serial_numbers: serials,
        actor_id: scope.actor,
        completed_at,
        missing,
        taken_back: 0,
    };
    let result = records(db)
        .update_one(
            doc! {"_id": key.bson()?, "completed": record.completed},
            doc! {
                "$inc": {"completed": complete.quantity},
                "$set": {"components": bson::to_bson(&record.components).map_err(Error::custom)?},
                "$push": {"completions": bson::to_bson(&completion).map_err(Error::custom)?},
            },
        )
        .session(&mut *session)
        .await?;
    if result.matched_count != 1 {
        return Err(Error::custom(
            "assembly order changed during the completion",
        ));
    }
    record.completed += complete.quantity;
    record.completions.push(completion);
    Ok((record, true))
}

/// Builds `quantity` pieces in all instead of more: the parts of the others go back to stock and to
/// the next waiting orders. None at all cancels the assembly order. Repeating it changes nothing.
async fn lower_once(
    session: &mut ClientSession,
    db: &Database,
    (scope, id, quantity): (Scope, Uuid, i32),
) -> Result<Record> {
    let key = Key::new(scope, id);
    let mut record = records(db)
        .find_one(doc! {"_id": key.bson()?})
        .session(&mut *session)
        .await?
        .ok_or_else(|| reject(Rejected::NotFound))?;
    if record.cancelled_at.is_some() {
        return if quantity == 0 {
            Ok(record)
        } else {
            Err(reject(Rejected::Conflict(
                "order_cancelled",
                "This assembly order was cancelled; it builds nothing more".into(),
            )))
        };
    }
    if quantity == record.quantity {
        return Ok(record);
    }
    if quantity > record.quantity {
        return Err(reject(Rejected::Conflict(
            "more_pieces",
            format!(
                "This assembly order builds {} pieces; it can only build fewer",
                record.quantity
            ),
        )));
    }
    let started = building::unfinished(session, db, scope, &record.key.assembly_order_id)
        .await?
        .len();
    let started = i32::try_from(started).map_err(|_| inconsistent())?;
    let least = record.completed + started.min(record.open());
    if quantity < least {
        return Err(reject(Rejected::Conflict(
            "pieces_finished",
            format!(
                "{} pieces are finished and {started} have a product file; it builds at least {least}",
                record.completed
            ),
        )));
    }
    let dropped = record.quantity - quantity;
    let mut rows = Vec::with_capacity(record.components.len());
    for component in &record.components {
        let row = preview::reservations(db)
            .find_one(doc! {"_id": component_row_key(scope, &record, component.line_id)})
            .session(&mut *session)
            .await?
            .ok_or_else(inconsistent)?;
        let line = OpenLine::of(&row).ok_or_else(inconsistent)?;
        // Parts of finished pieces that are still to be fitted stay needed.
        let needed = component
            .per_unit
            .checked_mul(dropped)
            .map(|less| line.requested - less)
            .filter(|needed| *needed >= 0)
            .ok_or_else(inconsistent)?;
        rows.push((row, needed));
    }
    let line = order_line(session, db, scope, record.sales_order_id, record.line_id).await?;
    let warehouse = preview::Warehouse {
        tenant: scope.tenant,
        organization: scope.organization,
        id: line.warehouse,
    };
    sales_order::shrink(session, db, warehouse, &rows).await?;
    let set = if quantity == 0 {
        record.cancelled_at = Some(DateTime::now());
        doc! {"cancelledAt": record.cancelled_at}
    } else {
        doc! {"quantity": quantity}
    };
    let result = records(db)
        .update_one(
            doc! {"_id": key.bson()?, "completed": record.completed, "quantity": record.quantity},
            doc! {"$set": set},
        )
        .session(&mut *session)
        .await?;
    if result.matched_count != 1 {
        return Err(Error::custom("assembly order changed meanwhile"));
    }
    if quantity > 0 {
        record.quantity = quantity;
    }
    Ok(record)
}

/// What a row still needs for pieces that are finished already.
fn late(record: &Record, component: &Component, needed: i32) -> i32 {
    (needed - component.per_unit.saturating_mul(record.open())).max(0)
}

/// Books out the parts that arrived for pieces finished without them. A repeated call finds
/// nothing left to book.
async fn fit_late_parts(
    session: &mut ClientSession,
    db: &Database,
    (scope, id): (Scope, Uuid),
) -> Result<Record> {
    let mut record = records(db)
        .find_one(doc! {"_id": Key::new(scope, id).bson()?})
        .session(&mut *session)
        .await?
        .ok_or_else(|| reject(Rejected::NotFound))?;
    let (booking, at) = (Uuid::new_v4(), DateTime::now());
    let mut components = record.components.clone();
    for (index, component) in record.components.iter().enumerate() {
        let row = preview::reservations(db)
            .find_one(doc! {"_id": component_row_key(scope, &record, component.line_id)})
            .session(&mut *session)
            .await?
            .ok_or_else(inconsistent)?;
        if row.contains_key("cancellation") {
            continue;
        }
        let line = OpenLine::of(&row).ok_or_else(inconsistent)?;
        let used = late(&record, component, line.requested).min(line.reserved);
        if used == 0 {
            continue;
        }
        let picks = shipment::book_out(session, db, scope, &row, &line, used).await?;
        take_back::note_used(&mut components[index], picks);
        journal::book(
            session,
            db,
            journal::Booked {
                kind: journal::ASSEMBLY,
                id: booking,
                line: index,
                stock: row.get_document("stock").map_err(|_| inconsistent())?,
                location: None,
                delta: -used,
                actor: scope.actor,
                at,
                number: None,
                reason: None,
            },
        )
        .await?;
    }
    if components != record.components {
        records(db)
            .update_one(
                doc! {"_id": record.key.bson()?},
                doc! {"$set": {"components": bson::to_bson(&components).map_err(Error::custom)?}},
            )
            .session(&mut *session)
            .await?;
        record.components = components;
    }
    Ok(record)
}

#[derive(Debug, PartialEq, Serialize)]
struct ComponentView {
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    per_unit: Quantity,
    /// Still to consume: reserved plus outstanding.
    needed: Quantity,
    reserved: Quantity,
    /// Not in stock for this assembly yet: what purchasing still has to bring.
    outstanding: Quantity,
    consumed: Quantity,
    /// Of `needed`: for pieces finished without the part; it is fitted later.
    late: Quantity,
}

#[derive(Debug, PartialEq, Serialize)]
struct CompletionView {
    command_id: Uuid,
    quantity: Quantity,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    serial_numbers: Vec<String>,
    completed_by: Uuid,
    completed_at: String,
}

#[derive(Debug, PartialEq, Serialize)]
struct AssemblyView {
    assembly_order_id: Uuid,
    /// `open`, `completed`, or `cancelled` with the Sales order.
    state: &'static str,
    sales_order_id: Uuid,
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    quantity: Quantity,
    completed: Quantity,
    open: Quantity,
    components: Vec<ComponentView>,
    completions: Vec<CompletionView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    take_backs: Vec<take_back::View>,
    /// Units with a product file, oldest first.
    units: Vec<building::UnitView>,
    /// Said when the order is read: each piece has a serial number, so its file can be started.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    serial_numbered: bool,
}

async fn view(db: &Database, scope: Scope, record: &Record) -> Result<AssemblyView> {
    let mut components = Vec::with_capacity(record.components.len());
    for component in &record.components {
        let row = preview::reservations(db)
            .find_one(doc! {"_id": component_row_key(scope, record, component.line_id)})
            .await?
            .ok_or_else(inconsistent)?;
        let count = |n: i32| amount(n, &component.unit).ok_or_else(inconsistent);
        // (needed, reserved, outstanding, consumed); a row released with the cancelled Sales
        // order keeps only what was consumed.
        let (needed, reserved, outstanding, consumed) = if row.contains_key("cancellation") {
            (0, 0, 0, row.get_i32("shipped").unwrap_or(0))
        } else {
            let line = OpenLine::of(&row).ok_or_else(inconsistent)?;
            (
                line.requested,
                line.reserved,
                line.outstanding,
                line.shipped,
            )
        };
        components.push(ComponentView {
            line_id: component.line_id,
            sku: component.sku.clone(),
            product_revision: component.product_revision.clone(),
            per_unit: count(component.per_unit)?,
            needed: count(needed)?,
            reserved: count(reserved)?,
            outstanding: count(outstanding)?,
            consumed: count(consumed)?,
            late: count(late(record, component, needed))?,
        });
    }
    let count = |n: i32| pieces(n).ok_or_else(inconsistent);
    Ok(AssemblyView {
        assembly_order_id: Uuid::parse_str(&record.key.assembly_order_id)
            .map_err(|_| inconsistent())?,
        state: record.state(),
        sales_order_id: record.sales_order_id,
        line_id: record.line_id,
        sku: record.sku.clone(),
        product_revision: record.product_revision.clone(),
        quantity: count(record.quantity)?,
        completed: count(record.completed)?,
        open: count(record.open())?,
        components,
        completions: record
            .completions
            .iter()
            .map(|done| {
                Ok(CompletionView {
                    command_id: done.command_id,
                    quantity: count(done.quantity)?,
                    serial_numbers: done.serial_numbers.clone(),
                    completed_by: done.actor_id,
                    completed_at: done
                        .completed_at
                        .try_to_rfc3339_string()
                        .map_err(|_| inconsistent())?,
                })
            })
            .collect::<Result<_>>()?,
        take_backs: (record.take_backs.iter())
            .map(take_back::TakeBack::view)
            .collect::<Result<_>>()?,
        units: building::of_order(db, scope, &record.key.assembly_order_id).await?,
        serial_numbered: false,
    })
}

/// What the assembly orders of one Sales order build.
#[derive(Default)]
pub(crate) struct Assembling {
    /// Units the Sales order lines have in open assembly orders, per line.
    pub(crate) open: HashMap<Uuid, i32>,
    /// The Sales order line each assembly order builds.
    pub(crate) line_of: HashMap<Uuid, Uuid>,
}

async fn of_order(db: &Database, scope: Scope, order: Uuid) -> Result<Vec<Record>> {
    records(db)
        .find(doc! {
            "_id.tenantId": scope.tenant.to_string(),
            "_id.organizationId": scope.organization.to_string(),
            "salesOrderId": order.to_string(),
        })
        .limit(MAX_PER_LINE * 25)
        .await?
        .try_collect()
        .await
}

/// The components consumed for the order, less the pieces built from them. A part that is still
/// missing in a finished piece is not consumed yet.
pub(crate) async fn taken(db: &Database, scope: Scope, order: Uuid) -> Result<Vec<Taken>> {
    let mut taken = Vec::new();
    for record in of_order(db, scope, order).await? {
        let Some(at) = record
            .completions
            .iter()
            .map(|done| done.completed_at)
            .max()
        else {
            continue;
        };
        for component in &record.components {
            let consumed = preview::reservations(db)
                .find_one(doc! {"_id": component_row_key(scope, &record, component.line_id)})
                .await?
                .ok_or_else(inconsistent)?
                .get_i32("shipped")
                .unwrap_or(0);
            taken.push(Taken {
                sku: component.sku.clone(),
                unit: component.unit.clone(),
                steps: i64::from(consumed),
                at,
            });
        }
        taken.push(Taken {
            sku: record.sku.clone(),
            unit: pieces_unit(),
            steps: -i64::from(record.completed),
            at,
        });
    }
    Ok(taken)
}

/// The assembly orders of `order`: open units per line and the line each one builds.
pub(crate) async fn in_assembly_by_line(
    db: &Database,
    scope: Scope,
    order: Uuid,
) -> Result<Assembling> {
    let mut assembling = Assembling::default();
    for record in of_order(db, scope, order).await? {
        let id = Uuid::parse_str(&record.key.assembly_order_id).map_err(|_| inconsistent())?;
        assembling.line_of.insert(id, record.line_id);
        let sum: &mut i32 = assembling.open.entry(record.line_id).or_default();
        *sum = sum.checked_add(record.open()).ok_or_else(inconsistent)?;
    }
    Ok(assembling)
}

/// Serial numbers assembled for the lines of `order`, oldest first, per line.
pub(crate) async fn serial_numbers_by_line(
    db: &Database,
    scope: Scope,
    order: Uuid,
) -> Result<HashMap<Uuid, Vec<String>>> {
    let records: Vec<Record> = records(db)
        .find(doc! {
            "_id.tenantId": scope.tenant.to_string(),
            "_id.organizationId": scope.organization.to_string(),
            "salesOrderId": order.to_string(),
            "completions.serialNumbers.0": {"$exists": true},
        })
        .sort(doc! {"createdAt": 1})
        .limit(MAX_PER_LINE * 25)
        .await?
        .try_collect()
        .await?;
    let mut lines: HashMap<Uuid, Vec<String>> = HashMap::new();
    for record in records {
        let numbers = lines.entry(record.line_id).or_default();
        for done in &record.completions {
            numbers.extend(record.still_built(done).cloned());
        }
    }
    Ok(lines)
}

/// Marks the open assembly orders of a cancelled Sales order cancelled, in the transaction that
/// releases the order's reservations; the caller releases their component rows with it.
pub(crate) async fn cancel_with_order(
    session: &mut ClientSession,
    db: &Database,
    (tenant, organization): (&str, &str),
    order: Uuid,
) -> Result<()> {
    records(db)
        .update_many(
            doc! {
                "_id.tenantId": tenant, "_id.organizationId": organization,
                "salesOrderId": order.to_string(), "cancelledAt": {"$exists": false},
                "$expr": {"$lt": ["$completed", "$quantity"]},
            },
            doc! {"$set": {"cancelledAt": DateTime::now()}},
        )
        .session(session)
        .await?;
    Ok(())
}

pub(crate) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    router
        .route(LIST, get(states))
        .route(
            PATH,
            get(read)
                .put(reserve)
                .layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route(
            COMPLETIONS,
            post(complete).layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route(
            UNITS,
            post(start_unit).layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route(
            QUANTITY,
            put(lower).layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route(LATE_PARTS, post(late_parts))
        .route(
            take_back::PATH,
            post(take_back::take_back).layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
}

fn id(value: &str) -> std::result::Result<Uuid, StatusCode> {
    Uuid::try_parse(value)
        .ok()
        .filter(|id| !id.is_nil() && id.hyphenated().to_string() == value)
        .ok_or(StatusCode::BAD_REQUEST)
}

/// An answer that is not the resource; boxed, so handler results stay small.
struct Refusal(Box<Response>);

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        *self.0
    }
}

fn refuse(answer: impl IntoResponse) -> Refusal {
    Refusal(Box::new(answer.into_response()))
}

fn refusal(error: &Error) -> Refusal {
    match error.get_custom::<Rejected>() {
        Some(Rejected::NotFound) => refuse(
            Problem::new(StatusCode::NOT_FOUND)
                .with_detail("No such assembly order or confirmed Sales order line"),
        ),
        Some(Rejected::Conflict(code, detail)) => {
            let status = StatusCode::CONFLICT;
            refuse(problem(status, detail, "reason", (*code).into()))
        }
        Some(Rejected::Short(detail, missing)) => {
            let missing = missing
                .iter()
                .map(|(sku, quantity)| {
                    // Pieces stay the whole number they were before articles could be measured.
                    let quantity = match counted(quantity, i32::MAX) {
                        Some(pieces) => pieces.into(),
                        None => serde_json::json!(quantity),
                    };
                    serde_json::json!({"sku": sku, "quantity": quantity})
                })
                .collect::<Vec<_>>();
            let status = StatusCode::CONFLICT;
            refuse(problem(status, detail, "missing", missing.into()))
        }
        Some(Rejected::Left(detail, pieces)) => {
            let status = StatusCode::CONFLICT;
            refuse(problem(status, detail, "pieces_left", (*pieces).into()))
        }
        Some(Rejected::Invalid(code, detail)) => {
            let status = StatusCode::UNPROCESSABLE_ENTITY;
            refuse(problem(status, detail, "reason", (*code).into()))
        }
        _ => match stock_admission::refusal(error) {
            Some(detail) => refuse(crate::refusal::other_unit(detail)),
            None => refuse(shipment_status(error)),
        },
    }
}

/// A problem with one structured fact next to its detail, so a client need not parse text.
fn problem(status: StatusCode, detail: &str, name: &str, fact: serde_json::Value) -> Response {
    let body = serde_json::json!({
        "type": nabs_owner_http::problem::ABOUT_BLANK,
        "title": status.canonical_reason().unwrap_or("Refused"),
        "status": status.as_u16(),
        "detail": detail,
        name: fact,
    });
    (
        status,
        [(header::CONTENT_TYPE, "application/problem+json")],
        Json(body),
    )
        .into_response()
}

fn shipment_status(error: &Error) -> StatusCode {
    match error.get_custom::<shipment::Rejected>() {
        Some(_) => StatusCode::CONFLICT,
        None => StatusCode::SERVICE_UNAVAILABLE,
    }
}

fn invalid(detail: String) -> Refusal {
    refuse(Problem::new(StatusCode::UNPROCESSABLE_ENTITY).with_detail(&detail))
}

async fn bounded<T>(operation: impl Future<Output = Result<T>>) -> std::result::Result<T, Refusal> {
    match tokio::time::timeout(DB_TIME, operation).await {
        Err(_) => Err(refuse(StatusCode::SERVICE_UNAVAILABLE)),
        Ok(Err(error)) => Err(refusal(&error)),
        Ok(Ok(value)) => Ok(value),
    }
}

async fn read(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(assembly): Path<String>,
) -> std::result::Result<Json<AssemblyView>, Refusal> {
    let scope = authorize(&state.auth, &headers, READ).map_err(refuse)?;
    let assembly = id(&assembly).map_err(refuse)?;
    let db = &state.db;
    let mut found = bounded(async {
        let record = records(db)
            .find_one(doc! {"_id": Key::new(scope, assembly).bson()?})
            .await?
            .ok_or_else(|| reject(Rejected::NotFound))?;
        view(db, scope, &record).await
    })
    .await?;
    // Only a hint for people; the start of a file asks again.
    found.serial_numbered =
        shipment::articles::serial_numbered(&headers, scope, BTreeSet::from([found.sku.clone()]))
            .await
            .is_ok_and(|skus| !skus.is_empty());
    Ok(Json(found))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatesQuery {
    ids: String,
}

/// How many of the open pieces the reserved components suffice for, per open assembly order.
async fn buildable(db: &Database, scope: Scope, found: &[Record]) -> Result<HashMap<String, i32>> {
    let open = || found.iter().filter(|record| record.open() > 0);
    let keys: Vec<Document> = open()
        .flat_map(|record| {
            (record.components.iter()).map(|own| component_row_key(scope, record, own.line_id))
        })
        .collect();
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<Document> = preview::reservations(db)
        .find(doc! {"_id": {"$in": keys}})
        .await?
        .try_collect()
        .await?;
    let mut reserved = HashMap::with_capacity(rows.len());
    for row in &rows {
        let key = row.get_document("_id").map_err(|_| inconsistent())?;
        reserved.insert(
            key.to_string(),
            OpenLine::of(row).map_or(0, |line| line.reserved),
        );
    }
    Ok(open()
        .map(|record| {
            let pieces = record.components.iter().map(|own| {
                let key = component_row_key(scope, record, own.line_id).to_string();
                reserved.get(&key).copied().unwrap_or(0) / own.per_unit.max(1)
            });
            let most = pieces.min().unwrap_or(0).clamp(0, record.open());
            (record.key.assembly_order_id.clone(), most)
        })
        .collect())
}

/// The state of each named assembly order: `open`, `completed` or `cancelled`, and for an open
/// one how many pieces can be built now. Unknown IDs are left out.
async fn states(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Query(query): Query<StatesQuery>,
) -> std::result::Result<Json<serde_json::Value>, Refusal> {
    let scope = authorize(&state.auth, &headers, ASSEMBLY_READ)
        .or_else(|_| authorize(&state.auth, &headers, READ))
        .map_err(refuse)?;
    let ids = query
        .ids
        .split(',')
        .map(id)
        .collect::<std::result::Result<BTreeSet<_>, _>>()
        .map_err(refuse)?;
    if ids.len() > MAX_STATES {
        return Err(refuse(StatusCode::BAD_REQUEST));
    }
    let keys = ids
        .iter()
        .map(|assembly| Key::new(scope, *assembly).bson())
        .collect::<Result<Vec<_>>>()
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE))?;
    let (found, buildable) = bounded(async {
        let found: Vec<Record> = records(&state.db)
            .find(doc! {"_id": {"$in": keys}})
            .await?
            .try_collect()
            .await?;
        let buildable = buildable(&state.db, scope, &found).await?;
        Ok((found, buildable))
    })
    .await?;
    let items = found
        .iter()
        .map(|record| {
            let id = &record.key.assembly_order_id;
            let mut item = serde_json::json!({"assembly_order_id": id, "state": record.state()});
            if let Some(pieces) = buildable.get(id) {
                item["buildable"] = (*pieces).into();
            }
            item
        })
        .collect::<Vec<_>>();
    Ok(Json(serde_json::json!({"items": items})))
}

async fn reserve(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(assembly): Path<String>,
    payload: std::result::Result<Json<ReserveBody>, JsonRejection>,
) -> std::result::Result<(StatusCode, Json<AssemblyView>), Refusal> {
    authorize(&state.auth, &headers, READ).map_err(refuse)?;
    let scope = authorize(&state.auth, &headers, CREATE).map_err(refuse)?;
    let assembly = id(&assembly).map_err(refuse)?;
    let Json(body) = payload.map_err(|_| refuse(StatusCode::BAD_REQUEST))?;
    let command = body.validate().map_err(invalid)?;
    let db = &state.db;
    let (record, created) = bounded(stock_admission::transaction(
        db,
        (db, (scope, assembly, &command)),
        |session, (db, command)| reserve_once(session, db, *command).boxed(),
    ))
    .await?;
    let view = bounded(view(db, scope, &record)).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(view)))
}

async fn complete(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(assembly): Path<String>,
    payload: std::result::Result<Json<CompleteBody>, JsonRejection>,
) -> std::result::Result<(StatusCode, Json<AssemblyView>), Refusal> {
    authorize(&state.auth, &headers, READ).map_err(refuse)?;
    let scope = authorize(&state.auth, &headers, COMPLETE).map_err(refuse)?;
    let assembly = id(&assembly).map_err(refuse)?;
    let Json(body) = payload.map_err(|_| refuse(StatusCode::BAD_REQUEST))?;
    let command = body.validate().map_err(invalid)?;
    let db = &state.db;
    let record = bounded(async {
        records(db)
            .find_one(doc! {"_id": Key::new(scope, assembly).bson()?})
            .await?
            .ok_or_else(|| reject(Rejected::NotFound))
    })
    .await?;
    // Ask Master Data before the transaction whether the article ships with serial numbers.
    let numbered =
        shipment::articles::serial_numbered(&headers, scope, BTreeSet::from([record.sku.clone()]))
            .await
            .map_err(refuse)?
            .contains(&record.sku);
    // Stock from before versions counts as the first one, which only Master Data knows.
    let initial = if record
        .article_version
        .as_ref()
        .is_some_and(|version| version.label != INITIAL)
    {
        releases::initial(
            &headers,
            (scope.tenant, scope.organization),
            std::slice::from_ref(&record.sku),
        )
        .await
        .map_err(refuse)?
        .remove(&record.sku)
        .and_then(|version| bson::from_document::<ArticleVersion>(version).ok())
    } else {
        None
    };
    if numbered && command.serial_numbers.is_empty() {
        bounded(counter(db, scope, &record.sku)).await?;
    }
    let (record, created) = bounded(stock_admission::transaction(
        db,
        (db, (scope, assembly, &command, numbered), initial.as_ref()),
        |session, (db, command, initial)| complete_once(session, db, *command, *initial).boxed(),
    ))
    .await?;
    let view = bounded(view(db, scope, &record)).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(view)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LowerBody {
    quantity: Quantity,
}

async fn lower(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(assembly): Path<String>,
    payload: std::result::Result<Json<LowerBody>, JsonRejection>,
) -> std::result::Result<Json<AssemblyView>, Refusal> {
    authorize(&state.auth, &headers, READ).map_err(refuse)?;
    let scope = authorize(&state.auth, &headers, CREATE).map_err(refuse)?;
    let assembly = id(&assembly).map_err(refuse)?;
    let Json(body) = payload.map_err(|_| refuse(StatusCode::BAD_REQUEST))?;
    let quantity = if pieces(0).as_ref() == Some(&body.quantity) {
        0
    } else {
        counted(&body.quantity, MAX_PIECES)
            .ok_or_else(|| invalid("The quantity must be whole pieces in the count unit".into()))?
    };
    let db = &state.db;
    let record = bounded(stock_admission::transaction(
        db,
        (db, (scope, assembly, quantity)),
        |session, (db, command)| lower_once(session, db, *command).boxed(),
    ))
    .await?;
    bounded(view(db, scope, &record)).await.map(Json)
}

/// Creates the counter outside the transaction so concurrent first numbers share it.
async fn counter(db: &Database, scope: Scope, sku: &str) -> Result<()> {
    db.collection::<Document>(SEQUENCES)
        .update_one(
            doc! {"_id": sequence_key(scope, sku)},
            doc! {"$setOnInsert": {"last": 0_i64}},
        )
        .upsert(true)
        .await
        .map(|_| ())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartBody {
    instance_id: Uuid,
    #[serde(default)]
    serial_number: Option<String>,
}

/// The product file of a unit starts with its assembly; without a number it gets the next one.
async fn start_unit(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(assembly): Path<String>,
    payload: std::result::Result<Json<StartBody>, JsonRejection>,
) -> std::result::Result<(StatusCode, Json<AssemblyView>), Refusal> {
    authorize(&state.auth, &headers, READ).map_err(refuse)?;
    let scope = authorize(&state.auth, &headers, COMPLETE).map_err(refuse)?;
    let assembly = id(&assembly).map_err(refuse)?;
    let Json(body) = payload.map_err(|_| refuse(StatusCode::BAD_REQUEST))?;
    if body.instance_id.is_nil() {
        return Err(invalid("A unit needs an ID".into()));
    }
    let serial = body
        .serial_number
        .map(|value| {
            shipment::serial_number(&value)
                .ok_or_else(|| invalid("A serial number is 1 to 64 characters".into()))
        })
        .transpose()?;
    let start = Start {
        instance: body.instance_id,
        serial,
    };
    let db = &state.db;
    let sku = bounded(async {
        records(db)
            .find_one(doc! {"_id": Key::new(scope, assembly).bson()?})
            .await?
            .map(|record| record.sku)
            .ok_or_else(|| reject(Rejected::NotFound))
    })
    .await?;
    let numbered =
        shipment::articles::serial_numbered(&headers, scope, BTreeSet::from([sku.clone()]))
            .await
            .map_err(refuse)?;
    if !numbered.contains(&sku) {
        return Err(invalid("This article has no serial numbers".into()));
    }
    bounded(counter(db, scope, &sku)).await?;
    let (record, created) = bounded(stock_admission::transaction(
        db,
        (db, (scope, assembly, &start)),
        |session, (db, command)| start_once(session, db, *command).boxed(),
    ))
    .await?;
    let view = bounded(view(db, scope, &record)).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(view)))
}

/// The missing parts of finished pieces are fitted now: one step, no body.
async fn late_parts(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(assembly): Path<String>,
) -> std::result::Result<Json<AssemblyView>, Refusal> {
    authorize(&state.auth, &headers, READ).map_err(refuse)?;
    let scope = authorize(&state.auth, &headers, COMPLETE).map_err(refuse)?;
    let assembly = id(&assembly).map_err(refuse)?;
    let db = &state.db;
    let record = bounded(stock_admission::transaction(
        db,
        (db, (scope, assembly)),
        |session, (db, order)| fit_late_parts(session, db, *order).boxed(),
    ))
    .await?;
    bounded(view(db, scope, &record)).await.map(Json)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    fn reserve(components: serde_json::Value) -> std::result::Result<Reserve, String> {
        serde_json::from_value::<ReserveBody>(json!({
            "sales_order_id": Uuid::from_u128(1), "line_id": Uuid::from_u128(2),
            "quantity": {"value": "2", "unit": "EA"}, "components": components,
        }))
        .map_err(|error| error.to_string())?
        .validate()
    }

    /// Reserves the components for all pieces of an order line and answers as the API does.
    pub(crate) async fn reserved(
        db: &Database,
        (scope, assembly): (Scope, Uuid),
        (order, line): (Uuid, Uuid),
        quantity: i32,
        components: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let wanted = serde_json::from_value::<ReserveBody>(json!({
            "sales_order_id": order, "line_id": line,
            "quantity": {"value": quantity.to_string(), "unit": "EA"}, "components": components,
        }));
        let wanted = wanted.unwrap().validate().unwrap();
        let (record, _) =
            stock_admission::transaction(db, (db, scope, assembly, &wanted), |session, ctx| {
                reserve_once(session, ctx.0, (ctx.1, ctx.2, ctx.3)).boxed()
            })
            .await?;
        Ok(json!(view(db, scope, &record).await?))
    }

    /// Completes pieces of a reserved assembly and answers as the API does.
    pub(crate) async fn completed(
        db: &Database,
        (scope, assembly): (Scope, Uuid),
        quantity: i32,
    ) -> Result<serde_json::Value> {
        let complete = Complete {
            command_id: Uuid::new_v4(),
            quantity,
            serial_numbers: Vec::new(),
            parts_later: false,
        };
        let (record, _) =
            stock_admission::transaction(db, (db, scope, assembly, &complete), |session, ctx| {
                complete_once(session, ctx.0, (ctx.1, ctx.2, ctx.3, false), None).boxed()
            })
            .await?;
        Ok(json!(view(db, scope, &record).await?))
    }

    /// Reports pieces as the API takes them, or takes a report back; answers as the API does.
    pub(crate) async fn sent(
        db: &Database,
        (scope, assembly): (Scope, Uuid),
        numbered: bool,
        body: serde_json::Value,
    ) -> Result<(serde_json::Value, bool)> {
        let (record, new) = if body.get("completion_id").is_some() {
            let body = serde_json::from_value::<take_back::Body>(body).unwrap();
            let command = body.validate().unwrap();
            stock_admission::transaction(db, (db, scope, assembly, &command), |session, ctx| {
                take_back::take_back_once(session, ctx.0, (ctx.1, ctx.2, ctx.3)).boxed()
            })
            .await?
        } else {
            let body = serde_json::from_value::<CompleteBody>(body).unwrap();
            let command = body.validate().unwrap();
            if numbered {
                let sku = view_sku(db, scope, assembly).await?;
                counter(db, scope, &sku).await?;
            }
            let ctx = (db, scope, assembly, &command, numbered);
            stock_admission::transaction(db, ctx, |session, ctx| {
                complete_once(session, ctx.0, (ctx.1, ctx.2, ctx.3, ctx.4), None).boxed()
            })
            .await?
        };
        Ok((json!(view(db, scope, &record).await?), new))
    }

    async fn view_sku(db: &Database, scope: Scope, assembly: Uuid) -> Result<String> {
        let key = doc! {"_id": Key::new(scope, assembly).bson()?};
        Ok(records(db).find_one(key).await?.unwrap().sku)
    }

    pub(crate) async fn late_parts_fitted(
        db: &Database,
        assembly: (Scope, Uuid),
    ) -> Result<serde_json::Value> {
        let record = stock_admission::transaction(db, (db, assembly), |session, ctx| {
            fit_late_parts(session, ctx.0, ctx.1).boxed()
        })
        .await?;
        Ok(json!(view(db, assembly.0, &record).await?))
    }

    /// The stable code of a refusal.
    pub(crate) fn refused(error: &Error) -> &'static str {
        match error.get_custom::<Rejected>() {
            Some(Rejected::Conflict(code, _) | Rejected::Invalid(code, _)) => code,
            Some(Rejected::Left(..)) => "pieces_left",
            other => panic!("{other:?} {error}"),
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable MongoDB replica set"]
    async fn mongo_a_machine_is_finished_without_its_line_and_before_its_last_part() {
        use crate::consumer::{FactLine, Intent, OrderFact};
        let client = mongodb::Client::with_uri_str(
            std::env::var("INVENTORY_RECEIPT_TEST_MONGO_URI").unwrap(),
        )
        .await
        .unwrap();
        let db = client.default_database().unwrap();
        let scope = Scope {
            actor: Uuid::new_v4(),
            tenant: Uuid::new_v4(),
            organization: Uuid::new_v4(),
        };
        let warehouse = preview::Warehouse {
            tenant: scope.tenant,
            organization: scope.organization,
            id: Uuid::new_v4(),
        };
        let balances = db.collection::<Document>("balances");
        let (part, machine) = (
            warehouse.stock_key("PRT-1", None),
            warehouse.stock_key("MCH-1", None),
        );
        balances
            .insert_one(doc! {
                "_id": &part, "available": 1, "expected": 0, "onHand": 1, "schemaVersion": 1,
            })
            .await
            .unwrap();
        // The line the assembly order builds for, and one that stays on the order.
        let (built, kept) = (Uuid::from_u128(2), Uuid::from_u128(3));
        let mut fact = OrderFact {
            message_id: Uuid::new_v4(),
            correlation_id: Uuid::new_v4(),
            order_id: Uuid::from_u128(1),
            customer_id: None,
            revision: 2,
            intent: Intent::Confirmed,
            lines: [(built, "MCH-1"), (kept, "MCH-2")]
                .map(|(line_id, sku)| FactLine {
                    line_id,
                    sku: sku.into(),
                    product_revision: None,
                    article_version: None,
                    requested: 2,
                })
                .into(),
            whole_order: true,
            delivery_date: None,
        };
        sales_order::apply(&db, warehouse, &fact).await.unwrap();
        let wanted = reserve(json!([{"sku": "PRT-1", "quantity": {"value": "2", "unit": "EA"}}]));
        let (id, wanted) = (Uuid::from_u128(12), wanted.unwrap());
        stock_admission::transaction(&db, (&db, scope, id, &wanted), |session, ctx| {
            reserve_once(session, ctx.0, (ctx.1, ctx.2, ctx.3)).boxed()
        })
        .await
        .unwrap();
        fact.message_id = Uuid::new_v4();
        fact.revision = 3;
        fact.intent = Intent::Changed;
        fact.lines.remove(0);
        sales_order::apply(&db, warehouse, &fact).await.unwrap();

        let mut complete = Complete {
            command_id: Uuid::new_v4(),
            quantity: 2,
            serial_numbers: Vec::new(),
            parts_later: false,
        };
        // Without a word the missing part refuses the completion; with one the machines are done.
        let refused =
            stock_admission::transaction(&db, (&db, scope, id, &complete), |session, ctx| {
                complete_once(session, ctx.0, (ctx.1, ctx.2, ctx.3, false), None).boxed()
            })
            .await
            .unwrap_err();
        assert!(matches!(
            refused.get_custom::<Rejected>(),
            Some(Rejected::Short(_, missing))
                if *missing == [("PRT-1".to_owned(), pieces(1).unwrap())]
        ));
        // One of the two pieces has its part.
        let found = records(&db).find_one(doc! {}).await.unwrap().unwrap();
        let ready = buildable(&db, scope, std::slice::from_ref(&found)).await;
        assert_eq!(ready.unwrap()[&id.to_string()], 1);
        complete.parts_later = true;
        let (record, _) =
            stock_admission::transaction(&db, (&db, scope, id, &complete), |session, ctx| {
                complete_once(session, ctx.0, (ctx.1, ctx.2, ctx.3, false), None).boxed()
            })
            .await
            .unwrap();
        assert_eq!(record.state(), "completed");
        let stock = |key: Document| balances.find_one(doc! {"_id": key});
        let machines = stock(machine).await.unwrap().unwrap();
        assert_eq!(
            (machines.get_i32("onHand"), machines.get_i32("available")),
            (Ok(2), Ok(2))
        );
        assert_eq!(
            stock(part.clone())
                .await
                .unwrap()
                .unwrap()
                .get_i32("onHand"),
            Ok(0)
        );
        let figures = async || {
            let seen = view(&db, scope, &record)
                .await
                .unwrap()
                .components
                .remove(0);
            [seen.late, seen.outstanding, seen.consumed].map(|n| n.value.to_string())
        };
        assert_eq!(figures().await, ["1", "1", "1"]);

        // The part arrives: goods receipt reserves it, one step fits it, a second does nothing.
        let row = component_row_key(scope, &record, record.components[0].line_id);
        balances
            .update_one(doc! {"_id": &part}, doc! {"$inc": {"onHand": 1}})
            .await
            .unwrap();
        preview::reservations(&db)
            .update_one(
                doc! {"_id": row},
                doc! {"$set": {"reserved": 1, "outstanding": 0}},
            )
            .await
            .unwrap();
        for _ in 0..2 {
            stock_admission::transaction(&db, (&db, scope, id), |session, ctx| {
                fit_late_parts(session, ctx.0, (ctx.1, ctx.2)).boxed()
            })
            .await
            .unwrap();
            assert_eq!(figures().await, ["0", "0", "2"]);
        }
        assert_eq!(stock(part).await.unwrap().unwrap().get_i32("onHand"), Ok(0));
    }

    #[tokio::test]
    #[ignore = "requires a disposable MongoDB replica set"]
    async fn mongo_automatic_serial_numbers_skip_the_ones_in_use() {
        let client = mongodb::Client::with_uri_str(
            std::env::var("INVENTORY_RECEIPT_TEST_MONGO_URI").unwrap(),
        )
        .await
        .unwrap();
        let db = client.default_database().unwrap();
        let scope = Scope {
            actor: Uuid::new_v4(),
            tenant: Uuid::new_v4(),
            organization: Uuid::new_v4(),
        };
        let row = |collection: &str, document: Document| {
            let rows = db.collection::<Document>(collection);
            async move { rows.insert_one(document).await.unwrap() }
        };
        row(
            SEQUENCES,
            doc! {"_id": sequence_key(scope, "MCH-1"), "last": 0_i64},
        )
        .await;
        // One typed in at an earlier completion, one shipped from purchased stock.
        for serial in ["MCH-1-000002", "MCH-1-000003"] {
            row(
                shipment::SERIAL_NUMBERS,
                doc! {"_id": shipment::serial_key(scope, "MCH-1", serial), "instanceId": serial},
            )
            .await;
        }
        let mut session = client.start_session().await.unwrap();
        let mut numbers = async |quantity| {
            next_numbers(&mut session, &db, scope, "MCH-1", quantity)
                .await
                .unwrap()
        };
        assert_eq!(numbers(2).await, ["MCH-1-000001", "MCH-1-000004"]);
        assert_eq!(numbers(1).await, ["MCH-1-000005"]);
    }

    #[test]
    fn components_are_whole_pieces_per_assembled_unit() {
        let reserved = reserve(json!([
            {"sku": "PRT-1", "quantity": {"value": "4", "unit": "EA"}},
            {"sku": "SUB-1", "product_revision": "A", "quantity": {"value": "2", "unit": "EA"}},
        ]))
        .unwrap();
        assert_eq!(reserved.quantity, 2);
        assert_eq!(
            reserved
                .components
                .iter()
                .map(|c| (c.sku.as_str(), c.product_revision.as_deref(), c.per_unit))
                .collect::<Vec<_>>(),
            [("PRT-1", None, 2), ("SUB-1", Some("A"), 1)]
        );
        let cable = json!([{"sku": "PRT-1", "quantity": {"value": "4.7", "unit": "M"}}]);
        let cable = reserve(cable).unwrap().components.remove(0);
        assert_eq!((cable.per_unit, cable.unit.as_str()), (2350, "M"));
        for bad in [
            json!([]),
            json!([{"sku": "PRT-1", "quantity": {"value": "3", "unit": "EA"}}]),
            json!([{"sku": "PRT-1", "quantity": {"value": "4.001", "unit": "KG"}}]),
            json!([{"sku": "PRT-1", "assembled": true, "quantity": {"value": "4", "unit": "KG"}}]),
            json!([{"sku": "PRT-1", "product_revision": "A", "quantity": {"value": "4", "unit": "KG"}}]),
            json!([{"sku": "PRT-1", "quantity": {"value": "0", "unit": "EA"}}]),
            json!([{"sku": "PRT-1", "quantity": {"value": "2", "unit": "EA"}},
                   {"sku": "PRT-1", "quantity": {"value": "2", "unit": "EA"}}]),
            json!([{"sku": "PRT-1", "product_revision": "", "quantity": {"value": "2", "unit": "EA"}}]),
        ] {
            assert!(reserve(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_completion_names_whole_pieces_and_each_serial_number_once() {
        let parse = |body: serde_json::Value| {
            serde_json::from_value::<CompleteBody>(body)
                .map_err(|error| error.to_string())
                .and_then(CompleteBody::validate)
        };
        let id = Uuid::from_u128(5);
        let ok = parse(
            json!({"command_id": id, "quantity": {"value": "2", "unit": "EA"},
            "serial_numbers": [" M-1 ", "M-2"]}),
        )
        .unwrap();
        assert_eq!(
            (ok.quantity, ok.serial_numbers),
            (2, vec!["M-1".into(), "M-2".into()])
        );
        assert!(
            parse(json!({"command_id": id, "quantity": {"value": "1", "unit": "EA"}}))
                .unwrap()
                .serial_numbers
                .is_empty()
        );
        for bad in [
            json!({"command_id": Uuid::nil(), "quantity": {"value": "1", "unit": "EA"}}),
            json!({"command_id": id, "quantity": {"value": "1.5", "unit": "EA"}}),
            json!({"command_id": id, "quantity": {"value": "2", "unit": "EA"}, "serial_numbers": ["M-1", "M-1 "]}),
            json!({"command_id": id, "quantity": {"value": "1", "unit": "EA"}, "serial_numbers": [""]}),
            json!({"command_id": id, "quantity": {"value": "1", "unit": "EA"}, "warehouse_id": id}),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn shortages_and_what_is_left_are_structured_facts() {
        use http_body_util::BodyExt;
        let error = reject(Rejected::Short(
            "Not enough components reserved for 2 pieces: missing 3 SCREW-1".into(),
            vec![
                ("SCREW-1".into(), pieces(3).unwrap()),
                ("CABLE-1".into(), Quantity::parse("2.35", "M").unwrap()),
            ],
        ));
        let response = refusal(&error).into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            json["missing"],
            serde_json::json!([
                {"sku": "SCREW-1", "quantity": 3},
                {"sku": "CABLE-1", "quantity": {"value": "2.35", "unit": "M"}},
            ])
        );
        assert_eq!(json["status"], 409);
        let error = reject(Rejected::Left("Only 1 of 2 pieces are left".into(), 1));
        let bytes = refusal(&error)
            .into_response()
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["pieces_left"], 1);
        assert_eq!(json["detail"], "Only 1 of 2 pieces are left");
    }
}
