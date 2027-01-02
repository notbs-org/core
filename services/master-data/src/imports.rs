//! Import customers, suppliers or Articles from one spreadsheet.
//!
//! Uploading a file (`POST /v1/imports`, CSV or XLSX in a fixed column template) only checks it:
//! the rows are kept with a dry-run report (new, changed, unchanged or error per row number) and
//! no partner or Article is written. Applying the import (`POST /v1/imports/{id}/apply`) checks
//! every row again against the current records and writes the good rows through the same rules
//! as the single-record API; bad rows do not block good ones. Partners are matched by code and
//! Articles by SKU, so importing the same file again creates nothing twice. A repeated apply
//! returns the recorded result.
mod articles;

pub(crate) use articles::unit;

use crate::{
    classification::{CLASSIFICATION_ASSIGN, Change},
    domain::Scope,
    http::{ARTICLE_RENAME, SeesPurchasePrices, authorize, problem, unavailable},
    store::Store,
    tags::TAG_ASSIGN,
};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, Request, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use mongodb::{
    Collection, Database, IndexModel,
    bson::{self, DateTime, doc},
    options::ReturnDocument,
};
use nabs_identity::Auth;
use nabs_spreadsheet::{self as table, Unreadable};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

const CHECK: &str = "master-data.import.check";
const APPLY: &str = "master-data.import.apply";
const UNIT_ROLES_WRITE: &str = "master-data.article-unit-roles.write";
pub(crate) const MAX_FILE_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_ROWS: usize = 2000;
/// An apply that stopped half way (a restart) may be taken over after this long.
const STALE_APPLY: Duration = Duration::from_secs(10 * 60);

/// What the person may set through a file besides prices and the names of new Articles.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rights {
    pub(crate) purchase_prices: bool,
    pub(crate) classify: bool,
    pub(crate) tag: bool,
    pub(crate) units: bool,
    pub(crate) rename: bool,
}

impl Rights {
    fn of(auth: &Auth, request: &Request) -> Self {
        let may = |permission| auth.authorize(request.headers(), permission).is_ok();
        let sees = request.extensions().get::<SeesPurchasePrices>();
        Self {
            purchase_prices: sees.is_some_and(|sees| sees.0),
            classify: may(CLASSIFICATION_ASSIGN),
            tag: may(TAG_ASSIGN),
            units: may(UNIT_ROLES_WRITE),
            rename: may(ARTICLE_RENAME),
        }
    }
}

async fn rights(State(auth): State<Auth>, mut request: Request, next: Next) -> Response {
    let rights = Rights::of(&auth, &request);
    request.extensions_mut().insert(rights);
    next.run(request).await
}

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    let rights = middleware::from_fn_with_state(auth.clone(), rights);
    Router::new()
        .route(
            "/v1/imports",
            post(check)
                .layer(DefaultBodyLimit::max(MAX_FILE_BYTES))
                .layer(rights.clone())
                .layer(middleware::from_fn_with_state(
                    (auth.clone(), CHECK),
                    authorize,
                )),
        )
        .route(
            "/v1/imports/{id}",
            get(find).layer(middleware::from_fn_with_state(
                (auth.clone(), CHECK),
                authorize,
            )),
        )
        .route(
            "/v1/imports/{id}/apply",
            post(apply)
                .layer(rights)
                .layer(middleware::from_fn_with_state(
                    (auth.clone(), APPLY),
                    authorize,
                )),
        )
}

/// What one file holds; told by its header row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Partners,
    Articles,
}

