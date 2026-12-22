//! Shelves: where the physical stock of a warehouse pool lies. The pool stays the one truth
//! for physical, reserved and available stock; shelves only say on which location of the
//! warehouse layout its pieces are. Pieces that leave without a named shelf come first from
//! the pieces on no shelf, then from the shelves in location code order. Receiving onto a
//! shelf, moving between shelves and handing over from a shelf change the shelves in the
//! transaction that changes the pool.
use super::{Layout, Reject, store};
use crate::stock_admission;
use futures_util::FutureExt;
use mongodb::{
    ClientSession, Collection, Database,
    bson::{self, DateTime, Document, doc},
    error::{Error, Result},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Why a shelf change was refused, in words the person can act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ShelfRefused {
    /// The location is not an active location of the pool's warehouse.
    UnknownShelf,
    /// The shelf (or "no shelf" for `None`) holds fewer pieces than asked.
    NotEnough { shelf: Option<String>, pieces: i32 },
}

impl ShelfRefused {
    pub(crate) fn detail(&self) -> String {
        match self {
            Self::UnknownShelf => "No such shelf in this warehouse".to_owned(),
            Self::NotEnough {
                shelf: Some(code),
                pieces,
            } => format!("Only {pieces} pieces lie on shelf {code}"),
            Self::NotEnough {
                shelf: None,
                pieces,
            } => format!("Only {pieces} pieces lie on no shelf"),
        }
    }
}

impl ShelfRefused {
    pub(crate) fn status(&self) -> axum::http::StatusCode {
        match self {
            Self::UnknownShelf => axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Self::NotEnough { .. } => axum::http::StatusCode::CONFLICT,
        }
    }

    /// The refusal as problem+json with a stable code and what to change.
    pub(crate) fn problem(&self) -> axum::response::Response {
        use axum::response::IntoResponse;
        let (code, title) = match self {
            Self::UnknownShelf => ("inventory-unknown-shelf", "No such shelf"),
            Self::NotEnough { .. } => ("inventory-shelf-short", "Not enough on the shelf"),
        };
        nabs_owner_http::problem::Problem::new(self.status())
            .with_type(format!("https://notbs.org/problems/{code}"), title)
            .with_detail(self.detail())
            .into_response()
    }

    /// The problem for a refused shelf change inside a larger command, if it was one.
    pub(crate) fn of(error: &Error) -> Option<axum::response::Response> {
        error.get_custom::<Self>().map(Self::problem)
    }
}

fn refused(rule: ShelfRefused) -> Error {
    Error::custom(rule)
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Stored {
    #[serde(with = "uuid::serde::hyphenated")]
    location_id: Uuid,
    pieces: i32,
}

/// The pieces of one pool on one shelf.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct OnShelf {
    pub location_id: Uuid,
    pub code: String,
    pub name: String,
    pub pieces: i32,
}

pub(crate) fn shelves(db: &Database) -> Collection<Document> {
    db.collection("shelf_stock")
}

fn moves(db: &Database) -> Collection<Document> {
    db.collection("shelf_moves")
}

pub(super) async fn provision(db: &Database) -> Result<()> {
    store::ensure_collection(db, moves(db).name()).await
}

fn warehouse_of(pool: &Document) -> Result<Uuid> {
    pool.get_str("warehouseId")
        .ok()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| Error::custom("Stock pool without warehouse"))
}

fn scope_of(pool: &Document) -> Result<Scope> {
    let id = |field| {
        pool.get_str(field)
            .ok()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| Error::custom("Stock pool without scope"))
    };
    Ok(Scope {
        tenant: id("tenantId")?,
        organization: id("organizationId")?,
        actor: Uuid::nil(),
    })
}

