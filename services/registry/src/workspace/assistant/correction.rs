//! "Which order loses its reservation if we count 0?": what a stock count would change, from the
//! same preview the stock page shows, with the number and customer of each order. Nothing is
//! booked.
use super::export::query;
use crate::workspace::owner::{Owner, Owners};
use axum::http::{HeaderValue, StatusCode};
use nabs_assistant_tools::{Column, ColumnType, Param, ParamType, Spec, Table};
use nabs_identity::Scope;
use serde_json::{Map, Value};

/// Orders named at most; a count that takes pieces from more is for the stock page.
const MAX_ORDERS: usize = 20;

pub(super) fn spec() -> Spec {
    Spec {
        name: "stock_count_effect".into(),
        description: "What a stock count or correction (Inventur, Fehlbestand) of one article \
                      would change, without booking it: expected and counted pieces and which \
                      orders, with customer, would lose reserved pieces. Only this says whose \
                      reservation is lost; no order in the result means nobody loses any."
            .into(),
        permission: "inventory.reservation.read".into(),
        kind: "order".into(),
        parameters: vec![
            Param::new("sku", ParamType::Text, "The article's exact SKU")
                .maximum(64)
                .required(),
            Param::new("counted", ParamType::Count, "Pieces counted, 0 when none").required(),
        ],
        columns: vec![
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("expected", "Expected", ColumnType::Quantity),
            Column::new("counted", "Counted", ColumnType::Quantity),
            Column::new("order_number", "Order", ColumnType::Text),
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("lost", "Loses reserved", ColumnType::Quantity),
            Column::new("delivery_date", "Delivery date", ColumnType::Date),
            Column::new("order_id", "Order ID", ColumnType::Id),
        ],
    }
}

pub(super) async fn run(
    spec: &Spec,
    arguments: Map<String, Value>,
    scope: Scope,
    owners: &Owners,
    bearer: &HeaderValue,
) -> Result<Table, StatusCode> {
    let read = |owner, path: String| async move { owners.get(owner, &path, scope, bearer).await };
    let sku = arguments
        .get("sku")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_uppercase();
    let counted = arguments.get("counted").and_then(Value::as_u64);
    let counted = counted.ok_or(StatusCode::UNPROCESSABLE_ENTITY)?.to_string();
    let stock = read(
        Owner::Inventory,
        format!(
            "/v1/inventory/article-stock/revisions?{}",
            query(&[("sku", &sku)])
        ),
    )
    .await?;
    let revisions = stock
        .as_ref()
        .and_then(|stock| stock["revisions"].as_array());
    let mut asked = vec![("sku", sku.as_str()), ("counted", &counted)];
    match revisions.map(Vec::as_slice) {
        // Without a stock there is nothing to count; an empty answer would read as "nobody loses".
        None | Some([]) => return Err(StatusCode::UNPROCESSABLE_ENTITY),
        Some([one]) => {
            if let Some(revision) = one["product_revision"].as_str() {
                asked.push(("product_revision", revision));
            }
        }
        // A count is of one revision; the stock page lets the person choose it.
        Some(_) => return Err(StatusCode::UNPROCESSABLE_ENTITY),
    }
    let preview = read(
        Owner::Inventory,
        format!("/v1/inventory/stock-corrections/preview?{}", query(&asked)),
    )
    .await?
    .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let counts = |row: &mut Map<String, Value>| {
        row.insert("sku".into(), sku.clone().into());
        for key in ["expected", "counted"] {
            row.insert(key.into(), preview[key].clone());
        }
    };
    let lines = preview["withdrawals"]
        .as_array()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let mut rows = Vec::new();
    for line in lines.iter().take(MAX_ORDERS) {
        let mut row = Map::new();
        counts(&mut row);
        let id = line["sales_order_id"]
            .as_str()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        row.insert("order_id".into(), id.into());
        row.insert("lost".into(), line["quantity"].clone());
        if line["delivery_date"].is_string() {
            row.insert("delivery_date".into(), line["delivery_date"].clone());
        }
        // Without the right to read orders the answer still says that one loses its pieces.
        let path = format!("/v1/sales/order-directory/combined?order_id={id}&limit=1");
        let order = match read(Owner::Sales, path).await {
            Ok(page) => page
                .map(|mut page| page["items"][0].take())
                .unwrap_or_default(),
            Err(StatusCode::FORBIDDEN) => Value::Null,
            Err(status) => return Err(status),
        };
        for (key, value) in [
            ("order_number", &order["order_number"]),
            ("customer", &order["order"]["customer"]["name"]),
        ] {
            if value.is_string() {
                row.insert(key.into(), value.clone());
            }
        }
        rows.push(row);
    }
    let total = lines.len().max(1) as u64;
    if rows.is_empty() {
        let mut row = Map::new();
        counts(&mut row);
        rows.push(row);
    }
    Ok(Table::new(spec, arguments, rows, total))
}
