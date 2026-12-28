//! Where stock lies. A warehouse keeps one balance per article and revision: the pool, the one
//! truth for physical, reserved and available pieces. A located balance says how many of these
//! pieces lie at one location of the warehouse; pieces at no recorded location are the pool's
//! `unshelved` rest. Every change of the pool settles its locations in the same transaction:
//! pieces that leave without a named location, and pieces reserved for orders, come first from
//! the rest and then from the locations in code order.
use super::{Reject, store};
use crate::values::{shown, unit_of};
use crate::{
    item::{self, Item},
    legacy_stock,
    order_receipt::{
        self, ArticleVersion,
        stock::{DRAWN, Drawn, Hold, Lot, Pool, adopt_holds},
    },
    preview, stock_admission,
    stock_identity::CatalogStock,
};
use futures_util::TryStreamExt;
use mongodb::{
    ClientSession, Database,
    bson::{self, Bson, DateTime, Document, doc},
    error::{Error, Result},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

pub(super) const SCHEMA: i32 = 1;
/// A located balance that is part of its pool. Version 1 kept its pieces beside the pool.
pub(super) const LOCATED: i32 = 2;

fn inconsistent() -> Error {
    Error::custom("Unsupported or inconsistent stock balance")
}

/// The pieces of one pool at one location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Spot {
    pub location: Uuid,
    pub physical: i32,
    /// Held at this location by an explicit reservation.
    pub held: i32,
    /// Neither held here nor needed for the pool's other reservations.
    pub available: i32,
    /// Changes whenever `physical` or `held` does; 0 before the first recorded change.
    pub revision: i32,
}

impl Spot {
    pub(super) fn empty(location: Uuid) -> Self {
        Self {
            location,
            physical: 0,
            held: 0,
            available: 0,
            revision: 0,
        }
    }

    pub(super) fn read(row: &Document) -> Result<Self> {
        let count = |field| row.get_i32(field).ok().filter(|n| *n >= 0);
        (|| {
            let spot = Self {
                location: location_of(row.get_document("_id").ok()?)?,
                physical: count("onHand")?,
                held: count("held")?,
                available: count("available")?,
                revision: count("stockRevision")?,
            };
            (row.get_i32("schemaVersion") == Ok(LOCATED)
                && spot.held.checked_add(spot.available)? <= spot.physical)
                .then_some(spot)
        })()
        .ok_or_else(inconsistent)
    }

    /// Pieces that may leave this location: everything but what is held here.
    pub(super) fn movable(&self) -> i32 {
        self.physical - self.held
    }
}

fn location_of(id: &Document) -> Option<Uuid> {
    Uuid::parse_str(id.get_str("locationId").ok()?).ok()
}

/// The located balance ID of a pool's pieces at a location.
pub(super) fn located_id(pool: &Document, location: Uuid) -> Document {
    let mut id = Document::new();
    for field in ["tenantId", "organizationId", "warehouseId"] {
        id.insert(field, pool.get(field));
    }
    id.insert("locationId", location.to_string());
    id.insert(
        "item",
        doc! {
            "catalogSku": pool.get("catalogSku"),
            "productRevision": pool.get("productRevision"),
            "unit": pool.get("unit"),
        },
    );
    id
}

/// The pool and the location a located balance ID names.
pub(super) fn place_of(id: &Document) -> Result<(Document, Uuid)> {
    let location = location_of(id).ok_or_else(inconsistent)?;
    let mut pool = Document::new();
    for field in ["tenantId", "organizationId", "warehouseId"] {
        pool.insert(field, id.get(field));
    }
    for (field, value) in id.get_document("item").map_err(Error::custom)? {
        pool.insert(field, value.clone());
    }
    Ok((pool, location))
}

pub(super) fn located_filter(pool: &Document) -> Document {
    doc! {
        "_id.tenantId": pool.get("tenantId"),
        "_id.organizationId": pool.get("organizationId"),
        "_id.item.catalogSku": pool.get("catalogSku"),
        "_id.item.productRevision": pool.get("productRevision"),
        "_id.warehouseId": pool.get("warehouseId"),
    }
}

pub(super) fn scope_of(pool: &Document) -> Result<(Scope, Uuid)> {
    let id = |field| {
        pool.get_str(field)
            .ok()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(inconsistent)
    };
    let scope = Scope {
        tenant: id("tenantId")?,
        organization: id("organizationId")?,
        actor: Uuid::nil(),
    };
    Ok((scope, id("warehouseId")?))
}