/// Stored shelves clipped to the physical stock, in location code order, with names.
fn effective(layout: Option<&Layout>, stored: &[Stored], on_hand: i32) -> Vec<OnShelf> {
    let Some(layout) = layout else {
        return Vec::new();
    };
    let mut locations: Vec<_> = layout.locations.iter().collect();
    locations.sort_by(|a, b| a.code.cmp(&b.code));
    let mut rows: Vec<OnShelf> = locations
        .into_iter()
        .filter_map(|location| {
            let pieces: i32 = stored
                .iter()
                .filter(|row| row.location_id == location.id && row.pieces > 0)
                .map(|row| row.pieces)
                .sum();
            (pieces > 0).then(|| OnShelf {
                location_id: location.id,
                code: location.code.clone(),
                name: location.name.clone(),
                pieces,
            })
        })
        .collect();
    let mut excess = rows.iter().map(|row| row.pieces).sum::<i32>() - on_hand.max(0);
    for row in &mut rows {
        if excess <= 0 {
            break;
        }
        let taken = row.pieces.min(excess);
        row.pieces -= taken;
        excess -= taken;
    }
    rows.retain(|row| row.pieces > 0);
    rows
}

async fn on_hand(db: &Database, session: &mut ClientSession, pool: &Document) -> Result<i32> {
    Ok(db
        .collection::<Document>("balances")
        .find_one(doc! {"_id": pool})
        .session(session)
        .await?
        .and_then(|row| row.get_i32("onHand").ok())
        .unwrap_or(0))
}

async fn stored(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
) -> Result<Vec<Stored>> {
    let Some(row) = shelves(db)
        .find_one(doc! {"_id": pool})
        .session(session)
        .await?
    else {
        return Ok(Vec::new());
    };
    bson::from_bson(
        row.get("shelves")
            .cloned()
            .unwrap_or(bson::Bson::Array(vec![])),
    )
    .map_err(Error::custom)
}

/// The shelves of one pool as they are now, read in the caller's session.
async fn current(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
) -> Result<(Option<Layout>, Vec<OnShelf>, i32)> {
    let scope = scope_of(pool)?;
    let layout = store::snapshot(db, &store::key(scope, warehouse_of(pool)?), session).await?;
    let on_hand = on_hand(db, session, pool).await?;
    let stored = stored(db, session, pool).await?;
    let rows = effective(layout.as_ref(), &stored, on_hand);
    Ok((layout, rows, on_hand))
}

async fn save(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    rows: &[OnShelf],
) -> Result<()> {
    let stored: Vec<Stored> = rows
        .iter()
        .filter(|row| row.pieces > 0)
        .map(|row| Stored {
            location_id: row.location_id,
            pieces: row.pieces,
        })
        .collect();
    shelves(db)
        .update_one(
            doc! {"_id": pool},
            doc! {"$set": {
                "shelves": bson::to_bson(&stored).map_err(Error::custom)?,
                "updatedAt": DateTime::now(),
            }},
        )
        .upsert(true)
        .session(session)
        .await?;
    Ok(())
}

/// A shelf is an active location nothing else lies in: the root and other groups are not.
fn is_shelf(layout: &Layout, location: &super::Location) -> bool {
    location.active
        && !layout
            .locations
            .iter()
            .any(|child| child.active && child.parent_id == Some(location.id))
}

fn shelf_of(layout: Option<&Layout>, location: Uuid) -> Result<(String, String)> {
    layout
        .filter(|layout| layout.warehouse.active)
        .and_then(|layout| {
            layout
                .location(location)
                .ok()
                .filter(|found| is_shelf(layout, found))
        })
        .map(|location| (location.code.clone(), location.name.clone()))
        .ok_or_else(|| refused(ShelfRefused::UnknownShelf))
}

fn change(rows: &mut Vec<OnShelf>, location: Uuid, code: String, name: String, delta: i32) {
    match rows.iter_mut().find(|row| row.location_id == location) {
        Some(row) => row.pieces += delta,
        None => rows.push(OnShelf {
            location_id: location,
            code,
            name,
            pieces: delta,
        }),
    }
}

/// Before `pieces` arrive in the pool: they go onto this shelf. Call before the pool grows.
pub(crate) async fn receive_onto(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
    pieces: i32,
) -> Result<()> {
    let (layout, mut rows, _) = current(db, session, pool).await?;
    let (code, name) = shelf_of(layout.as_ref(), location)?;
    change(&mut rows, location, code, name, pieces);
    save(db, session, pool, &rows).await
}

/// Before `pieces` leave the pool: they come from this shelf. Call before the pool shrinks.
pub(crate) async fn take_from(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
    pieces: i32,
) -> Result<()> {
    let (layout, mut rows, _) = current(db, session, pool).await?;
    let (code, name) = shelf_of(layout.as_ref(), location)?;
    let lying = rows
        .iter()
        .find(|row| row.location_id == location)
        .map_or(0, |row| row.pieces);
    if lying < pieces {
        return Err(refused(ShelfRefused::NotEnough {
            shelf: Some(code),
            pieces: lying,
        }));
    }
    change(&mut rows, location, code, name, -pieces);
    save(db, session, pool, &rows).await
}

