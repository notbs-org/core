use super::{SavedOrder, Store, older, partial};
use crate::domain::OrderView;
use mongodb::{
    Collection, IndexModel,
    bson::{Document, doc},
    error::Error,
    options::IndexOptions,
};
use nabs_identity::Scope;
use serde::{Serialize, de::DeserializeOwned};
use std::{fmt, time::Duration};
use uuid::Uuid;

struct Fields {
    tenant: &'static str,
    organization: &'static str,
    id: &'static str,
    created_at: &'static str,
    number: &'static str,
    customer_id: &'static str,
    customer_code: &'static str,
    /// Where the order keeps its delivery note numbers; partial-delivery orders keep none.
    delivery_note: Option<&'static str>,
    /// Every path an article code can have; orders stored with one line used `draft.line`.
    sku: &'static [&'static str],
}

const LEGACY: Fields = Fields {
    tenant: "tenant_id",
    organization: "organization_id",
    id: "draft.id",
    created_at: "draft.created_at",
    number: "confirmation.order_number",
    customer_id: "draft.customer.id",
    customer_code: "draft.customer.code",
    delivery_note: Some("shipments.delivery_note_number"),
    sku: &["draft.lines.sku", "draft.line.sku"],
};

const PARTIAL: Fields = Fields {
    tenant: "_id.tenant_id",
    organization: "_id.organization_id",
    id: "_id.id",
    created_at: "created_at",
    number: "confirmation.number",
    customer_id: "customer.id",
    customer_code: "customer.code",
    delivery_note: None,
    sku: &["lines.sku"],
};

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
}

#[derive(Serialize)]
pub(crate) struct Entry {
    pub order_number: Option<String>,
    pub order: OrderView,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    Legacy,
    PartialDelivery,
}

/// Where a page of the combined directory ends. Late orders come first, by delivery date and
/// ID; then every other order, newest first.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Cursor {
    Late { delivery_date: String, id: Uuid },
    Rest { id: Uuid, kind: Kind },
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
        let (id, kind) = value.split_once(':')?;
        let kind = match kind {
            "legacy" => Kind::Legacy,
            "partial-delivery" => Kind::PartialDelivery,
            _ => return None,
        };
        Some(Self::Rest {
            id: canonical(id)?,
            kind,
        })
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Late { delivery_date, id } => write!(formatter, "late:{delivery_date}:{id}"),
            Self::Rest { id, kind } => {
                let kind = match kind {
                    Kind::Legacy => "legacy",
                    Kind::PartialDelivery => "partial-delivery",
                };
                write!(formatter, "{id}:{kind}")
            }
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum CombinedEntry {
    Legacy {
        order_number: Option<String>,
        order: Box<OrderView>,
        /// Confirmed, past its delivery date and goods still to ship.
        late: bool,
    },
    PartialDelivery {
        order_number: Option<String>,
        order: Box<partial::View>,
        late: bool,
    },
}

impl CombinedEntry {
    fn legacy(order: SavedOrder, today: &str) -> Self {
        let late = order.is_late(today);
        let Entry {
            order_number,
            mut order,
        } = order.directory_entry();
        order.drop_texts();
        Self::Legacy {
            order_number,
            order: Box::new(order),
            late,
        }
    }

    pub(crate) fn id(&self) -> Uuid {
        self.rest_position().0
    }

    pub(crate) fn set_tags(&mut self, tags: Vec<String>) {
        match self {
            Self::Legacy { order, .. } => order.set_tags(tags),
            Self::PartialDelivery { order, .. } => order.tags = Some(tags),
        }
    }

    fn created_at(&self) -> &str {
        match self {
            Self::Legacy { order, .. } => order.created_at(),
            Self::PartialDelivery { order, .. } => &order.created_at,
        }
    }

    fn rest_position(&self) -> (Uuid, Kind) {
        match self {
            Self::Legacy { order, .. } => (order.id(), Kind::Legacy),
            Self::PartialDelivery { order, .. } => (order.id, Kind::PartialDelivery),
        }
    }
}

pub(crate) enum CombinedRead {
    Page {
        items: Vec<CombinedEntry>,
        next: Option<Cursor>,
    },
    AmbiguousNumber,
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

impl Fields {
    fn keys(&self, field: &str) -> Document {
        doc! { self.tenant: 1, self.organization: 1, field: 1 }
    }

    fn newest_first(&self) -> IndexModel {
        let mut keys = doc! { self.tenant: 1, self.organization: 1, self.created_at: -1 };
        keys.insert(self.id, -1);
        IndexModel::builder().keys(keys).build()
    }