/// The recorded locations of a pool in location code order.
pub(super) async fn spots(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
) -> Result<Vec<Spot>> {
    if !pool.contains_key("catalogSku") {
        return Ok(Vec::new());
    }
    let rows: Vec<Document> = store::balances(db)
        .find(located_filter(pool))
        .session(&mut *session)
        .await?
        .stream(&mut *session)
        .try_collect()
        .await?;
    let mut spots = rows.iter().map(Spot::read).collect::<Result<Vec<_>>>()?;
    if spots.len() > 1 {
        let (scope, warehouse) = scope_of(pool)?;
        let layout = store::snapshot(db, &store::key(scope, warehouse), session).await?;
        let codes: HashMap<Uuid, String> = layout
            .into_iter()
            .flat_map(|layout| layout.locations)
            .map(|location| (location.id, location.code))
            .collect();
        spots.sort_by_key(|spot| (codes.get(&spot.location).cloned(), spot.location));
    }
    Ok(spots)
}

/// Brings the locations in line with the pool: together they hold at most its physical pieces
/// and their available pieces and those of the rest add up to the pool's. Returns the rest.
fn balance(physical: i32, available: i32, spots: &mut [Spot]) -> Option<(i32, i32)> {
    let sum = |spots: &[Spot], of: fn(&Spot) -> i32| {
        spots
            .iter()
            .try_fold(0_i32, |sum, spot| sum.checked_add(of(spot)))
    };
    let mut excess = sum(spots, |spot| spot.physical)?.checked_sub(physical)?;
    for spot in &mut *spots {
        let gone = spot.movable().min(excess);
        if gone <= 0 {
            continue;
        }
        spot.physical -= gone;
        excess -= gone;
    }
    let rest = physical - sum(spots, |spot| spot.physical)?;
    let mut reserved = physical
        .checked_sub(available)?
        .checked_sub(sum(spots, |spot| spot.held)?)?;
    if rest < 0 || reserved < 0 {
        return None;
    }
    let from_rest = reserved.min(rest);
    reserved -= from_rest;
    for spot in &mut *spots {
        let taken = spot.movable().min(reserved);
        spot.available = spot.movable() - taken;
        reserved -= taken;
    }
    (reserved == 0).then_some((rest, rest - from_rest))
}

/// Settles the locations of a pool whose new totals are being written. Called by every writer
/// of a pool, in its transaction.
pub(crate) async fn settle(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    physical: Option<i32>,
    available: i32,
) -> Result<()> {
    let before = spots(db, session, pool).await?;
    if before.is_empty() {
        return Ok(());
    }
    let mut after = before.clone();
    let (rest, free) = physical
        .and_then(|physical| balance(physical, available, &mut after))
        .ok_or_else(inconsistent)?;
    for (old, new) in before.iter().zip(&mut after) {
        if old != new {
            if (old.physical, old.held) != (new.physical, new.held) {
                new.revision = next(old.revision)?;
            }
            write(db, session, pool, new).await?;
        }
    }
    store::balances(db)
        .update_one(
            doc! {"_id": pool},
            doc! {"$set": {"unshelved": {"onHand": rest, "available": free}}},
        )
        .session(session)
        .await?;
    Ok(())
}

fn next(revision: i32) -> Result<i32> {
    revision
        .checked_add(1)
        .ok_or_else(|| Error::custom("Located stock revision exhausted"))
}

pub(super) async fn write(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    spot: &Spot,
) -> Result<()> {
    store::balances(db)
        .update_one(
            doc! {"_id": located_id(pool, spot.location)},
            doc! {"$set": {
                "onHand": spot.physical, "held": spot.held, "available": spot.available,
                "stockRevision": spot.revision, "schemaVersion": LOCATED,
            }},
        )
        .upsert(true)
        .session(session)
        .await?;
    Ok(())
}

/// Changes one location before the pool is saved, which settles the rest.
async fn change(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
    physical: i32,
    held: i32,
) -> Result<()> {
    let mut spot = spots(db, session, pool)
        .await?
        .into_iter()
        .find(|spot| spot.location == location)
        .unwrap_or_else(|| Spot::empty(location));
    spot.physical = spot
        .physical
        .checked_add(physical)
        .ok_or_else(inconsistent)?;
    spot.held += held;
    if spot.held < 0 || spot.movable() < 0 {
        return Err(inconsistent());
    }
    spot.available = 0;
    spot.revision = next(spot.revision)?;
    write(db, session, pool, &spot).await
}

pub(super) async fn put_on(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
    pieces: i32,
) -> Result<()> {
    change(db, session, pool, location, pieces, 0).await
}

/// Returned pieces go back to the only place their article has. With several, or with pieces
/// that lie nowhere, people say where they put them. The caller saves the pool after it.
pub(crate) async fn put_home(
    db: &Database,
    session: &mut ClientSession,
    row: &Document,
    pieces: i32,
) -> Result<()> {
    let pool = row.get_document("_id").map_err(Error::custom)?;
    let loose = (row.get_document("unshelved"))
        .is_ok_and(|rest| rest.get_i32("onHand").is_ok_and(|n| n > 0));
    match spots(db, session, pool).await?.as_slice() {
        [only] if !loose => put_on(db, session, pool, only.location, pieces).await,
        _ => Ok(()),
    }
}

