//! Bounded observation of the Inventory-owned catalog balance snapshot.
use crate::values::shown;
use crate::{
    exact_stock,
    item::{Item, positive},
    preview::{self, Warehouse},
    query::{Inventory, authorize},
};
use axum::{
    Json,
    extract::{Path, Query, State, rejection::PathRejection, rejection::QueryRejection},
    http::{HeaderMap, StatusCode},
};
use mongodb::{
    Database, IndexModel,
    bson::{Bson, Document, doc},
    options::{Collation, Hint, IndexOptions, ReadPreference, SelectionCriteria},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, io, time::Duration};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

pub(super) const PATH: &str = "/v1/inventory/warehouses/{warehouse_id}/stock-threshold";
const PERMISSION: &str = "inventory.stock-threshold.read";
const INDEX: &str = "stock_threshold_scope_v1";
const MAX_BALANCES: usize = 256;
const MAX_AGE_SECONDS: i64 = 30;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Filters {
    unit: String,
    threshold: String,
}

#[derive(Serialize)]
pub(super) struct Answer {
    warehouse_id: Uuid,
    unit: String,
    threshold: String,
    observed_at: String,
    rows: Vec<Row>,
}

#[derive(Serialize)]
struct Row {
    sku: String,
    revision: Option<String>,
    available: String,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    physical_stock: Option<PhysicalStock>,
}

#[derive(Serialize)]
struct PhysicalStock {
    physical: String,
    held: String,
}

struct Balance {
    item: Item,
    available: i32,
    physical: Option<i32>,
}

impl Balance {
    fn decode(row: &Document, warehouse: Warehouse) -> Option<Self> {
        let key = row.get_document("_id").ok()?;
        let item = Item {
            unit: key.get_str("unit").ok()?.into(),
            sku: key.get_str("catalogSku").ok()?.into(),
            revision: match key.get("productRevision")? {
                Bson::Null => None,
                Bson::String(revision) => Some(revision.clone()),
                _ => return None,
            },
        };
        if !item.valid()
            || *key != warehouse.stock_in(&item.sku, item.revision.as_deref(), &item.unit)
            || row.get_i32("schemaVersion") != Ok(1)
        {
            return None;
        }
        let available = row.get_i32("available").ok().filter(|n| *n >= 0)?;
        let physical = row
            .get("onHand")
            .map(|value| value.as_i32().filter(|n| *n >= available).ok_or(()))
            .transpose()
            .ok()?;
        Some(Self {
            item,
            available,
            physical,
        })
    }

    fn view(self) -> Row {
        let text = |steps| shown(steps, &self.item.unit);
        Row {
            available: text(self.available),
            physical_stock: self.physical.map(|physical| PhysicalStock {
                physical: text(physical),
                held: text(physical - self.available),
            }),
            sku: self.item.sku,
            revision: self.item.revision,
        }
    }
}

pub(super) async fn get(
    State(state): State<Inventory>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<Filters>, QueryRejection>,
) -> Result<Json<Answer>, StatusCode> {
    let scope = authorize(&state.auth, &headers, PERMISSION)?;
    let Path(id) = path.map_err(|_| StatusCode::BAD_REQUEST)?;
    let warehouse_id = Uuid::try_parse(&id)
        .ok()
        .filter(|value| !value.is_nil() && value.to_string() == id)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let warehouse = Warehouse {
        tenant: scope.tenant,
        organization: scope.organization,
        id: warehouse_id,
    };
    if state.stock_warehouse != Some(warehouse) {
        return Err(StatusCode::FORBIDDEN);
    }
    let Query(filters) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let threshold = positive(&filters.threshold, &filters.unit).ok_or(StatusCode::BAD_REQUEST)?;

    tokio::time::timeout(
        Duration::from_secs(5),
        observe(&state.db, warehouse, threshold, filters.unit),
    )
    .await
    .map_err(|_| UNAVAILABLE)?
    .map(Json)
}