    fn search_indexes(&self) -> impl Iterator<Item = IndexModel> + '_ {
        [self.customer_id, self.customer_code]
            .into_iter()
            .chain(self.sku.iter().copied())
            .map(|field| {
                let mut keys = self.keys(field);
                keys.insert(self.id, 1);
                IndexModel::builder().keys(keys).build()
            })
    }

    fn query(&self, scope: Scope, filter: Option<&Filter>) -> Document {
        let mut query = doc! {
            self.tenant: scope.tenant.to_string(),
            self.organization: scope.organization.to_string(),
        };
        match filter {
            Some(Filter::Number(value)) => {
                query.insert(self.number, doc! { "$eq": value, "$type": "string" })
            }
            Some(Filter::OrderId(value)) => query.insert(self.id, value.to_string()),
            Some(Filter::Ids(ids)) => query.insert(self.id, doc! { "$in": ids }),
            Some(Filter::CustomerId(value)) => query.insert(self.customer_id, value.to_string()),
            Some(Filter::CustomerCode(value)) => query.insert(self.customer_code, value),
            Some(Filter::DeliveryNote(value)) => match self.delivery_note {
                Some(path) => query.insert(path, value),
                None => query.insert(self.id, doc! { "$in": [] }),
            },
            Some(Filter::Sku(value)) => match self.sku {
                [path] => query.insert(*path, value),
                paths => query.insert(
                    "$or",
                    paths
                        .iter()
                        .map(|path| doc! { *path: value.as_str() })
                        .collect::<Vec<_>>(),
                ),
            },
            None => None,
        };
        query
    }

    fn rest_query(
        &self,
        scope: Scope,
        filter: Option<&Filter>,
        after: Option<&(String, Uuid, Kind)>,
        kind: Kind,
    ) -> Document {
        let mut query = self.query(scope, filter);
        if let Some((created_at, id, after_kind)) = after {
            let same = if kind > *after_kind { "$lte" } else { "$lt" };
            query.insert(
                "$and",
                vec![older((self.created_at, created_at), (self.id, *id), same)],
            );
        }
        query
    }
}

pub(super) async fn create_indexes(orders: &Collection<SavedOrder>) -> Result<(), Error> {
    let number = IndexModel::builder()
        .keys(LEGACY.keys(LEGACY.number))
        .options(
            IndexOptions::builder()
                .unique(true)
                .partial_filter_expression(doc! { LEGACY.number: { "$type": "string" } })
                .build(),
        )
        .build();
    orders
        .create_indexes(
            [number, LEGACY.newest_first()]
                .into_iter()
                .chain(LEGACY.search_indexes()),
        )
        .await?;
    Ok(())
}

pub(super) fn partial_indexes() -> impl Iterator<Item = IndexModel> {
    let by_id = IndexModel::builder().keys(PARTIAL.keys(PARTIAL.id)).build();
    let mut keys = PARTIAL.keys(PARTIAL.number);
    keys.insert(PARTIAL.id, 1);
    let by_number = IndexModel::builder().keys(keys).build();
    [by_id, by_number, PARTIAL.newest_first()]
        .into_iter()
        .chain(PARTIAL.search_indexes())
}

async fn read_rows<T: DeserializeOwned + Send + Sync>(
    orders: &Collection<T>,
    query: Document,
    fields: &Fields,
    cap: usize,
) -> Result<Vec<T>, Error> {
    let mut cursor = orders
        .find(query)
        .sort(doc! { fields.created_at: -1, fields.id: -1 })
        .limit(cap as i64)
        .max_time(Duration::from_secs(2))
        .await?;
    let mut rows = Vec::new();
    while cursor.advance().await? {
        rows.push(cursor.deserialize_current()?);
    }
    Ok(rows)
}

