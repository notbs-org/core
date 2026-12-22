use super::{Layout, Location, Reject, Warehouse};
use crate::{preview, stock_admission};
use futures_util::{FutureExt, TryStreamExt};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, Document, doc},
    error::{Error, ErrorKind, Result, WriteFailure},
    options::{Hint, IndexOptions},
};
use nabs_identity::Scope;
use std::{collections::HashMap, io, time::Duration};
use uuid::Uuid;

const CODE_INDEX: &str = "warehouse_code_scope_v1";
const STOCK_INDEX: &str = "warehouse_stock_location_v1";
const SKU_LOCATED_INDEX: &str = "stock_sku_located_v1";
const SKU_POOL_INDEX: &str = "stock_sku_pool_v1";
pub(super) const PLACEMENT: &str = "location-placement";
pub(super) const TRANSFER: &str = "location-transfer";
pub(super) const REVERSAL: &str = "location-transfer-reversal";
pub(super) const RECEIPT: &str = "location-transfer-receipt";
pub(super) const COUNT_ADJUSTMENT: &str = "stock-count-adjustment";

fn layouts(db: &Database) -> Collection<Document> {
    db.collection("warehouse_layouts")
}

pub(super) fn balances(db: &Database) -> Collection<Document> {
    db.collection("balances")
}

pub(super) fn ledger(db: &Database) -> Collection<Document> {
    db.collection("stock_movements")
}

pub(super) fn movement_key(key: &Document, kind: &str, id: Uuid) -> Document {
    let mut scoped = key.clone();
    scoped.extend(doc! {"kind": kind, "movementId": id.to_string()});
    scoped
}

// Check after taking the warehouse write fence and recognizing exact replay.
// A UUID already used in any participating warehouse cannot be claimed again.
pub(super) async fn reject_reused_movement_id(
    ledger: &Collection<Document>,
    session: &mut ClientSession,
    key: &Document,
    id: Uuid,
) -> Result<()> {
    let keys = [PLACEMENT, TRANSFER, REVERSAL, RECEIPT, COUNT_ADJUSTMENT]
        .map(|kind| movement_key(key, kind, id));
    if ledger
        .find_one(doc! {"_id": {"$in": Vec::from(keys)}})
        .session(session)
        .await?
        .is_some()
    {
        return Err(Error::custom(Reject::Conflict));
    }
    Ok(())
}

pub(super) fn key(scope: Scope, warehouse: Uuid) -> Document {
    let mut key = preview::scoped(scope.tenant, scope.organization);
    key.insert("warehouseId", warehouse.to_string());
    key
}

pub(super) fn scoped_warehouse(key: &Document) -> Document {
    doc! {
        "_id.tenantId": key.get("tenantId"),
        "_id.organizationId": key.get("organizationId"),
        "_id.warehouseId": key.get("warehouseId"),
    }
}

fn check_version(row: &Document) -> Result<()> {
    if row.get_i32("schemaVersion") != Ok(1) {
        return Err(Error::custom("Unsupported warehouse layout"));
    }
    Ok(())
}

fn decode(row: Document) -> Result<Layout> {
    check_version(&row)?;
    bson::from_document(row).map_err(Error::custom)
}

pub(crate) async fn provision() -> io::Result<()> {
    let db = preview::open().await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        layouts(&db)
            .create_index(
                IndexModel::builder()
                    .keys(doc! {"_id.tenantId": 1, "_id.organizationId": 1, "warehouse.code": 1})
                    .options(
                        IndexOptions::builder()
                            .name(CODE_INDEX.to_owned())
                            .unique(true)
                            .build(),
                    )
                    .build(),
            )
            .await?;
        balances(&db)
            .create_indexes([
                IndexModel::builder()
                    .keys(doc! {"_id.tenantId": 1, "_id.organizationId": 1, "_id.warehouseId": 1, "_id.locationId": 1})
                    .options(IndexOptions::builder().name(STOCK_INDEX.to_owned()).build())
                    .build(),
                // Serve the stock directory's article filters for located and pool stock.
                IndexModel::builder()
                    .keys(doc! {"_id.tenantId": 1, "_id.organizationId": 1, "_id.item.catalogSku": 1})
                    .options(IndexOptions::builder().name(SKU_LOCATED_INDEX.to_owned()).build())
                    .build(),
                IndexModel::builder()
                    .keys(doc! {"_id.tenantId": 1, "_id.organizationId": 1, "_id.catalogSku": 1})
                    .options(IndexOptions::builder().name(SKU_POOL_INDEX.to_owned()).build())
                    .build(),
            ])
            .await?;
        ledger(&db)
            .create_indexes(
                super::journal::indexes()
                    .into_iter()
                    .chain([super::transfer::reversal_index()]),
            )
            .await?;
        super::stock_count::provision(&db).await?;
        super::kanban::provision(&db).await?;
        super::stock_run::provision(&db).await?;
        super::measured_run::provision(&db).await?;
        super::shelf::provision(&db).await?;
        Ok::<(), Error>(())
    })
    .await
    .map_err(|_| io::Error::other("Inventory warehouse index provision timed out"))?
    .map_err(|_| io::Error::other("Inventory warehouse index provision failed"))
}

