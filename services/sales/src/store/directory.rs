use super::{SavedOrder, Store, newest_first, scoped};
use crate::domain::OrderView;
use mongodb::{
    Collection, IndexModel,
    bson::{Document, doc},
    error::Error,
    options::IndexOptions,
};
use nabs_identity::Scope;
use serde::Serialize;
use std::{fmt, time::Duration};
use uuid::Uuid;

const NUMBER: &str = "confirmation.order_number";
const CUSTOMER_ID: &str = "draft.customer.id";
const CUSTOMER_CODE: &str = "draft.customer.code";
/// Every path an article code can have; orders stored with one line used `draft.line`.
const SKU: [&str; 2] = ["draft.lines.sku", "draft.line.sku"];

pub(crate) enum Filter {
    /// Orders with one of these IDs, such as the orders carrying a tag.
    Ids(Vec<String>),
    Number(String),
    OrderId(Uuid),
    CustomerId(Uuid),
    CustomerCode(String),
    Sku(String),
    /// The delivery note of one of the order's shipments.
    DeliveryNote(String),
    /// Orders with something delivered or done that is not billed yet; the company's own
    /// projects never are.
    ToBill,
}

/// Every delivery note and every service done is billed once, so the numbers tell whether
/// something is left.
pub(super) fn to_bill(mut query: Document) -> Document {
    let size = |field: &str| doc! {"$size": {"$ifNull": [field, []]}};
    query.insert("draft.status", "confirmed");
    query.insert("draft.internal", doc! {"$ne": true});
    query.insert(
        "$expr",
        doc! {"$or": [
            {"$gt": [size("$shipments"), size("$billed_shipments")]},
            {"$gt": [size("$services_done"), size("$billed_services")]},
        ]},
    );
    query
}

#[derive(Serialize)]
pub(crate) struct Entry {
    pub order_number: Option<String>,
    pub order: OrderView,
}

/// Where a page of the combined directory ends. Late orders come first, by delivery date and
/// ID; then every other order, newest first.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Cursor {
    Late { delivery_date: String, id: Uuid },
    Rest(Uuid),
}

fn canonical(id: &str) -> Option<Uuid> {
    let uuid: Uuid = id.parse().ok()?;
    (!uuid.is_nil() && uuid.to_string() == id).then_some(uuid)
}

impl Cursor {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        if let Some(late) = value.strip_prefix("late:") {
            let (date, id) = late.split_once(':')?;
            crate::domain::parse_date(date)?;
            return Some(Self::Late {
                delivery_date: date.to_owned(),
                id: canonical(id)?,
            });
        }
        canonical(value.strip_suffix(":legacy")?).map(Self::Rest)
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Late { delivery_date, id } => write!(formatter, "late:{delivery_date}:{id}"),
            Self::Rest(id) => write!(formatter, "{id}:legacy"),
        }
    }
}

/// `kind` is always `legacy`; clients of the v1 contract read it.
#[derive(Serialize)]
#[serde(tag = "kind", rename = "legacy")]
pub(crate) struct CombinedEntry {
    order_number: Option<String>,
    pub order: OrderView,
    /// Confirmed, past its delivery date and goods still to ship.
    late: bool,
}

impl CombinedEntry {
    fn new(order: SavedOrder, today: &str) -> Self {
        let late = order.is_late(today);
        let Entry {
            order_number,
            mut order,
        } = order.directory_entry();
        order.drop_texts();
        Self {
            order_number,
            order,
            late,
        }
    }
}

impl SavedOrder {
    pub(super) fn directory_entry(self) -> Entry {
        let order_number = self
            .confirmation
            .as_ref()
            .map(|confirmation| confirmation.order_number.clone());
        let (shipments, services) = (
            self.billed_shipments().to_vec(),
            self.billed_services().to_vec(),
        );
        Entry {
            order_number,
            order: self.view().with_billing((&shipments, &services), None),
        }
    }
}

fn search(scope: Scope, filter: Option<&Filter>) -> Document {
    let mut query = scoped(scope);
    match filter {
        Some(Filter::Number(value)) => {
            query.insert(NUMBER, doc! { "$eq": value, "$type": "string" })
        }
        Some(Filter::OrderId(value)) => query.insert("draft.id", value.to_string()),
        Some(Filter::Ids(ids)) => query.insert("draft.id", doc! { "$in": ids }),
        Some(Filter::CustomerId(value)) => query.insert(CUSTOMER_ID, value.to_string()),
        Some(Filter::CustomerCode(value)) => query.insert(CUSTOMER_CODE, value),
        Some(Filter::DeliveryNote(value)) => query.insert("shipments.delivery_note_number", value),
        Some(Filter::Sku(value)) => query.insert(
            "$or",
            SKU.map(|path| doc! { path: value.as_str() }).to_vec(),
        ),
        Some(Filter::ToBill) => return to_bill(query),
        None => None,
    };
    query
}

