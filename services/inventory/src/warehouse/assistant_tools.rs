//! The assistant's typed read tools over stock: how much of each article is on hand and
//! available across all warehouses, and how long the stock on hand has been there. They run
//! the stock directory and journal reads with the caller's own credentials.
use super::{
    directory::{self, Filter, Order, Sku, Sort},
    http, journal, store, usage,
};
use crate::{
    query::Inventory,
    shipment::{components, instances},
    values::count_unit,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use nabs_assistant_tools::{
    CATALOG_PATH, Catalog, Column, ColumnType, Param, ParamType, Spec, Table, quantity,
};
use nabs_identity::{Denial, Scope};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, time::Duration};

const DIRECTORY_READ: &str = "inventory.warehouse-stock.directory.read";
const JOURNAL_READ: &str = "inventory.warehouse-stock.journal.read";
/// The stock age reads at most this many warehouses and recent movements per warehouse.
const MAX_WAREHOUSES: i64 = 20;
const MAX_MOVEMENTS: usize = 5000;
/// Stock directory rows the stock age reads per page and in all.
const DIRECTORY_PAGE: usize = 500;
const MAX_DIRECTORY_ROWS: usize = 5000;
const DAY_MILLIS: i64 = 24 * 60 * 60 * 1000;
/// Stock rows read per article: one per warehouse location holding it.
const ROWS_PER_ARTICLE: usize = 50;

fn stock_spec() -> Spec {
    Spec {
        name: "article_stock".into(),
        description: "What is in stock (Lagerbestand) over all warehouses: on hand and available \
                      (not reserved) per article. Without skus every article that has stock. For \
                      words such as motors first find the SKUs with article_search."
            .into(),
        permission: DIRECTORY_READ.into(),
        kind: "article".into(),
        parameters: vec![
            Param::new(
                "skus",
                ParamType::Texts,
                "Only these SKUs, for example from the previous result",
            )
            .maximum(50),
            Param::new(
                "in_stock",
                ParamType::Boolean,
                "Only articles with stock on hand or available",
            ),
            Param::new(
                "limit",
                ParamType::Integer,
                "Without skus at most this many articles (default 25)",
            )
            .maximum(50),
        ],
        columns: vec![
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("on_hand", "On hand", ColumnType::Quantity),
            Column::new("available", "Available", ColumnType::Quantity),
        ],
    }
}

pub(super) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    router
        .route(CATALOG_PATH, get(catalog))
        .route("/v1/assistant/tools/{name}", post(run))
}

fn denied(denial: Denial) -> StatusCode {
    match denial {
        Denial::Unauthenticated => StatusCode::UNAUTHORIZED,
        Denial::InvalidScope => StatusCode::BAD_REQUEST,
        Denial::Forbidden => StatusCode::FORBIDDEN,
    }
}

fn age_spec() -> Spec {
    Spec {
        name: "stock_age".into(),
        description: "How long the stock on hand has been in the warehouse, oldest first, or \
                      the slow movers: articles in stock that have not been issued for the \
                      longest time. Ages follow the receipts first in, first out."
            .into(),
        permission: JOURNAL_READ.into(),
        kind: "article".into(),
        parameters: vec![
            Param::new(
                "sort",
                ParamType::Choice,
                "oldest: longest in stock first (default); slowest: longest without an issue first",
            )
            .choices(&["oldest", "slowest"]),
            Param::new("skus", ParamType::Texts, "Only these SKUs").maximum(50),
            Param::new(
                "min_days",
                ParamType::Integer,
                "Only articles at least this many days in stock (oldest) or without an issue (slowest)",
            )
            .maximum(3650),
            Param::new(
                "limit",
                ParamType::Integer,
                "At most this many rows (default 25)",
            )
            .maximum(100),
        ],
        columns: vec![
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("on_hand", "On hand", ColumnType::Quantity),
            Column::new("in_stock_since", "In stock since", ColumnType::Date),
            Column::new("days_in_stock", "Days in stock", ColumnType::Number),
            Column::new("last_issue", "Last issue", ColumnType::Date),
            Column::new("days_without_issue", "Days without issue", ColumnType::Number),
            Column::new("age_basis", "Age basis", ColumnType::Text),
        ],
    }
}

fn bin_spec() -> Spec {
    Spec {
        name: "bin_usage".into(),
        description: "Is there room in the warehouse? Pieces on hand against the capacity of each active bin, fullest first. No capacity set means the room left is unknown.".into(),
        permission: DIRECTORY_READ.into(),
        kind: "bin".into(),
        parameters: vec![
            Param::new("warehouse", ParamType::Text, "Only this warehouse code").maximum(32),
            Param::new("limit", ParamType::Integer, "At most this many bins (default 25)").maximum(100),
        ],
        columns: vec![
            Column::new("warehouse", "Warehouse", ColumnType::Text),
            Column::new("bin", "Bin", ColumnType::Text),
            Column::new("used", "Used", ColumnType::Quantity),
            Column::new("capacity", "Capacity", ColumnType::Quantity),
            Column::new("status", "Status", ColumnType::Text),
        ],
    }
}

