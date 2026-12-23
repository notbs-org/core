//! The purchases of one article, read from the issued purchase orders. Nothing is written.
use super::{DB_TIMEOUT, Failure, Record, Store, rfc3339, scoped};
use crate::{
    Scope,
    order_purchasing::{
        material_cost::{Price, Source, UsedLine},
        price_history::{Purchase, per_piece},
    },
};
use futures_util::TryStreamExt;
use jiff::{Timestamp, tz::TimeZone};
use mongodb::bson::{DateTime, doc};
use uuid::Uuid;

/// Purchase orders of one article that one answer reads, the latest first.
const MAX_ORDERS: i64 = 500;
/// The states of an order that agreed on a price with the supplier.
const BOUGHT: [&str; 3] = ["issued", "partly_received", "received"];

impl Record {
    /// The lines of this order that buy the article, at the price agreed now.
    pub(super) fn purchases(&self, sku: &str) -> Result<Vec<Purchase>, Failure> {
        let Some(issued) = self.issued.as_ref().filter(|_| self.consistent()) else {
            return Err(Failure::Unavailable);
        };
        let issued_on = Timestamp::from_millisecond(issued.issued_at.timestamp_millis())
            .map_err(|_| Failure::Unavailable)?
            .to_zoned_datetime(TimeZone::UTC)
            .date();
        let issued_at = rfc3339(issued.issued_at)?;
        self.lines
            .iter()
            .map(|line| &line.line)
            .filter(|line| line.part.as_ref().is_some_and(|part| part.sku == sku))
            .map(|line| {
                Ok(Purchase {
                    issued_on,
                    issued_at: issued_at.clone(),
                    purchase_order_id: self.purchase_order_id,
                    purchase_order_number: issued.number.clone(),
                    supplier: self.supplier.clone(),
                    unit_price: per_piece(&line.unit_price).map_err(|_| Failure::Unavailable)?,
                    article_version: line.article_version.clone(),
                })
            })
            .collect()
    }
}

impl Store {
    /// The price agreed on the latest purchase order issued before the material was used, one
    /// raised for this Sales order first. None if the article was not bought before.
    pub(crate) async fn price_before(
        &self,
        scope: Scope,
        sales_order_id: Uuid,
        used: UsedLine,
    ) -> Result<Option<(String, Price)>, Failure> {
        let until =
            DateTime::parse_rfc3339_str(&used.last_used_at).map_err(|_| Failure::Unavailable)?;
        let mut filter = scoped(scope);
        filter.insert("lines.sku", &used.sku);
        filter.insert("state", doc! {"$in": BOUGHT.to_vec()});
        filter.insert("issued.issuedAt", doc! {"$lte": until});
        let mut for_the_order = filter.clone();
        for_the_order.insert("salesOrderId", sales_order_id.to_string());
        for filter in [for_the_order, filter] {
            let record: Option<Record> = self
                .orders
                .find_one(filter)
                .sort(doc! {"issued.issuedAt": -1, "_id": -1})
                .max_time(DB_TIMEOUT)
                .await
                .map_err(|_| Failure::Unavailable)?;
            let Some(record) = record else { continue };
            let issued = record
                .issued
                .as_ref()
                .filter(|_| record.consistent())
                .ok_or(Failure::Unavailable)?;
            let line = record
                .lines
                .iter()
                .map(|line| &line.line)
                .find(|line| line.part.as_ref().is_some_and(|part| part.sku == used.sku))
                .ok_or(Failure::Unavailable)?;
            let price = Price {
                name: line.name.clone(),
                unit_price: Some(line.unit_price.clone()),
                purchase_order: Some(Source {
                    id: record.purchase_order_id,
                    number: issued.number.clone(),
                }),
            };
            return Ok(Some((used.sku, price)));
        }
        Ok(None)
    }

    /// The latest purchases of this SKU, newest first, and whether older ones were left out.
    /// Drafts are not agreed yet and cancelled orders were not bought.
    pub(crate) async fn purchases(
        &self,
        scope: Scope,
        sku: &str,
    ) -> Result<(Vec<Purchase>, bool), Failure> {
        let mut filter = scoped(scope);
        filter.insert("lines.sku", sku);
        filter.insert("state", doc! {"$in": BOUGHT.to_vec()});
        let records: Vec<Record> = self
            .orders
            .find(filter)
            .sort(doc! {"issued.issuedAt": -1, "_id": -1})
            .limit(MAX_ORDERS + 1)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let more = records.len() > MAX_ORDERS as usize;
        let mut purchases = Vec::new();
        for record in records.iter().take(MAX_ORDERS as usize) {
            purchases.extend(record.purchases(sku)?);
        }
        Ok((purchases, more))
    }
}