pub(super) async fn create_indexes(orders: &Collection<SavedOrder>) -> Result<(), Error> {
    let number = IndexModel::builder()
        .keys(doc! { "tenant_id": 1, "organization_id": 1, NUMBER: 1 })
        .options(
            IndexOptions::builder()
                .unique(true)
                .partial_filter_expression(doc! { NUMBER: { "$type": "string" } })
                .build(),
        )
        .build();
    let searches = [CUSTOMER_ID, CUSTOMER_CODE]
        .into_iter()
        .chain(SKU)
        .map(|field| {
            IndexModel::builder()
                .keys(doc! { "tenant_id": 1, "organization_id": 1, field: 1, "draft.id": 1 })
                .build()
        });
    orders
        .create_indexes(
            [number, newest_first("draft.created_at", "draft.id")]
                .into_iter()
                .chain(searches),
        )
        .await?;
    Ok(())
}

impl Store {
    pub(crate) async fn directory(
        &self,
        scope: Scope,
        filter: Option<Filter>,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<(Vec<Entry>, Option<Uuid>), Error> {
        let query = search(scope, filter.as_ref());
        let (orders, next) = self.page_orders(scope, query, after, limit).await?;
        Ok((
            orders
                .into_iter()
                .map(SavedOrder::directory_entry)
                .collect(),
            next,
        ))
    }

    /// Orders that are late now, by delivery date and ID. Bounded like the overdue list on the
    /// Today view.
    async fn late_orders(
        &self,
        scope: Scope,
        filter: Option<&Filter>,
        today: &str,
    ) -> Result<Vec<SavedOrder>, Error> {
        let mut query = search(scope, filter);
        query.insert("draft.status", "confirmed");
        query.insert("draft.delivery_date", doc! {"$lt": today});
        let mut cursor = self
            .orders
            .find(query)
            .sort(doc! {"draft.delivery_date": 1, "draft.id": 1})
            .limit(5000)
            .max_time(Duration::from_secs(2))
            .await?;
        let mut late = Vec::new();
        while cursor.advance().await? {
            let order: SavedOrder = cursor.deserialize_current()?;
            if order.is_late(today) {
                late.push(order);
            }
        }
        Ok(late)
    }

    pub(crate) async fn combined_directory(
        &self,
        scope: Scope,
        filter: Option<&Filter>,
        after: Option<Cursor>,
        limit: usize,
        today: &str,
    ) -> Result<(Vec<CombinedEntry>, Option<Cursor>), Error> {
        let entries = |orders: Vec<SavedOrder>| {
            orders
                .into_iter()
                .map(|order| CombinedEntry::new(order, today))
                .collect()
        };
        let late = self.late_orders(scope, filter, today).await?;
        let late_ids: Vec<String> = late
            .iter()
            .map(|order| order.draft.id.to_string())
            .collect();
        // Beside the filter, which can name the order ID itself.
        let mut rest = search(scope, filter);
        rest.insert("$nor", vec![doc! { "draft.id": { "$in": late_ids } }]);
        let (mut page, rest_after) = match after {
            Some(Cursor::Rest(id)) => (Vec::new(), Some(id)),
            Some(Cursor::Late { delivery_date, id }) => {
                let following = late
                    .into_iter()
                    .filter(|order| {
                        let date = order.draft.delivery_date().unwrap_or_default();
                        (date, order.draft.id) > (delivery_date.as_str(), id)
                    })
                    .collect();
                (following, None)
            }
            None => (late, None),
        };
        if page.len() >= limit {
            let more =
                page.len() > limit || !self.page_orders(scope, rest, None, 1).await?.0.is_empty();
            page.truncate(limit);
            let next = page.last().filter(|_| more).map(|order| Cursor::Late {
                delivery_date: order.draft.delivery_date().unwrap_or_default().to_owned(),
                id: order.draft.id,
            });
            return Ok((entries(page), next));
        }
        let (others, next) = self
            .page_orders(scope, rest, rest_after, limit - page.len())
            .await?;
        page.extend(others);
        Ok((entries(page), next.map(Cursor::Rest)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_name_the_late_phase_or_the_rest_and_nothing_else() {
        let id = Uuid::from_u128(7);
        for cursor in [
            Cursor::Late {
                delivery_date: "2026-12-01".into(),
                id,
            },
            Cursor::Rest(id),
        ] {
            assert!(Cursor::parse(&cursor.to_string()) == Some(cursor));
        }
        for wrong in [
            "late:2026-13-01:00000000-0000-0000-0000-000000000007",
            "late:00000000-0000-0000-0000-000000000007",
            "00000000-0000-0000-0000-000000000000:legacy",
            "00000000-0000-0000-0000-000000000007:other",
        ] {
            assert!(Cursor::parse(wrong).is_none(), "{wrong}");
        }
    }
}