impl Kind {
    pub(crate) const fn columns(self) -> &'static [&'static str] {
        match self {
            Self::Partners => crate::partners::import::COLUMNS,
            Self::Articles => articles::COLUMNS,
        }
    }

    /// The template column a heading means: its name, or the heading of an export in German or
    /// English.
    fn column(self, heading: &str) -> Option<&'static str> {
        let heading = name(heading);
        self.columns()
            .iter()
            .copied()
            .find(|column| *column == heading)
            .or_else(|| {
                let labels = match self {
                    Self::Partners => crate::export::PARTNER_LABELS,
                    Self::Articles => crate::export::ARTICLE_LABELS,
                };
                labels
                    .iter()
                    .find(|(_, label)| [label.en, label.de].iter().any(|l| name(l) == heading))
                    .map(|(column, _)| *column)
            })
            .or_else(|| {
                let vat = [
                    "ust.",
                    "ust",
                    "mwst.",
                    "mwst",
                    "mehrwertsteuer",
                    "steuersatz",
                    "vat",
                ];
                (self == Self::Articles && vat.contains(&heading.trim_end_matches(['%', '_'])))
                    .then_some("vat_percent")
            })
            // As people head the columns of their own lists.
            .or_else(|| match (self, heading.trim_matches(['.', '_'])) {
                (Self::Articles, "artikelnr" | "artikel_nr" | "article_no" | "article_number") => {
                    Some("sku")
                }
                (Self::Articles, "preis" | "price" | "vk" | "vk_preis" | "vk_netto") => {
                    Some("sales_price")
                }
                (Self::Articles, "ek" | "ek_preis" | "ek_netto") => Some("purchase_price"),
                (Self::Articles, "lieferantennr" | "lieferanten_nr") => Some("supplier_code"),
                (Self::Articles, "lieferzeit_(tage)" | "lieferzeit_tage") => Some("lead_time_days"),
                (Self::Articles, "einheit") => Some("unit"),
                (Self::Articles, "lagereinheit") => Some("stock_unit"),
                (Self::Articles, "nummer" | "number") => Some("sku"),
                (Self::Articles, "artikelklasse" | "article_class") => Some("class"),
                (Self::Articles, "zolltarifnr" | "warennummer" | "hs_code") => {
                    Some("tariff_number")
                }
                (Self::Partners, "e_mail" | "mail" | "e_mail_adresse") => Some("email"),
                (Self::Partners, "telefonnummer" | "tel") => Some("phone"),
                (Self::Partners, "zahlungsziel") => Some("payment_days"),
                (Self::Partners, "plz") => Some("postal_code"),
                (Self::Partners, "firma") => Some("name"),
                (Self::Partners, "ustid" | "ust_id" | "ust_idnr" | "ust_id_nr" | "uid") => {
                    Some("vat_id")
                }
                (Self::Partners, other) => role(other).map(|_| "code"),
                _ => None,
            })
    }

    /// `sku` makes an Article file, `code` a partner file.
    fn of(header: &[String]) -> Option<Self> {
        let has = |kind: Self, key| {
            header
                .iter()
                .any(|heading| kind.column(heading) == Some(key))
        };
        // "Nummer" alone is an Article's, unless the other columns are a partner's.
        let exact =
            |heading: &String| !vague(heading) && Self::Articles.column(heading) == Some("sku");
        let partner = |heading: &String| {
            Self::Partners.column(heading).is_some() && Self::Articles.column(heading).is_none()
        };
        if header.iter().any(exact) {
            Some(Self::Articles)
        } else if has(Self::Partners, "code") {
            Some(Self::Partners)
        } else if has(Self::Articles, "sku") && !header.iter().any(partner) {
            Some(Self::Articles)
        } else {
            None
        }
    }
}

/// "Nummer" is the Article number only while no other heading says it better.
fn vague(heading: &str) -> bool {
    ["nummer", "number"].contains(&name(heading).trim_matches(['.', '_']))
}

/// Whose numbers a column holds: a list of customers or of suppliers says so in its heading.
fn role(heading: &str) -> Option<&'static str> {
    match name(heading).trim_matches(['.', '_']) {
        "kundennummer" | "kundennr" | "kunden_nr" | "customer_no" => Some("customer"),
        "lieferantennummer" | "lieferantennr" | "lieferanten_nr" | "supplier_no" => {
            Some("supplier")
        }
        _ => None,
    }
}

/// One data row: its spreadsheet row number and the non-empty cells of known columns.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Row {
    pub(crate) row: u32,
    pub(crate) cells: BTreeMap<String, String>,
}