/// Takes pieces off a location; `Err` with what may leave it when that is less.
pub(super) async fn take_off(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
    pieces: i32,
) -> Result<std::result::Result<(), i32>> {
    let movable = spots(db, session, pool)
        .await?
        .iter()
        .find(|spot| spot.location == location)
        .map_or(0, Spot::movable);
    if movable < pieces {
        return Ok(Err(movable));
    }
    change(db, session, pool, location, -pieces, 0).await?;
    Ok(Ok(()))
}

/// The balance of a pool under its admission guard. Opens it when `open`. A pool from before
/// physical stock was recorded holds what is free and what is reserved.
pub(crate) async fn pool_row(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    open: bool,
) -> Result<Option<Document>> {
    stock_admission::legacy(db, pool, session).await?;
    let balances = store::balances(db);
    let Some(mut row) = balances
        .find_one(doc! {"_id": pool})
        .session(&mut *session)
        .await?
    else {
        if !open {
            return Ok(None);
        }
        let row = doc! {
            "_id": pool, "available": 0, "expected": 0, "onHand": 0, "schemaVersion": SCHEMA,
        };
        balances
            .insert_one(&row)
            .session(session)
            .await
            .map_err(stock_admission::retry_first_write)?;
        return Ok(Some(row));
    };
    if !row.contains_key("onHand") && !row.contains_key("versionBalances") {
        let mut physical = legacy_stock::available(&row).map_err(|_| inconsistent())?;
        let held: Vec<Document> = preview::reservations(db)
            .find(doc! {"stock": pool, "cancellation": {"$exists": false}, "reserved": {"$gt": 0}})
            .session(&mut *session)
            .await?
            .stream(&mut *session)
            .try_collect()
            .await?;
        for hold in held {
            physical = hold
                .get_i32("reserved")
                .ok()
                .and_then(|reserved| physical.checked_add(reserved))
                .ok_or_else(inconsistent)?;
        }
        row.insert("onHand", physical);
    }
    Ok(Some(row))
}

/// Books new pieces at a location: they are stock of the warehouse at once and go to waiting
/// order lines first, as received goods do.
pub(super) async fn gain(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
    lots: &[Lot],
) -> Result<()> {
    let row = pool_row(db, session, pool, true)
        .await?
        .ok_or_else(inconsistent)?;
    let mut stock = Pool::read(&row)?;
    let mut pieces = 0_i32;
    for (version, quantity) in lots {
        pieces = pieces
            .checked_add(*quantity)
            .ok_or_else(|| Error::custom(Reject::Conflict))?;
        let adopted = stock
            .put(version.as_ref(), *quantity)
            .map_err(|_| Error::custom(Reject::Conflict))?;
        if let Some(initial) = adopted {
            adopt_holds(db, pool, &initial.document(), session).await?;
        }
    }
    put_on(db, session, pool, location, pieces).await?;
    let (scope, _) = scope_of(pool)?;
    order_receipt::serve(session, db, (scope.tenant, scope.organization), &row, stock).await?;
    serve_sold(db, session, pool).await
}

/// Takes free pieces at a location out of the warehouse; with `rest` also those that lie at no
/// recorded location. `Err` with what is free there when that is less.
pub(super) async fn lose(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
    quantity: i32,
    rest: bool,
) -> Result<std::result::Result<Vec<Lot>, i32>> {
    let Some(row) = pool_row(db, session, pool, false).await? else {
        return Ok(Err(0));
    };
    let mut stock = Pool::read(&row)?;
    let (physical, available) = stock.totals();
    let spots = spots(db, session, pool).await?;
    let here = spots
        .iter()
        .find(|spot| spot.location == location)
        .map_or(0, Spot::movable);
    let elsewhere: i32 = spots.iter().map(|spot| spot.physical).sum();
    let unshelved = physical.unwrap_or(0) - elsewhere;
    let free = (here + if rest { unshelved.max(0) } else { 0 }).min(available);
    if free < quantity {
        return Ok(Err(free));
    }
    let lots = stock.take(quantity)?;
    if here > 0 {
        change(db, session, pool, location, -here.min(quantity), 0).await?;
    }
    stock.save(session, db, &row).await?;
    Ok(Ok(lots))
}

/// Moves pieces of one pool between its locations and the rest (`None`). Reservations stay with
/// the article. `Err` with what may leave the source when that is less.
pub(super) async fn shelve(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    from: Option<Uuid>,
    to: Option<Uuid>,
    pieces: i32,
) -> Result<std::result::Result<(), i32>> {
    let Some(row) = pool_row(db, session, pool, false).await? else {
        return Ok(Err(0));
    };
    let stock = Pool::read(&row)?;
    match from {
        Some(location) => {
            if let Err(movable) = take_off(db, session, pool, location, pieces).await? {
                return Ok(Err(movable));
            }
        }
        None => {
            let placed: i32 = spots(db, session, pool)
                .await?
                .iter()
                .map(|spot| spot.physical)
                .sum();
            let rest = stock.totals().0.unwrap_or(0) - placed;
            if rest < pieces {
                return Ok(Err(rest.max(0)));
            }
        }
    }
    if let Some(location) = to {
        put_on(db, session, pool, location, pieces).await?;
    }
    stock.save(session, db, &row).await?;
    Ok(Ok(()))
}

