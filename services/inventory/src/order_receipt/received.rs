//! The assistant's list of what arrived from suppliers, one row per goods receipt.
use super::{ExpectedOrder, Receipt, order_key, orders, receipts, timeline::goods};
use futures_util::TryStreamExt;
use mongodb::{
    Database,
    bson::{DateTime, Document, doc},
    error::{Error, Result},
};
use nabs_assistant_tools::{Column, ColumnType, Param, ParamType, Spec, Table};
use nabs_identity::Scope;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use time::{Date, Duration, macros::format_description};
use uuid::Uuid;

pub(crate) const TOOL: &str = "goods_received";
const SHOWN: i64 = 50;

pub(crate) fn spec() -> Spec {
    Spec {
        name: TOOL.into(),
        description: "What has arrived from suppliers (angekommen, eingegangen, Wareneingänge): \
                      one row per goods receipt with the goods in it and its purchase order, \
                      newest first, up to 50. For a period, for one article, or both. What is \
                      still to come: open_po_lines. The supplier: purchase_order_by_number."
            .into(),
        permission: super::timeline::READ.into(),
        kind: "purchase_order".into(),
        parameters: vec![
            Param::new("from", ParamType::Text, "On or after this day, YYYY-MM-DD").maximum(10),
            Param::new(
                "until",
                ParamType::Text,
                "On or before this day, YYYY-MM-DD",
            )
            .maximum(10),
            Param::new("sku", ParamType::Text, "Only receipts with this SKU").maximum(64),
        ],
        columns: vec![
            Column::new("received_on", "Arrived on", ColumnType::Date),
            Column::new("goods", "Goods", ColumnType::Text),
            Column::new("purchase_order_number", "Purchase order", ColumnType::Text),
            Column::new("purchase_order_id", "Purchase order ID", ColumnType::Id),
        ],
    }
}

/// The receipts the arguments ask for; `None` for a day that is none.
fn filter(scope: Scope, arguments: &Map<String, Value>) -> Option<Document> {
    let text = |key: &str| arguments.get(key).and_then(Value::as_str);
    let midnight =
        |day: Date| DateTime::from_millis(day.midnight().assume_utc().unix_timestamp() * 1000);
    let day = |key: &str| match text(key) {
        Some(day) => Date::parse(day, format_description!("[year]-[month]-[day]"))
            .ok()
            .map(Some),
        None => Some(None),
    };
    let mut days = Document::new();
    if let Some(from) = day("from")? {
        days.insert("$gte", midnight(from));
    }
    if let Some(until) = day("until")? {
        days.insert("$lt", midnight(until.checked_add(Duration::DAY)?));
    }
    let mut filter = doc! {
        "_id.tenantId": scope.tenant.to_string(),
        "_id.organizationId": scope.organization.to_string(),
        // A delivery that was refused as a whole did not arrive.
        "lines.0": {"$exists": true},
    };
    if !days.is_empty() {
        filter.insert("recordedAt", days);
    }
    if let Some(sku) = text("sku") {
        filter.insert("lines.sku", sku.trim().to_uppercase());
    }
    Some(filter)
}

pub(crate) async fn read(
    db: &Database,
    scope: Scope,
    spec: &Spec,
    arguments: Map<String, Value>,
) -> Result<Option<Table>> {
    let Some(filter) = filter(scope, &arguments) else {
        return Ok(None);
    };
    let total = receipts(db).count_documents(filter.clone()).await?;
    let found: Vec<Receipt> = receipts(db)
        .find(filter)
        .sort(doc! {"recordedAt": -1})
        .limit(SHOWN)
        .await?
        .try_collect()
        .await?;
    let keys = (found.iter())
        .map(|receipt| order_key(scope.tenant, scope.organization, receipt.purchase_order_id))
        .collect::<Result<Vec<_>>>()?;
    let known: Vec<ExpectedOrder> = orders(db)
        .find(doc! {"_id": {"$in": keys}})
        .await?
        .try_collect()
        .await?;
    let numbers: HashMap<Uuid, String> = known
        .into_iter()
        .filter_map(|order| Some((order.key.purchase_order_id, order.purchase_order_number?)))
        .collect();
    let rows = (found.iter())
        .map(|receipt| {
            let at = (receipt.recorded_at.try_to_rfc3339_string()).map_err(Error::custom)?;
            let mut row = Map::from_iter([
                ("received_on".to_owned(), json!(at.get(..10))),
                ("goods".to_owned(), goods(receipt).into()),
                (
                    "purchase_order_id".to_owned(),
                    json!(receipt.purchase_order_id),
                ),
            ]);
            if let Some(number) = numbers.get(&receipt.purchase_order_id) {
                row.insert("purchase_order_number".into(), json!(number));
            }
            Ok(row)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(Table::new(spec, arguments, rows, total)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_period_includes_its_last_day() {
        let scope = Scope {
            tenant: Uuid::from_u128(1),
            organization: Uuid::from_u128(2),
            actor: Uuid::from_u128(3),
        };
        assert!(spec().valid());
        let asked = |given: Value| {
            let given = spec().arguments(&given).unwrap();
            filter(scope, &given)
        };
        let day = |text| DateTime::parse_rfc3339_str(text).unwrap();
        let week = asked(json!({"from": "2026-12-28", "until": "2026-12-31"})).unwrap();
        assert_eq!(
            *week.get_document("recordedAt").unwrap(),
            doc! {"$gte": day("2026-12-28T00:00:00Z"), "$lt": day("2027-01-01T00:00:00Z")}
        );
        let article = asked(json!({"sku": "prt-1"})).unwrap();
        assert_eq!(article.get_str("lines.sku").unwrap(), "PRT-1");
        assert!(!article.contains_key("recordedAt"));
        assert!(asked(json!({"from": "today"})).is_none());
    }
}
