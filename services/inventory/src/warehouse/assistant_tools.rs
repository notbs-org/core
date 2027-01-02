//! The assistant's typed read tools over stock: how much of each article is on hand and
//! available across all warehouses, and how long the stock on hand has been there. They run
//! the stock directory and journal reads with the caller's own credentials.
use super::{
    directory::{self, Filter, Held, Order, Sku, Sort},
    http, kanban, stock_age, store, usage,
};
use crate::{
    order_receipt::received,
    query::Inventory,
    shipment::{cases, components, instances},
    stock_unit,
    values::{count_unit, shown},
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
const KANBAN: &str = "kanban_points";
const JOURNAL_READ: &str = "inventory.warehouse-stock.journal.read";
/// The bin usage reads at most this many warehouses.
const MAX_WAREHOUSES: i64 = 20;
/// Stock rows read per article: one per warehouse location holding it.
const ROWS_PER_ARTICLE: usize = 50;

fn stock_spec() -> Spec {
    Spec {
        name: "article_stock".into(),
        description: "What is in stock (Lagerbestand) over all warehouses: on hand and available \
                      (not reserved) per article. Without skus every article that has stock. For \
                      words such as motors first find the SKUs with article_search, then ask for all of \
                      them at once. Shelves, orders and goods on order of one article: \
                      article_stock_detail."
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
            Column::new("issued_last_year", "Issued in 12 months", ColumnType::Quantity),
            Column::new("recorded_since", "Recorded since", ColumnType::Date),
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

fn kanban_spec() -> Spec {
    Spec {
        name: KANBAN.into(),
        description: "Kanban refill points (Nachschub): which article is refilled from which bin \
                      to which, how much at a time, and how many refill requests are waiting."
            .into(),
        permission: http::KANBAN_READ.into(),
        kind: "bin".into(),
        parameters: vec![],
        columns: vec![
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("destination", "Refilled bin", ColumnType::Text),
            Column::new("source", "Taken from", ColumnType::Text),
            Column::new("container", "Quantity each time", ColumnType::Quantity),
            Column::new("waiting", "Requests waiting", ColumnType::Number),
            Column::new("status", "Status", ColumnType::Text),
        ],
    }
}

fn specs() -> [Spec; 8] {
    [
        kanban_spec(),
        stock_spec(),
        age_spec(),
        bin_spec(),
        received::spec(),
        instances::spec(),
        components::spec(),
        cases::spec(),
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
        if !["serial_number", "instance_id"]
            .iter()
            .any(|key| arguments.contains_key(*key))
        {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let mut table = http::bounded(components::read(&state.db, scope, &spec, arguments)).await?;
        components::name(&headers, scope, &mut table).await;
        return Ok(Json(table));
    }
    if spec.name == cases::TOOL {
        return http::bounded(cases::read(&state.db, scope, &spec, arguments))
            .await
            .map(Json);
    }
    if spec.name == instances::TOOL {
        return http::bounded(instances::search(&state.db, scope, &spec, arguments))
            .await
            .map(Json);
    }
    if spec.name == received::TOOL {
        return http::bounded(received::read(&state.db, scope, &spec, arguments))
            .await?
            .map(Json)
            .ok_or(StatusCode::UNPROCESSABLE_ENTITY);
    }
    if spec.name == KANBAN {
        let refills = http::bounded(kanban::refills(&state.db, scope, 100)).await?;
        let rows: Vec<_> = refills
            .into_iter()
            .map(|own| {
                row(json!({
                    "sku": own.sku,
                    "destination": own.destination,
                    "source": own.source,
                    "container": quantity(&own.container, &own.unit),
                    "waiting": own.waiting,
                    "status": if own.active { "active" } else { "paused" },
                }))
            })
            .collect();
        let total = rows.len() as u64;
        return Ok(Json(Table::new(&spec, arguments, rows, total)));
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
            let mut found = BTreeMap::new();
            page.sum(&mut found);
            let held = match found.remove(&sku) {
                Some(held) => held,
                None => Held {
                    unit: stock_unit::of(&state.db, (scope.tenant, scope.organization), &sku)
                        .await?,
                    physical: 0,
                    available: 0,
                },
            };
            if in_stock && held.physical <= 0 && held.available <= 0 {
                continue;
            }
            rows.push(stock_row(&sku, &held));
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

fn stock_row(sku: &str, held: &Held) -> Map<String, Value> {
    row(json!({
        "sku": sku,
        "on_hand": quantity(&shown(held.physical, &held.unit), &held.unit),
        "available": quantity(&shown(held.available, &held.unit), &held.unit),
    }))
}

/// Every article with stock over all warehouses, by SKU.
async fn everything_in_stock(
    state: &Inventory,
    scope: Scope,
    spec: &Spec,
    arguments: Map<String, Value>,
) -> Result<Json<Table>, StatusCode> {
    let stock = tokio::time::timeout(Duration::from_secs(8), stock_age::stocked(&state.db, scope))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(super::http::storage_status)?;
    let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(25) as usize;
    let total = stock.len() as u64;
    let rows = stock
        .iter()
        .take(limit)
        .map(|(sku, held)| stock_row(sku, held))
        .collect();
    Ok(Json(Table::new(spec, arguments, rows, total)))
}

async fn stock_age(
    state: &Inventory,
    scope: Scope,
    spec: &Spec,
    arguments: Map<String, Value>,
) -> Result<Json<Table>, StatusCode> {
    let skus = arguments.get("skus").and_then(Value::as_array).map(|skus| {
        skus.iter()
            .filter_map(|sku| sku.as_str().map(str::to_ascii_uppercase))
            .collect()
    });
    let sort = match arguments.get("sort").and_then(Value::as_str) {
        Some("slowest") => stock_age::Sort::Slowest,
        _ => stock_age::Sort::Oldest,
    };
    let query = stock_age::Filter {
        skus,
        sort,
        min_days: arguments.get("min_days").and_then(Value::as_i64),
        limit: arguments.get("limit").and_then(Value::as_u64).unwrap_or(25) as usize,
    };
    let page = http::bounded(stock_age::read(&state.db, scope, query)).await?;
    let rows = page
        .rows
        .into_iter()
        .map(|age| {
            let mut cells = row(json!({
                "sku": age.sku,
                "on_hand": quantity(&age.on_hand.value, &age.on_hand.unit),
                "in_stock_since": age.in_stock_since,
                "days_in_stock": age.days_in_stock,
                "last_issue": age.last_issue,
                "days_without_issue": age.days_without_issue,
                "issued_last_year": quantity(&age.issued_last_year.value, &age.issued_last_year.unit),
                "recorded_since": age.recorded_since,
                "age_basis": if age.at_least { "at_least" } else { "receipts" },
            }));
            cells.retain(|_, value| !value.is_null());
            cells
        })
        .collect();
    Ok(Json(Table::new(spec, arguments, rows, page.total)))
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
}
