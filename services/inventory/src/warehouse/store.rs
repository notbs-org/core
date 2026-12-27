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
use std::{
    collections::{BTreeMap, HashMap},
    io,
    time::Duration,
};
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

/// A code names one warehouse of a company. Creating a warehouse relies on it.
pub(crate) async fn code_index(db: &Database) -> Result<()> {
    layouts(db)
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
        .await
        .map(|_| ())
}

pub(crate) async fn provision() -> io::Result<()> {
    let db = preview::open().await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        code_index(&db).await?;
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
    match layouts(db).find_one(doc! {"_id": key}).await? {
        Some(row) => decode(row),
        None => unwritten_first(db, key, None)
            .await?
            .ok_or_else(|| Error::custom(Reject::Missing)),
    }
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

/// What the company calls these warehouses.
pub(crate) async fn names(
    db: &Database,
    scope: Scope,
    warehouses: &[Uuid],
) -> Result<HashMap<Uuid, String>> {
    let mut session = db.client().start_session().await?;
    let layouts = snapshot_many(db, scope, warehouses, &mut session).await?;
    let named = layouts.into_iter();
    Ok(named.map(|(id, own)| (id, own.warehouse.name)).collect())
}

pub(super) async fn snapshot(
    db: &Database,
    key: &Document,
    session: &mut ClientSession,
) -> Result<Option<Layout>> {
    let row = layouts(db)
        .find_one(doc! {"_id": key})
        .session(&mut *session)
        .await?;
    match row {
        Some(row) => decode(row).map(Some),
        None => unwritten_first(db, key, Some(session)).await,
    }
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
    let first = Layout::first(scope.tenant, scope.organization).warehouse;
    if rows.is_empty()
        && first.code.starts_with(prefix)
        && first.code.as_str() > after
        && keeps_none(db, scope.tenant, scope.organization, None).await?
    {
        rows.push(first);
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
            vec![doc! {"schemaVersion": super::stock::LOCATED, "onHand": 0}],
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
    if let Some(row) = lock(db, key, session).await? {
        return decode(row);
    }
    let first = unwritten_first(db, key, Some(&mut *session))
        .await?
        .ok_or_else(|| Error::custom(Reject::Missing))?;
    layouts(db)
        .insert_one(record(key, &first)?)
        .session(session)
        .await
        .map_err(stock_admission::retry_first_write)?;
    Ok(first)
}

/// The warehouse a company's orders are booked in, chosen from all of its warehouses.
enum Chosen {
    /// The one marked `primary`, otherwise the first active one by code, and whether it is marked.
    Kept(Uuid, bool),
    /// Every warehouse of the company is closed.
    Closed,
    /// The company has no warehouse yet.
    None,
}

async fn chosen(db: &Database, tenant: Uuid, organization: Uuid) -> Result<Chosen> {
    // One read decides, so a warehouse created meanwhile never reads as a closed one.
    let row = layouts(db)
        .find_one(doc! {
            "_id.tenantId": tenant.to_string(),
            "_id.organizationId": organization.to_string(),
        })
        .sort(doc! {"warehouse.active": -1, "primary": -1, "warehouse.code": 1})
        .projection(doc! {"_id": 1, "primary": 1, "warehouse.active": 1})
        .await?;
    let Some(row) = row else {
        return Ok(Chosen::None);
    };
    let active = row
        .get_document("warehouse")
        .and_then(|warehouse| warehouse.get_bool("active"))
        .map_err(Error::custom)?;
    if !active {
        return Ok(Chosen::Closed);
    }
    let id = row
        .get_document("_id")
        .and_then(|key| key.get_str("warehouseId"))
        .map_err(Error::custom)?;
    Ok(Chosen::Kept(
        Uuid::parse_str(id).map_err(Error::custom)?,
        row.get_bool("primary").unwrap_or(false),
    ))
}

/// The warehouse a company's orders are booked in; none when all of its warehouses are closed.
pub(crate) async fn of_company(
    db: &Database,
    tenant: Uuid,
    organization: Uuid,
) -> Result<Option<Uuid>> {
    Ok(match chosen(db, tenant, organization).await? {
        Chosen::Kept(id, _) => Some(id),
        Chosen::Closed => None,
        Chosen::None => Some(Layout::first(tenant, organization).warehouse.id),
    })
}

/// Whether the company has an active warehouse that is stored.
pub(crate) async fn kept(db: &Database, tenant: Uuid, organization: Uuid) -> Result<bool> {
    Ok(matches!(
        chosen(db, tenant, organization).await?,
        Chosen::Kept(..)
    ))
}

/// Whether the company has no warehouse yet. Its first one then reads as if it existed and is
/// written with the first change to it.
async fn keeps_none(
    db: &Database,
    tenant: Uuid,
    organization: Uuid,
    session: Option<&mut ClientSession>,
) -> Result<bool> {
    let layouts = layouts(db);
    let find = layouts
        .find_one(doc! {
            "_id.tenantId": tenant.to_string(),
            "_id.organizationId": organization.to_string(),
        })
        .projection(doc! {"_id": 1});
    let found = match session {
        Some(session) => find.session(session).await?,
        None => find.await?,
    };
    Ok(found.is_none())
}

/// The company's first warehouse, if `key` names it and nothing has been written to it yet.
async fn unwritten_first(
    db: &Database,
    key: &Document,
    session: Option<&mut ClientSession>,
) -> Result<Option<Layout>> {
    let id = |field| {
        key.get_str(field)
            .ok()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| Error::custom(Reject::Invalid))
    };
    let (tenant, organization) = (id("tenantId")?, id("organizationId")?);
    let first = Layout::first(tenant, organization);
    if first.warehouse.id != id("warehouseId")? {
        return Ok(None);
    }
    Ok(keeps_none(db, tenant, organization, session)
        .await?
        .then_some(first))
}

/// As [`of_company`]; a company without a warehouse gets its first one. The warehouse stays the
/// company's when it adds others later.
pub(crate) async fn ensure_for_company(
    db: &Database,
    tenant: Uuid,
    organization: Uuid,
) -> Result<Uuid> {
    let scope = Scope {
        tenant,
        organization,
        actor: Uuid::nil(),
    };
    for number in 1..=9 {
        let mut layout = Layout::first(tenant, organization);
        match chosen(db, tenant, organization).await? {
            Chosen::Kept(id, primary) => {
                if !primary {
                    layouts(db)
                        .update_one(
                            doc! {"_id": key(scope, id)},
                            doc! {"$set": {"primary": true}},
                        )
                        .await?;
                }
                return Ok(id);
            }
            // One of the closed warehouses may keep the code.
            Chosen::Closed => {
                layout.warehouse.id = Uuid::new_v4();
                layout.warehouse.code = format!("{}-{number}", layout.warehouse.code);
            }
            Chosen::None => {}
        }
        let id = layout.warehouse.id;
        match create(db, key(scope, id), layout, false).await {
            Ok(_) => return Ok(id),
            // Another writer created it at the same time: read again.
            Err(error) if error.get_custom::<Reject>() == Some(&Reject::Conflict) => {}
            Err(error) => return Err(error),
        }
    }
    Err(Error::custom("No free code for the first warehouse"))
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

/// Adds the locations (name by code) the warehouse does not have, as one change of its layout.
pub(super) async fn add_locations(
    db: &Database,
    key: Document,
    wanted: BTreeMap<String, String>,
) -> Result<Layout> {
    stock_admission::transaction(db, (db, key, wanted), |session, (db, key, wanted)| {
        async move {
            let mut layout = load_for_update(db, key, session).await?;
            let missing: Vec<_> = wanted
                .iter()
                .filter(|(code, _)| !layout.locations.iter().any(|at| at.code == **code))
                .collect();
            if missing.is_empty() {
                return Ok(layout);
            }
            for (code, name) in missing {
                let added = layout.put_location(Location {
                    id: Uuid::new_v4(),
                    code: code.clone(),
                    name: name.clone(),
                    parent_id: None,
                    active: true,
                    capacity: None,
                });
                // Full or closed since the check: the caller finds the shelf missing.
                if added.is_err() {
                    break;
                }
            }
            let revision = layout.warehouse.revision;
            layout.advance(revision).map_err(Error::custom)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Orders placed before anybody created a warehouse are expected in the company's first
    /// one, also when both consumers and a person need it at the same moment.
    #[tokio::test]
    #[ignore = "requires a disposable MongoDB replica set"]
    async fn a_company_has_its_first_warehouse_without_creating_one() {
        let uri = std::env::var("INVENTORY_RECEIPT_TEST_MONGO_URI").unwrap();
        let db = mongodb::Client::with_uri_str(uri)
            .await
            .unwrap()
            .default_database()
            .unwrap();
        code_index(&db).await.unwrap();
        let scope = Scope {
            tenant: Uuid::new_v4(),
            organization: Uuid::new_v4(),
            actor: Uuid::new_v4(),
        };
        let company = (scope.tenant, scope.organization);
        let listed = || async { list(&db, scope, "", "", 50).await.unwrap() };
        let stored = || async {
            layouts(&db)
                .count_documents(doc! {"_id.tenantId": scope.tenant.to_string()})
                .await
                .unwrap()
        };
        // Reading names the warehouse and its location and writes nothing.
        let [first] = &listed().await[..] else {
            panic!("one warehouse")
        };
        let first = first.id;
        let layout = load(&db, &key(scope, first)).await.unwrap();
        assert_eq!(layout.locations.len(), 1);
        assert_eq!(
            of_company(&db, company.0, company.1).await.unwrap(),
            Some(first)
        );
        assert_eq!(stored().await, 0);
        let ids = futures_util::future::join_all(
            (0..4).map(|_| ensure_for_company(&db, company.0, company.1)),
        )
        .await;
        assert!(ids.into_iter().all(|id| id.unwrap() == first));
        assert_eq!(stored().await, 1);
        // Later warehouses never take over the company's orders.
        let other = Layout::new(Uuid::new_v4(), "A".into(), "Annex".into(), false);
        create(&db, key(scope, other.warehouse.id), other, false)
            .await
            .unwrap();
        assert_eq!(listed().await.len(), 2);
        assert_eq!(
            ensure_for_company(&db, company.0, company.1).await.unwrap(),
            first
        );

        // Changing the first warehouse stores it, too.
        let (tenant, organization) = (Uuid::new_v4(), Uuid::new_v4());
        let scope = Scope {
            tenant,
            organization,
            ..scope
        };
        let first = of_company(&db, tenant, organization)
            .await
            .unwrap()
            .unwrap();
        let change = Edit::Warehouse {
            name: "Werkstatt".into(),
            active: true,
        };
        edit(&db, key(scope, first), 1, change).await.unwrap();
        let renamed = load(&db, &key(scope, first)).await.unwrap();
        assert_eq!(
            (renamed.warehouse.name.as_str(), renamed.primary),
            ("Werkstatt", true)
        );
        // An installation for one company refuses the events of another one, which gets no
        // warehouse from them, until a person has created one there.
        let other = (Uuid::new_v4(), Uuid::new_v4());
        let served = preview::Warehouses::of_one_company(Some(preview::Warehouse {
            tenant,
            organization,
            id: first,
        }));
        let of = async |company: (Uuid, Uuid)| {
            let found = served.for_event(&db, company.0, company.1).await.unwrap();
            found.map(|warehouse| warehouse.id)
        };
        assert_eq!(of((tenant, organization)).await, Some(first));
        assert_eq!(of(other).await, None);
        assert!(!kept(&db, other.0, other.1).await.unwrap());
        let own = ensure_for_company(&db, other.0, other.1).await.unwrap();
        assert_eq!(of(other).await, Some(own));
        // Without that setting every company an event names is served.
        let third = (Uuid::new_v4(), Uuid::new_v4());
        let served = preview::Warehouses::of_one_company(None);
        let found = served.for_event(&db, third.0, third.1).await.unwrap();
        assert!(found.is_some() && kept(&db, third.0, third.1).await.unwrap());

        // Another company's first warehouse stays hidden.
        let foreign = Scope {
            tenant: Uuid::new_v4(),
            ..scope
        };
        assert!(load(&db, &key(foreign, first)).await.is_err());
    }
}
