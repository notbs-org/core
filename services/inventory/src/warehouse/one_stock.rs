//! Brings stock from before one location model together. Older releases kept located stock
//! beside the pool, where orders could not use it, and shelves as notes on the pool, where
//! production could not use them. Both become located balances that are part of the pool: no
//! piece is lost or counted twice, holds stay holds.
//!
//! All material revisions of an article in a warehouse join in one transaction, because an order
//! without a revision is served from any of them. The transaction also removes what marks the
//! rows as old, so an interrupted or repeated run simply continues. An article whose rows do not
//! add up stays as it is and is reported; it stops nothing else.
//!
//! An older Inventory that ran again in between may have left new old rows beside joined ones.
//! They are added to the joined places, never written over them.
use super::{reservation, stock, store};
use crate::{
    order_receipt::{self, stock::Pool},
    stock_admission,
};
use futures_util::{FutureExt, TryStreamExt};
use mongodb::{
    ClientSession, Collection, Database,
    bson::{self, Bson, Document, doc},
    error::{Error, ErrorKind, Result},
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};
use tokio::sync::watch;
use uuid::Uuid;

const OLD: i32 = 1;
/// How soon stock that could not join is tried again.
pub(crate) const RECHECK: Duration = Duration::from_secs(300);

fn old_shelves(db: &Database) -> Collection<Document> {
    db.collection("shelf_stock")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OldShelf {
    location_id: String,
    pieces: i32,
}

/// An article in one warehouse: a pool ID without its material revision.
fn article_of(pool: &Document) -> Document {
    let mut article = pool.clone();
    article.remove("productRevision");
    article
}

/// The `_id` fields of a pool row that name this article.
fn pools_filter(article: &Document) -> Document {
    article
        .iter()
        .map(|(field, value)| (format!("_id.{field}"), value.clone()))
        .collect()
}

fn located_filter(article: &Document) -> Document {
    doc! {
        "_id.tenantId": article.get("tenantId"),
        "_id.organizationId": article.get("organizationId"),
        "_id.item.catalogSku": article.get("catalogSku"),
        "_id.warehouseId": article.get("warehouseId"),
        "_id.locationId": {"$exists": true},
    }
}

/// Joins all old stock and returns the number of articles that could not join. Fails only when
/// the database does not answer.
pub(crate) async fn migrate(db: &Database) -> Result<usize> {
    // Each article with those of its pools that may have shelf notes.
    let mut articles: BTreeMap<String, (Document, Vec<Document>)> = BTreeMap::new();
    let mut refused = 0;
    let mut found = |pool: Result<Document>| match pool {
        Ok(pool) => {
            let article = article_of(&pool);
            articles
                .entry(article.to_string())
                .or_insert_with(|| (article, Vec::new()))
                .1
                .push(pool);
        }
        Err(error) => {
            refused += 1;
            tracing::error!(
                cause = cause(&error),
                "Inventory cannot read an old stock row; it stays out of the stock"
            );
        }
    };
    let noted = store::balances(db)
        .distinct("_id", doc! {order_receipt::stock::DRAWN: {"$exists": true}})
        .await?;
    for pool in noted.iter().filter_map(Bson::as_document) {
        let moved = stock_admission::transaction(db, (db, pool), |session, (db, pool)| {
            stock::move_notes(db, session, pool).boxed()
        });
        if let Err(error) = moved.await {
            if unreachable(db, &error).await {
                return Err(error);
            }
            tracing::error!(
                cause = cause(&error),
                "Inventory cannot move the notes of a stock"
            );
        }
    }
    let id = |row: &Document| row.get_document("_id").cloned().map_err(Error::custom);
    let old = doc! {"_id.locationId": {"$exists": true}, "schemaVersion": OLD};
    let mut rows = store::balances(db)
        .find(old)
        .projection(doc! {"_id": 1})
        .await?;
    while let Some(row) = rows.try_next().await? {
        found(id(&row).and_then(|id| Ok(stock::place_of(&id)?.0)));
    }
    let mut rows = old_shelves(db)
        .find(doc! {})
        .projection(doc! {"_id": 1})
        .await?;
    while let Some(row) = rows.try_next().await? {
        found(id(&row));
    }
    for pool in unsettled(db).await? {
        found(Ok(pool));
    }
    let mut holds = Holds::default();
    let mut joined = 0;
    for (article, pools) in articles.values() {
        match join_article(db, article, pools, &mut holds).await {
            Ok(()) => joined += 1,
            Err(error) if unreachable(db, &error).await => return Err(error),
            Err(error) => {
                refused += 1;
                let revisions = old_revisions(db, article).await;
                let name = |field| article.get_str(field).unwrap_or("?").to_owned();
                tracing::error!(
                    tenant = name("tenantId"),
                    company = name("organizationId"),
                    warehouse = name("warehouseId"),
                    article = name("catalogSku"),
                    ?revisions,
                    cause = cause(&error),
                    "Inventory cannot join the old stock of an article; the article waits, the rest works"
                );
            }
        }
    }
    if joined > 0 {
        tracing::info!(
            articles = joined,
            "Inventory joined located stock and shelves"
        );
    }
    Ok(refused)
}

/// The driver prints no text for our own errors.
fn cause(error: &Error) -> String {
    match error.get_custom::<&'static str>() {
        Some(cause) => (*cause).to_owned(),
        None => match error.get_custom::<order_receipt::Rejected>() {
            Some(cause) => format!("{cause:?}"),
            None => error.to_string(),
        },
    }
}