async fn observe(
    db: &Database,
    warehouse: Warehouse,
    threshold: i32,
    unit: String,
) -> Result<Answer, StatusCode> {
    let mut session = db
        .client()
        .start_session()
        .snapshot(true)
        .await
        .map_err(|_| UNAVAILABLE)?;
    let balances = db.collection::<Document>("balances");
    let mut cursor = balances
        .find(doc! {
            "_id.tenantId": warehouse.tenant.to_string(),
            "_id.organizationId": warehouse.organization.to_string(),
            "_id.warehouseId": warehouse.id.to_string(),
            "_id.unit": &unit,
            "_id.catalogSku": {"$exists": true},
            "$nor": [exact_stock::pool_shape()],
        })
        .hint(Hint::Name(INDEX.into()))
        .collation(Collation::builder().locale("simple".to_owned()).build())
        .selection_criteria(SelectionCriteria::ReadPreference(ReadPreference::Primary))
        .projection(doc! {"_id": 1, "available": 1, "onHand": 1, "schemaVersion": 1})
        .limit((MAX_BALANCES + 1) as i64)
        .batch_size(16)
        .max_time(Duration::from_secs(3))
        .session(&mut session)
        .await
        .map_err(|_| UNAVAILABLE)?;

    // Validate the whole bounded population before deciding whether no rows match.
    let mut seen = BTreeSet::new();
    let mut matches = Vec::new();
    while let Some(row) = cursor.next(&mut session).await {
        let row = row.map_err(|_| UNAVAILABLE)?;
        if seen.len() == MAX_BALANCES {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let balance = Balance::decode(&row, warehouse)
            .filter(|balance| seen.insert(balance.item.clone()))
            .ok_or(UNAVAILABLE)?;
        if balance.available < threshold {
            matches.push(balance);
        }
    }
    let timestamp = session.snapshot_time().ok_or(UNAVAILABLE)?;
    let observed_at = fresh_timestamp(i64::from(timestamp.time), OffsetDateTime::now_utc())?;
    if seen.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    matches.sort_unstable_by(|a, b| {
        a.available
            .cmp(&b.available)
            .then_with(|| a.item.cmp(&b.item))
    });
    Ok(Answer {
        warehouse_id: warehouse.id,
        threshold: shown(threshold, &unit),
        unit,
        observed_at,
        rows: matches.into_iter().map(Balance::view).collect(),
    })
}

fn fresh_timestamp(epoch_seconds: i64, now: OffsetDateTime) -> Result<String, StatusCode> {
    let time = OffsetDateTime::from_unix_timestamp(epoch_seconds).map_err(|_| UNAVAILABLE)?;
    if !(0..=MAX_AGE_SECONDS).contains(&(now.unix_timestamp() - epoch_seconds)) {
        return Err(UNAVAILABLE);
    }
    time.format(&Rfc3339).map_err(|_| UNAVAILABLE)
}

pub(super) async fn provision() -> io::Result<()> {
    let db = preview::open().await?;
    db.collection::<Document>("balances")
        .create_index(
            IndexModel::builder()
                .keys(doc! {
                    "_id.tenantId": 1,
                    "_id.organizationId": 1,
                    "_id.warehouseId": 1,
                    "_id.unit": 1,
                })
                .options(
                    IndexOptions::builder()
                        .name(INDEX.to_owned())
                        .collation(Collation::builder().locale("simple".to_owned()).build())
                        .partial_filter_expression(doc! {"_id.catalogSku": {"$exists": true}})
                        .build(),
                )
                .build(),
        )
        .await
        .map_err(|_| io::Error::other("Could not provision Inventory stock threshold index"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_time_must_be_recent_and_not_in_the_future() {
        let now = OffsetDateTime::parse("2026-11-28T09:00:30Z", &Rfc3339).unwrap();
        let epoch = now.unix_timestamp();
        assert_eq!(
            fresh_timestamp(epoch - 30, now).unwrap(),
            "2026-11-28T09:00:00Z"
        );
        assert_eq!(fresh_timestamp(epoch - 31, now), Err(UNAVAILABLE));
        assert_eq!(fresh_timestamp(epoch + 1, now), Err(UNAVAILABLE));
    }
}
