//! Physical settlement of a scoped Manufacturing measurement in the exact pool.

use super::{
    Reject,
    http::bounded_with,
    journal, stock,
    stock_run::{
        ManufacturingPeer, empty_body, posting_key, read_owner_completion, run_id, status,
    },
    store,
};
use crate::values::StockQuantity;
use crate::{
    exact_stock::{Balance, Quantity, VERSION},
    item::Item,
    query::{Inventory, authorize},
    stock_admission::{Denied, exact},
    stock_identity::CatalogStock,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    routing::get,
};
use futures_util::FutureExt;
use mongodb::{
    ClientSession, Collection, Database,
    bson::{self, DateTime, Document, doc},
    error::{Error, Result},
    options::{CollectionOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, time::Duration};
use uuid::Uuid;

const READ: &str = "inventory.measured-run.read";
const POST: &str = "inventory.measured-run.post";
const KG: &str = "KG";
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const COMPLETION_LIMIT: usize = 32 * 1024;
const MOVEMENT_KIND: &str = "measured-run-posting";

type Reply<T> = std::result::Result<T, StatusCode>;
type Written = (StatusCode, Json<Posting>);

pub(super) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    router
        .route(
            "/v1/inventory/measured-runs/{run_id}/posting",
            get(get_posting).post(post),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/exact-stock",
            get(observe),
        )
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    Input,
    GoodOutput,
    StockableResidue,
}

impl Role {
    fn debit(self) -> bool {
        self == Self::Input
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    #[serde(deserialize_with = "item_with_revision")]
    item: Item,
    role: Role,
    article_id: Uuid,
    unit_roles_revision: i32,
    stock_increment: Quantity,
}

fn item_with_revision<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Item, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct WireItem {
        sku: String,
        #[serde(deserialize_with = "Deserialize::deserialize")]
        revision: Option<String>,
    }
    let item = WireItem::deserialize(input)?;
    Ok(Item {
        sku: item.sku,
        revision: item.revision,
        unit: crate::values::pieces_unit(),
    })
}