fn specs() -> [Spec; 5] {
    [
        stock_spec(),
        age_spec(),
        bin_spec(),
        instances::spec(),
        components::spec(),
    ]
}

/// The tools the caller may run in the requested scope.
async fn catalog(
    State(state): State<Inventory>,
    headers: HeaderMap,
) -> Result<Json<Catalog>, StatusCode> {
    let mut tools = Vec::new();
    for spec in specs() {
        if spec.name == "bin_usage" && state.auth.authorize(&headers, http::READ).is_err() {
            continue;
        }
        match state.auth.authorize(&headers, &spec.permission) {
            Ok(_) => tools.push(spec),
            Err(Denial::Forbidden) => {}
            Err(denial) => return Err(denied(denial)),
        }
    }
    Ok(Json(Catalog { tools }))
}

async fn run(
    State(state): State<Inventory>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Table>, StatusCode> {
    let spec = specs()
        .into_iter()
        .find(|spec| spec.name == name)
        .ok_or(StatusCode::NOT_FOUND)?;
    let scope = state
        .auth
        .authorize(&headers, &spec.permission)
        .map_err(denied)?;
    let arguments = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|arguments| spec.arguments(&arguments).ok())
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    if spec.name == components::TOOL {
        return http::bounded(components::read(&state.db, scope, &spec, arguments))
            .await
            .map(Json);
    }
    if spec.name == instances::TOOL {
        return http::bounded(instances::search(&state.db, scope, &spec, arguments))
            .await
            .map(Json);
    }
    if spec.name == "bin_usage" {
        state.auth.authorize(&headers, http::READ).map_err(denied)?;
        return bin_usage(&state, scope, &spec, arguments).await;
    }
    if spec.name == "stock_age" {
        // The age is made of the stock directory as well as the journal.
        state
            .auth
            .authorize(&headers, DIRECTORY_READ)
            .map_err(denied)?;
        return stock_age(&state, scope, &spec, arguments).await;
    }
    article_stock(&state, scope, &spec, arguments).await
}

async fn bin_usage(
    state: &Inventory,
    scope: Scope,
    spec: &Spec,
    arguments: Map<String, Value>,
) -> Result<Json<Table>, StatusCode> {
    let code = arguments
        .get("warehouse")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_uppercase();
    if !code.is_empty() && !super::valid_code(&code) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(25) as usize;
    let mut bins = http::bounded(async {
        let warehouses = store::list(&state.db, scope, &code, "", MAX_WAREHOUSES + 1).await?;
        if code.is_empty() && warehouses.len() > MAX_WAREHOUSES as usize {
            return Err(mongodb::error::Error::custom("Select a warehouse"));
        }
        let mut bins = Vec::new();
        for warehouse in warehouses {
            if warehouse.active && (code.is_empty() || warehouse.code == code) {
                bins.extend(usage::read(&state.db, scope, warehouse.id).await?.rows);
            }
        }
        Ok(bins)
    })
    .await?;
    bins.sort_unstable_by(usage::Bin::fullest);
    let total = bins.len() as u64;
    let rows = bins
        .into_iter()
        .take(limit)
        .map(|bin| {
            let mut cells = row(json!({"warehouse": bin.warehouse, "bin": bin.code}));
            if let Some((used, capacity)) = bin.used.zip(bin.capacity) {
                cells.insert("used".into(), quantity(&used.to_string(), count_unit()));
                cells.insert(
                    "capacity".into(),
                    quantity(&capacity.value.to_string(), count_unit()),
                );
            } else {
                cells.insert("status".into(), "No capacity set".into());
            }
            cells
        })
        .collect();
    Ok(Json(Table::new(spec, arguments, rows, total)))
}