impl Row {
    pub(crate) fn get(&self, column: &str) -> Option<&str> {
        self.cells.get(column).map(String::as_str)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    /// Dry run: the row would create a record.
    New,
    /// Dry run: the row would change the listed fields.
    Changed,
    Unchanged,
    Error,
    /// Applied: the record was created.
    Created,
    /// Applied: the listed fields were changed.
    Updated,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Report {
    pub(crate) row: u32,
    /// The partner code or SKU; empty when the row has none.
    pub(crate) key: String,
    pub(crate) status: Status,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) changes: Vec<String>,
    /// The class the Article has afterwards, when the row says something about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) class: Option<String>,
    /// Each attribute the row sets, before and after.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) attributes: Vec<Change>,
    /// The sales price of an Article that is already there, before and after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sales_price: Option<articles::Shift<nabs_values::UnitPrice>>,
    /// How an Article that is already there is bought, before and after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) purchase: Option<articles::Purchase>,
    /// The tags the Article gets in addition.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) tags: Vec<articles::AddedTag>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) errors: Vec<String>,
}

impl Report {
    pub(crate) fn error(row: u32, key: &str, errors: Vec<String>) -> Self {
        Self {
            row,
            key: key.to_owned(),
            status: Status::Error,
            changes: Vec::new(),
            class: None,
            attributes: Vec::new(),
            sales_price: None,
            purchase: None,
            tags: Vec::new(),
            errors,
        }
    }
}

/// Later rows that repeat the key of an earlier row are errors; the first one counts.
pub(crate) fn repeated(rows: &[(u32, String)]) -> BTreeMap<u32, String> {
    let mut first = BTreeMap::new();
    let mut repeats = BTreeMap::new();
    for (row, key) in rows {
        if key.is_empty() {
            continue;
        }
        match first.get(key) {
            Some(earlier) => {
                repeats.insert(*row, format!("Repeats {key} of row {earlier}"));
            }
            None => {
                first.insert(key.clone(), *row);
            }
        }
    }
    repeats
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Checked,
    Applying,
    Applied,
}

#[derive(Serialize, Deserialize)]
struct Import {
    #[serde(rename = "_id", with = "uuid::serde::hyphenated")]
    id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    created_by: Uuid,
    created_at: String,
    kind: Kind,
    ignored_columns: Vec<String>,
    rows: Vec<Row>,
    check: Vec<Report>,
    phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claimed_at: Option<DateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied: Option<Applied>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Applied {
    applied_at: String,
    #[serde(with = "uuid::serde::hyphenated")]
    applied_by: Uuid,
    rows: Vec<Report>,
}

#[derive(Default, Serialize)]
struct Counts {
    new: usize,
    changed: usize,
    unchanged: usize,
    error: usize,
    created: usize,
    updated: usize,
}

fn counts(reports: &[Report]) -> Counts {
    let mut counts = Counts::default();
    for report in reports {
        *match report.status {
            Status::New => &mut counts.new,
            Status::Changed => &mut counts.changed,
            Status::Unchanged => &mut counts.unchanged,
            Status::Error => &mut counts.error,
            Status::Created => &mut counts.created,
            Status::Updated => &mut counts.updated,
        } += 1;
    }
    counts
}

impl Import {
    /// As the reader may see it: purchase prices only with their own right.
    fn view(&self, SeesPurchasePrices(sees): SeesPurchasePrices) -> serde_json::Value {
        let shown = |rows: &[Report]| {
            let mut rows = rows.to_vec();
            for purchase in rows.iter_mut().filter_map(|row| row.purchase.as_mut()) {
                if !sees {
                    purchase.price = None;
                }
            }
            rows
        };
        let status = match self.phase {
            Phase::Checked => "checked",
            Phase::Applying => "applying",
            Phase::Applied => "applied",
        };
        serde_json::json!({
            "id": self.id,
            "kind": self.kind,
            "status": status,
            "created_at": self.created_at,
            "created_by": self.created_by,
            "ignored_columns": self.ignored_columns,
            "check": {"counts": counts(&self.check), "rows": shown(&self.check)},
            "result": self.applied.as_ref().map(|applied| serde_json::json!({
                "applied_at": applied.applied_at,
                "applied_by": applied.applied_by,
                "counts": counts(&applied.rows),
                "rows": shown(&applied.rows),
            })),
        })
    }
}

fn collection(database: &Database) -> Collection<Import> {
    database.collection("imports")
}

pub(crate) async fn ensure_index(database: &Database) -> mongodb::error::Result<()> {
    collection(database)
        .create_index(
            IndexModel::builder()
                .keys(doc! {"tenant_id": 1, "organization_id": 1, "created_at": -1})
                .build(),
        )
        .await
        .map(drop)
}

/// A heading as it is compared: lower case, spaces and hyphens as underscores.
fn name(heading: &str) -> String {
    heading.trim().to_lowercase().replace([' ', '-'], "_")
}

/// The known columns and rows of a file, or why it cannot be imported at all.
fn rows_of(table: table::Table) -> Result<(Kind, Vec<String>, Vec<Row>), &'static str> {
    let kind = Kind::of(&table.header).ok_or(
        "The header row must name the template columns: code, name, roles, … for partners or sku, name, kind, … for Articles",
    )?;
    let mut known: BTreeMap<usize, &str> = BTreeMap::new();
    let mut ignored = Vec::new();
    for (index, heading) in table.header.iter().enumerate() {
        let better = |name| {
            let mut others = table.header.iter().filter(|other| !vague(other));
            vague(heading) && others.any(|other| kind.column(other) == Some(name))
        };
        match kind.column(heading) {
            Some(column) if !known.values().any(|known| *known == column) && !better(column) => {
                known.insert(index, column);
            }
            _ if heading.trim().is_empty() => {}
            _ => ignored.push(heading.clone()),
        }
    }
    let role = table
        .header
        .iter()
        .find_map(|heading| role(heading))
        .filter(|_| kind == Kind::Partners && !known.values().any(|known| *known == "roles"));
    if table.rows.is_empty() {
        return Err("The file has no rows below the header");
    }
    if table.rows.len() > MAX_ROWS {
        return Err("A file may hold at most 2000 rows");
    }
    let rows = table
        .rows
        .into_iter()
        .map(|(row, cells)| Row {
            row,
            cells: cells
                .into_iter()
                .enumerate()
                .filter(|(_, value)| !value.is_empty())
                .filter_map(|(index, value)| Some(((*known.get(&index)?).to_owned(), value)))
                .chain(role.map(|role| ("roles".to_owned(), role.to_owned())))
                .collect(),
        })
        .collect();
    Ok((kind, ignored, rows))
}

async fn plan(
    store: &Store,
    scope: Scope,
    rights: Rights,
    kind: Kind,
    rows: &[Row],
) -> mongodb::error::Result<Vec<Report>> {
    match kind {
        Kind::Partners => crate::partners::import::run(store, scope, rows, false).await,
        Kind::Articles => articles::run(store, scope, rights, rows, false).await,
    }
}

async fn check(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Extension(rights): Extension<Rights>,
    Extension(sees): Extension<SeesPurchasePrices>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let media_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let table = match table::read_fitting(media_type, &body, |header| Kind::of(header).is_some()) {
        Ok(table) => table,
        Err(Unreadable::MediaType) => {
            return problem(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Upload a CSV (text/csv) or XLSX file",
            );
        }
        Err(Unreadable::Content(detail)) => {
            return problem(StatusCode::UNPROCESSABLE_ENTITY, detail);
        }
    };
    let (kind, ignored_columns, rows) = match rows_of(table) {
        Ok(parts) => parts,
        Err(detail) => return problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
    };
    let check = match plan(&store, scope, rights, kind, &rows).await {
        Ok(check) => check,
        Err(error) => return unavailable("check_import", error),
    };
    let import = Import {
        id: Uuid::new_v4(),
        tenant_id: scope.tenant,
        organization_id: scope.organization,
        created_by: scope.actor,
        created_at: crate::article_management::now(),
        kind,
        ignored_columns,
        rows,
        check,
        phase: Phase::Checked,
        claimed_at: None,
        applied: None,
    };
    match collection(store.database()).insert_one(&import).await {
        Ok(_) => (
            StatusCode::CREATED,
            [(header::LOCATION, format!("/v1/imports/{}", import.id))],
            Json(import.view(sees)),
        )
            .into_response(),
        Err(error) => unavailable("store_import", error),
    }
}

fn import_id(id: &str) -> Option<Uuid> {
    Uuid::try_parse(id)
        .ok()
        .filter(|parsed| !parsed.is_nil() && parsed.to_string() == id)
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

/// At most this many rows answer `only=errors`; the counts still tell all.
const MAX_ERROR_ROWS: usize = 100;

async fn find(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Extension(sees): Extension<SeesPurchasePrices>,
    Path(id): Path<String>,
    query: Result<Query<FindQuery>, QueryRejection>,
) -> Response {
    let Some(id) = import_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid import ID");
    };
    let Ok(Query(query)) = query else {
        return problem(StatusCode::BAD_REQUEST, "Invalid import query");
    };
    match collection(store.database())
        .find_one(Store::scoped_id(scope, id))
        .await
    {
        Ok(Some(mut import)) => {
            let view = import.view(sees);
            if let Some(Only::Errors) = query.only {
                let errors = |rows: &mut Vec<Report>| {
                    rows.retain(|row| row.status == Status::Error);
                    rows.truncate(MAX_ERROR_ROWS);
                };
                errors(&mut import.check);
                if let Some(applied) = import.applied.as_mut() {
                    errors(&mut applied.rows);
                }
                let mut short = import.view(sees);
                // The counts stay those of the whole file.
                short["check"]["counts"] = view["check"]["counts"].clone();
                if !view["result"].is_null() {
                    short["result"]["counts"] = view["result"]["counts"].clone();
                }
                return Json(short).into_response();
            }
            Json(view).into_response()
        }
        Ok(None) => problem(StatusCode::NOT_FOUND, "Import not found"),
        Err(error) => unavailable("find_import", error),
    }
}

async fn apply(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Extension(rights): Extension<Rights>,
    Extension(sees): Extension<SeesPurchasePrices>,
    Path(id): Path<String>,
) -> Response {
    let Some(id) = import_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid import ID");
    };
    let imports = collection(store.database());
    let stale =
        DateTime::from_millis(DateTime::now().timestamp_millis() - STALE_APPLY.as_millis() as i64);
    let mut filter = Store::scoped_id(scope, id);
    filter.insert(
        "$or",
        vec![
            doc! {"phase": "checked"},
            doc! {"phase": "applying", "claimed_at": {"$lt": stale}},
        ],
    );
    let claimed = imports
        .find_one_and_update(
            filter,
            doc! {"$set": {"phase": "applying", "claimed_at": DateTime::now()}},
        )
        .return_document(ReturnDocument::After)
        .await;
    let import = match claimed {
        Ok(Some(import)) => import,
        Ok(None) => {
            return match imports.find_one(Store::scoped_id(scope, id)).await {
                Ok(Some(import)) if import.phase == Phase::Applied => {
                    Json(import.view(sees)).into_response()
                }
                Ok(Some(_)) => problem(StatusCode::CONFLICT, "This import is being applied now"),
                Ok(None) => problem(StatusCode::NOT_FOUND, "Import not found"),
                Err(error) => unavailable("apply_import", error),
            };
        }
        Err(error) => return unavailable("apply_import", error),
    };
    let rows = match import.kind {
        Kind::Partners => crate::partners::import::run(&store, scope, &import.rows, true).await,
        Kind::Articles => articles::run(&store, scope, rights, &import.rows, true).await,
    };
    let rows = match rows {
        Ok(rows) => rows,
        // The claim runs out and the next apply checks every row again.
        Err(error) => return unavailable("apply_import", error),
    };
    let applied = Applied {
        applied_at: crate::article_management::now(),
        applied_by: scope.actor,
        rows,
    };
    let encoded = match bson::to_bson(&applied) {
        Ok(encoded) => encoded,
        Err(_) => {
            return problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Cannot encode the import result",
            );
        }
    };
    let done = imports
        .find_one_and_update(
            Store::scoped_id(scope, id),
            doc! {"$set": {"phase": "applied", "applied": encoded}, "$unset": {"claimed_at": ""}},
        )
        .return_document(ReturnDocument::After)
        .await;
    match done {
        Ok(Some(import)) => Json(import.view(sees)).into_response(),
        Ok(None) => problem(StatusCode::NOT_FOUND, "Import not found"),
        Err(error) => unavailable("apply_import", error),
    }
}