/// A refusal of the stored rows is about this article; any other error is only if the database
/// still answers.
async fn unreachable(db: &Database, error: &Error) -> bool {
    !matches!(*error.kind, ErrorKind::Custom(_)) && db.run_command(doc! {"ping": 1}).await.is_err()
}

async fn old_revisions(db: &Database, article: &Document) -> Vec<String> {
    let mut filter = located_filter(article);
    filter.insert("schemaVersion", OLD);
    let rows = store::balances(db)
        .distinct("_id.item.productRevision", filter)
        .await;
    let notes = old_shelves(db)
        .distinct("_id.productRevision", pools_filter(article))
        .await;
    let mut revisions: Vec<String> = [rows, notes]
        .into_iter()
        .flatten()
        .flatten()
        .map(|revision| revision.as_str().unwrap_or("-").to_owned())
        .collect();
    revisions.sort_unstable();
    revisions.dedup();
    revisions
}

/// Pools an older Inventory changed after they had joined: their places no longer add up.
async fn unsettled(db: &Database) -> Result<Vec<Document>> {
    let mut placed: HashMap<String, (i64, i64)> = HashMap::new();
    let count = |row: &Document, field| i64::from(row.get_i32(field).unwrap_or_default());
    let mut rows = store::balances(db)
        .find(doc! {"_id.locationId": {"$exists": true}, "schemaVersion": stock::LOCATED})
        .projection(doc! {"onHand": 1, "available": 1})
        .await?;
    while let Some(row) = rows.try_next().await? {
        if let Ok(id) = row.get_document("_id")
            && let Ok((pool, _)) = stock::place_of(id)
        {
            let sum = placed.entry(pool.to_string()).or_default();
            sum.0 += count(&row, "onHand");
            sum.1 += count(&row, "available");
        }
    }
    let mut changed = Vec::new();
    let mut rows = store::balances(db)
        .find(doc! {"unshelved": {"$exists": true}})
        .projection(doc! {"onHand": 1, "available": 1, "unshelved": 1})
        .await?;
    while let Some(row) = rows.try_next().await? {
        let (Ok(pool), Ok(rest)) = (row.get_document("_id"), row.get_document("unshelved")) else {
            continue;
        };
        let (physical, available) = placed.get(&pool.to_string()).copied().unwrap_or_default();
        if physical + count(rest, "onHand") != count(&row, "onHand")
            || available + count(rest, "available") != count(&row, "available")
        {
            changed.push(pool.clone());
        }
    }
    Ok(changed)
}

/// Joins one article in one warehouse, in all its material revisions.
async fn join_article(
    db: &Database,
    article: &Document,
    pools: &[Document],
    holds: &mut Holds,
) -> Result<()> {
    let holds = holds.of(db, article).await?;
    let context = (db, article, pools, holds);
    stock_admission::transaction(db, context, |session, (db, article, pools, holds)| {
        join(db, session, article, pools, holds).boxed()
    })
    .await
}

/// The rows of one pool that take part.
struct Rows {
    pool: Document,
    located: Vec<Document>,
    shelves: Option<Document>,
}

impl Rows {
    fn of(pools: &mut BTreeMap<String, Self>, pool: Document) -> &mut Self {
        pools.entry(pool.to_string()).or_insert_with(|| Self {
            pool,
            located: Vec::new(),
            shelves: None,
        })
    }
}

async fn join(
    db: &Database,
    session: &mut ClientSession,
    article: &Document,
    noted: &[Document],
    holds: &[Allocation],
) -> Result<()> {
    let mut pools: BTreeMap<String, Rows> = BTreeMap::new();
    let located: Vec<Document> = store::balances(db)
        .find(located_filter(article))
        .session(&mut *session)
        .await?
        .stream(&mut *session)
        .try_collect()
        .await?;
    for row in located {
        let (pool, _) = stock::place_of(row.get_document("_id").map_err(Error::custom)?)?;
        Rows::of(&mut pools, pool).located.push(row);
    }
    let notes: Vec<Document> = old_shelves(db)
        .find(doc! {"_id": {"$in": noted}})
        .session(&mut *session)
        .await?
        .stream(&mut *session)
        .try_collect()
        .await?;
    for row in notes {
        let pool = row.get_document("_id").map_err(Error::custom)?.clone();
        Rows::of(&mut pools, pool).shelves = Some(row);
    }
    // First every revision, then the orders: one that names no revision reads them all.
    for rows in pools.values() {
        join_pool(db, session, rows, holds).await?;
    }
    for rows in pools.values() {
        stock::serve_sold(db, session, &rows.pool).await?;
    }
    Ok(())
}