async fn article_stock(
    state: &Inventory,
    scope: Scope,
    spec: &Spec,
    arguments: Map<String, Value>,
) -> Result<Json<Table>, StatusCode> {
    let Some(skus) = arguments.get("skus").and_then(Value::as_array) else {
        return everything_in_stock(state, scope, spec, arguments).await;
    };
    let skus: Vec<String> = skus
        .iter()
        .filter_map(|sku| sku.as_str().map(str::to_ascii_uppercase))
        .collect();
    let in_stock = arguments.get("in_stock") == Some(&Value::Bool(true));
    let read = async {
        let mut rows = Vec::new();
        for sku in skus {
            let filter = Filter {
                sku: Some(Sku::Exact(sku.clone())),
                revision: None,
                warehouse: None,
                location: None,
                placement: None,
                include_empty: false,
                sort: Sort::Article,
                order: Order::Asc,
            };
            let page = directory::list(&state.db, scope, filter, None, ROWS_PER_ARTICLE).await?;
            let page = serde_json::to_value(&page).unwrap_or_default();
            let sum = |key: &str| -> i64 {
                page["rows"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|row| row[key].as_str()?.parse::<i64>().ok())
                    .sum()
            };
            let (on_hand, available) = (sum("physical"), sum("available"));
            if in_stock && on_hand <= 0 && available <= 0 {
                continue;
            }
            let unit = count_unit();
            rows.push(row(json!({
                "sku": sku,
                "on_hand": quantity(&on_hand.to_string(), unit),
                "available": quantity(&available.to_string(), unit),
            })));
        }
        Ok::<_, mongodb::error::Error>(rows)
    };
    let rows = tokio::time::timeout(Duration::from_secs(8), read)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(super::http::storage_status)?;
    let total = rows.len() as u64;
    Ok(Json(Table::new(spec, arguments, rows, total)))
}

/// Every article with stock over all warehouses, by SKU.
async fn everything_in_stock(
    state: &Inventory,
    scope: Scope,
    spec: &Spec,
    arguments: Map<String, Value>,
) -> Result<Json<Table>, StatusCode> {
    let stock = tokio::time::timeout(Duration::from_secs(8), stocked(state, scope))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(super::http::storage_status)?;
    let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(25) as usize;
    let total = stock.len() as u64;
    let unit = count_unit();
    let rows = stock
        .into_iter()
        .take(limit)
        .map(|(sku, (on_hand, available))| {
            row(json!({
                "sku": sku,
                "on_hand": quantity(&on_hand.to_string(), unit),
                "available": quantity(&available.to_string(), unit),
            }))
        })
        .collect();
    Ok(Json(Table::new(spec, arguments, rows, total)))
}

/// Physical stock on hand per SKU over all warehouses.
async fn on_hand(state: &Inventory, scope: Scope) -> mongodb::error::Result<BTreeMap<String, i64>> {
    let stock = stocked(state, scope).await?;
    Ok(stock
        .into_iter()
        .map(|(sku, (on_hand, _))| (sku, on_hand))
        .collect())
}

/// Physical and available stock per SKU on hand over all warehouses.
async fn stocked(
    state: &Inventory,
    scope: Scope,
) -> mongodb::error::Result<BTreeMap<String, (i64, i64)>> {
    let mut stock = BTreeMap::new();
    let mut after = None;
    let mut read = 0;
    while read < MAX_DIRECTORY_ROWS {
        let filter = Filter {
            sku: None,
            revision: None,
            warehouse: None,
            location: None,
            placement: None,
            include_empty: false,
            sort: Sort::Article,
            order: Order::Asc,
        };
        let page = directory::list(&state.db, scope, filter, after, DIRECTORY_PAGE).await?;
        let page = serde_json::to_value(&page).unwrap_or_default();
        for row in page["rows"].as_array().into_iter().flatten() {
            read += 1;
            let count = |key: &str| row[key].as_str().and_then(|q| q.parse::<i64>().ok());
            let Some(sku) = row["sku"].as_str() else {
                continue;
            };
            let sum = stock.entry(sku.to_owned()).or_insert((0, 0));
            sum.0 += count("physical").unwrap_or(0);
            sum.1 += count("available").unwrap_or(0);
        }
        match page["next_after"].as_str() {
            Some(next) => after = Some(journal::decode_cursor(next)?),
            None => break,
        }
    }
    stock.retain(|_, (on_hand, _)| *on_hand > 0);
    Ok(stock)
}

/// How old one article's stock on hand is.
#[derive(Debug, PartialEq)]
struct Age {
    sku: String,
    on_hand: i64,
    /// The receipt that the oldest piece still on hand came with (first in, first out).
    since: Option<i64>,
    last_issue: Option<i64>,
    /// The receipts read do not cover all stock on hand; the stock is at least this old.
    at_least: bool,
}

/// The ages of the stock on hand from the stock changes, newest first.
fn ages(on_hand: &BTreeMap<String, i64>, flows: &[journal::Flow], complete: bool) -> Vec<Age> {
    on_hand
        .iter()
        .map(|(sku, &on_hand)| {
            let mut covered = 0;
            let mut since = None;
            let mut last_issue = None;
            for flow in flows.iter().filter(|flow| &flow.sku == sku) {
                let at = flow.at.timestamp_millis();
                if flow.delta < 0 {
                    last_issue = Some(last_issue.unwrap_or(at).max(at));
                } else if covered < on_hand {
                    covered += flow.delta;
                    since = Some(since.unwrap_or(at).min(at));
                }
            }
            Age {
                sku: sku.clone(),
                on_hand,
                since,
                last_issue,
                at_least: covered < on_hand || !complete && last_issue.is_none(),
            }
        })
        .collect()
}

