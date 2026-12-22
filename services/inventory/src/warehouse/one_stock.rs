//! Brings stock from before one location model together. Older releases kept located stock
//! beside the pool, where orders could not use it, and shelves as notes on the pool, where
//! production could not use them. Both become located balances that are part of the pool: no
//! piece is lost or counted twice, holds stay holds. Each pool changes in one transaction that
//! also removes what marks it as old, so an interrupted or repeated run simply continues.
use super::{stock, store};
use crate::{
    order_receipt::{self, stock::Pool},
    stock_admission,
};
use futures_util::{FutureExt, TryStreamExt};
use mongodb::{
    ClientSession, Collection, Database,
    bson::{self, Document, doc},
    error::{Error, Result},
};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use uuid::Uuid;

const OLD: i32 = 1;

fn old_shelves(db: &Database) -> Collection<Document> {
    db.collection("shelf_stock")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OldShelf {
    location_id: String,
    pieces: i32,
}

/// Runs before Inventory answers its first request.
pub(crate) async fn migrate(db: &Database) -> Result<()> {
    let old = doc! {"_id.locationId": {"$exists": true}, "schemaVersion": OLD};
    let located: Vec<Document> = store::balances(db)
        .find(old)
        .projection(doc! {"_id": 1})
        .await?
        .try_collect()
        .await?;
    let shelved: Vec<Document> = old_shelves(db)
        .find(doc! {})
        .projection(doc! {"_id": 1})
        .await?
        .try_collect()
        .await?;
    let mut pools = Vec::new();
    for row in &located {
        pools.push(stock::place_of(row.get_document("_id").map_err(Error::custom)?)?.0);
    }
    for row in shelved {
        pools.push(row.get_document("_id").map_err(Error::custom)?.clone());
    }
    let mut done = 0;
    let mut seen: Vec<&Document> = Vec::new();
    for pool in &pools {
        if seen.contains(&pool) {
            continue;
        }
        seen.push(pool);
        stock_admission::transaction(db, (db, pool), |session, (db, pool)| {
            join(db, session, pool).boxed()
        })
        .await?;
        done += 1;
    }
    if done > 0 {
        tracing::info!(
            articles = done,
            "Inventory joined located stock and shelves"
        );
    }
    Ok(())
}

async fn join(db: &Database, session: &mut ClientSession, pool: &Document) -> Result<()> {
    let mut old = stock::located_filter(pool);
    old.insert("schemaVersion", OLD);
    stock_admission::legacy(db, pool, session).await?;
    let located: Vec<Document> = store::balances(db)
        .find(old)
        .session(&mut *session)
        .await?
        .stream(&mut *session)
        .try_collect()
        .await?;
    let shelves = old_shelves(db)
        .find_one(doc! {"_id": pool})
        .session(&mut *session)
        .await?;
    if located.is_empty() && shelves.is_none() {
        return Ok(());
    }
    let row = stock::pool_row(db, session, pool, true)
        .await?
        .ok_or_else(|| Error::custom("Missing stock pool"))?;
    let mut total = Pool::read(&row)?;
    let mut spots: BTreeMap<Uuid, stock::Spot> = BTreeMap::new();
    for (location, pieces) in shelved(db, session, pool, shelves, total.totals().0).await? {
        spots
            .entry(location)
            .or_insert_with(|| stock::Spot::empty(location))
            .physical += pieces;
    }
    for old in located {
        let (_, location) = stock::place_of(old.get_document("_id").map_err(Error::custom)?)?;
        let count = |field| {
            old.get_i32(field)
                .ok()
                .filter(|n| *n >= 0)
                .ok_or_else(|| Error::custom("Unsupported located stock"))
        };
        let (physical, available) = (count("onHand")?, count("available")?);
        let mut held = physical
            .checked_sub(available)
            .filter(|held| *held >= 0)
            .ok_or_else(|| Error::custom("Unsupported located stock"))?;
        if held > 0 {
            // Only reservations at a location still end; other holds have no owner any more.
            held = held.min(open_holds(db, session, pool, location).await?);
        }
        total.absorb(physical, physical - held)?;
        let spot = spots
            .entry(location)
            .or_insert_with(|| stock::Spot::empty(location));
        spot.physical = spot
            .physical
            .checked_add(physical)
            .ok_or_else(|| Error::custom("Located stock exceeds range"))?;
        spot.held = held;
        spot.revision = old.get_i32("stockRevision").unwrap_or(0);
    }
    for spot in spots.values_mut() {
        spot.revision += 1;
        stock::write(db, session, pool, spot).await?;
    }
    old_shelves(db)
        .delete_one(doc! {"_id": pool})
        .session(&mut *session)
        .await?;
    // Waiting orders get what is free now, as after a receipt; so do those that wait for a
    // finished article without naming the revision it was built from.
    let (scope, _) = stock::scope_of(pool)?;
    let company = (scope.tenant, scope.organization);
    order_receipt::serve(session, db, company, &row, total).await?;
    stock::serve_sold(db, session, pool).await
}

/// The pieces of the old shelf notes that still exist: pieces that left without a named shelf
/// came first from those on no shelf, then from the shelves in location code order.
async fn shelved(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    row: Option<Document>,
    physical: Option<i32>,
) -> Result<Vec<(Uuid, i32)>> {
    let Some(row) = row else {
        return Ok(Vec::new());
    };
    let stored: Vec<OldShelf> = row
        .get("shelves")
        .cloned()
        .map(bson::from_bson)
        .transpose()
        .map_err(Error::custom)?
        .unwrap_or_default();
    let (scope, warehouse) = stock::scope_of(pool)?;
    let codes: HashMap<Uuid, String> = store::snapshot(db, &store::key(scope, warehouse), session)
        .await?
        .into_iter()
        .flat_map(|layout| layout.locations)
        .map(|location| (location.id, location.code))
        .collect();
    let mut rows: Vec<(Uuid, i32)> = stored
        .into_iter()
        .filter_map(|shelf| Some((Uuid::parse_str(&shelf.location_id).ok()?, shelf.pieces)))
        .filter(|(location, pieces)| *pieces > 0 && codes.contains_key(location))
        .collect();
    rows.sort_by_key(|(location, _)| codes.get(location).cloned());
    let mut excess = rows.iter().map(|(_, pieces)| pieces).sum::<i32>() - physical.unwrap_or(0);
    for (_, pieces) in &mut rows {
        let gone = (*pieces).min(excess.max(0));
        *pieces -= gone;
        excess -= gone;
    }
    rows.retain(|(_, pieces)| *pieces > 0);
    Ok(rows)
}

/// The pieces of open reservations at this location.
async fn open_holds(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
) -> Result<i32> {
    let (scope, warehouse) = stock::scope_of(pool)?;
    let warehouse = store::key(scope, warehouse);
    let ledger = store::ledger(db);
    let allocations: Vec<Document> = ledger
        .find(doc! {
            "_id.warehouse": &warehouse, "_id.kind": super::reservation::ALLOCATION,
            "intent.item.sku": pool.get("catalogSku"),
            "intent.item.revision": pool.get("productRevision"),
        })
        .session(&mut *session)
        .await?
        .stream(&mut *session)
        .try_collect()
        .await?;
    let mut open = 0_i32;
    for row in allocations {
        let hold: super::reservation::Hold =
            bson::from_document(row.get_document("intent").map_err(Error::custom)?.clone())
                .map_err(Error::custom)?;
        let id = row.get_document("_id").map_err(Error::custom)?;
        let mut settlement = id.clone();
        settlement.insert("kind", super::reservation::SETTLEMENT);
        let settled = ledger
            .find_one(doc! {"_id": settlement})
            .session(&mut *session)
            .await?
            .is_some();
        if hold.location_id == location && !settled {
            open = open.saturating_add(row.get_i32("allocated").map_err(Error::custom)?);
        }
    }
    Ok(open)
}