async fn join_pool(
    db: &Database,
    session: &mut ClientSession,
    rows: &Rows,
    holds: &[Allocation],
) -> Result<()> {
    let pool = &rows.pool;
    let beyond = || Error::custom("Located stock exceeds range");
    let row = stock::pool_row(db, session, pool, true)
        .await?
        .ok_or_else(|| Error::custom("Missing stock pool"))?;
    let mut total = Pool::read(&row)?;
    let is_old = |row: &&Document| row.get_i32("schemaVersion") == Ok(OLD);
    // Places that joined before; an older Inventory may have shipped from the pool since, which
    // the pool settles when it is saved.
    let mut spots: BTreeMap<Uuid, stock::Spot> = BTreeMap::new();
    let mut placed = 0_i32;
    for joined in rows.located.iter().filter(|row| !is_old(row)) {
        let spot = stock::Spot::read(joined)?;
        placed = placed.checked_add(spot.physical).ok_or_else(beyond)?;
        spots.insert(spot.location, spot);
    }
    let mut add = |location, physical: i32, held: i32, revision: i32| {
        let spot = spots
            .entry(location)
            .or_insert_with(|| stock::Spot::empty(location));
        spot.physical = spot.physical.checked_add(physical).ok_or_else(beyond)?;
        spot.held = spot.held.checked_add(held).ok_or_else(beyond)?;
        spot.available = 0;
        spot.revision = spot
            .revision
            .max(revision)
            .checked_add(1)
            .ok_or_else(beyond)?;
        Ok::<_, Error>(())
    };
    // The notes are about pieces of the pool that lie at no joined place.
    let rest = (total.totals().0.unwrap_or(0) - placed).max(0);
    for (location, pieces) in shelved(db, session, pool, rows.shelves.as_ref(), rest).await? {
        add(location, pieces, 0, 0)?;
    }
    for old in rows.located.iter().filter(is_old) {
        let (_, location) = stock::place_of(old.get_document("_id").map_err(Error::custom)?)?;
        let count = |field| {
            old.get_i32(field)
                .ok()
                .filter(|n| *n >= 0)
                .ok_or_else(|| Error::custom("A place holds no valid number of pieces"))
        };
        let (physical, available) = (count("onHand")?, count("available")?);
        let mut held = physical
            .checked_sub(available)
            .filter(|held| *held >= 0)
            .ok_or_else(|| Error::custom("A place has more pieces free than it holds"))?;
        if held > 0 {
            // Only reservations at a location still end; other holds have no owner any more.
            held = held.min(open_holds(db, session, pool, location, holds).await?);
        }
        total.absorb(physical, physical - held)?;
        let revision = old.get_i32("stockRevision").unwrap_or(0);
        add(location, physical, held, revision)?;
    }
    for spot in spots.values() {
        stock::write(db, session, pool, spot).await?;
    }
    old_shelves(db)
        .delete_one(doc! {"_id": pool})
        .session(&mut *session)
        .await?;
    // Waiting orders get what is free now, as after a receipt.
    let (scope, _) = stock::scope_of(pool)?;
    let company = (scope.tenant, scope.organization);
    order_receipt::serve(session, db, company, &row, total).await?;
    Ok(())
}

/// The pieces of the old shelf notes that still exist: pieces that left without a named shelf
/// came first from those on no shelf, then from the shelves in location code order.
async fn shelved(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    row: Option<&Document>,
    physical: i32,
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
    let mut excess = rows
        .iter()
        .try_fold(0_i32, |sum, (_, pieces)| sum.checked_add(*pieces))
        .ok_or_else(|| Error::custom("Shelf notes exceed range"))?
        - physical;
    for (_, pieces) in &mut rows {
        let gone = (*pieces).min(excess.max(0));
        *pieces -= gone;
        excess -= gone;
    }
    rows.retain(|(_, pieces)| *pieces > 0);
    Ok(rows)
}

/// A reservation at a location, open or ended.
#[derive(Clone)]
struct Allocation {
    /// The ID of the entry that ends it.
    settlement: Document,
    sku: String,
    revision: Option<String>,
    location: String,
    pieces: i32,
}

/// The location reservations of each warehouse, read once: they never change, only end.
#[derive(Default)]
struct Holds(HashMap<String, HashMap<String, Vec<Allocation>>>);