fn valid_item(item: &Item) -> bool {
    item.valid() && !matches!(item.revision.as_deref(), Some("." | ".."))
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Material {
    pin: Pin,
    quantity: Quantity,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    run_id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    recorded_by: Uuid,
    definition_sku: String,
    definition_revision: String,
    materials: Vec<Material>,
    unexplained_variance: Quantity,
}

impl Completion {
    fn check(&self, scope: Scope, run: Uuid) -> Reply<()> {
        if self.run_id != run
            || self.tenant_id != scope.tenant
            || self.organization_id != scope.organization
            || self.warehouse_id.is_nil()
            || self.recorded_by.is_nil()
            || !(2..=25).contains(&self.materials.len())
            || self.unexplained_variance.unit.as_str() != KG
        {
            return Err(UNAVAILABLE);
        }
        let mut skus = BTreeSet::new();
        let (mut inputs, mut good, mut residues) = (0, 0, 0);
        let (mut received, mut produced) = (0_u128, 0_u128);
        for material in &self.materials {
            let pin = &material.pin;
            if !valid_item(&pin.item)
                || !skus.insert(&pin.item.sku)
                || pin.article_id.is_nil()
                || pin.unit_roles_revision < 1
                || pin.stock_increment.unit.as_str() != KG
            {
                return Err(UNAVAILABLE);
            }
            let value = material
                .quantity
                .on_increment(&pin.stock_increment)
                .filter(|n| *n > 0)
                .ok_or(UNAVAILABLE)?;
            // The terms are bounded to 24 digits and there are at most 25 of them.
            match pin.role {
                Role::Input => {
                    inputs += 1;
                    received += value;
                }
                Role::GoodOutput
                    if pin.item.sku == self.definition_sku
                        && pin.item.revision.as_deref() == Some(&self.definition_revision) =>
                {
                    good += 1;
                    produced += value;
                }
                Role::StockableResidue if pin.item.revision.is_none() => {
                    residues += 1;
                    produced += value;
                }
                _ => return Err(UNAVAILABLE),
            }
        }
        let variance = self.unexplained_variance.microunits().ok_or(UNAVAILABLE)?;
        if !(1..=16).contains(&inputs)
            || good != 1
            || residues > 8
            || received.checked_sub(produced) != Some(variance)
        {
            return Err(UNAVAILABLE);
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct Movement {
    movement_id: Uuid,
    material: Material,
}

#[derive(Deserialize, Serialize)]
struct Posting {
    run_id: Uuid,
    posting_id: Uuid,
    warehouse_id: Uuid,
    posted_at: String,
    posted_by: Uuid,
    definition_sku: String,
    definition_revision: String,
    movements: Vec<Movement>,
    unexplained_variance: Quantity,
}

#[derive(Deserialize, Serialize)]
struct Saved {
    #[serde(rename = "_id")]
    key: Document,
    schema_version: i32,
    posting: Posting,
}

impl Saved {
    fn view(self) -> Result<Posting> {
        if self.schema_version != VERSION || self.posting.posted_by.is_nil() {
            return Err(Error::custom("Unsupported measured-run posting"));
        }
        Ok(self.posting)
    }

    fn replay(self, scope: Scope) -> Result<Written> {
        let posting = self.view()?;
        if posting.posted_by != scope.actor {
            return Err(Error::custom(Reject::Conflict));
        }
        Ok((StatusCode::OK, Json(posting)))
    }
}

fn postings(db: &Database) -> Collection<Saved> {
    majority(db, "measured_run_postings")
}

pub(super) async fn provision(db: &Database) -> Result<()> {
    store::ensure_collection(db, postings(db).name()).await
}

fn majority<T: Send + Sync>(db: &Database, name: &str) -> Collection<T> {
    db.collection_with_options(
        name,
        CollectionOptions::builder()
            .read_concern(ReadConcern::majority())
            .build(),
    )
}

fn classify(error: Error) -> StatusCode {
    if error.get_custom::<Denied>() == Some(&Denied::HistoricalStock) {
        StatusCode::CONFLICT
    } else {
        status(error)
    }
}

async fn get_posting(
    State(inventory): State<Inventory>,
    headers: HeaderMap,
    Path(run): Path<Uuid>,
) -> Reply<Json<Posting>> {
    let scope = authorize(&inventory.auth, &headers, READ)?;
    let key = posting_key(scope, run_id(run)?);
    bounded_with(
        async {
            postings(&inventory.db)
                .find_one(doc! {"_id": key})
                .await?
                .map(Saved::view)
                .transpose()
        },
        classify,
    )
    .await?
    .map(Json)
    .ok_or(StatusCode::NOT_FOUND)
}

async fn post(
    State(inventory): State<Inventory>,
    Extension(ManufacturingPeer(peer)): Extension<ManufacturingPeer>,
    Path(run): Path<Uuid>,
    request: Request,
) -> Reply<Written> {
    authorize(&inventory.auth, request.headers(), READ)?;
    let scope = authorize(&inventory.auth, request.headers(), POST)?;
    let run = run_id(run)?;
    let headers = empty_body(request).await?;
    let key = posting_key(scope, run);
    let db = &inventory.db;
    if let Some(saved) = bounded_with(
        postings(db).find_one(doc! {"_id": &key}).into_future(),
        classify,
    )
    .await?
    {
        return saved.replay(scope).map_err(classify);
    }
    let peer = peer.ok_or(UNAVAILABLE)?;
    let bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let completion: Completion = read_owner_completion(
        &peer,
        scope,
        bearer,
        format!("/v1/manufacturing/measured-runs/{run}/completion"),
        COMPLETION_LIMIT,
    )
    .await?;
    completion.check(scope, run)?;
    bounded_with(post_batch(db, scope, key, completion), classify).await
}

async fn post_batch(
    db: &Database,
    scope: Scope,
    key: Document,
    completion: Completion,
) -> Result<Written> {
    let mut session = db.client().start_session().await?;
    session
        .start_transaction()
        .read_concern(ReadConcern::snapshot())
        .write_concern(WriteConcern::majority())
        .max_commit_time(Duration::from_secs(2))
        .and_run((db, key, completion), |session, (db, key, completion)| {
            async move {
                let postings = postings(db);
                if let Some(saved) = postings
                    .find_one(doc! {"_id": &*key})
                    .session(&mut *session)
                    .await?
                {
                    return saved.replay(scope);
                }
                let posting = apply(db, session, scope, completion).await?;
                let saved = Saved {
                    key: key.clone(),
                    schema_version: VERSION,
                    posting,
                };
                postings.insert_one(&saved).session(session).await?;
                Ok((StatusCode::CREATED, Json(saved.view()?)))
            }
            .boxed()
        })
        .await
}

async fn apply(
    db: &Database,
    session: &mut ClientSession,
    scope: Scope,
    completion: &Completion,
) -> Result<Posting> {
    let warehouse_id = completion.warehouse_id;
    let layout = store::load_for_update(db, &store::key(scope, warehouse_id), session).await?;
    if !layout.warehouse.active {
        return Err(Error::custom(Reject::Conflict));
    }
    let posting_id = Uuid::new_v4();
    let at = DateTime::now();
    let mut movements = Vec::with_capacity(completion.materials.len());
    for material in &completion.materials {
        let stock = stock::stock_key(scope, warehouse_id, &material.pin.item);
        shift(db, session, &stock, material).await?;
        let movement_id = Uuid::new_v4();
        let direction = if material.pin.role.debit() {
            "debit"
        } else {
            "credit"
        };
        store::ledger(db).insert_one(doc! {
            "_id": {"stock": stock.balance_id(), "kind": MOVEMENT_KIND, "movementId": movement_id.to_string()},
            "schemaVersion": VERSION, "postingId": posting_id.to_string(),
            "runId": completion.run_id.to_string(), "createdAt": at, "actor": scope.actor.to_string(),
            "direction": direction,
            "exactDelta": bson::to_document(&material.quantity).map_err(Error::custom)?,
            "materialPin": bson::to_document(&material.pin).map_err(Error::custom)?,
        }).session(&mut *session).await?;
        movements.push(Movement {
            movement_id,
            material: material.clone(),
        });
    }
    Ok(Posting {
        run_id: completion.run_id,
        posting_id,
        warehouse_id,
        posted_at: journal::timestamp(at)?,
        posted_by: scope.actor,
        definition_sku: completion.definition_sku.clone(),
        definition_revision: completion.definition_revision.clone(),
        movements,
        unexplained_variance: completion.unexplained_variance.clone(),
    })
}

async fn shift(
    db: &Database,
    session: &mut ClientSession,
    stock: &CatalogStock<'_>,
    material: &Material,
) -> Result<()> {
    let increment = &material.pin.stock_increment;
    let debit = material.pin.role.debit();
    let fresh = exact::lock(db, stock, KG, session).await?;
    let conflict = || Error::custom(Reject::Conflict);
    let invalid = || Error::custom("Invalid exact stock representation");
    let balances = store::balances(db);
    let id = stock.balance_id();
    let (physical, free) = if fresh {
        if debit {
            return Err(conflict());
        }
        exact::prove_empty(db, stock, session).await?;
        (0, 0)
    } else {
        let row = balances
            .find_one(doc! {"_id": &id})
            .session(&mut *session)
            .await?
            .ok_or_else(invalid)?;
        let old = Balance::read(&row, stock).ok_or_else(invalid)?;
        if &old.increment != increment {
            return Err(conflict());
        }
        (
            old.on_hand.on_increment(increment).ok_or_else(invalid)?,
            old.available.on_increment(increment).ok_or_else(invalid)?,
        )
    };
    let amount = material
        .quantity
        .on_increment(increment)
        .ok_or_else(invalid)?;
    // Both changes have the same magnitude. The held portion is untouched,
    // and a debit cannot consume any of it even when on-hand would suffice.
    let change = |previous: u128| {
        let next = if debit {
            previous.checked_sub(amount)
        } else {
            previous.checked_add(amount)
        };
        next.and_then(|n| Quantity::from_micros(n, KG))
            .ok_or_else(conflict)
    };
    let balance = Balance {
        on_hand: change(physical)?,
        available: change(free)?,
        increment: increment.clone(),
    };
    let row = balance.document(&id)?;
    if fresh {
        balances.insert_one(row).session(session).await?;
    } else {
        balances
            .replace_one(doc! {"_id": id}, row)
            .session(session)
            .await?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StockQuery {
    sku: String,
    revision: Option<String>,
}

#[derive(Serialize)]
struct Observation {
    on_hand: Quantity,
    available: Quantity,
    increment: Quantity,
}

async fn observe(
    State(inventory): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
    query: std::result::Result<Query<StockQuery>, axum::extract::rejection::QueryRejection>,
) -> Reply<Json<Observation>> {
    let scope = authorize(&inventory.auth, &headers, READ)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let item = Item {
        sku: query.sku,
        revision: query.revision,
        unit: crate::values::pieces_unit(),
    };
    if warehouse.is_nil() || !valid_item(&item) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let db = &inventory.db;
    let stock = stock::stock_key(scope, warehouse, &item);
    bounded_with(
        async {
            store::load(db, &store::key(scope, warehouse)).await?;
            let row = majority::<Document>(db, "balances").find_one(doc! {
            "_id": stock.balance_id(), "schemaVersion": VERSION, "exactBalance.increment.unit": KG,
        }).await?.ok_or_else(|| Error::custom(Reject::Missing))?;
            let balance = Balance::read(&row, &stock)
                .ok_or_else(|| Error::custom("Invalid exact stock balance"))?;
            Ok(Json(Observation {
                on_hand: balance.on_hand,
                available: balance.available,
                increment: balance.increment,
            }))
        },
        classify,
    )
    .await
}