/// Create a collection that a transaction asks first whether something already happened.
///
/// While the first of two simultaneous transactions commits and thereby creates the collection,
/// the other can read it as empty although it already sees everything else the first one wrote
/// (seen with MongoDB 8.0.38). A repeated posting then finds no posting, only stock that is
/// already used, and is refused. With a collection that exists this does not happen.
pub(super) async fn ensure_collection(db: &Database, name: &str) -> Result<()> {
    db.create_collection(name)
        .await
        .or_else(|error| match &*error.kind {
            ErrorKind::Command(command) if command.code == 48 => Ok(()),
            _ => Err(error),
        })
}

pub(super) async fn load(db: &Database, key: &Document) -> Result<Layout> {
    decode(
        layouts(db)
            .find_one(doc! {"_id": key})
            .await?
            .ok_or_else(|| Error::custom(Reject::Missing))?,
    )
}

pub(super) async fn snapshot_many(
    db: &Database,
    scope: Scope,
    warehouses: &[Uuid],
    session: &mut ClientSession,
) -> Result<HashMap<Uuid, Layout>> {
    let keys: Vec<_> = warehouses.iter().map(|id| key(scope, *id)).collect();
    let mut cursor = layouts(db)
        .find(doc! {"_id": {"$in": keys}})
        .session(&mut *session)
        .await?;
    let mut found = HashMap::new();
    while let Some(row) = cursor.next(&mut *session).await {
        let layout = decode(row?)?;
        found.insert(layout.warehouse.id, layout);
    }
    Ok(found)
}

pub(super) async fn snapshot(
    db: &Database,
    key: &Document,
    session: &mut ClientSession,
) -> Result<Option<Layout>> {
    layouts(db)
        .find_one(doc! {"_id": key})
        .session(session)
        .await?
        .map(decode)
        .transpose()
}

pub(super) async fn list(
    db: &Database,
    scope: Scope,
    prefix: &str,
    after: &str,
    limit: i64,
) -> Result<Vec<Warehouse>> {
    // Codes use a fixed ASCII alphabet. "~" sorts above every allowed code byte.
    let mut cursor = layouts(db)
        .find(doc! {
            "_id.tenantId": scope.tenant.to_string(),
            "_id.organizationId": scope.organization.to_string(),
            "warehouse.code": {"$gte": prefix, "$lt": format!("{prefix}~"), "$gt": after},
        })
        .hint(Hint::Name(CODE_INDEX.into()))
        .sort(doc! {"warehouse.code": 1})
        .projection(doc! {"_id": 0, "warehouse": 1, "schemaVersion": 1})
        .limit(limit)
        .await?;
    let mut rows = Vec::new();
    while let Some(row) = cursor.try_next().await? {
        check_version(&row)?;
        let warehouse = row.get_document("warehouse").map_err(Error::custom)?;
        rows.push(bson::from_document(warehouse.clone()).map_err(Error::custom)?);
    }
    Ok(rows)
}

async fn has_stock(
    db: &Database,
    key: &Document,
    location: Option<Uuid>,
    session: Option<&mut ClientSession>,
) -> Result<bool> {
    let mut selector = scoped_warehouse(key);
    if let Some(location) = location {
        selector.insert("_id.locationId", location.to_string());
        selector.insert(
            "$nor",
            vec![doc! {"schemaVersion": 1, "onHand": 0, "available": 0}],
        );
    }
    let balances = balances(db);
    let find = balances
        .find_one(selector)
        .hint(Hint::Name(STOCK_INDEX.into()))
        .projection(doc! {"_id": 1});
    match session {
        Some(session) => find.session(session).await,
        None => find.await,
    }
    .map(|row| row.is_some())
}

pub(super) async fn create(
    db: &Database,
    key: Document,
    layout: Layout,
    known_runtime_warehouse: bool,
) -> Result<Warehouse> {
    // A find with a hint can succeed against a nonexistent collection.
    // Confirm the uniqueness index before accepting the first insert.
    let layouts = layouts(db);
    if !layouts
        .list_index_names()
        .await?
        .iter()
        .any(|name| name == CODE_INDEX)
    {
        return Err(Error::custom("Warehouse uniqueness index unavailable"));
    }
    if layout.warehouse.linked_existing
        && !known_runtime_warehouse
        && !has_stock(db, &key, None, None).await?
    {
        return Err(Error::custom(Reject::Missing));
    }
    layouts
        .insert_one(record(&key, &layout)?)
        .await
        .map_err(|error| {
            if matches!(&*error.kind, ErrorKind::Write(WriteFailure::WriteError(write)) if write.code == 11000) {
                Error::custom(Reject::Conflict)
            } else {
                error
            }
        })?;
    Ok(layout.warehouse)
}