impl Holds {
    async fn of(&mut self, db: &Database, article: &Document) -> Result<&[Allocation]> {
        let (scope, warehouse) = stock::scope_of(article)?;
        let warehouse = store::key(scope, warehouse);
        let key = warehouse.to_string();
        if !self.0.contains_key(&key) {
            let mut found: HashMap<String, Vec<Allocation>> = HashMap::new();
            let mut rows = store::ledger(db)
                .find(doc! {"_id.warehouse": warehouse, "_id.kind": reservation::ALLOCATION})
                .await?;
            while let Some(row) = rows.try_next().await? {
                let allocation = (|| {
                    let intent = row.get_document("intent").ok()?;
                    let hold: reservation::Hold = bson::from_document(intent.clone()).ok()?;
                    let mut settlement = row.get_document("_id").ok()?.clone();
                    settlement.insert("kind", reservation::SETTLEMENT);
                    Some(Allocation {
                        settlement,
                        sku: hold.item.sku,
                        revision: hold.item.revision,
                        location: hold.location_id.to_string(),
                        pieces: row.get_i32("allocated").ok()?,
                    })
                })();
                match allocation {
                    Some(allocation) => found
                        .entry(allocation.sku.clone())
                        .or_default()
                        .push(allocation),
                    None => tracing::error!(
                        reservation = ?row.get("_id"),
                        "Inventory cannot read a reservation at a location"
                    ),
                }
            }
            self.0.insert(key.clone(), found);
        }
        Ok(article
            .get_str("catalogSku")
            .ok()
            .and_then(|sku| self.0.get(&key)?.get(sku))
            .map_or(&[], Vec::as_slice))
    }
}

/// The pieces of open reservations at this location.
async fn open_holds(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
    holds: &[Allocation],
) -> Result<i32> {
    let location = location.to_string();
    let here: Vec<&Allocation> = holds
        .iter()
        .filter(|hold| {
            hold.location == location
                && pool.get_str("catalogSku") == Ok(hold.sku.as_str())
                && pool.get("productRevision")
                    == Some(&hold.revision.clone().map_or(Bson::Null, Bson::String))
        })
        .collect();
    if here.is_empty() {
        return Ok(0);
    }
    let ids: Vec<&Document> = here.iter().map(|hold| &hold.settlement).collect();
    let ended: Vec<Document> = store::ledger(db)
        .find(doc! {"_id": {"$in": ids}})
        .projection(doc! {"_id": 1})
        .session(&mut *session)
        .await?
        .stream(&mut *session)
        .try_collect()
        .await?;
    let ended: HashSet<String> = ended
        .iter()
        .filter_map(|row| Some(row.get_document("_id").ok()?.to_string()))
        .collect();
    Ok(here
        .iter()
        .filter(|hold| !ended.contains(&hold.settlement.to_string()))
        .fold(0, |open, hold| open.saturating_add(hold.pieces)))
}

/// Whether one of these articles still has stock that could not join.
pub(crate) async fn waits(
    db: &Database,
    tenant: Uuid,
    organization: Uuid,
    skus: &[String],
) -> Result<bool> {
    let company = doc! {
        "_id.tenantId": tenant.to_string(), "_id.organizationId": organization.to_string(),
    };
    let mut located = company.clone();
    located.extend(doc! {
        "_id.item.catalogSku": {"$in": skus}, "_id.locationId": {"$exists": true},
        "schemaVersion": {"$ne": stock::LOCATED},
    });
    let mut notes = company;
    notes.insert("_id.catalogSku", doc! {"$in": skus});
    Ok(store::balances(db).find_one(located).await?.is_some()
        || old_shelves(db).find_one(notes).await?.is_some())
}

/// Joins old stock in the background, whether anybody opens Inventory or not. Holds the number
/// of articles that could not join, `None` until the first run is through.
pub(crate) fn keep_joined(db: Database) -> watch::Receiver<Option<usize>> {
    let (done, state) = watch::channel(None);
    tokio::spawn(async move {
        loop {
            let wait = match migrate(&db).await {
                Ok(refused) => {
                    if done.send(Some(refused)).is_err() || refused == 0 {
                        return;
                    }
                    RECHECK
                }
                Err(error) => {
                    tracing::warn!(cause = %error, "Inventory could not join old stock yet");
                    Duration::from_secs(2)
                }
            };
            tokio::time::sleep(wait).await;
        }
    });
    state
}

/// For a worker, before it applies anything: events wait in the stream until the old stock has
/// joined, so none of them fails because of it.
pub(crate) async fn join_first(db: &Database) {
    while let Err(error) = migrate(db).await {
        tracing::warn!(cause = %error, "Inventory could not join old stock yet; events wait");
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}
