//! Stock coverage of one Sales order: per line what it needs, what is reserved for it and what
//! is still outstanding, next to the warehouse stock of its article. Procurement reads this to
//! show what is missing for the order. A read only; nothing is written.
use crate::{
    order_receipt::{ArticleVersion, http::VersionView, stock::Pool},
    preview,
    query::{Inventory, authorize},
    values::{amount, count_unit, most, unit_of},
};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use futures_util::TryStreamExt;
use mongodb::bson::{Document, doc};
use nabs_values::Quantity;
use serde::Serialize;
use std::time::Duration;
use uuid::Uuid;

pub(crate) const PATH: &str = "/v1/inventory/sales-orders/{order_id}/stock-coverage";
const READ: &str = "inventory.reservation.read";
const DB_TIME: Duration = Duration::from_secs(3);

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Coverage {
    order_id: Uuid,
    /// `active`, or `cancelled` once the order's reservations were released.
    state: &'static str,
    /// The latest Sales order revision applied to the reservations, if known.
    sales_revision: Option<i64>,
    /// A later Sales change that could not be applied yet (a line is held by warehouse work).
    blocked: bool,
    /// The requested delivery date; received goods go to the earliest date first.
    delivery_date: Option<String>,
    lines: Vec<Line>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Line {
    line_id: Uuid,
    warehouse_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    offered_version: Option<VersionView>,
    needed: Quantity,
    reserved: Quantity,
    outstanding: Quantity,
    /// Physical stock of the article in the warehouse; `null` where the pool does not track it.
    in_stock: Option<Quantity>,
    /// Stock nobody has reserved yet.
    available: Quantity,
    /// Pieces of the line that open assembly orders build; nobody needs to buy them.
    #[serde(skip_serializing_if = "Option::is_none")]
    in_assembly: Option<Quantity>,
    /// The assembly order that consumes this component; the line is no Sales order line.
    #[serde(skip_serializing_if = "Option::is_none")]
    assembly_order_id: Option<Uuid>,
    /// A component the company builds itself.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    assembled: bool,
    /// The Sales order line that assembly order builds.
    #[serde(skip_serializing_if = "Option::is_none")]
    assembly_line_id: Option<Uuid>,
}

fn count(row: &Document, field: &str, unit: &str) -> Option<i32> {
    row.get_i32(field)
        .ok()
        .filter(|n| (0..=most(unit)).contains(n))
}

/// One open reservation row as a coverage line. Released rows (removed or cancelled lines)
/// are not part of the order any more and give `Ok(None)`.
fn line(row: &Document, balance: Option<&Document>) -> Result<Option<Line>, ()> {
    // A fully shipped line needs nothing more.
    if row.contains_key("cancellation") || row.get_i32("requested") == Ok(0) {
        return Ok(None);
    }
    let stock = row.get_document("stock").map_err(|_| ())?;
    let unit = unit_of(stock).map_err(|_| ())?;
    let quantity = |steps: i32| amount(steps, unit).ok_or(());
    let line_id = row
        .get_document("_id")
        .ok()
        .and_then(|key| key.get_str("lineId").ok())
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or(())?;
    let (needed, reserved, outstanding) = (
        count(row, "requested", unit).ok_or(())?,
        count(row, "reserved", unit).ok_or(())?,
        count(row, "outstanding", unit).ok_or(())?,
    );
    if reserved.checked_add(outstanding) != Some(needed) {
        return Err(());
    }
    let offered = ArticleVersion::read(row, "offeredVersion").map_err(|_| ())?;
    let (in_stock, available) = match balance {
        Some(balance) => Pool::read(balance)
            .map_err(|_| ())?
            .taken_by(ArticleVersion::taken_by(row).map_err(|_| ())?),
        None => (None, 0),
    };
    Ok(Some(Line {
        offered_version: offered.as_ref().map(Into::into),
        line_id,
        warehouse_id: stock
            .get_str("warehouseId")
            .ok()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or(())?,
        sku: stock.get_str("catalogSku").map_err(|_| ())?.to_owned(),
        product_revision: stock.get_str("productRevision").ok().map(str::to_owned),
        needed: quantity(needed)?,
        reserved: quantity(reserved)?,
        outstanding: quantity(outstanding)?,
        in_stock: in_stock.map(quantity).transpose()?,
        available: quantity(available)?,
        in_assembly: None,
        assembled: row.get_bool("assembled").unwrap_or(false),
        assembly_line_id: None,
        assembly_order_id: row
            .get_str("assemblyOrderId")
            .ok()
            .map(|id| Uuid::parse_str(id).map_err(|_| ()))
            .transpose()?,
    }))
}

fn order_state(record: Option<&Document>) -> (&'static str, Option<i64>, bool) {
    let Some(record) = record else {
        // Orders confirmed line by line before order events have no order record.
        return ("active", None, false);
    };
    let state = if record.get_str("state") == Ok("cancelled") {
        "cancelled"
    } else {
        "active"
    };
    let revision = record.get_i64("revision").ok().filter(|r| *r > 0);
    (state, revision, record.contains_key("blocked"))
}

pub(crate) async fn get(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(order_id): Path<String>,
) -> Result<Json<Coverage>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let order_id = Uuid::try_parse(&order_id)
        .ok()
        .filter(|id| !id.is_nil() && id.hyphenated().to_string() == order_id)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let unavailable = |_| StatusCode::SERVICE_UNAVAILABLE;
    let (tenant, organization) = (scope.tenant.to_string(), scope.organization.to_string());
    let rows: Vec<Document> = preview::reservations(&state.db)
        .find(doc! {
            "_id.tenantId": &tenant,
            "_id.organizationId": &organization,
            "_id.orderId": order_id.to_string(),
            "sourceEventId": {"$exists": true},
        })
        .sort(doc! {"createdAt": 1, "stock.catalogSku": 1, "_id.lineId": 1})
        .max_time(DB_TIME)
        .await
        .map_err(unavailable)?
        .try_collect()
        .await
        .map_err(unavailable)?;
    if rows.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut scope_key = preview::scoped(scope.tenant, scope.organization);
    scope_key.insert("orderId", order_id.to_string());
    let record = state
        .db
        .collection::<Document>("sales_orders")
        .find_one(doc! {"_id": scope_key})
        .max_time(DB_TIME)
        .await
        .map_err(unavailable)?;
    let assembling = tokio::time::timeout(
        DB_TIME,
        crate::assembly::in_assembly_by_line(&state.db, scope, order_id),
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    .map_err(unavailable)?;
    let stocks: Vec<&Document> = rows
        .iter()
        .filter_map(|row| row.get_document("stock").ok())
        .collect();
    let balances: Vec<Document> = state
        .db
        .collection("balances")
        .find(doc! {"_id": {"$in": stocks}})
        .max_time(DB_TIME)
        .await
        .map_err(unavailable)?
        .try_collect()
        .await
        .map_err(unavailable)?;
    let mut lines = Vec::with_capacity(rows.len());
    for row in &rows {
        if row.contains_key("cancellation") {
            continue;
        }
        let stock = row
            .get_document("stock")
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if stock.get_str("tenantId") != Ok(tenant.as_str())
            || stock.get_str("organizationId") != Ok(organization.as_str())
        {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let balance = balances
            .iter()
            .find(|balance| balance.get_document("_id") == Ok(stock));
        if let Some(mut line) = line(row, balance).map_err(|()| StatusCode::SERVICE_UNAVAILABLE)? {
            if let Some(n) = assembling.open.get(&line.line_id).filter(|n| **n > 0) {
                line.in_assembly =
                    Some(amount(*n, count_unit()).ok_or(StatusCode::SERVICE_UNAVAILABLE)?);
            }
            line.assembly_line_id = line
                .assembly_order_id
                .and_then(|order| assembling.line_of.get(&order).copied());
            lines.push(line);
        }
    }
    let (order_state, sales_revision, blocked) = order_state(record.as_ref());
    let delivery_date = record
        .as_ref()
        .and_then(|record| record.get_str("deliveryDate").ok())
        .map(str::to_owned);
    Ok(Json(Coverage {
        order_id,
        state: order_state,
        sales_revision,
        blocked,
        delivery_date,
        lines,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::DateTime;
    use serde_json::json;

    fn row(requested: i32, reserved: i32) -> Document {
        doc! {
            "_id": {"tenantId": "t", "organizationId": "o", "orderId": "x",
                    "lineId": Uuid::from_u128(5).to_string()},
            "stock": {"tenantId": "t", "organizationId": "o",
                      "warehouseId": Uuid::from_u128(3).to_string(),
                      "catalogSku": "NM-2000", "productRevision": "A", "unit": "EA"},
            "requested": requested, "reserved": reserved, "outstanding": requested - reserved,
            "sourceEventId": "e", "createdAt": DateTime::from_millis(0), "schemaVersion": 1,
        }
    }

    #[test]
    fn a_line_shows_need_reservation_and_stock_as_exact_quantities() {
        let balance = doc! {"available": 2, "onHand": 9, "schemaVersion": 1};
        let covered = line(&row(10, 6), Some(&balance)).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&covered).unwrap(),
            json!({
                "line_id": Uuid::from_u128(5), "warehouse_id": Uuid::from_u128(3),
                "sku": "NM-2000", "product_revision": "A",
                "needed": {"value": "10", "unit": "EA"},
                "reserved": {"value": "6", "unit": "EA"},
                "outstanding": {"value": "4", "unit": "EA"},
                "in_stock": {"value": "9", "unit": "EA"},
                "available": {"value": "2", "unit": "EA"},
            })
        );
        // A legacy pool without physical stock reports only what is free.
        let legacy = line(&row(3, 0), Some(&doc! {"available": 0}))
            .unwrap()
            .unwrap();
        assert_eq!(legacy.in_stock, None);
        assert_eq!(legacy.available, Quantity::parse("0", "EA").unwrap());
    }

    #[test]
    fn a_measured_component_is_shown_in_its_unit() {
        let mut cable = row(7_050, 2_350);
        cable.get_document_mut("stock").unwrap().insert("unit", "M");
        let balance = doc! {"available": 90_000, "onHand": 2_000_000_000, "schemaVersion": 1};
        let covered = line(&cable, Some(&balance)).unwrap().unwrap();
        let shown = [
            Some(covered.needed),
            Some(covered.reserved),
            Some(covered.outstanding),
            covered.in_stock,
            Some(covered.available),
        ]
        .map(|quantity| quantity.unwrap().to_string());
        assert_eq!(shown, ["7.05 M", "2.35 M", "4.7 M", "2000000 M", "90 M"]);
    }

    #[test]
    fn released_lines_are_skipped_and_inconsistent_rows_fail_closed() {
        let mut released = row(4, 0);
        released.insert("cancellation", doc! {"released": 0});
        assert_eq!(line(&released, None), Ok(None));
        let mut broken = row(4, 1);
        broken.insert("outstanding", 1);
        assert_eq!(line(&broken, None), Err(()));
        let mut no_unit = row(4, 1);
        no_unit.get_document_mut("stock").unwrap().remove("unit");
        assert_eq!(line(&no_unit, None), Err(()));
        let less_on_hand = doc! {"available": 5, "onHand": 2, "schemaVersion": 1};
        assert_eq!(line(&row(4, 1), Some(&less_on_hand)), Err(()));
    }

    #[test]
    fn order_state_follows_the_applied_sales_events() {
        assert_eq!(order_state(None), ("active", None, false));
        let cancelled = doc! {"state": "cancelled", "revision": 4_i64};
        assert_eq!(order_state(Some(&cancelled)), ("cancelled", Some(4), false));
        let blocked = doc! {"state": "active", "revision": 2_i64, "blocked": {"revision": 3_i64}};
        assert_eq!(order_state(Some(&blocked)), ("active", Some(2), true));
    }
}