fn date(millis: i64) -> Option<String> {
    journal::timestamp(mongodb::bson::DateTime::from_millis(millis))
        .ok()
        .map(|text| text[..10].to_owned())
}

async fn stock_age(
    state: &Inventory,
    scope: Scope,
    spec: &Spec,
    arguments: Map<String, Value>,
) -> Result<Json<Table>, StatusCode> {
    let read = async {
        let mut on_hand = on_hand(state, scope).await?;
        if let Some(skus) = arguments.get("skus").and_then(Value::as_array) {
            let skus: Vec<String> = skus
                .iter()
                .filter_map(|sku| sku.as_str().map(str::to_ascii_uppercase))
                .collect();
            on_hand.retain(|sku, _| skus.contains(sku));
        }
        let mut flows = Vec::new();
        let mut complete = true;
        for warehouse in store::list(&state.db, scope, "", "", MAX_WAREHOUSES).await? {
            let (more, whole) =
                journal::flows(&state.db, scope, warehouse.id, MAX_MOVEMENTS).await?;
            flows.extend(more);
            complete &= whole;
        }
        Ok::<_, mongodb::error::Error>(ages(&on_hand, &flows, complete))
    };
    let ages = tokio::time::timeout(Duration::from_secs(8), read)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(super::http::storage_status)?;
    let now = mongodb::bson::DateTime::now().timestamp_millis();
    let days = |at: Option<i64>| at.map(|at| (now - at).max(0) / DAY_MILLIS);
    let slowest = arguments.get("sort").and_then(Value::as_str) == Some("slowest");
    let min_days = arguments.get("min_days").and_then(Value::as_i64);
    let mut ages: Vec<(Age, Option<i64>, Option<i64>)> = ages
        .into_iter()
        .map(|age| {
            let in_stock = days(age.since);
            // Never issued: idle since the stock came.
            let idle = days(age.last_issue.or(age.since));
            (age, in_stock, idle)
        })
        .filter(|(_, in_stock, idle)| {
            min_days.is_none_or(|min| if slowest { *idle } else { *in_stock } >= Some(min))
        })
        .collect();
    ages.sort_by(|(l, l_in, l_idle), (r, r_in, r_idle)| {
        let (l_key, r_key) = if slowest {
            (l_idle, r_idle)
        } else {
            (l_in, r_in)
        };
        r_key.cmp(l_key).then_with(|| l.sku.cmp(&r.sku))
    });
    let total = ages.len() as u64;
    let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(25) as usize;
    let rows = ages
        .into_iter()
        .take(limit)
        .map(|(age, in_stock, idle)| {
            let mut cells = row(json!({
                "sku": age.sku,
                "on_hand": quantity(&age.on_hand.to_string(), count_unit()),
                "in_stock_since": age.since.and_then(date),
                "days_in_stock": in_stock,
                "last_issue": age.last_issue.and_then(date),
                "days_without_issue": idle,
                "age_basis": if age.at_least { "at_least" } else { "receipts" },
            }));
            cells.retain(|_, value| !value.is_null());
            cells
        })
        .collect();
    Ok(Json(Table::new(spec, arguments, rows, total)))
}

fn row(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(cells) => cells,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_is_valid() {
        assert!(specs().iter().all(Spec::valid));
    }

    #[test]
    fn stock_ages_first_in_first_out() {
        let day = |n: i64| mongodb::bson::DateTime::from_millis(n * DAY_MILLIS);
        let flow = |sku: &str, at: i64, delta: i64| journal::Flow {
            sku: sku.into(),
            at: day(at),
            delta,
        };
        // Newest first: 5 came on day 30, 4 left on day 20, 10 came on day 10, 3 on day 1.
        let flows = [
            flow("NM-MOTOR-48", 30, 5),
            flow("NM-MOTOR-48", 20, -4),
            flow("NM-MOTOR-48", 10, 10),
            flow("NM-MOTOR-48", 1, 3),
            flow("NM-FRAME-1", 5, 2),
        ];
        let on_hand = BTreeMap::from([("NM-MOTOR-48".to_owned(), 12), ("NM-FRAME-1".into(), 4)]);
        let ages = ages(&on_hand, &flows, true);
        assert_eq!(
            ages[1],
            Age {
                sku: "NM-MOTOR-48".into(),
                on_hand: 12,
                since: Some(10 * DAY_MILLIS),
                last_issue: Some(20 * DAY_MILLIS),
                at_least: false,
            }
        );
        // More on hand than the receipts read: the age is a lower bound.
        assert!(ages[0].at_least);
        assert_eq!(ages[0].since, Some(5 * DAY_MILLIS));
    }
}