fn record(key: &Document, layout: &Layout) -> Result<Document> {
    let mut record = bson::to_document(layout).map_err(Error::custom)?;
    record.insert("_id", key);
    record.insert("schemaVersion", 1);
    Ok(record)
}

async fn lock(
    db: &Database,
    key: &Document,
    session: &mut ClientSession,
) -> Result<Option<Document>> {
    layouts(db)
        .find_one_and_update(
            doc! {"_id": key},
            doc! {"$set": {"writeToken": Uuid::new_v4().to_string()}},
        )
        .session(session)
        .await
}

pub(super) async fn load_for_update(
    db: &Database,
    key: &Document,
    session: &mut ClientSession,
) -> Result<Layout> {
    decode(
        lock(db, key, session)
            .await?
            .ok_or_else(|| Error::custom(Reject::Missing))?,
    )
}

/// The company's warehouse when it has exactly one active warehouse.
pub(crate) async fn single_active(
    db: &Database,
    tenant: Uuid,
    organization: Uuid,
) -> Result<Option<Uuid>> {
    let rows: Vec<Document> = layouts(db)
        .find(doc! {
            "_id.tenantId": tenant.to_string(),
            "_id.organizationId": organization.to_string(),
            "warehouse.active": true,
        })
        .projection(doc! {"_id": 1})
        .limit(2)
        .await?
        .try_collect()
        .await?;
    let [row] = rows.as_slice() else {
        return Ok(None);
    };
    let id = row
        .get_document("_id")
        .and_then(|key| key.get_str("warehouseId"))
        .map_err(Error::custom)?;
    Uuid::parse_str(id).map(Some).map_err(Error::custom)
}

pub(crate) async fn lock_for_stock(
    db: &Database,
    stock: &Document,
    session: &mut ClientSession,
) -> Result<()> {
    let mut key = Document::new();
    for field in ["tenantId", "organizationId", "warehouseId"] {
        key.insert(field, stock.get_str(field).map_err(Error::custom)?);
    }
    // Linked layouts cannot be deactivated. The existing per-item stock
    // admission still serializes their pool writers against placement.
    if let Some(row) = layouts(db)
        .find_one_and_update(
            doc! {"_id": key, "warehouse.linked_existing": false},
            doc! {"$set": {"writeToken": Uuid::new_v4().to_string()}},
        )
        .projection(doc! {"warehouse.active": 1, "schemaVersion": 1})
        .session(session)
        .await?
    {
        check_version(&row)?;
        let warehouse = row.get_document("warehouse").map_err(Error::custom)?;
        if !warehouse.get_bool("active").map_err(Error::custom)? {
            return Err(Error::custom(Reject::Conflict));
        }
    }
    Ok(())
}

pub(super) enum Edit {
    Warehouse {
        name: String,
        active: bool,
    },
    CreateLocation {
        id: Uuid,
        code: String,
        name: String,
        parent_id: Option<Uuid>,
        capacity: Option<super::usage::Capacity>,
    },
    UpdateLocation {
        id: Uuid,
        name: String,
        parent_id: Option<Uuid>,
        active: bool,
        capacity: Option<Option<super::usage::Capacity>>,
    },
}

pub(super) async fn edit(
    db: &Database,
    key: Document,
    expected: i32,
    edit: Edit,
) -> Result<Layout> {
    stock_admission::transaction(db, (db, key, edit), |session, (db, key, edit)| {
        async move {
            let mut layout = load_for_update(db, key, session).await?;
            layout.advance(expected).map_err(Error::custom)?;
            match edit {
                Edit::Warehouse { name, active } => {
                    if !active
                        && (layout.warehouse.linked_existing
                            || layout.locations.iter().any(|location| location.active)
                            || has_stock(db, key, None, Some(session)).await?)
                    {
                        return Err(Error::custom(Reject::Conflict));
                    }
                    layout.warehouse.name.clone_from(name);
                    layout.warehouse.active = *active;
                }
                Edit::CreateLocation {
                    id,
                    code,
                    name,
                    parent_id,
                    capacity,
                } => {
                    layout
                        .put_location(Location {
                            id: *id,
                            code: code.clone(),
                            name: name.clone(),
                            parent_id: *parent_id,
                            active: true,
                            capacity: *capacity,
                        })
                        .map_err(Error::custom)?;
                }
                Edit::UpdateLocation {
                    id,
                    name,
                    parent_id,
                    active,
                    capacity,
                } => {
                    let mut location = layout.location(*id).map_err(Error::custom)?.clone();
                    if !active && has_stock(db, key, Some(*id), Some(session)).await? {
                        return Err(Error::custom(Reject::Conflict));
                    }
                    location.name.clone_from(name);
                    location.parent_id = *parent_id;
                    location.active = *active;
                    if let Some(value) = capacity {
                        location.capacity = *value;
                    }
                    layout.put_location(location).map_err(Error::custom)?;
                }
            }
            layouts(db)
                .replace_one(doc! {"_id": key}, record(key, &layout)?)
                .session(session)
                .await?;
            Ok(layout)
        }
        .boxed()
    })
    .await
}