/// The shelves of each pool and the pieces on no shelf, for reads.
pub(crate) async fn of_pool(db: &Database, pool: &Document) -> Result<(Vec<OnShelf>, i32)> {
    let mut session = db.client().start_session().snapshot(true).await?;
    let (_, rows, on_hand) = current(db, &mut session, pool).await?;
    let unshelved = on_hand - rows.iter().map(|row| row.pieces).sum::<i32>();
    Ok((rows, unshelved.max(0)))
}

/// A move of pieces of one pool: from a shelf or from no shelf, onto a shelf or off all shelves.
pub(crate) struct Move {
    pub command_id: Uuid,
    pub pool: Document,
    pub from: Option<Uuid>,
    pub to: Option<Uuid>,
    pub pieces: i32,
}

/// Moves pieces once; a retry with the same command and facts changes nothing (false).
pub(crate) async fn relocate(db: &Database, scope: Scope, command: Move) -> Result<bool> {
    if command.pieces <= 0 || command.from == command.to {
        return Err(Error::custom(Reject::Invalid));
    }
    stock_admission::transaction(db, (db, scope, command), |session, (db, scope, command)| {
        relocate_once(db, session, *scope, command).boxed()
    })
    .await
}

async fn relocate_once(
    db: &Database,
    session: &mut ClientSession,
    scope: Scope,
    command: &Move,
) -> Result<bool> {
    let key = doc! {
        "tenantId": scope.tenant.to_string(),
        "organizationId": scope.organization.to_string(),
        "commandId": command.command_id.to_string(),
    };
    let side = |id: Option<Uuid>| id.map_or(bson::Bson::Null, |id| id.to_string().into());
    let intent = doc! {
        "pool": &command.pool, "from": side(command.from), "to": side(command.to),
        "pieces": command.pieces, "actor": scope.actor.to_string(),
    };
    if let Some(row) = moves(db)
        .find_one(doc! {"_id": &key})
        .session(&mut *session)
        .await?
    {
        return if row.get_document("intent") == Ok(&intent) {
            Ok(false)
        } else {
            Err(Error::custom(Reject::Conflict))
        };
    }
    stock_admission::legacy(db, &command.pool, session).await?;
    let (layout, mut rows, on_hand) = current(db, session, &command.pool).await?;
    match command.from {
        Some(location) => {
            let (code, name) = shelf_of(layout.as_ref(), location)?;
            let lying = rows
                .iter()
                .find(|row| row.location_id == location)
                .map_or(0, |row| row.pieces);
            if lying < command.pieces {
                return Err(refused(ShelfRefused::NotEnough {
                    shelf: Some(code),
                    pieces: lying,
                }));
            }
            change(&mut rows, location, code, name, -command.pieces);
        }
        None => {
            let unshelved = on_hand - rows.iter().map(|row| row.pieces).sum::<i32>();
            if unshelved < command.pieces {
                return Err(refused(ShelfRefused::NotEnough {
                    shelf: None,
                    pieces: unshelved.max(0),
                }));
            }
        }
    }
    if let Some(location) = command.to {
        let (code, name) = shelf_of(layout.as_ref(), location)?;
        change(&mut rows, location, code, name, command.pieces);
    }
    save(db, session, &command.pool, &rows).await?;
    moves(db)
        .insert_one(doc! {"_id": key, "intent": intent, "createdAt": DateTime::now()})
        .session(session)
        .await
        .map_err(stock_admission::retry_first_write)?;
    Ok(true)
}

