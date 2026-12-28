//! Opening stock and stock counts from one spreadsheet.
//!
//! Uploading a file (`POST /v1/inventory/stock-imports`, CSV or XLSX with the columns `sku`,
//! `quantity`, optionally `product_revision`, `unit`, `location` and `reason`) only checks it: every row is
//! previewed as a stock correction (see `stock_correction`) and kept with its result, and no
//! stock changes. A first stock is only accepted for an article Master Data knows. Applying the import books every row that differs as one correction, guarded
//! by the stock the check saw: a row whose stock moved since the check is reported and not
//! booked. Bad rows do not block good ones. Each row carries its correction ID from the check,
//! so applying again, or after an interruption, books nothing twice.
//! A named location is the shelf the article lies on: one the warehouse does not have yet is
//! created, and what a booked row leaves on no shelf goes there.
//! Without a unit a row counts in the one the article is already kept in, else in pieces.
use crate::{
    order_receipt::http::valid_revision,
    preview::{Warehouse, Warehouses},
    query::{Inventory, authorize},
    shipment::articles::{self, Known},
    stock_admission,
    stock_correction::{self, Command, Outcome, Rejected, Request},
    stock_unit,
    values::{amount, count_unit, is_pieces, most, pieces_unit, read_steps, valid_unit},
    warehouse::shelf::{self, Place, Planned},
};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use mongodb::{
    Collection, Database,
    bson::{self, DateTime, doc},
};
use nabs_owner_http::problem::Problem;
use nabs_spreadsheet::{self as table, Unreadable};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use uuid::Uuid;

const CORRECT: &str = "inventory.stock-correction.write";
/// Whoever may not put goods away or add shelves has the locations of a file ignored.
const SHELVE: [&str; 2] = [
    "inventory.warehouse-stock.place",
    "inventory.warehouse.write",
];
const PATH: &str = "/v1/inventory/stock-imports";
const MAX_FILE_BYTES: usize = 1024 * 1024;
/// As many as an article import takes: both may come from one file.
const MAX_ROWS: usize = 2000;
const MAX_REASON_CHARS: usize = 200;
/// At most this many rows answer `only=errors`; the counts still tell all.
const MAX_ERROR_ROWS: usize = 100;
/// Checking or booking every row of a large file takes longer than one command.
const DB_TIME: Duration = Duration::from_secs(50);
const COLUMNS: [&str; 6] = [
    "sku",
    "product_revision",
    "quantity",
    "unit",
    "location",
    "reason",
];

pub(crate) fn routes(router: Router<Inventory>, warehouses: Warehouses) -> Router<Inventory> {
    let imports = Router::new()
        .route(
            PATH,
            post(check).layer(DefaultBodyLimit::max(MAX_FILE_BYTES)),
        )
        .route(&format!("{PATH}/{{import_id}}"), get(find))
        .route(&format!("{PATH}/{{import_id}}/apply"), post(apply))
        .route_layer(Extension(warehouses));
    router.merge(imports)
}

fn problem(status: StatusCode, detail: &str) -> Response {
    Problem::new(status).with_detail(detail).into_response()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    /// Check: the first stock of an article (opening stock).
    New,
    /// Check: the count differs from the stock Inventory keeps.
    Changed,
    Unchanged,
    Error,
    /// Apply: booked as one stock correction.
    Booked,
}

/// One row and what the check, or the apply, made of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Report {
    row: u32,
    /// The SKU; empty when the row has none.
    key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    product_revision: Option<String>,
    status: Status,
    /// All quantities of the row are steps of this unit.
    #[serde(default = "pieces_unit", skip_serializing_if = "is_pieces")]
    unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    counted: Option<i32>,
    /// The quantity of the article in all its rows, when it is counted on several shelves. Its
    /// rows share one correction ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_total: Option<i32>,
    /// Order lines that give reserved pieces back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    withdrawals: Vec<Withdrawal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// The shelf the pieces go to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    location: Option<Place>,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "optional_id")]
    correction_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    errors: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Withdrawal {
    #[serde(with = "uuid::serde::hyphenated")]
    sales_order_id: Uuid,
    quantity: i32,
    #[serde(default = "pieces_unit", skip_serializing_if = "is_pieces")]
    unit: String,
}

/// Pieces as a whole number, a measured quantity with its unit.
fn quantity_view(steps: i32, unit: &str) -> serde_json::Value {
    if is_pieces(unit) {
        steps.into()
    } else {
        serde_json::json!(amount(steps, unit))
    }
}

impl Withdrawal {
    fn view(&self) -> serde_json::Value {
        serde_json::json!({
            "sales_order_id": self.sales_order_id,
            "quantity": quantity_view(self.quantity, &self.unit),
        })
    }
}

mod optional_id {
    use serde::{Deserialize, Deserializer, Serializer};
    use uuid::Uuid;

