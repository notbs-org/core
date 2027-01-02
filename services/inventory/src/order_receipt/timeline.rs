//! Goods receipts as timeline entries (`GET /v1/inventory/timeline/{kind}/{id}`): the timeline
//! of one receipt (`goods-receipt`), Inventory's part of a purchase order's timeline
//! (`order-purchase-order`, its receipts) and of the order file (`sales-order`, the receipts of
//! its purchase orders and those that reserved stock for it). Read from the stored receipts;
//! nothing is written. Requires `inventory.reservation.read`, as the receipts read does.
use super::{ExpectedOrder, Receipt, orders, receipts};
use crate::{
    query::{Inventory, authorize},
    values::{is_pieces, of_article, shown},
};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use futures_util::TryStreamExt;
use mongodb::bson::{Document, doc};
use nabs_record_file::{Entry, Link, RecordRef, Source, Timeline};
use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};
use uuid::Uuid;

pub(super) const READ: &str = "inventory.reservation.read";
pub(crate) const RECEIPT: &str = "goods-receipt";
const PURCHASE_ORDER: &str = "order-purchase-order";
const SALES_ORDER: &str = "sales-order";
/// Receipts one timeline shows at most; a purchase order has a few.
const MAX_RECEIPTS: i64 = 100;
const MAX_ORDERS: i64 = 50;
const DB_TIME: Duration = Duration::from_secs(5);

fn purchase_order(id: Uuid, number: Option<&str>) -> RecordRef {
    RecordRef::new(PURCHASE_ORDER, id, number)
}

fn link(record: RecordRef, state: Option<&str>) -> Link {
    let timeline = match record.kind.as_str() {
        PURCHASE_ORDER => format!("/v1/procurement/timeline/{PURCHASE_ORDER}/{}", record.id),
        SALES_ORDER => format!("/v1/sales/timeline/{SALES_ORDER}/{}", record.id),
        _ => format!("/v1/inventory/timeline/{}/{}", record.kind, record.id),
    };
    Link {
        record,
        state: state.map(str::to_owned),
        timeline,
    }
}

