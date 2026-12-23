//! The deliveries of one article, read from the purchase orders. Nothing is written.
use super::{DB_TIMEOUT, Failure, Record, Store, scoped};
use crate::{Scope, order_purchasing::delivery_times::Delivery};
use futures_util::TryStreamExt;
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use mongodb::bson::doc;

/// Purchase orders of one article that one answer reads, the latest first.
const MAX_ORDERS: i64 = 50;

impl Record {
    fn deliveries(&self, sku: &str) -> Result<Vec<Delivery>, Failure> {
        let Some(issued) = self.issued.as_ref().filter(|_| self.consistent()) else {
            return Err(Failure::Unavailable);
        };
        let issued_on = Timestamp::from_millisecond(issued.issued_at.timestamp_millis())
            .map_err(|_| Failure::Unavailable)?
            .to_zoned_datetime(TimeZone::UTC)
            .date();
        self.lines
            .iter()
            .filter(|line| line.line.part.as_ref().is_some_and(|part| part.sku == sku))
            .filter_map(|line| line.received_on.as_deref())
            .map(|received| {
                let received_on: Date = received.parse().map_err(|_| Failure::Unavailable)?;
                Ok(Delivery {
                    purchase_order_id: self.purchase_order_id,
                    purchase_order_number: issued.number.clone(),
                    supplier: self.supplier.clone(),
                    issued_on: issued_on.to_string(),
                    received_on: received.to_owned(),
                    days: (received_on - issued_on).get_days().max(0),
                })
            })
            .collect()
    }
}

impl Store {
    /// The fully received lines of this SKU on its latest orders.
    pub(crate) async fn deliveries(
        &self,
        scope: Scope,
        sku: &str,
    ) -> Result<Vec<Delivery>, Failure> {
        let mut filter = scoped(scope);
        filter.insert(
            "lines",
            doc! {"$elemMatch": {"sku": sku, "received_on": {"$exists": true}}},
        );
        filter.insert("state", doc! {"$in": ["partly_received", "received"]});
        let records: Vec<Record> = self
            .orders
            .find(filter)
            .sort(doc! {"issued.issuedAt": -1, "_id": -1})
            .limit(MAX_ORDERS)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let mut deliveries = Vec::new();
        for record in &records {
            deliveries.extend(record.deliveries(sku)?);
        }
        Ok(deliveries)
    }
}