/// Each shelf of a warehouse with the pieces of every article on it, in location code order.
pub(crate) async fn of_warehouse(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
) -> Result<Option<Vec<ShelfContents>>> {
    let mut session = db.client().start_session().snapshot(true).await?;
    let Some(layout) = store::snapshot(db, &store::key(scope, warehouse), &mut session).await?
    else {
        return Ok(None);
    };
    let mut locations: Vec<_> = layout
        .locations
        .iter()
        .filter(|location| is_shelf(&layout, location))
        .collect();
    locations.sort_by(|a, b| a.code.cmp(&b.code));
    let mut contents: Vec<ShelfContents> = locations
        .into_iter()
        .map(|location| ShelfContents {
            location_id: location.id,
            code: location.code.clone(),
            name: location.name.clone(),
            articles: Vec::new(),
        })
        .collect();
    let mut cursor = shelves(db)
        .find(doc! {
            "_id.tenantId": scope.tenant.to_string(),
            "_id.organizationId": scope.organization.to_string(),
            "_id.warehouseId": warehouse.to_string(),
        })
        .limit(2000)
        .session(&mut session)
        .await?;
    let mut pools = Vec::new();
    while let Some(row) = cursor.next(&mut session).await {
        let row = row?;
        let pool = row.get_document("_id").map_err(Error::custom)?.clone();
        let stored: Vec<Stored> = bson::from_bson(
            row.get("shelves")
                .cloned()
                .unwrap_or(bson::Bson::Array(vec![])),
        )
        .map_err(Error::custom)?;
        pools.push((pool, stored));
    }
    for (pool, stored) in pools {
        let on_hand = on_hand(db, &mut session, &pool).await?;
        let sku = pool.get_str("catalogSku").unwrap_or_default().to_owned();
        let revision = pool.get_str("productRevision").ok().map(str::to_owned);
        for row in effective(Some(&layout), &stored, on_hand) {
            if let Some(shelf) = contents
                .iter_mut()
                .find(|shelf| shelf.location_id == row.location_id)
            {
                shelf.articles.push(ArticlePieces {
                    sku: sku.clone(),
                    product_revision: revision.clone(),
                    pieces: row.pieces,
                });
            }
        }
    }
    for shelf in &mut contents {
        shelf.articles.sort_by(|a, b| a.sku.cmp(&b.sku));
    }
    Ok(Some(contents))
}

#[derive(Serialize)]
pub(crate) struct ShelfContents {
    pub location_id: Uuid,
    pub code: String,
    pub name: String,
    pub articles: Vec<ArticlePieces>,
}

#[derive(Serialize)]
pub(crate) struct ArticlePieces {
    pub sku: String,
    pub product_revision: Option<String>,
    pub pieces: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(codes: &[(&str, u128)]) -> Layout {
        let mut layout = Layout::new(Uuid::from_u128(1), "MAIN".into(), "Main".into(), false);
        layout.locations = codes
            .iter()
            .map(|(code, id)| super::super::Location {
                id: Uuid::from_u128(*id),
                code: (*code).into(),
                name: format!("Shelf {code}"),
                parent_id: None,
                active: true,
                capacity: None,
            })
            .collect();
        layout
    }

    fn stored(rows: &[(u128, i32)]) -> Vec<Stored> {
        rows.iter()
            .map(|(id, pieces)| Stored {
                location_id: Uuid::from_u128(*id),
                pieces: *pieces,
            })
            .collect()
    }

    #[test]
    fn shelves_follow_the_physical_stock_in_code_order() {
        let layout = layout(&[("B", 2), ("A", 1)]);
        let both = stored(&[(1, 3), (2, 4)]);
        let rows = |on_hand| {
            effective(Some(&layout), &both, on_hand)
                .into_iter()
                .map(|row| (row.code, row.pieces))
                .collect::<Vec<_>>()
        };
        assert_eq!(rows(10), [("A".into(), 3), ("B".into(), 4)]);
        assert_eq!(rows(7), [("A".into(), 3), ("B".into(), 4)]);
        // Two pieces left without a named shelf: first from shelf A.
        assert_eq!(rows(5), [("A".into(), 1), ("B".into(), 4)]);
        assert_eq!(rows(0), Vec::<(String, i32)>::new());
        // A location that is no longer in the layout holds nothing.
        assert!(effective(Some(&layout), &stored(&[(9, 5)]), 5).is_empty());
        assert!(effective(None, &both, 10).is_empty());
    }

    #[test]
    fn refusals_name_the_shelf_and_what_lies_there() {
        let detail = ShelfRefused::NotEnough {
            shelf: Some("A-1".into()),
            pieces: 2,
        }
        .detail();
        assert_eq!(detail, "Only 2 pieces lie on shelf A-1");
    }
}