impl Store {
    pub(crate) async fn directory(
        &self,
        scope: Scope,
        filter: Option<Filter>,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<(Vec<Entry>, Option<Uuid>), Error> {
        let query = LEGACY.query(scope, filter.as_ref());
        let (orders, next) = self.page_orders(scope, query, after, limit).await?;
        Ok((
            orders
                .into_iter()
                .map(SavedOrder::directory_entry)
                .collect(),
            next,
        ))
    }

    /// Orders that are late now, by delivery date and ID. Only single-delivery orders have a
    /// delivery date. Bounded like the overdue list on the Today view.
    async fn late_orders(
        &self,
        scope: Scope,
        filter: Option<&Filter>,
        today: &str,
    ) -> Result<Vec<SavedOrder>, Error> {
        let mut query = LEGACY.query(scope, filter);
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
    ) -> Result<CombinedRead, Error> {
        if matches!(filter, Some(Filter::Number(_))) {
            // A second candidate is sufficient to detect ambiguity even at limit=1.
            let partials = partial::collection(self.database());
            let legacy = read_rows(&self.orders, LEGACY.query(scope, filter), &LEGACY, 2);
            let partial = read_rows(&partials, PARTIAL.query(scope, filter), &PARTIAL, 2);
            let (legacy, partial) = tokio::try_join!(legacy, partial)?;
            if legacy.len() + partial.len() > 1 {
                return Ok(CombinedRead::AmbiguousNumber);
            }
            let items = legacy
                .into_iter()
                .map(|order| CombinedEntry::legacy(order, today))
                .chain(partial.into_iter().map(partial_entry))
                .collect();
            return Ok(CombinedRead::Page { items, next: None });
        }
        let late = self.late_orders(scope, filter, today).await?;
        let late_ids: Vec<String> = late
            .iter()
            .map(|order| order.draft.id.to_string())
            .collect();
        let late_position = |order: &SavedOrder| Cursor::Late {
            delivery_date: order.draft.delivery_date().unwrap_or_default().to_owned(),
            id: order.draft.id,
        };
        let page: Vec<SavedOrder> = match &after {
            Some(Cursor::Rest { .. }) => Vec::new(),
            Some(Cursor::Late { delivery_date, id }) => late
                .into_iter()
                .filter(|order| {
                    let date = order.draft.delivery_date().unwrap_or_default();
                    (date, order.draft.id) > (delivery_date.as_str(), *id)
                })
                .collect(),
            None => late,
        };
        let rest_after = match after {
            Some(Cursor::Rest { id, kind }) => Some((id, kind)),
            _ => None,
        };
        if page.len() >= limit {
            let more = page.len() > limit
                || !self
                    .rest_page(scope, filter, None, 1, &late_ids, today)
                    .await?
                    .is_empty();
            let next = page[..limit].last().filter(|_| more).map(late_position);
            let items = page
                .into_iter()
                .take(limit)
                .map(|order| CombinedEntry::legacy(order, today))
                .collect();
            return Ok(CombinedRead::Page { items, next });
        }
        let mut items: Vec<CombinedEntry> = page
            .into_iter()
            .map(|order| CombinedEntry::legacy(order, today))
            .collect();
        let room = limit - items.len();
        let mut rest = self
            .rest_page(scope, filter, rest_after, room + 1, &late_ids, today)
            .await?;
        let has_more = rest.len() > room;
        rest.truncate(room);
        let next = if has_more {
            rest.last().map(|entry| {
                let (id, kind) = entry.rest_position();
                Cursor::Rest { id, kind }
            })
        } else {
            None
        };
        items.extend(rest);
        Ok(CombinedRead::Page { items, next })
    }

    /// Every order that is not late, newest first.
    async fn rest_page(
        &self,
        scope: Scope,
        filter: Option<&Filter>,
        after: Option<(Uuid, Kind)>,
        cap: usize,
        late_ids: &[String],
        today: &str,
    ) -> Result<Vec<CombinedEntry>, Error> {
        let after = match after {
            None => None,
            Some((id, kind)) => {
                let created_at = match kind {
                    Kind::Legacy => self
                        .get(scope, id)
                        .await?
                        .map(|order| order.draft.created_at().to_owned()),
                    Kind::PartialDelivery => partial::created_at(self, scope, id).await?,
                };
                let Some(created_at) = created_at else {
                    return Ok(Vec::new());
                };
                Some((created_at, id, kind))
            }
        };
        let mut legacy_query = LEGACY.rest_query(scope, filter, after.as_ref(), Kind::Legacy);
        if !late_ids.is_empty() {
            legacy_query.insert(LEGACY.id, doc! {"$nin": late_ids});
        }
        let partials = partial::collection(self.database());
        let legacy = read_rows(&self.orders, legacy_query, &LEGACY, cap);
        let partial = read_rows(
            &partials,
            PARTIAL.rest_query(scope, filter, after.as_ref(), Kind::PartialDelivery),
            &PARTIAL,
            cap,
        );
        let (legacy, partial) = tokio::try_join!(legacy, partial)?;
        let mut items: Vec<_> = legacy
            .into_iter()
            .map(|order| CombinedEntry::legacy(order, today))
            .chain(partial.into_iter().map(partial_entry))
            .collect();
        items.sort_unstable_by(|a, b| {
            let ((a_id, a_kind), (b_id, b_kind)) = (a.rest_position(), b.rest_position());
            (b.created_at(), b_id)
                .cmp(&(a.created_at(), a_id))
                .then(a_kind.cmp(&b_kind))
        });
        items.truncate(cap);
        Ok(items)
    }
}

fn partial_entry(order: partial::Order) -> CombinedEntry {
    let order = order.into_view(true);
    CombinedEntry::PartialDelivery {
        order_number: order.order_number.clone(),
        order: Box::new(order),
        late: false,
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
            Cursor::Rest {
                id,
                kind: Kind::PartialDelivery,
            },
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