/// A decimal as people type it (`12,50`, `12.50`, `1.234,50`, `1,234.50`) in the canonical form
/// of the value types. `1.250` is refused: a German file means 1250 and an English one 1.25, and
/// nothing in the cell tells which.
pub(crate) fn decimal(text: &str) -> Option<String> {
    let text = text.trim();
    let grouped = |whole: &str, separator: char| {
        let mut groups = whole.split(separator);
        groups
            .next()
            .is_some_and(|first| (1..=3).contains(&first.len()) && !first.starts_with('0'))
            && groups.all(|group| group.len() == 3)
    };
    let text = match (text.rfind('.'), text.rfind(',')) {
        (Some(dot), Some(comma)) => {
            let (at, separator) = if dot > comma {
                (dot, ',')
            } else {
                (comma, '.')
            };
            let whole = &text[..at];
            if !grouped(whole, separator) {
                return None;
            }
            format!("{}.{}", whole.replace(separator, ""), &text[at + 1..])
        }
        (Some(_), None) if grouped(text, '.') => return None,
        (None, Some(_)) if grouped(text, ',') => return None,
        _ => text.replacen(',', ".", 1),
    };
    let text = match text.split_once('.') {
        Some((whole, fraction)) => {
            let fraction = fraction.trim_end_matches('0');
            if fraction.is_empty() {
                whole.to_owned()
            } else {
                format!("{whole}.{fraction}")
            }
        }
        None => text,
    };
    text.parse::<nabs_values::Decimal>()
        .ok()
        .map(|value| value.to_string())
}