    pub fn serialize<S: Serializer>(id: &Option<Uuid>, output: S) -> Result<S::Ok, S::Error> {
        match id {
            Some(id) => output.serialize_str(&id.hyphenated().to_string()),
            None => output.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Uuid>, D::Error> {
        Option::<String>::deserialize(input)?
            .map(|id| Uuid::parse_str(&id).map_err(serde::de::Error::custom))
            .transpose()
    }
}

impl Report {
    fn error(row: u32, key: &str, errors: Vec<String>) -> Self {
        Self {
            row,
            key: key.to_owned(),
            product_revision: None,
            status: Status::Error,
            unit: pieces_unit(),
            expected: None,
            counted: None,
            article_total: None,
            withdrawals: Vec::new(),
            reason: None,
            location: None,
            correction_id: None,
            errors,
        }
    }

    fn view(&self) -> serde_json::Value {
        let mut view = serde_json::json!(self);
        for (name, steps) in [
            ("expected", self.expected),
            ("counted", self.counted),
            ("article_total", self.article_total),
        ] {
            if let Some(steps) = steps {
                view[name] = quantity_view(steps, &self.unit);
            }
        }
        if !self.withdrawals.is_empty() {
            view["withdrawals"] = self.withdrawals.iter().map(Withdrawal::view).collect();
        }
        view
    }
}

fn withdrawals(outcome: &Outcome) -> Vec<Withdrawal> {
    outcome
        .changes
        .iter()
        .filter(|change| change.quantity < 0)
        .map(|change| Withdrawal {
            sales_order_id: change.sales_order_id,
            quantity: -change.quantity,
            unit: outcome.unit.clone(),
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Checked,
    Applied,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportKey {
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    import_id: Uuid,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Import {
    #[serde(rename = "_id")]
    key: ImportKey,
    #[serde(with = "uuid::serde::hyphenated")]
    created_by: Uuid,
    created_at: DateTime,
    ignored_columns: Vec<String>,
    /// Rows without a quantity: nothing was counted, so nothing is booked.
    #[serde(default)]
    uncounted_rows: u32,
    check: Vec<Report>,
    phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied: Option<Applied>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Applied {
    applied_at: DateTime,
    #[serde(with = "uuid::serde::hyphenated")]
    applied_by: Uuid,
    rows: Vec<Report>,
}

fn counts(reports: &[Report]) -> BTreeMap<Status, usize> {
    let mut counts = BTreeMap::new();
    for report in reports {
        *counts.entry(report.status).or_default() += 1;
    }
    counts
}

fn counts_view(reports: &[Report], statuses: &[Status]) -> serde_json::Value {
    let counts = counts(reports);
    statuses
        .iter()
        .map(|status| {
            let name = serde_json::to_value(status)
                .ok()
                .and_then(|name| name.as_str().map(str::to_owned))
                .unwrap_or_default();
            (name, counts.get(status).copied().unwrap_or(0).into())
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// The Sales orders that would give reserved stock back, with how much each per unit, in the
/// order the rows name them; at most 100.
fn withdrawn(reports: &[Report]) -> Vec<Withdrawal> {
    let mut orders: Vec<Withdrawal> = Vec::new();
    for withdrawal in reports.iter().flat_map(|report| &report.withdrawals) {
        let known = orders.iter().position(|order| {
            order.sales_order_id == withdrawal.sales_order_id && order.unit == withdrawal.unit
        });
        match known {
            Some(index) => orders[index].quantity += withdrawal.quantity,
            None if orders.len() < MAX_ERROR_ROWS => orders.push(withdrawal.clone()),
            None => {}
        }
    }
    orders
}

const CHECKED: [Status; 4] = [
    Status::New,
    Status::Changed,
    Status::Unchanged,
    Status::Error,
];
const BOOKED: [Status; 3] = [Status::Booked, Status::Unchanged, Status::Error];

impl Import {
    fn view(&self, only_errors: bool) -> serde_json::Value {
        let rows = |rows: &[Report]| -> Vec<serde_json::Value> {
            if only_errors {
                rows.iter()
                    .filter(|row| row.status == Status::Error)
                    .take(MAX_ERROR_ROWS)
                    .map(Report::view)
                    .collect()
            } else {
                rows.iter().map(Report::view).collect()
            }
        };
        let time = |at: DateTime| at.try_to_rfc3339_string().unwrap_or_default();
        serde_json::json!({
            "id": self.key.import_id,
            "kind": "stock",
            "status": match self.phase {
                Phase::Checked => "checked",
                Phase::Applied => "applied",
            },
            "created_at": time(self.created_at),
            "created_by": self.created_by,
            "ignored_columns": self.ignored_columns,
            "uncounted_rows": self.uncounted_rows,
            "check": {
                "counts": counts_view(&self.check, &CHECKED),
                "withdrawals": withdrawn(&self.check).iter().map(Withdrawal::view).collect::<Vec<_>>(),
                "rows": rows(&self.check),
            },
            "result": self.applied.as_ref().map(|applied| serde_json::json!({
                "applied_at": time(applied.applied_at),
                "applied_by": applied.applied_by,
                "counts": counts_view(&applied.rows, &BOOKED),
                "rows": rows(&applied.rows),
            })),
        })
    }
}

fn imports(db: &Database) -> Collection<Import> {
    db.collection("stock_imports")
}

fn key(scope: nabs_identity::Scope, import_id: Uuid) -> Result<bson::Bson, StatusCode> {
    bson::to_bson(&ImportKey {
        tenant_id: scope.tenant,
        organization_id: scope.organization,
        import_id,
    })
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// A row with the cells of the known columns.
#[derive(Debug, PartialEq)]
struct Row {
    row: u32,
    cells: BTreeMap<&'static str, String>,
}

/// The column a heading means, by its name or as German spreadsheets call it.
fn column(heading: &str) -> Option<&'static str> {
    let heading = heading.trim().to_lowercase().replace([' ', '-'], "_");
    let name = match heading.trim_end_matches('.') {
        "artikelnummer" | "artikelnr" | "artikel_nr" | "article_no" | "article_number" => "sku",
        "counted" | "menge" | "bestand" | "anzahl" | "stock" => "quantity",
        "revision" | "materialrevision" => "product_revision",
        "grund" => "reason",
        "einheit" | "mengeneinheit" => "unit",
        "lagerplatz" | "platz" | "regal" | "shelf" | "bin" => "location",
        _ if vague(&heading).is_some() => return vague(&heading),
        other => other,
    };
    COLUMNS.into_iter().find(|known| *known == name)
}

/// What a heading means only while no other one says it better: "Nummer" beside
/// "Artikelnummer" is some other number, "Lagerort" beside "Lagerplatz" the warehouse.
fn vague(heading: &str) -> Option<&'static str> {
    match heading.trim().to_lowercase().trim_end_matches('.') {
        "nummer" | "number" => Some("sku"),
        "lagerort" => Some("location"),
        _ => None,
    }
}

fn names_columns(header: &[String]) -> bool {
    ["sku", "quantity"]
        .iter()
        .all(|name| header.iter().any(|heading| column(heading) == Some(name)))
}

/// What a file says about stock.
#[derive(Debug)]
struct Counted {
    ignored_columns: Vec<String>,
    /// An article list with a stock column leaves it empty for services and machines built to
    /// order; such a row counts nothing.
    uncounted_rows: u32,
    rows: Vec<Row>,
}

/// The rows of a file, or why it cannot be imported at all.
fn rows_of(table: table::Table, shelves: bool) -> Result<Counted, &'static str> {
    let mut known: BTreeMap<usize, &'static str> = BTreeMap::new();
    let mut ignored = Vec::new();
    for (index, heading) in table.header.iter().enumerate() {
        let better = |name| {
            let mut others = table.header.iter().filter(|other| vague(other).is_none());
            vague(heading).is_some() && others.any(|other| column(other) == Some(name))
        };
        match column(heading) {
            Some(column)
                if !known.values().any(|seen| *seen == column)
                    && !better(column)
                    && (shelves || column != "location") =>
            {
                known.insert(index, column);
            }
            _ if !heading.is_empty() => ignored.push(heading.clone()),
            _ => {}
        }
    }
    if !names_columns(&table.header) {
        return Err("The header row must name the columns sku and quantity");
    }
    if table.rows.is_empty() {
        return Err("The file has no rows below the header");
    }
    if table.rows.len() > MAX_ROWS {
        return Err("A file may hold at most 2000 rows");
    }
    let (rows, uncounted): (Vec<Row>, Vec<Row>) = table
        .rows
        .into_iter()
        .map(|(row, cells)| Row {
            row,
            cells: cells
                .into_iter()
                .enumerate()
                .filter(|(_, value)| !value.is_empty())
                .filter_map(|(index, value)| Some((*known.get(&index)?, value)))
                .collect(),
        })
        .partition(|row| row.cells.contains_key("quantity"));
    if rows.is_empty() {
        return Err("No row has a quantity");
    }
    Ok(Counted {
        ignored_columns: ignored,
        uncounted_rows: u32::try_from(uncounted.len()).unwrap_or(u32::MAX),
        rows,
    })
}

/// The code of a unit as people write it: `m` is `M`, `Stk.` the pieces.
fn unit_code(written: &str) -> String {
    let unit = written.trim().trim_end_matches('.').to_uppercase();
    match unit.as_str() {
        "STK" | "STÜCK" | "STCK" | "ST" | "PCS" | "PC" | "PIECE" | "PIECES" => pieces_unit(),
        _ => unit,
    }
}

/// Gives every row without a unit the one its article is kept in, if that is not pieces.
async fn name_units(
    db: &Database,
    warehouse: Warehouse,
    rows: &mut [Row],
) -> mongodb::error::Result<()> {
    let company = (warehouse.tenant, warehouse.organization);
    let without = rows.iter().filter(|row| !row.cells.contains_key("unit"));
    let skus = without.filter_map(|row| row.cells.get("sku").map(String::as_str));
    let units = stock_unit::of_all(db, company, skus.collect()).await?;
    for row in rows {
        if let Some(unit) = row.cells.get("sku").and_then(|sku| units.get(sku)) {
            row.cells.entry("unit").or_insert_with(|| unit.clone());
        }
    }
    Ok(())
}

/// The correction a valid row asks for, or what is wrong with it.
fn request(row: &Row) -> Result<(Request, bool), Vec<String>> {
    let cell = |column| row.cells.get(column).map(String::as_str);
    let mut errors = Vec::new();
    let sku = cell("sku").unwrap_or_default();
    if sku.is_empty() {
        errors.push("The SKU is missing".to_owned());
    } else if !nabs_article_code::is_valid(sku) {
        errors.push(format!("{sku} is not a valid SKU"));
    }
    let revision = cell("product_revision");
    if revision.is_some_and(|revision| !valid_revision(revision)) {
        errors.push("The product revision is not valid".to_owned());
    }
    let unit = cell("unit").map_or_else(pieces_unit, unit_code);
    let known_unit = valid_unit(&unit);
    if !known_unit {
        errors.push(format!(
            "{} is not a unit such as {}, KG or M",
            cell("unit").unwrap_or_default(),
            count_unit()
        ));
    }
    let counted = match cell("quantity") {
        None => {
            errors.push("The quantity is missing".to_owned());
            None
        }
        Some(text) => {
            let counted = read_steps(text, &unit);
            if counted.is_none() && known_unit {
                errors.push(if is_pieces(&unit) {
                    format!("The quantity {text} is not a whole number of pieces from 0 to 1000000")
                } else {
                    format!(
                        "The quantity {text} is not a number of {unit} from 0 to 1000000 with at most three decimals"
                    )
                });
            }
            counted
        }
    };
    let reason = cell("reason");
    if reason.is_some_and(|reason| reason.chars().count() > MAX_REASON_CHARS) {
        errors.push("The reason is longer than 200 characters".to_owned());
    }
    match counted {
        Some(counted) if errors.is_empty() => Ok((
            Request {
                sku: sku.to_owned(),
                version_id: None,
                product_revision: revision.map(str::to_owned),
                unit,
                counted,
                expected: None,
                reason: reason.unwrap_or_default().to_owned(),
            },
            reason.is_some(),
        )),
        _ => Err(errors),
    }
}

/// What a row counts: the article and its product revision.
fn article(row: &Row) -> (Option<&String>, Option<&String>) {
    (row.cells.get("sku"), row.cells.get("product_revision"))
}

/// What rows of one article count together: each names another shelf. `None` when nobody can say
/// which row is the stock.
fn on_shelves(rows: &[&Row]) -> Option<i32> {
    let mut shelves = BTreeSet::new();
    let mut total = 0i32;
    let mut unit = None;
    for row in rows {
        let shelf = row.cells.get("location")?.trim().to_lowercase();
        if !shelves.insert(shelf) {
            return None;
        }
        let request = request(row).ok()?.0;
        if *unit.get_or_insert_with(|| request.unit.clone()) != request.unit {
            return None;
        }
        total = total.checked_add(request.counted)?;
    }
    (total <= most(&unit?)).then_some(total)
}

/// Previews every row as a correction.
async fn check_rows(
    db: &Database,
    warehouse: Warehouse,
    rows: &[Row],
) -> mongodb::error::Result<Vec<Report>> {
    // Two rows of one article are its first stock on two shelves, or nobody can say which count
    // is the stock and neither row is booked.
    let mut same: BTreeMap<_, Vec<&Row>> = BTreeMap::new();
    for row in rows {
        same.entry(article(row)).or_default().push(row);
    }
    let mut shared: BTreeMap<_, (Uuid, String)> = BTreeMap::new();
    let mut reports = Vec::with_capacity(rows.len());
    for row in rows {
        let key = row.cells.get("sku").cloned().unwrap_or_default();
        let (request, named_reason) = match request(row) {
            Ok(request) => request,
            Err(errors) => {
                reports.push(Report::error(row.row, &key, errors));
                continue;
            }
        };
        let together = same.get(&article(row)).map_or(&[][..], Vec::as_slice);
        let other = together.iter().find(|other| other.row != row.row);
        let repeats = |other: &Row| {
            let error = format!("Repeats {key} of row {}", other.row);
            Report::error(row.row, &key, vec![error])
        };
        let article_total = other.and_then(|_| on_shelves(together));
        if let (Some(other), None) = (other, article_total) {
            reports.push(repeats(other));
            continue;
        }
        let outcome = match stock_correction::preview(
            db,
            warehouse,
            &request,
            article_total.unwrap_or(request.counted),
        )
        .await
        {
            Ok((outcome, _)) => outcome,
            Err(error) if error.get_custom::<Rejected>() == Some(&Rejected::VersionRequired) => {
                reports.push(Report::error(
                    row.row,
                    &key,
                    vec!["Count each article version separately".to_owned()],
                ));
                continue;
            }
            Err(error) if error.get_custom::<Rejected>() == Some(&Rejected::Conflict) => {
                reports.push(Report::error(
                    row.row,
                    &key,
                    vec![
                        "Reserved pieces held by warehouse work would have to be taken back"
                            .to_owned(),
                    ],
                ));
                continue;
            }
            Err(error) => match stock_admission::refusal(&error) {
                Some(reason) => {
                    reports.push(Report::error(row.row, &key, vec![reason.to_owned()]));
                    continue;
                }
                None => return Err(error),
            },
        };
        let status = match outcome.difference() {
            0 => Status::Unchanged,
            _ if outcome.expected == 0 => Status::New,
            _ => Status::Changed,
        };
        // Which shelf of an article already in stock lost or gained pieces is a count there.
        if let Some(other) = other.filter(|_| status == Status::Changed) {
            reports.push(repeats(other));
            continue;
        }
        let reason = if named_reason {
            request.reason
        } else if status == Status::New {
            "Opening stock".to_owned()
        } else {
            "Stock count".to_owned()
        };
        // One article is one correction, whatever its shelves.
        let (correction_id, reason) = if article_total.is_some() {
            let first = || (Uuid::new_v4(), reason);
            shared.entry(article(row)).or_insert_with(first).clone()
        } else {
            (Uuid::new_v4(), reason)
        };
        let books = matches!(status, Status::New | Status::Changed);
        reports.push(Report {
            row: row.row,
            key,
            product_revision: request.product_revision,
            status,
            unit: request.unit,
            expected: Some(outcome.expected),
            counted: Some(request.counted),
            article_total,
            withdrawals: withdrawals(&outcome),
            reason: Some(reason),
            location: None,
            correction_id: books.then_some(correction_id),
            errors: Vec::new(),
        });
    }
    Ok(reports)
}

/// A first stock needs an article: a mistyped number would put stock where nobody finds it.
/// Rows of a Manufacturing product revision stay, Master Data may not know their number.
fn refuse_unknown(reports: &mut [Report], known: &BTreeMap<String, Known>) {
    for report in reports.iter_mut().filter(|report| opens(report)) {
        let error = match known.get(&report.key) {
            None => format!("No article has the number {}", report.key),
            Some(article) if article.service => "A service has no stock".to_owned(),
            Some(_) => continue,
        };
        *report = Report::error(report.row, &report.key, vec![error]);
    }
}

/// Gives every row to be booked the shelf its file names; a name no shelf can have is an error.
async fn place_rows(
    db: &Database,
    scope: nabs_identity::Scope,
    warehouse: Warehouse,
    rows: &[Row],
    reports: &mut [Report],
) -> mongodb::error::Result<()> {
    let named: Vec<(&mut Report, &str)> = reports
        .iter_mut()
        .zip(rows)
        .filter(|(report, _)| report.correction_id.is_some() && report.counted != Some(0))
        .filter_map(|(report, row)| Some((report, row.cells.get("location")?.as_str())))
        .collect();
    let names = named.iter().map(|(_, name)| *name);
    let planned = shelf::plan(db, scope, warehouse.id, names).await?;
    let mut incomplete = BTreeSet::new();
    for ((report, name), planned) in named.into_iter().zip(planned) {
        match planned {
            Planned::Nowhere => {}
            Planned::Place(place) => report.location = Some(place),
            Planned::Impossible => {
                let error = format!("{name} cannot be a storage location");
                incomplete.extend(report.correction_id);
                *report = Report::error(report.row, &report.key, vec![error]);
            }
        }
    }
    // The other shelves of that article are not its whole stock.
    for report in reports {
        if report
            .correction_id
            .is_some_and(|id| incomplete.contains(&id))
        {
            let error = format!("Another row of {} has an error", report.key);
            *report = Report::error(report.row, &report.key, vec![error]);
        }
    }
    Ok(())
}

/// Puts what a booked row left on no shelf onto the row's shelf; of an article on several
/// shelves the pieces of the row.
async fn shelve(
    db: &Database,
    scope: nabs_identity::Scope,
    warehouse: Warehouse,
    report: &Report,
    correction_id: Uuid,
    to: Uuid,
) -> mongodb::error::Result<()> {
    let pool = warehouse.stock_in(
        &report.key,
        report.product_revision.as_deref(),
        &report.unit,
    );
    if let (Some(_), Some(pieces @ 1..)) = (report.article_total, report.counted) {
        let command = shelf::Move {
            command_id: Uuid::new_v5(&correction_id, format!("shelf {}", report.row).as_bytes()),
            pool,
            from: None,
            to: Some(to),
            pieces,
        };
        return match shelf::relocate(db, scope, command).await {
            // Pieces that left since stay counted; the rest waits on no shelf.
            Err(error) if error.get_custom::<shelf::ShelfRefused>().is_none() => Err(error),
            _ => Ok(()),
        };
    }
    let (_, pieces) = shelf::of_pool(db, &pool).await?;
    if pieces == 0 {
        return Ok(());
    }
    let command = shelf::Move {
        command_id: Uuid::new_v5(&correction_id, b"shelf"),
        pool,
        from: None,
        to: Some(to),
        pieces,
    };
    shelf::relocate(db, scope, command).await.map(drop)
}

fn opens(report: &Report) -> bool {
    report.status == Status::New && report.product_revision.is_none()
}

/// Books every row the check found different, each as its own guarded correction.
async fn book_rows(
    db: &Database,
    warehouse: Warehouse,
    scope: nabs_identity::Scope,
    checked: &[Report],
) -> mongodb::error::Result<Vec<Report>> {
    let places = checked.iter().filter_map(|report| report.location.as_ref());
    let shelves = shelf::ensure(db, scope, warehouse.id, places).await?;
    let mut rows: Vec<Report> = Vec::with_capacity(checked.len());
    for report in checked {
        let (Some(correction_id), Some(expected), Some(counted), Some(reason)) = (
            report.correction_id,
            report.expected,
            report.counted,
            report.reason.clone(),
        ) else {
            rows.push(report.clone());
            continue;
        };
        let command = Command {
            warehouse,
            actor: scope.actor,
            correction_id,
            request: Request {
                sku: report.key.clone(),
                version_id: None,
                product_revision: report.product_revision.clone(),
                unit: report.unit.clone(),
                counted: report.article_total.unwrap_or(counted),
                expected: Some(expected),
                reason,
            },
        };
        let mut row = report.clone();
        match stock_correction::correct(db, &command).await {
            Ok((correction, _)) => {
                row.status = Status::Booked;
                row.withdrawals = withdrawals(&correction.outcome);
                let shelf = row.location.as_ref().and_then(|at| shelves.get(&at.code));
                match shelf {
                    Some(to) => shelve(db, scope, warehouse, report, correction_id, *to).await?,
                    // Closed or taken since the check: the pieces are there, on no shelf.
                    None => row.location = None,
                }
            }
            Err(error) => match error.get_custom::<Rejected>() {
                Some(Rejected::NoDifference) => row.status = Status::Unchanged,
                Some(Rejected::Conflict | Rejected::VersionRequired) => {
                    row.status = Status::Error;
                    row.errors =
                        vec!["The stock changed since the check; check the file again".to_owned()];
                }
                _ => match stock_admission::refusal(&error) {
                    Some(reason) => {
                        row.status = Status::Error;
                        row.errors = vec![reason.to_owned()];
                    }
                    None => return Err(error),
                },
            },
        }
        rows.push(row);
    }
    Ok(rows)
}

async fn bounded<T>(
    operation: impl IntoFuture<Output = mongodb::error::Result<T>>,
) -> Result<T, StatusCode> {
    tokio::time::timeout(DB_TIME, operation.into_future())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn warehouse(
    state: &Inventory,
    warehouses: Warehouses,
    scope: nabs_identity::Scope,
) -> Result<Warehouse, StatusCode> {
    bounded(warehouses.of(&state.db, scope.tenant, scope.organization))
        .await?
        .ok_or(StatusCode::CONFLICT)
}

async fn check(
    State(state): State<Inventory>,
    Extension(warehouses): Extension<Warehouses>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StatusCode> {
    let scope = authorize(&state.auth, &headers, CORRECT)?;
    if scope.actor.is_nil() {
        return Err(StatusCode::FORBIDDEN);
    }
    let media_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let table = match table::read_fitting(media_type, &body, names_columns) {
        Ok(table) => table,
        Err(Unreadable::MediaType) => {
            return Ok(problem(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Upload a CSV (text/csv) or XLSX file",
            ));
        }
        Err(Unreadable::Content(detail)) => {
            return Ok(problem(StatusCode::UNPROCESSABLE_ENTITY, detail));
        }
    };
    let shelves = SHELVE
        .iter()
        .all(|grant| authorize(&state.auth, &headers, grant).is_ok());
    let Counted {
        ignored_columns,
        uncounted_rows,
        mut rows,
    } = match rows_of(table, shelves) {
        Ok(counted) => counted,
        Err(detail) => return Ok(problem(StatusCode::UNPROCESSABLE_ENTITY, detail)),
    };
    let warehouse = warehouse(&state, warehouses, scope).await?;
    bounded(name_units(&state.db, warehouse, &mut rows)).await?;
    let mut check = bounded(check_rows(&state.db, warehouse, &rows)).await?;
    let new = check.iter().filter(|report| opens(report));
    let known = articles::known(&headers, scope, new.map(|row| row.key.clone()).collect()).await?;
    refuse_unknown(&mut check, &known);
    bounded(place_rows(&state.db, scope, warehouse, &rows, &mut check)).await?;
    let import = Import {
        key: ImportKey {
            tenant_id: scope.tenant,
            organization_id: scope.organization,
            import_id: Uuid::new_v4(),
        },
        created_by: scope.actor,
        created_at: DateTime::now(),
        ignored_columns,
        uncounted_rows,
        check,
        phase: Phase::Checked,
        applied: None,
    };
    bounded(imports(&state.db).insert_one(&import)).await?;
    Ok((
        StatusCode::CREATED,
        [(header::LOCATION, format!("{PATH}/{}", import.key.import_id))],
        Json(import.view(false)),
    )
        .into_response())
}

fn import_id(id: &str) -> Result<Uuid, StatusCode> {
    Uuid::try_parse(id)
        .ok()
        .filter(|parsed| !parsed.is_nil() && parsed.hyphenated().to_string() == id)
        .ok_or(StatusCode::BAD_REQUEST)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindQuery {
    only: Option<Only>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Only {
    Errors,
}

async fn find(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(id): Path<String>,
    query: Result<Query<FindQuery>, QueryRejection>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let scope = authorize(&state.auth, &headers, CORRECT)?;
    let id = import_id(&id)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let import = bounded(imports(&state.db).find_one(doc! {"_id": key(scope, id)?}))
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(import.view(matches!(query.only, Some(Only::Errors)))))
}

async fn apply(
    State(state): State<Inventory>,
    Extension(warehouses): Extension<Warehouses>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let scope = authorize(&state.auth, &headers, CORRECT)?;
    if scope.actor.is_nil() {
        return Err(StatusCode::FORBIDDEN);
    }
    let id = import_id(&id)?;
    let filter = doc! {"_id": key(scope, id)?};
    let mut import = bounded(imports(&state.db).find_one(filter.clone()))
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;
    if import.phase == Phase::Applied {
        return Ok(Json(import.view(false)));
    }
    let warehouse = bounded(warehouses.ensure(&state.db, scope.tenant, scope.organization)).await?;
    // Every booked row has its own correction ID, so a concurrent or repeated apply books
    // nothing twice and reaches the same result.
    let rows = bounded(book_rows(&state.db, warehouse, scope, &import.check)).await?;
    let applied = Applied {
        applied_at: DateTime::now(),
        applied_by: scope.actor,
        rows,
    };
    let encoded = bson::to_bson(&applied).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    bounded(imports(&state.db).update_one(
        doc! {"_id": key(scope, id)?, "phase": "checked"},
        doc! {"$set": {"phase": "applied", "applied": encoded}},
    ))
    .await?;
    let stored = bounded(imports(&state.db).find_one(filter)).await?;
    import = stored.ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(import.view(false)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(csv: &str) -> Result<(Vec<String>, Vec<Row>), &'static str> {
        rows_of(table::read(table::CSV, csv.as_bytes()).unwrap(), true)
            .map(|counted| (counted.ignored_columns, counted.rows))
    }

    #[test]
    fn reads_the_template_columns_and_lists_the_others() {
        let (ignored, rows) =
            parse("SKU;Counted;Revision;Colour\nNM-1000;3;A;R1\nNM-2000;0;;\n").unwrap();
        assert_eq!(ignored, ["Colour"]);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            request(&rows[0]).unwrap(),
            (
                Request {
                    sku: "NM-1000".into(),
                    version_id: None,
                    product_revision: Some("A".into()),
                    unit: "EA".into(),
                    counted: 3,
                    expected: None,
                    reason: String::new(),
                },
                false
            )
        );
        assert_eq!(request(&rows[1]).unwrap().0.counted, 0);
        assert!(parse("sku;name\nNM-1;x\n").is_err());
        let (_, rows) = parse("Artikelnummer;Menge;Lagerort\nNM-1;3;R1\n").unwrap();
        assert_eq!(request(&rows[0]).unwrap().0.counted, 3);
        assert!(parse("Article no.;Name;Quantity\nNM-1;Bolt;3\n").is_ok());
        assert!(parse("sku;quantity\n").is_err());
    }

    #[test]
    fn a_vague_heading_gives_way_to_an_exact_one() {
        let (_, rows) = parse("Nummer;Menge;Lagerort\nNM-1;3;R1\n").unwrap();
        assert_eq!(rows[0].cells["sku"], "NM-1");
        assert_eq!(rows[0].cells["location"], "R1");
        let (ignored, rows) =
            parse("Nummer;Artikelnummer;Menge;Lagerort;Lagerplatz\n7;NM-1;3;Halle;R1\n").unwrap();
        assert_eq!(ignored, ["Nummer", "Lagerort"]);
        assert_eq!(rows[0].cells["sku"], "NM-1");
        assert_eq!(rows[0].cells["location"], "R1");
    }

    #[test]
    fn locations_are_ignored_for_people_who_may_not_put_goods_away() {
        let table = table::read(table::CSV, b"sku;quantity;shelf\nNM-1;3;R1\n").unwrap();
        let counted = rows_of(table, false).unwrap();
        assert_eq!(counted.ignored_columns, ["shelf"]);
        assert!(!counted.rows[0].cells.contains_key("location"));
    }

    #[test]
    fn an_article_list_counts_only_the_rows_with_a_quantity() {
        let csv = "sku;name;quantity\nNM-1;Bolt;3\nNM-2;Repair;\nNM-3;Nut;0\n";
        let counted = rows_of(table::read(table::CSV, csv.as_bytes()).unwrap(), true).unwrap();
        assert_eq!(counted.uncounted_rows, 1);
        assert_eq!(
            counted.rows.iter().map(|row| row.row).collect::<Vec<_>>(),
            [2, 4]
        );
        assert_eq!(
            parse("sku;name;quantity\nNM-1;Bolt;\n").unwrap_err(),
            "No row has a quantity"
        );
    }

    #[test]
    fn a_bad_row_names_every_problem() {
        let (_, rows) = parse("sku,quantity,reason\nnm 1,1.5,x\n,1,\u{20}\n").unwrap();
        assert_eq!(
            request(&rows[0]).unwrap_err(),
            [
                "nm 1 is not a valid SKU",
                "The quantity 1.5 is not a whole number of pieces from 0 to 1000000",
            ]
        );
        assert_eq!(request(&rows[1]).unwrap_err(), ["The SKU is missing"]);
    }

    #[test]
    fn a_unit_column_counts_measured_stock() {
        let (_, rows) = parse(
            "sku;quantity;Einheit\nCAB-1;2.35;m\nCAB-1;2.3505;M\nNM-1;3;Stk.\nNM-1;1.5;Stück\nNM-1;1;??\n",
        )
        .unwrap();
        let cable = request(&rows[0]).unwrap().0;
        assert_eq!((cable.unit.as_str(), cable.counted), ("M", 2350));
        assert_eq!(
            request(&rows[1]).unwrap_err(),
            [
                "The quantity 2.3505 is not a number of M from 0 to 1000000 with at most three decimals"
            ]
        );
        assert_eq!(request(&rows[2]).unwrap().0.unit, "EA");
        assert!(request(&rows[3]).is_err());
        assert_eq!(
            request(&rows[4]).unwrap_err(),
            ["?? is not a unit such as EA, KG or M"]
        );
        let order = Uuid::from_u128(1);
        let report = Report {
            unit: "M".into(),
            counted: Some(2350),
            withdrawals: vec![Withdrawal {
                sales_order_id: order,
                quantity: 500,
                unit: "M".into(),
            }],
            ..Report::error(2, "CAB-1", Vec::new())
        };
        let view = report.view();
        assert_eq!(
            view["counted"],
            serde_json::json!({"value": "2.35", "unit": "M"})
        );
        assert_eq!(
            view["withdrawals"],
            serde_json::json!([{"sales_order_id": order, "quantity": {"value": "0.5", "unit": "M"}}])
        );
    }

    #[test]
    fn a_first_stock_needs_a_known_article() {
        let row = |key: &str, status, revision: Option<&str>| Report {
            status,
            product_revision: revision.map(str::to_owned),
            ..Report::error(2, key, Vec::new())
        };
        let mut reports = [
            row("NM-1", Status::New, None),
            row("NM-11", Status::New, None),
            row("NM-12", Status::Changed, None),
            row("NM-13", Status::New, Some("A")),
            row("S-1", Status::New, None),
        ];
        let known = |service| Known {
            service,
            ..Known::default()
        };
        refuse_unknown(
            &mut reports,
            &BTreeMap::from([("NM-1".into(), known(false)), ("S-1".into(), known(true))]),
        );
        assert_eq!(
            reports.each_ref().map(|report| report.status),
            [
                Status::New,
                Status::Error,
                Status::Changed,
                Status::New,
                Status::Error,
            ]
        );
        assert_eq!(reports[1].errors, ["No article has the number NM-11"]);
        assert_eq!(reports[4].errors, ["A service has no stock"]);
    }

    #[test]
    fn counts_name_every_status_of_the_phase() {
        let mut row = Report::error(2, "NM-1", vec!["x".into()]);
        let reports = vec![row.clone(), {
            row.status = Status::New;
            row
        }];
        assert_eq!(
            counts_view(&reports, &CHECKED),
            serde_json::json!({"new": 1, "changed": 0, "unchanged": 0, "error": 1})
        );
    }
}
