//! The timelines of purchase orders for Sales orders, read from what each order keeps: drafted,
//! issued, the supplier's confirmation and a cancellation. Nothing is written.
use super::{Confirmed, DB_TIMEOUT, Failure, Record, State, Store, rfc3339, scoped};
use crate::Scope;
use futures_util::TryStreamExt;
use mongodb::bson::doc;
use nabs_record_file::{Attachment, Entry, Link, RecordRef, Severity, Source, Timeline};
use uuid::Uuid;

pub(crate) const KIND: &str = "order-purchase-order";
pub(crate) const SALES_ORDER: &str = "sales-order";
/// A Sales order has a purchase order per supplier; more is not a small company's order.
const MAX_ORDERS: i64 = 50;

pub(crate) fn path(id: Uuid) -> String {
    format!("/v1/procurement/timeline/{KIND}/{id}")
}

fn state(state: State) -> &'static str {
    match state {
        State::Draft => "draft",
        State::Issued => "issued",
        State::PartlyReceived => "partly_received",
        State::Received => "received",
        State::Cancelled => "cancelled",
    }
}

impl Record {
    fn reference(&self) -> RecordRef {
        RecordRef::new(
            KIND,
            self.purchase_order_id,
            self.issued.as_ref().map(|issued| issued.number.as_str()),
        )
    }

    pub(super) fn entries(&self) -> Result<Vec<Entry>, Failure> {
        let record = self.reference();
        let sales_order = self
            .sales_order_id
            .map(|id| RecordRef::new(SALES_ORDER, id, None));
        let supplier = &self.supplier.name;
        let with_order = |entry: Entry| match &sales_order {
            Some(order) => entry.refer(order.clone()),
            None => entry,
        };
        let mut entries = vec![with_order(
            Entry::new(
                &record,
                "drafted",
                &rfc3339(self.created_at)?,
                Source::User,
                "order-purchase-order.drafted",
                format!("Purchase order drafted for {supplier}"),
            )
            .by(Some(&self.created_by.to_string()), None)
            .param("supplier", supplier),
        )];
        if let Some(issued) = &self.issued {
            let number = &issued.number;
            entries.push(with_order(
                Entry::new(
                    &record,
                    "issued",
                    &rfc3339(issued.issued_at)?,
                    Source::User,
                    "order-purchase-order.issued",
                    format!("Purchase order {number} issued to {supplier}"),
                )
                .by(
                    Some(&issued.actor_id.to_string()),
                    issued.actor_name.as_deref(),
                )
                .param("number", number)
                .param("supplier", supplier)
                .param("total", self.total.to_string())
                .param("expected_date", &self.expected_date)
                .attach(Attachment {
                    name: format!("{number}.pdf"),
                    media_type: "application/pdf".to_owned(),
                    href: Some(format!(
                        "/v1/procurement/order-purchase-orders/{}/issued/pdf",
                        self.purchase_order_id
                    )),
                    document_id: None,
                }),
            ));
        }
        // Every confirmation the supplier sent, also those a later one replaced.
        for confirmed in self.earlier_confirmations.iter().chain(&self.confirmed) {
            entries.push(with_order(self.confirmation(&record, confirmed)?));
        }
        if let Some(cancelled) = &self.cancelled {
            entries.push(with_order(
                Entry::new(
                    &record,
                    "cancelled",
                    &rfc3339(cancelled.cancelled_at)?,
                    Source::User,
                    "order-purchase-order.cancelled",
                    format!("Purchase order cancelled: {}", cancelled.reason),
                )
                .by(
                    Some(&cancelled.actor_id.to_string()),
                    cancelled.actor_name.as_deref(),
                )
                .param("reason", &cancelled.reason)
                .severity(Severity::Problem),
            ));
        }
        Ok(entries)
    }

    /// One supplier confirmation. A date later than the order expected, for the order or one
    /// of its lines, is a deviation and names the parts that come late.
    fn confirmation(&self, record: &RecordRef, confirmed: &Confirmed) -> Result<Entry, Failure> {
        let supplier = &self.supplier.name;
        let latest = confirmed
            .lines
            .iter()
            .map(|line| &line.delivery_date)
            .chain([&confirmed.delivery_date])
            .max()
            .unwrap_or(&confirmed.delivery_date);
        let late_lines: Vec<_> = self
            .lines
            .iter()
            .filter(|line| {
                let date = confirmed
                    .lines
                    .iter()
                    .find(|confirmed| confirmed.line_id == line.line_id)
                    .map_or(&confirmed.delivery_date, |confirmed| {
                        &confirmed.delivery_date
                    });
                *date > self.expected_date
            })
            .collect();
        let late: Vec<&str> = late_lines
            .iter()
            .filter_map(|line| line.line.part.as_ref().map(|part| part.sku.as_str()))
            .collect();
        let mut entry = Entry::new(
            record,
            &format!("confirmed:{}", confirmed.command_id),
            &rfc3339(confirmed.confirmed_at)?,
            Source::SupplierConfirmation,
            "order-purchase-order.confirmed",
            format!(
                "{supplier} confirmed delivery for {latest} (expected {})",
                self.expected_date
            ),
        )
        .by(
            Some(&confirmed.actor_id.to_string()),
            confirmed.actor_name.as_deref(),
        )
        .param("supplier", supplier)
        .param("delivery_date", latest)
        .param("expected_date", &self.expected_date);
        if let Some(reference) = &confirmed.supplier_reference {
            entry = entry.param("supplier_reference", reference);
        }
        if !late.is_empty() {
            entry = entry.param("late_parts", late.join(", "));
        }
        if !confirmed.amendments.is_empty() {
            entry = entry.param("amended_lines", confirmed.amendments.len().to_string());
        }
        if !late_lines.is_empty() || !confirmed.amendments.is_empty() {
            entry = entry.severity(Severity::Warning);
        }
        Ok(entry)
    }

    fn link(&self) -> Link {
        Link {
            record: self.reference(),
            state: Some(state(self.state).to_owned()),
            timeline: path(self.purchase_order_id),
        }
    }
}

impl Store {
    /// The timeline of one purchase order (`order-purchase-order`), or Procurement's part of a
    /// Sales order's file (`sales-order`): the entries of every purchase order raised for it.
    pub(crate) async fn timeline(
        &self,
        scope: Scope,
        kind: &str,
        id: Uuid,
    ) -> Result<Timeline, Failure> {
        let mut filter = scoped(scope);
        match kind {
            KIND => filter.extend(doc! {"_id": id.to_string()}),
            SALES_ORDER => filter.extend(super::for_order(id)),
            _ => return Err(Failure::NotFound),
        };
        let records: Vec<Record> = self
            .orders
            .find(filter)
            .sort(doc! {"_id": 1})
            .limit(MAX_ORDERS)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let mut timeline = if kind == KIND {
            let record = records.first().ok_or(Failure::NotFound)?;
            let mut timeline = Timeline::new(record.reference());
            if let Some(order) = record.sales_order_id.or(record.for_sales_order_id) {
                timeline.links.push(Link {
                    record: RecordRef::new(SALES_ORDER, order, None),
                    state: None,
                    timeline: format!("/v1/sales/timeline/{SALES_ORDER}/{order}"),
                });
            }
            timeline
        } else {
            let mut timeline = Timeline::new(RecordRef::new(SALES_ORDER, id, None));
            timeline.links = records.iter().map(Record::link).collect();
            timeline
        };
        for record in &records {
            timeline.entries.extend(record.entries()?);
        }
        Ok(timeline.finish())
    }
}