/// A whole number in `range`, also when a spreadsheet wrote it as `30.0`.
pub(crate) fn whole(text: &str, range: std::ops::RangeInclusive<u16>) -> Option<u16> {
    let canonical = decimal(text)?;
    canonical
        .parse::<u16>()
        .ok()
        .filter(|value| range.contains(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(csv: &str) -> Result<(Kind, Vec<String>, Vec<Row>), &'static str> {
        rows_of(table::read(table::CSV, csv.as_bytes()).unwrap())
    }

    #[test]
    fn the_header_tells_the_kind_and_unknown_columns_are_ignored() {
        let (kind, ignored, read) = rows("SKU;Name;Note\nP-1;Bracket;keep dry\n").unwrap();
        assert_eq!(kind, Kind::Articles);
        assert_eq!(ignored, ["Note"]);
        assert_eq!(read[0].row, 2);
        assert_eq!(read[0].get("sku"), Some("P-1"));
        assert_eq!(read[0].get("name"), Some("Bracket"));
        assert_eq!(read[0].cells.len(), 2);
        let (kind, _, _) = rows("code,name,roles\nK-1,Muster,customer\n").unwrap();
        assert_eq!(kind, Kind::Partners);
        assert!(rows("article,title\nP-1,Bracket\n").is_err());
        assert!(rows("sku,name\n").is_err());
        let many = format!("sku\n{}", "P-1\n".repeat(MAX_ROWS + 1));
        assert!(rows(&many).is_err());
    }

    #[test]
    fn plain_lists_are_read_as_people_head_them() {
        let (kind, ignored, read) =
            rows("Kundennr.;Firma;Straße;PLZ;Ort\nK-1;Beispiel GmbH;Weg 1;70173;Stuttgart\n")
                .unwrap();
        assert!(kind == Kind::Partners && ignored.is_empty());
        for (column, value) in [
            ("code", "K-1"),
            ("roles", "customer"),
            ("name", "Beispiel GmbH"),
            ("postal_code", "70173"),
        ] {
            assert_eq!(read[0].get(column), Some(value));
        }
        let list = "Kundennummer;Name;E-Mail;Telefon;Zahlungsziel\nK-1;Beispiel GmbH;a@example.com;0711 1;14\n";
        let (_, ignored, read) = rows(list).unwrap();
        assert!(ignored.is_empty());
        for (column, value) in [
            ("email", "a@example.com"),
            ("phone", "0711 1"),
            ("payment_days", "14"),
        ] {
            assert_eq!(read[0].get(column), Some(value));
        }
        let (kind, ignored, read) =
            rows("Artikelnr;Bezeichnung;Preis;Lagerplatz\nM-1;Tisch;890,00;A1\n").unwrap();
        assert!(kind == Kind::Articles);
        assert_eq!(ignored, ["Lagerplatz"]);
        assert_eq!(read[0].get("sales_price"), Some("890,00"));
        let list = "Artikel-Nr.;EK netto;Lieferantennr.;Lieferzeit (Tage)\nM-1;7,50 €;L-1;5\n";
        let (kind, ignored, read) = rows(list).unwrap();
        assert!(kind == Kind::Articles && ignored.is_empty());
        assert_eq!(read[0].get("supplier_code"), Some("L-1"));
        assert_eq!(read[0].get("lead_time_days"), Some("5"));
        // A list of suppliers stays one.
        let (kind, _, _) = rows("Lieferantennr.;Firma\nL-1;Beispiel GmbH\n").unwrap();
        assert!(kind == Kind::Partners);
    }

    #[test]
    fn a_plain_number_is_the_article_number_unless_another_column_says_more() {
        let (kind, ignored, read) = rows("Nummer;Bezeichnung;Menge\nM-1;Tisch;3\n").unwrap();
        assert!(kind == Kind::Articles);
        assert_eq!(ignored, ["Menge"]);
        assert_eq!(read[0].get("sku"), Some("M-1"));
        let (kind, ignored, read) =
            rows("Nummer;Kundennummer;Firma\n1;K-1;Beispiel GmbH\n").unwrap();
        assert!(kind == Kind::Partners);
        assert_eq!(ignored, ["Nummer"]);
        assert_eq!(read[0].get("code"), Some("K-1"));
        let (_, ignored, read) = rows("Nummer;Artikelnummer;Name\n1;M-1;Tisch\n").unwrap();
        assert_eq!(ignored, ["Nummer"]);
        assert_eq!(read[0].get("sku"), Some("M-1"));
        // Nobody can tell a customer from a supplier here, and it is no Article list.
        assert!(rows("Nummer;Firma;PLZ\n1;Beispiel GmbH;70173\n").is_err());
    }

    #[test]
    fn later_rows_with_the_same_key_are_named() {
        let repeats = repeated(&[(2, "K-1".into()), (3, "K-2".into()), (4, "K-1".into())]);
        assert_eq!(
            repeats.into_iter().collect::<Vec<_>>(),
            [(4, "Repeats K-1 of row 2".to_owned())]
        );
    }

    #[test]
    fn decimals_are_read_as_people_type_them() {
        for (text, expected) in [
            ("12,50", Some("12.5")),
            ("12.50", Some("12.5")),
            ("12", Some("12")),
            ("1001.0", Some("1001")),
            ("0.4525", Some("0.4525")),
            ("1.234,5", Some("1234.5")),
            ("1,234.50", Some("1234.5")),
            ("1.234.567,8", Some("1234567.8")),
            ("0.125", Some("0.125")),
            ("1250.125", Some("1250.125")),
            // A number cell of a workbook, written with a fourth digit by nabs-spreadsheet.
            ("1.1250", Some("1.125")),
            // Thousands or decimals: nobody can tell.
            ("1.250", None),
            ("1,250", None),
            ("1.234.567", None),
            ("12.34,5", None),
            ("abc", None),
            ("", None),
        ] {
            assert_eq!(decimal(text).as_deref(), expected, "{text}");
        }
        assert_eq!(whole("30.0", 0..=365), Some(30));
        assert_eq!(whole("366", 0..=365), None);
        assert_eq!(whole("2.5", 0..=365), None);
    }
}