/// "3 x NM-1000, 2.35 M PRT-1".
pub(super) fn goods(receipt: &Receipt) -> String {
    (receipt.lines.iter())
        .map(|line| {
            if is_pieces(&line.unit) {
                format!("{} x {}", line.quantity, line.sku)
            } else {
                of_article(line.quantity, &line.unit, &line.sku)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// One receipt as an entry: who booked what against which purchase order, and the Sales orders
/// whose waiting lines got the stock.
fn entry(receipt: &Receipt, number: Option<&str>) -> Option<Entry> {
    let record = RecordRef::new(RECEIPT, receipt.key.receipt_id, None);
    let at = receipt.recorded_at.try_to_rfc3339_string().ok()?;
    let lines = goods(receipt);
    let not_accepted = receipt
        .not_accepted
        .iter()
        .map(|line| {
            let goods = &line.goods;
            if is_pieces(&goods.unit) {
                format!("{} x {}", goods.quantity, line.sku)
            } else {
                of_article(goods.quantity, &goods.unit, &line.sku)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let complete = receipt.completes_order.unwrap_or_else(|| {
        receipt
            .lines
            .iter()
            .all(|line| line.received_total >= line.ordered)
    });
    let po = number.map_or_else(|| "a purchase order".to_owned(), str::to_owned);
    let key = if receipt.lines.is_empty() {
        "goods-receipt.not-accepted"
    } else {
        "goods-receipt.received"
    };
    let mut text = match (receipt.lines.is_empty(), complete) {
        (true, _) => format!("Delivery for {po} not accepted: {not_accepted}"),
        (false, true) => format!("Goods received for {po}: {lines}"),
        (false, false) => format!("Goods received for {po}: {lines} (partly)"),
    };
    if !receipt.lines.is_empty() && !not_accepted.is_empty() {
        text = format!("{text}; not accepted: {not_accepted}");
    }
    let mut entry = Entry::new(&record, "received", &at, Source::User, key, text)
        .by(
            Some(&receipt.actor_id.to_string()),
            receipt.actor_name.as_deref(),
        )
        .param("purchase_order", number.unwrap_or_default())
        .param("lines", lines)
        .param("complete", complete.to_string())
        .refer(purchase_order(receipt.purchase_order_id, number));
    if !not_accepted.is_empty() {
        entry = entry.param("not_accepted", not_accepted);
    }
    let mut reserved: Vec<Uuid> = Vec::new();
    for allocation in &receipt.allocations {
        if !reserved.contains(&allocation.sales_order_id) {
            reserved.push(allocation.sales_order_id);
        }
    }
    if !reserved.is_empty() {
        let mut units: BTreeMap<&str, i64> = BTreeMap::new();
        for allocation in &receipt.allocations {
            *units.entry(&allocation.unit).or_default() += i64::from(allocation.quantity);
        }
        let sums = units.into_iter().map(|(unit, steps)| {
            let value = shown(steps, unit);
            if is_pieces(unit) {
                value
            } else {
                format!("{value} {unit}")
            }
        });
        entry = entry.param("reserved", sums.collect::<Vec<_>>().join(", "));
    }
    for order in reserved {
        entry = entry.refer(RecordRef::new(SALES_ORDER, order, None));
    }
    Some(entry)
}

/// The entries of these receipts with the purchase order numbers Inventory learned, and links
/// to each receipt and its purchase order.
fn timeline(
    record: RecordRef,
    found: &[Receipt],
    expected: &HashMap<Uuid, ExpectedOrder>,
) -> Result<Timeline, StatusCode> {
    let mut timeline = Timeline::new(record);
    for receipt in found {
        let order = expected.get(&receipt.purchase_order_id);
        let number = order.and_then(|order| order.purchase_order_number.as_deref());
        timeline
            .entries
            .push(entry(receipt, number).ok_or(StatusCode::SERVICE_UNAVAILABLE)?);
        timeline.links.push(link(
            RecordRef::new(RECEIPT, receipt.key.receipt_id, None),
            None,
        ));
        let state = order.map(|order| match order.state {
            super::OrderState::Open => "open",
            super::OrderState::Received => "received",
            super::OrderState::Cancelled => "cancelled",
        });
        timeline.links.push(link(
            purchase_order(receipt.purchase_order_id, number),
            state,
        ));
        if timeline.record.kind == RECEIPT {
            for allocation in &receipt.allocations {
                timeline.links.push(link(
                    RecordRef::new(SALES_ORDER, allocation.sales_order_id, None),
                    None,
                ));
            }
        }
    }
    Ok(timeline.finish())
}

fn scoped(scope: nabs_identity::Scope) -> Document {
    doc! {
        "_id.tenantId": scope.tenant.to_string(),
        "_id.organizationId": scope.organization.to_string(),
    }
}

pub(super) async fn read(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, String)>,
) -> Result<Json<Timeline>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let id = super::http::id(&id)?;
    let db = &state.db;
    let read = async {
        let mut receipt_filter = scoped(scope);
        let mut known: Vec<ExpectedOrder> = Vec::new();
        match kind.as_str() {
            RECEIPT => {
                receipt_filter.insert("_id.receiptId", id.to_string());
            }
            PURCHASE_ORDER => {
                receipt_filter.insert("purchaseOrderId", id.to_string());
            }
            SALES_ORDER => {
                let mut filter = scoped(scope);
                filter.insert("salesOrderId", id.to_string());
                known = orders(db)
                    .find(filter)
                    .limit(MAX_ORDERS)
                    .await?
                    .try_collect()
                    .await?;
                let ids: Vec<String> = known
                    .iter()
                    .map(|order| order.key.purchase_order_id.to_string())
                    .collect();
                receipt_filter.insert(
                    "$or",
                    vec![
                        doc! {"purchaseOrderId": {"$in": ids}},
                        doc! {"allocations.salesOrderId": id.to_string()},
                    ],
                );
            }
            _ => return Ok(Err(StatusCode::NOT_FOUND)),
        }
        let found: Vec<Receipt> = receipts(db)
            .find(receipt_filter)
            .sort(doc! {"recordedAt": -1})
            .limit(MAX_RECEIPTS)
            .await?
            .try_collect()
            .await?;
        let missing: Vec<String> = found
            .iter()
            .map(|receipt| receipt.purchase_order_id)
            .filter(|po| !known.iter().any(|order| order.key.purchase_order_id == *po))
            .map(|po| po.to_string())
            .collect();
        if !missing.is_empty() {
            let mut filter = scoped(scope);
            filter.insert("_id.purchaseOrderId", doc! {"$in": missing});
            let more: Vec<ExpectedOrder> = orders(db)
                .find(filter)
                .limit(MAX_RECEIPTS)
                .await?
                .try_collect()
                .await?;
            known.extend(more);
        }
        Ok::<_, mongodb::error::Error>(Ok((found, known)))
    };
    let (found, known) = tokio::time::timeout(DB_TIME, read)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??;
    let record = match kind.as_str() {
        RECEIPT => {
            let receipt = found.first().ok_or(StatusCode::NOT_FOUND)?;
            RecordRef::new(RECEIPT, receipt.key.receipt_id, None)
        }
        PURCHASE_ORDER => {
            let number = known
                .iter()
                .find(|order| order.key.purchase_order_id == id)
                .and_then(|order| order.purchase_order_number.as_deref());
            if number.is_none() && found.is_empty() {
                return Err(StatusCode::NOT_FOUND);
            }
            purchase_order(id, number)
        }
        _ => RecordRef::new(SALES_ORDER, id, None),
    };
    let expected = known
        .into_iter()
        .map(|order| (order.key.purchase_order_id, order))
        .collect();
    timeline(record, &found, &expected).map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::{self, DateTime};

    fn receipt(complete: bool) -> Receipt {
        bson::from_document(doc! {
            "_id": {"tenantId": Uuid::from_u128(1).to_string(),
                    "organizationId": Uuid::from_u128(2).to_string(),
                    "receiptId": Uuid::from_u128(3).to_string()},
            "purchaseOrderId": Uuid::from_u128(4).to_string(),
            "actorId": Uuid::from_u128(5).to_string(),
            "actorName": "Synthetic Receiver",
            "request": [],
            "lines": [{"lineId": Uuid::from_u128(6).to_string(), "sku": "BRG-6204",
                       "productRevision": null, "quantity": 4, "receivedTotal": 4,
                       "ordered": if complete { 4 } else { 10 }}],
            "allocations": [{"salesOrderId": Uuid::from_u128(7).to_string(),
                             "lineId": Uuid::from_u128(8).to_string(), "sku": "BRG-6204",
                             "productRevision": null, "quantity": 3, "deliveryDate": "2027-01-05"}],
            "messageId": Uuid::from_u128(9).to_string(),
            "recordedAt": DateTime::from_millis(1_766_000_000_000),
            "schemaVersion": 1,
        })
        .unwrap()
    }

    #[test]
    fn a_receipt_names_its_purchase_order_lines_and_the_orders_it_reserved_for() {
        let entry = entry(&receipt(false), Some("PO-00000007")).unwrap();
        assert_eq!(entry.source, Source::User);
        assert_eq!(entry.title.key, "goods-receipt.received");
        assert_eq!(
            entry.title.text,
            "Goods received for PO-00000007: 4 x BRG-6204 (partly)"
        );
        assert_eq!(entry.title.params["reserved"], "3");
        assert_eq!(entry.title.params["complete"], "false");
        assert_eq!(
            entry.actor.as_ref().and_then(|a| a.name.as_deref()),
            Some("Synthetic Receiver")
        );
        let kinds: Vec<&str> = entry.refs.iter().map(|r| r.kind.as_str()).collect();
        assert_eq!(kinds, [PURCHASE_ORDER, SALES_ORDER]);
        assert_eq!(entry.refs[0].number.as_deref(), Some("PO-00000007"));
        assert_eq!(
            entry.id,
            "goods-receipt:00000000-0000-0000-0000-000000000003:received"
        );
    }

    #[test]
    fn a_receipt_is_partial_while_another_line_of_the_order_is_open() {
        let text = |receipt: &Receipt| entry(receipt, Some("PO-00000007")).unwrap().title.text;
        let whole = "Goods received for PO-00000007: 4 x BRG-6204";
        // Its own line came in full; what else the order has is known only from the booking.
        let mut receipt = receipt(true);
        assert_eq!(text(&receipt), whole);
        receipt.completes_order = Some(true);
        assert_eq!(text(&receipt), whole);
        receipt.completes_order = Some(false);
        assert_eq!(text(&receipt), format!("{whole} (partly)"));
    }

    #[test]
    fn a_receipt_says_what_was_not_accepted() {
        let mut receipt = receipt(false);
        receipt.not_accepted = vec![super::super::NotAcceptedLine {
            sku: "BRG-6204".into(),
            goods: super::super::NotAccepted {
                line_id: Uuid::from_u128(6),
                quantity: 2,
                unit: "EA".into(),
                reason: super::super::Reason::Damaged,
                note: None,
            },
        }];
        let some = entry(&receipt, Some("PO-00000007")).unwrap();
        assert_eq!(some.title.key, "goods-receipt.received");
        assert_eq!(
            some.title.text,
            "Goods received for PO-00000007: 4 x BRG-6204 (partly); not accepted: 2 x BRG-6204"
        );
        receipt.lines.clear();
        receipt.completes_order = Some(false);
        let none = entry(&receipt, Some("PO-00000007")).unwrap();
        assert_eq!(none.title.key, "goods-receipt.not-accepted");
        assert_eq!(none.title.params["not_accepted"], "2 x BRG-6204");
        assert_eq!(
            none.title.text,
            "Delivery for PO-00000007 not accepted: 2 x BRG-6204"
        );
    }

    #[test]
    fn the_order_file_part_links_each_receipt_and_its_purchase_order() {
        let order = RecordRef::new(SALES_ORDER, Uuid::from_u128(7), None);
        let found = [receipt(true)];
        let part = timeline(order, &found, &HashMap::new()).unwrap();
        assert_eq!(part.entries.len(), 1);
        assert_eq!(
            part.entries[0].title.text,
            "Goods received for a purchase order: 4 x BRG-6204"
        );
        let links: Vec<&str> = part.links.iter().map(|l| l.timeline.as_str()).collect();
        assert_eq!(
            links,
            [
                "/v1/inventory/timeline/goods-receipt/00000000-0000-0000-0000-000000000003",
                "/v1/procurement/timeline/order-purchase-order/00000000-0000-0000-0000-000000000004",
            ]
        );
    }
}