/// Set on a pool whose pieces were built without naming a release while the article had more than
/// its first one, or while that could not be checked: nobody knows which release they are.
const RELEASE_OPEN: &str = "releaseOpen";

/// Notes before built pieces come in whether the article's first release is its only one.
pub(super) async fn note_release(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    only_first: bool,
) -> Result<()> {
    pool_row(db, session, pool, true).await?;
    let change = if only_first { "$unset" } else { "$set" };
    store::balances(db)
        .update_one(doc! {"_id": pool}, doc! {change: {RELEASE_OPEN: true}})
        .session(session)
        .await?;
    Ok(())
}

/// The release to book built pieces under: the one they were reported as. Stock of the article
/// without a release becomes `initial`, its first one, so that they can lie beside it. `None`
/// while unknown pieces from before lie there: they would otherwise claim a release, too.
pub(super) async fn built_as(
    db: &Database,
    session: &mut ClientSession,
    built: &Document,
    version: Option<&ArticleVersion>,
    initial: Option<&ArticleVersion>,
) -> Result<Option<ArticleVersion>> {
    let Some(version) = version else {
        return Ok(None);
    };
    let mut sold = built.clone();
    sold.insert("productRevision", Bson::Null);
    let mut known = Some(version.clone());
    for id in [&sold, built] {
        let Some(row) = pool_row(db, session, id, false).await? else {
            continue;
        };
        let mut pool = Pool::read(&row)?;
        if !pool.unversioned() {
            continue;
        }
        let open = row.get_bool(RELEASE_OPEN).unwrap_or(false);
        match initial.filter(|_| !open) {
            Some(initial) if pool.adopt(initial) => {
                pool.save(session, db, &row).await?;
                adopt_holds(db, id, &initial.document(), session).await?;
            }
            _ if id == built => known = None,
            _ => {}
        }
    }
    Ok(known)
}

/// The release under which pieces of `recorded` release may serve an order that offers
/// `offered`; `None` if they are not known to fit.
///
/// Nothing links a bill of materials revision to an article release, so a revision never says
/// one. Pieces with a recorded release keep it. Pieces without one count as the first release,
/// as all stock without a release does, unless the article had later ones when they were built.
fn fitting(
    recorded: Option<&ArticleVersion>,
    offered: Option<&ArticleVersion>,
    open: bool,
) -> Option<Option<ArticleVersion>> {
    match (recorded, offered) {
        (None, Some(first)) if first.label == order_receipt::stock::INITIAL && !open => {
            Some(Some(first.clone()))
        }
        _ => ArticleVersion::satisfies(recorded, offered).then(|| recorded.cloned()),
    }
}

/// Moves free pieces from one pool to another of the same article; they stay where they lie.
/// Both pools are read again afterwards.
async fn pass(
    db: &Database,
    session: &mut ClientSession,
    (from, source, taken): (&Document, &Document, &Pool),
    (to, target, put): (&Document, &Document, &Pool),
    quantity: i32,
) -> Result<()> {
    let places = spots(db, session, from).await?;
    let placed: i32 = places.iter().map(|spot| spot.physical).sum();
    let physical = taken.totals().0.unwrap_or(0) + quantity;
    let mut left = quantity - (physical - placed).clamp(0, quantity);
    let mut moved = Vec::new();
    for spot in &places {
        let pieces = spot.movable().min(left);
        if pieces > 0 {
            change(db, session, from, spot.location, -pieces, 0).await?;
            moved.push((spot.location, pieces));
            left -= pieces;
        }
    }
    taken.save(session, db, source).await?;
    for (location, pieces) in moved {
        put_on(db, session, to, location, pieces).await?;
    }
    put.save(session, db, target).await?;
    let kind = if from.get("productRevision") == Some(&Bson::Null) {
        "returned-to-revision"
    } else {
        "sold-as-article"
    };
    store::ledger(db)
        .insert_one(doc! {
            "_id": {"stock": from, "kind": kind, "movementId": Uuid::new_v4().to_string()},
            "schemaVersion": SCHEMA, "destination": to, "quantity": quantity,
            "createdAt": DateTime::now(),
        })
        .session(session)
        .await?;
    Ok(())
}

