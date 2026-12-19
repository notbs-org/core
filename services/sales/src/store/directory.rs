use super::{SavedOrder, Store, partial};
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
    number: &'static str,
    customer_id: &'static str,
    customer_code: &'static str,
    /// Every path an article code can have; orders stored with one line used `draft.line`.
    sku: &'static [&'static str],
}

const LEGACY: Fields = Fields {
    tenant: "tenant_id",
    organization: "organization_id",
    id: "draft.id",
    number: "confirmation.order_number",
    customer_id: "draft.customer.id",
    customer_code: "draft.customer.code",
    sku: &["draft.lines.sku", "draft.line.sku"],
};

const PARTIAL: Fields = Fields {
    tenant: "_id.tenant_id",
    organization: "_id.organization_id",
    id: "_id.id",
    number: "confirmation.number",
    customer_id: "customer.id",
    customer_code: "customer.code",
    sku: &["lines.sku"],
};

pub(crate) enum Filter {
    Number(String),
    OrderId(Uuid),
    CustomerId(Uuid),
    CustomerCode(String),
    Sku(String),
}

#[derive(Serialize)]
pub(crate) struct Entry {
    pub order_number: Option<String>,
    pub order: OrderView,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Legacy,
    PartialDelivery,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Cursor {
    id: Uuid,
    kind: Kind,
}

impl Cursor {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let (id, kind) = value.split_once(':')?;
        let uuid: Uuid = id.parse().ok()?;
        if uuid.is_nil() || uuid.to_string() != id {
            return None;
        }
        let kind = match kind {
            "legacy" => Kind::Legacy,
            "partial-delivery" => Kind::PartialDelivery,
            _ => return None,
        };
        Some(Self { id: uuid, kind })
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            Kind::Legacy => "legacy",
            Kind::PartialDelivery => "partial-delivery",
        };
        write!(formatter, "{}:{kind}", self.id)
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum CombinedEntry {
    Legacy(Box<Entry>),
    PartialDelivery {
        order_number: Option<String>,
        order: Box<partial::View>,
    },
}

impl CombinedEntry {
    fn cursor(&self) -> Cursor {
        match self {
            Self::Legacy(entry) => Cursor {
                id: entry.order.id(),
                kind: Kind::Legacy,
            },
            Self::PartialDelivery { order, .. } => Cursor {
                id: order.id,
                kind: Kind::PartialDelivery,
            },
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
            .and_then(|confirmation| confirmation.order_number.clone());
        Entry {
            order_number,
            order: self.view(),
        }
    }
}

impl Fields {
    fn keys(&self, field: &str) -> Document {
        doc! { self.tenant: 1, self.organization: 1, field: 1 }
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
            Some(Filter::CustomerId(value)) => query.insert(self.customer_id, value.to_string()),
            Some(Filter::CustomerCode(value)) => query.insert(self.customer_code, value),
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

    fn combined_query(
        &self,
        scope: Scope,
        filter: Option<&Filter>,
        after: Option<Cursor>,
        kind: Kind,
    ) -> Document {
        let mut query = self.query(scope, filter);
        if let Some(after) = after {
            let comparison = if kind > after.kind { "$gte" } else { "$gt" };
            query.insert(
                "$and",
                vec![doc! { self.id: { comparison: after.id.to_string() } }],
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
        .create_indexes([number].into_iter().chain(LEGACY.search_indexes()))
        .await?;
    Ok(())
}

pub(super) fn partial_indexes() -> impl Iterator<Item = IndexModel> {
    let by_id = IndexModel::builder().keys(PARTIAL.keys(PARTIAL.id)).build();
    let mut keys = PARTIAL.keys(PARTIAL.number);
    keys.insert(PARTIAL.id, 1);
    let by_number = IndexModel::builder().keys(keys).build();
    [by_id, by_number]
        .into_iter()
        .chain(PARTIAL.search_indexes())
}

async fn read_rows<T: DeserializeOwned + Send + Sync>(
    orders: &Collection<T>,
    query: Document,
    id_field: &str,
    cap: usize,
) -> Result<Vec<T>, Error> {
    let mut cursor = orders
        .find(query)
        .sort(doc! { id_field: 1 })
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
        let (orders, next) = self.page_orders(query, after, limit).await?;
        Ok((
            orders
                .into_iter()
                .map(SavedOrder::directory_entry)
                .collect(),
            next,
        ))
    }

    pub(crate) async fn combined_directory(
        &self,
        scope: Scope,
        filter: Option<&Filter>,
        after: Option<Cursor>,
        limit: usize,
        include_partial: bool,
    ) -> Result<CombinedRead, Error> {
        let exact_number = matches!(filter, Some(Filter::Number(_)));
        // A second candidate is sufficient to detect ambiguity even at limit=1.
        let cap = if exact_number { 2 } else { limit + 1 };
        let legacy = read_rows(
            &self.orders,
            LEGACY.combined_query(scope, filter, after, Kind::Legacy),
            LEGACY.id,
            cap,
        );
        let partial = async {
            if !include_partial {
                return Ok(Vec::new());
            }
            read_rows(
                &partial::collection(self.database()),
                PARTIAL.combined_query(scope, filter, after, Kind::PartialDelivery),
                PARTIAL.id,
                cap,
            )
            .await
        };
        let (legacy, partial) = tokio::try_join!(legacy, partial)?;
        if exact_number && legacy.len() + partial.len() > 1 {
            return Ok(CombinedRead::AmbiguousNumber);
        }
        let mut items: Vec<_> = legacy
            .into_iter()
            .map(|order| CombinedEntry::Legacy(Box::new(order.directory_entry())))
            .chain(partial.into_iter().map(|order| {
                let order = order.into_view(true);
                CombinedEntry::PartialDelivery {
                    order_number: order.order_number.clone(),
                    order: Box::new(order),
                }
            }))
            .collect();
        items.sort_unstable_by_key(CombinedEntry::cursor);
        let has_more = items.len() > limit;
        items.truncate(limit);
        let next = if has_more {
            items.last().map(CombinedEntry::cursor)
        } else {
            None
        };
        Ok(CombinedRead::Page { items, next })
    }
}