/// Built pieces are kept under the revision they were built from. A Sales order line that names
/// no revision takes them, too: what it still waits for moves from the article's revisions into
/// the stock the line is served from, and stays where it lies. Only pieces whose release is
/// known to fit the line are taken. Returns what was drawn, for the line's reservation.
pub(crate) async fn draw_built(
    db: &Database,
    session: &mut ClientSession,
    sold: &Document,
    mut wanted: i32,
    offered: Option<&ArticleVersion>,
) -> Result<Vec<Drawn>> {
    let mut drawn = Vec::new();
    if wanted <= 0 || !matches!(sold.get("productRevision"), Some(Bson::Null)) {
        return Ok(drawn);
    }
    let mut filter = sold.clone();
    filter.remove("productRevision");
    let mut filter: Document = filter
        .into_iter()
        .map(|(field, value)| (format!("_id.{field}"), value))
        .collect();
    filter.insert("_id.productRevision", doc! {"$type": "string"});
    filter.insert("available", doc! {"$gt": 0});
    let built: Vec<Document> = store::balances(db)
        .find(filter)
        .sort(doc! {"_id.productRevision": -1})
        .session(&mut *session)
        .await?
        .stream(&mut *session)
        .try_collect()
        .await?;
    for found in built {
        let pool = found.get_document("_id").map_err(Error::custom)?;
        let revision = pool.get_str("productRevision").map_err(Error::custom)?;
        let releases: Vec<Option<ArticleVersion>> = Pool::read(&found)?
            .layers()
            .iter()
            .map(|layer| layer.version.clone())
            .collect();
        for was in releases {
            if wanted == 0 {
                return Ok(drawn);
            }
            let source = pool_row(db, session, pool, false)
                .await?
                .ok_or_else(inconsistent)?;
            let open = source.get_bool(RELEASE_OPEN).unwrap_or(false);
            let Some(counts_as) = fitting(was.as_ref(), offered, open) else {
                continue;
            };
            let mut taken = Pool::read(&source)?;
            let quantity = taken.take_of(was.as_ref(), wanted);
            if quantity == 0 {
                continue;
            }
            let target = pool_row(db, session, sold, true)
                .await?
                .ok_or_else(inconsistent)?;
            let mut put = Pool::read(&target)?;
            let adopted = match put.receive(counts_as.as_ref(), quantity, None) {
                Ok((_, adopted)) => adopted,
                // The stock they would join cannot record them truthfully.
                Err(error)
                    if error.get_custom::<order_receipt::Rejected>()
                        == Some(&order_receipt::Rejected::Conflict) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Some(initial) = adopted {
                adopt_holds(db, sold, &initial.document(), session).await?;
            }
            pass(
                db,
                session,
                (pool, &source, &taken),
                (sold, &target, &put),
                quantity,
            )
            .await?;
            drawn.push(Drawn {
                revision: revision.to_owned(),
                was,
                counts_as,
                quantity,
            });
            wanted -= quantity;
        }
    }
    Ok(drawn)
}

/// Pieces an order gave back that were built from a revision return to it, so production finds
/// them again. They stay where they lie. Returns the stock they went to.
pub(crate) async fn return_built(
    db: &Database,
    session: &mut ClientSession,
    sold: &Document,
    drawn: Vec<Drawn>,
) -> Result<Vec<Document>> {
    let mut homes = Vec::new();
    for note in drawn {
        let source = pool_row(db, session, sold, false)
            .await?
            .ok_or_else(inconsistent)?;
        let mut taken = Pool::read(&source)?;
        // Stock without a release may have become the first one since.
        let counts_as = note.counts_as.or_else(|| {
            let first = |v: &&ArticleVersion| v.label == order_receipt::stock::INITIAL;
            let mut releases = taken.layers().iter().filter_map(|l| l.version.as_ref());
            releases.find(first).cloned()
        });
        let quantity = taken.take_of(counts_as.as_ref(), note.quantity);
        if quantity == 0 {
            continue;
        }
        let mut home = sold.clone();
        home.insert("productRevision", &note.revision);
        let target = pool_row(db, session, &home, true)
            .await?
            .ok_or_else(inconsistent)?;
        let mut put = Pool::read(&target)?;
        let adopted = match put.receive(note.was.as_ref(), quantity, None) {
            Ok((_, adopted)) => adopted,
            Err(error)
                if error.get_custom::<order_receipt::Rejected>()
                    == Some(&order_receipt::Rejected::Conflict) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        if let Some(initial) = adopted {
            adopt_holds(db, &home, &initial.document(), session).await?;
        }
        pass(
            db,
            session,
            (sold, &source, &taken),
            (&home, &target, &put),
            quantity,
        )
        .await?;
        if !homes.contains(&home) {
            homes.push(home);
        }
    }
    Ok(homes)
}

/// Notes on a reservation that some of its pieces were drawn from a revision.
pub(crate) async fn note_drawn(
    db: &Database,
    session: &mut ClientSession,
    line: &Document,
    drawn: Vec<Drawn>,
) -> Result<()> {
    if drawn.is_empty() {
        return Ok(());
    }
    let rows = preview::reservations(db);
    let row = rows
        .find_one(doc! {"_id": line})
        .session(&mut *session)
        .await?
        .ok_or_else(inconsistent)?;
    let mut hold = Hold::read(&row)?;
    hold.draw(drawn);
    rows.update_one(doc! {"_id": line}, hold.update(Document::new())?)
        .session(session)
        .await?;
    Ok(())
}

/// Hands free pieces of a revision out: Sales order lines waiting for the article first, then
/// work that waits for the revision.
pub(crate) async fn serve_built(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
) -> Result<()> {
    serve_sold(db, session, pool).await?;
    serve(db, session, pool).await
}

async fn serve(db: &Database, session: &mut ClientSession, pool: &Document) -> Result<()> {
    if let Some(row) = pool_row(db, session, pool, false).await? {
        let (scope, _) = scope_of(pool)?;
        let stock = Pool::read(&row)?;
        order_receipt::serve(session, db, (scope.tenant, scope.organization), &row, stock).await?;
    }
    Ok(())
}

/// After pieces of a revision came in: Sales order lines waiting for the article take them.
pub(super) async fn serve_sold(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
) -> Result<()> {
    if !matches!(pool.get("productRevision"), Some(Bson::String(_))) {
        return Ok(());
    }
    let mut sold = pool.clone();
    sold.insert("productRevision", Bson::Null);
    let (scope, _) = scope_of(pool)?;
    let company = (scope.tenant, scope.organization);
    // Each in its turn: what is drawn for a line is what that line gets.
    for (line, row) in order_receipt::in_turn(session, db, company, &sold).await? {
        let offered = ArticleVersion::read(&row, "offeredVersion")?;
        let short = line.outstanding;
        let drawn = draw_built(db, session, &sold, short, offered.as_ref()).await?;
        if !drawn.is_empty() {
            serve(db, session, &sold).await?;
            let id = row.get_document("_id").map_err(Error::custom)?;
            note_drawn(db, session, id, drawn).await?;
        }
    }
    Ok(())
}

/// A release before this one noted drawn pieces on the stock they went to. The notes move to
/// the reservations that hold the pieces.
pub(super) async fn move_notes(
    db: &Database,
    session: &mut ClientSession,
    sold: &Document,
) -> Result<()> {
    let Some(row) = pool_row(db, session, sold, false).await? else {
        return Ok(());
    };
    let Some(stored) = row.get(DRAWN) else {
        return Ok(());
    };
    let mut notes: Vec<Drawn> = bson::from_bson(stored.clone()).map_err(Error::custom)?;
    let rows: Vec<Document> = preview::reservations(db)
        .find(order_receipt::waiting_filter(sold, false))
        .session(&mut *session)
        .await?
        .stream(&mut *session)
        .try_collect()
        .await?;
    for row in rows {
        let takes = ArticleVersion::taken_by(&row)?;
        let mut left = Hold::read(&row)?.reserved;
        let mut held = Vec::new();
        for note in notes
            .iter_mut()
            .filter(|note| takes(note.counts_as.as_ref()))
        {
            let quantity = note.quantity.min(left);
            if quantity > 0 {
                note.quantity -= quantity;
                left -= quantity;
                held.push(Drawn {
                    quantity,
                    ..note.clone()
                });
            }
        }
        let id = row.get_document("_id").map_err(Error::custom)?;
        note_drawn(db, session, id, held).await?;
    }
    store::balances(db)
        .update_one(doc! {"_id": sold}, doc! {"$unset": {DRAWN: ""}})
        .session(session)
        .await?;
    Ok(())
}

/// Holds free pieces at a location for an explicit reservation, as many as there are. Returns
/// how many, and what the reservation keeps to give back exactly these.
pub(super) async fn hold(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
    requested: i32,
) -> Result<(i32, Document)> {
    let mut record = doc! {"reserved": 0};
    let Some(row) = pool_row(db, session, pool, false).await? else {
        return Ok((0, record));
    };
    let mut stock = Pool::read(&row)?;
    let here = spots(db, session, pool)
        .await?
        .iter()
        .find(|spot| spot.location == location)
        .map_or(0, Spot::movable);
    let hold = stock.resize(&record, requested.min(here).min(stock.totals().1))?;
    hold.write(&mut record)?;
    if hold.reserved > 0 {
        change(db, session, pool, location, 0, hold.reserved).await?;
        stock.save(session, db, &row).await?;
    }
    Ok((hold.reserved, record))
}

/// Ends a reservation: its pieces are free again, or they leave the warehouse.
pub(super) async fn settle_hold(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
    record: &Document,
    consume: bool,
) -> Result<()> {
    let row = pool_row(db, session, pool, false)
        .await?
        .ok_or_else(|| Error::custom("Missing allocated bin balance"))?;
    let mut stock = Pool::read(&row)?;
    let record = stock.attributed(record)?;
    let quantity = record.get_i32("reserved").map_err(Error::custom)?;
    if consume {
        stock.ship(&record, quantity)?;
        change(db, session, pool, location, -quantity, -quantity).await?;
    } else {
        stock.resize(&record, 0)?;
        change(db, session, pool, location, 0, -quantity).await?;
    }
    stock.save(session, db, &row).await
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CountSnapshot {
    pub warehouse_revision: i32,
    pub stock_revision: i32,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CountState {
    pub physical: i32,
    /// Held here or reserved for orders.
    pub reserved: i32,
    pub held: i32,
    pub stock_revision: i32,
}

/// What a count finds at a location: its pieces and those reserved or held among them.
pub(super) async fn count_state(
    db: &Database,
    session: &mut ClientSession,
    position: &Document,
) -> Result<Option<CountState>> {
    Ok(store::balances(db)
        .find_one(doc! {"_id": position})
        .session(session)
        .await?
        .map(|row| Spot::read(&row))
        .transpose()?
        .map(|spot| CountState {
            physical: spot.physical,
            reserved: spot.physical - spot.available,
            held: spot.held,
            stock_revision: spot.revision,
        }))
}

pub(super) fn stock_key(scope: Scope, warehouse: Uuid, item: &Item) -> CatalogStock<'_> {
    CatalogStock {
        tenant: scope.tenant,
        organization: scope.organization,
        warehouse,
        sku: &item.sku,
        revision: item.revision.as_deref(),
        unit: &item.unit,
    }
}

#[derive(Serialize)]
pub(super) struct Observation {
    warehouse_id: Uuid,
    location_id: Option<Uuid>,
    #[serde(flatten, serialize_with = "item::with_unit")]
    item: Item,
    #[serde(skip_serializing_if = "Option::is_none")]
    count_snapshot: Option<CountSnapshot>,
    total: Option<Quantities>,
    buckets: Vec<Bucket>,
}

#[derive(Serialize)]
struct Bucket {
    location_id: Option<Uuid>,
    #[serde(flatten)]
    quantities: Quantities,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Quantities {
    physical: Option<String>,
    reserved: Option<String>,
    available: String,
    /// The same in steps, for sums: physical, if recorded, and available.
    #[serde(skip)]
    pub steps: (Option<i64>, i64),
}

impl Quantities {
    fn new(available: i64, physical: Option<i64>, unit: &str) -> Self {
        Self {
            physical: physical.map(|steps| shown(steps, unit)),
            reserved: physical.map(|steps| shown(steps - available, unit)),
            available: shown(available, unit),
            steps: (physical, available),
        }
    }

    /// The pieces of a balance row: those at its location, or a pool's rest at none.
    pub(super) fn from_row(row: &Document, unit: &str) -> Result<Self> {
        if row
            .get_document("_id")
            .is_ok_and(|id| id.contains_key("locationId"))
        {
            let spot = Spot::read(row)?;
            return Ok(Self::new(
                i64::from(spot.available),
                Some(i64::from(spot.physical)),
                unit,
            ));
        }
        let rest = match row.get("unshelved") {
            Some(rest) => rest.as_document().ok_or_else(inconsistent)?,
            None => row,
        };
        let physical = rest
            .get("onHand")
            .map(|value| value.as_i32().ok_or_else(inconsistent))
            .transpose()?;
        let available = legacy_stock::aggregate(rest).map_err(|_| inconsistent())?;
        if physical.is_some_and(|physical| physical < available) {
            return Err(inconsistent());
        }
        Ok(Self::new(
            i64::from(available),
            physical.map(i64::from),
            unit,
        ))
    }

    pub(super) fn located(physical: i32, reserved: i32, unit: &str) -> Self {
        Self::new(
            i64::from(physical - reserved),
            Some(i64::from(physical)),
            unit,
        )
    }
}

pub(super) async fn observe(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    item: Item,
    location: Option<Uuid>,
) -> Result<Observation> {
    let mut session = db.client().start_session().snapshot(true).await?;
    let layout = store::snapshot(db, &store::key(scope, warehouse), &mut session).await?;
    let stock = stock_key(scope, warehouse, &item);
    let lookup = match (location, &layout) {
        (Some(id), Some(layout)) => {
            layout.location(id).map_err(Error::custom)?;
            vec![stock.located_balance_id(id)]
        }
        (Some(_), None) => return Err(Error::custom(Reject::Missing)),
        (None, _) => std::iter::once(stock.balance_id())
            .chain(layout.iter().flat_map(|layout| {
                layout
                    .locations
                    .iter()
                    .map(|loc| stock.located_balance_id(loc.id))
            }))
            .collect(),
    };
    let balances = store::balances(db);
    let mut cursor = balances
        .find(doc! {"_id": {"$in": lookup}})
        .session(&mut session)
        .await?;
    let mut rows = Vec::new();
    while let Some(row) = cursor.next(&mut session).await {
        let row = row?;
        let id = row.get_document("_id").map_err(Error::custom)?;
        rows.push((location_of(id), row));
    }
    rows.sort_by_key(|(location, _)| *location);
    if layout.is_none() && rows.is_empty() {
        return Err(Error::custom(Reject::Missing));
    }
    let mut count_snapshot = None;
    if let (Some(id), Some(layout), Some((_, row))) = (location, &layout, rows.first()) {
        let bin = layout.location(id).map_err(Error::custom)?;
        if layout.warehouse.active && bin.active {
            count_snapshot = Some(CountSnapshot {
                warehouse_revision: layout.warehouse.revision,
                stock_revision: Spot::read(row)?.revision,
            });
        }
    }
    let mut available = 0_i64;
    let mut physical = Some(0_i64);
    let buckets = rows
        .iter()
        .map(|(location_id, row)| {
            let quantities = Quantities::from_row(row, &item.unit)?;
            available += quantities.steps.1;
            physical = physical
                .zip(quantities.steps.0)
                .map(|(sum, more)| sum + more);
            Ok(Bucket {
                location_id: *location_id,
                quantities,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Observation {
        warehouse_id: warehouse,
        location_id: location,
        count_snapshot,
        total: (!buckets.is_empty()).then(|| Quantities::new(available, physical, &item.unit)),
        item,
        buckets,
    })
}

#[derive(Serialize)]
pub(super) struct Posted {
    pub movement_id: Uuid,
}

/// Moves free pieces between two located positions, of one warehouse or two. Callers hold the
/// layout fences. Both stock revisions are checked first; a missing position has revision 0.
pub(super) async fn move_free(
    db: &Database,
    session: &mut ClientSession,
    positions: [&Document; 2],
    quantity: i32,
    expected: Option<[i32; 2]>,
) -> Result<[Moved; 2]> {
    let conflict = || Error::custom(Reject::Conflict);
    let mut before = Vec::with_capacity(2);
    for position in positions {
        before.push(count_state(db, session, position).await?);
    }
    if let Some(expected) = expected
        && before
            .iter()
            .zip(expected)
            .any(|(state, revision)| state.as_ref().map_or(0, |s| s.stock_revision) != revision)
    {
        return Err(conflict());
    }
    let (from, source) = place_of(positions[0])?;
    let (to, destination) = place_of(positions[1])?;
    if from == to {
        shelve(
            db,
            session,
            &from,
            Some(source),
            Some(destination),
            quantity,
        )
        .await?
        .map_err(|_| conflict())?;
    } else {
        let lots = lose(db, session, &from, source, quantity, false)
            .await?
            .map_err(|_| conflict())?;
        let source = pool_row(db, session, &from, false).await?;
        if source.is_some_and(|row| row.get_bool(RELEASE_OPEN).unwrap_or(false)) {
            note_release(db, session, &to, false).await?;
        }
        gain(db, session, &to, destination, &lots).await?;
    }
    let mut moved = Vec::with_capacity(2);
    for (position, before) in positions.into_iter().zip(before) {
        let after = count_state(db, session, position)
            .await?
            .ok_or_else(inconsistent)?;
        moved.push(Moved {
            unit: unit_of(position)?.to_owned(),
            before,
            after,
        });
    }
    moved.try_into().map_err(|_| inconsistent())
}

/// A position before and after a movement.
pub(super) struct Moved {
    pub unit: String,
    pub before: Option<CountState>,
    pub after: CountState,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spot(location: u128, physical: i32, held: i32) -> Spot {
        Spot {
            location: Uuid::from_u128(location),
            physical,
            held,
            available: 0,
            revision: 1,
        }
    }

    fn settled(physical: i32, available: i32, spots: &[Spot]) -> Option<Vec<(i32, i32)>> {
        let mut spots = spots.to_vec();
        let rest = balance(physical, available, &mut spots)?;
        let mut rows = vec![rest];
        rows.extend(spots.iter().map(|spot| (spot.physical, spot.available)));
        assert_eq!(rows.iter().map(|row| row.0).sum::<i32>(), physical);
        assert_eq!(rows.iter().map(|row| row.1).sum::<i32>(), available);
        Some(rows)
    }

    #[test]
    fn locations_follow_the_pool_in_code_order() {
        let shelves = [spot(1, 3, 0), spot(2, 4, 0)];
        // Three pieces lie on no shelf; what is reserved is counted there first.
        assert_eq!(settled(10, 10, &shelves).unwrap(), [(3, 3), (3, 3), (4, 4)]);
        assert_eq!(settled(10, 5, &shelves).unwrap(), [(3, 0), (3, 1), (4, 4)]);
        // Five pieces left without a named shelf: the rest first, then the first shelf.
        assert_eq!(settled(5, 5, &shelves).unwrap(), [(0, 0), (1, 1), (4, 4)]);
        assert_eq!(settled(0, 0, &shelves).unwrap(), [(0, 0), (0, 0), (0, 0)]);
    }

    #[test]
    fn held_pieces_stay_at_their_location() {
        let shelves = [spot(1, 3, 2), spot(2, 4, 0)];
        assert_eq!(settled(5, 3, &shelves).unwrap(), [(0, 0), (2, 0), (3, 3)]);
        assert_eq!(settled(7, 1, &shelves).unwrap(), [(0, 0), (3, 0), (4, 1)]);
        // More available than the holds leave is a broken balance, not a guess.
        assert!(settled(7, 6, &shelves).is_none());
        assert!(settled(1, 0, &shelves).is_none());
    }
}
