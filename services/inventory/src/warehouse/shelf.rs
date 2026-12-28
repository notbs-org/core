//! Shelves: the locations of a warehouse layout, as people receive onto them, move goods between
//! them and hand over from them. What lies where is the located stock of the warehouse
//! (see `stock`); a shelf change happens in the transaction that changes the stock.
use super::{Layout, Location, MAX_LOCATIONS, Reject, stock, store, valid_code, valid_name};
use crate::{
    stock_admission,
    values::{is_pieces, shown, unit_of},
};
use futures_util::FutureExt;
use mongodb::{
    ClientSession, Database,
    bson::{Bson, DateTime, Document, doc},
    error::{Error, Result},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Why a shelf change was refused, in words the person can act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ShelfRefused {
    /// The location is not an active location of the pool's warehouse.
    UnknownShelf,
    /// The shelf (or "no shelf" for `None`) holds less than asked; `pieces` are steps of `unit`.
    NotEnough {
        shelf: Option<String>,
        pieces: i32,
        unit: String,
    },
}

impl ShelfRefused {
    pub(crate) fn detail(&self) -> String {
        match self {
            Self::UnknownShelf => "No such shelf in this warehouse".to_owned(),
            Self::NotEnough {
                shelf,
                pieces,
                unit,
            } => {
                let there = shown(*pieces, unit);
                let unit = if is_pieces(unit) { "pieces" } else { unit };
                match shelf {
                    Some(code) => format!("Only {there} {unit} lie on shelf {code}"),
                    None => format!("Only {there} {unit} lie on no shelf"),
                }
            }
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

/// A shelf as a list of stock names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Place {
    pub code: String,
    pub name: String,
    /// The warehouse does not have it yet.
    pub new: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Planned {
    Place(Place),
    /// The warehouse itself: no shelf.
    Nowhere,
    /// Closed, holding other shelves, no usable name, or one shelf too many.
    Impossible,
}

/// "Regal 3 / links" as a code: REGAL-3-LINKS.
fn code_of(name: &str) -> String {
    let plain = name
        .to_uppercase()
        .replace('Ä', "AE")
        .replace('Ö', "OE")
        .replace('Ü', "UE");
    let words: Vec<&str> = plain
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .filter(|word| !word.is_empty())
        .collect();
    words.join("-")
}

fn plan_in(layout: &Layout, names: &[&str]) -> Vec<Planned> {
    let same = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
    let mut new: BTreeMap<String, String> = BTreeMap::new();
    let mut place = |written: &str| {
        let name = written.trim();
        let code = code_of(name);
        let site = &layout.warehouse;
        let at = &layout.locations;
        let found = at
            .iter()
            .find(|location| location.code == code)
            .or_else(|| at.iter().find(|location| same(&location.name, name)));
        if let Some(found) = found {
            return if is_shelf(layout, found) {
                Planned::Place(Place {
                    code: found.code.clone(),
                    name: found.name.clone(),
                    new: false,
                })
            } else {
                Planned::Impossible
            };
        }
        if same(&site.name, name) || site.code == code {
            return Planned::Nowhere;
        }
        let room = new.contains_key(&code) || at.len() + new.len() < MAX_LOCATIONS;
        if !(room && valid_code(&code) && valid_name(name)) {
            return Planned::Impossible;
        }
        let name = new.entry(code.clone()).or_insert_with(|| name.to_owned());
        Planned::Place(Place {
            code,
            name: name.clone(),
            new: true,
        })
    };
    names.iter().map(|name| place(name)).collect()
}

/// The shelf each name means: an open one of the warehouse by code or name, or a new one.
pub(crate) async fn plan(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    names: impl Iterator<Item = &str>,
) -> Result<Vec<Planned>> {
    let names: Vec<&str> = names.collect();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let layout = store::load(db, &store::key(scope, warehouse)).await?;
    Ok(plan_in(&layout, &names))
}

/// The open shelves of these places by code, after creating the missing ones.
pub(crate) async fn ensure(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    places: impl Iterator<Item = &Place>,
) -> Result<BTreeMap<String, Uuid>> {
    let wanted: BTreeMap<String, String> = places
        .map(|place| (place.code.clone(), place.name.clone()))
        .collect();
    if wanted.is_empty() {
        return Ok(BTreeMap::new());
    }
    let layout = store::add_locations(db, store::key(scope, warehouse), wanted.clone()).await?;
    Ok(layout
        .locations
        .iter()
        .filter(|location| wanted.contains_key(&location.code) && is_shelf(&layout, location))
        .map(|location| (location.code.clone(), location.id))
        .collect())
}

/// The pieces of one pool on one shelf.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct OnShelf {
    pub location_id: Uuid,
    pub code: String,
    pub name: String,
    pub pieces: i32,
}

async fn named(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
) -> Result<(Option<Layout>, Vec<OnShelf>)> {
    let (scope, warehouse) = stock::scope_of(pool)?;
    let layout = store::snapshot(db, &store::key(scope, warehouse), session).await?;
    let rows = stock::spots(db, session, pool)
        .await?
        .into_iter()
        .filter(|spot| spot.physical > 0)
        .filter_map(|spot| {
            let location = layout.as_ref()?.location(spot.location).ok()?;
            Some(OnShelf {
                location_id: spot.location,
                code: location.code.clone(),
                name: location.name.clone(),
                pieces: spot.physical,
            })
        })
        .collect();
    Ok((layout, rows))
}

/// A shelf is an active location nothing else lies in: the root and other groups are not.
fn is_shelf(layout: &Layout, location: &Location) -> bool {
    location.active
        && !layout
            .locations
            .iter()
            .any(|child| child.active && child.parent_id == Some(location.id))
}

/// The code of a shelf goods can be put on.
async fn open_shelf(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
) -> Result<String> {
    let (scope, warehouse) = stock::scope_of(pool)?;
    store::snapshot(db, &store::key(scope, warehouse), session)
        .await?
        .filter(|layout| layout.warehouse.active)
        .and_then(|layout| {
            layout
                .location(location)
                .ok()
                .filter(|found| is_shelf(&layout, found))
                .map(|found| found.code.clone())
        })
        .ok_or_else(|| Error::custom(ShelfRefused::UnknownShelf))
}

/// The refusal of taking more than `pieces` from a location or from no shelf.
async fn short(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Option<Uuid>,
    pieces: i32,
) -> Result<Error> {
    let unit = unit_of(pool)?.to_owned();
    let Some(location) = location else {
        return Ok(Error::custom(ShelfRefused::NotEnough {
            shelf: None,
            pieces,
            unit,
        }));
    };
    let (scope, warehouse) = stock::scope_of(pool)?;
    let layout = store::snapshot(db, &store::key(scope, warehouse), session).await?;
    Ok(Error::custom(
        match layout.and_then(|layout| layout.location(location).ok().map(|at| at.code.clone())) {
            Some(code) => ShelfRefused::NotEnough {
                shelf: Some(code),
                pieces,
                unit,
            },
            None => ShelfRefused::UnknownShelf,
        },
    ))
}

/// Before `pieces` arrive in the pool: they go onto this shelf. Call before the pool grows.
pub(crate) async fn receive_onto(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
    pieces: i32,
) -> Result<()> {
    open_shelf(db, session, pool, location).await?;
    stock::put_on(db, session, pool, location, pieces).await
}

/// Before `pieces` leave the pool: they come from this shelf. Call before the pool shrinks.
pub(crate) async fn take_from(
    db: &Database,
    session: &mut ClientSession,
    pool: &Document,
    location: Uuid,
    pieces: i32,
) -> Result<()> {
    match stock::take_off(db, session, pool, location, pieces).await? {
        Ok(()) => Ok(()),
        Err(there) => Err(short(db, session, pool, Some(location), there).await?),
    }
}

/// The shelves of each pool and the pieces on no shelf, for reads.
pub(crate) async fn of_pool(db: &Database, pool: &Document) -> Result<(Vec<OnShelf>, i32)> {
    let mut session = db.client().start_session().snapshot(true).await?;
    let (_, rows) = named(db, &mut session, pool).await?;
    let physical = store::balances(db)
        .find_one(doc! {"_id": pool})
        .session(&mut session)
        .await?
        .and_then(|row| row.get_i32("onHand").ok())
        .unwrap_or(0);
    let unshelved = physical - rows.iter().map(|row| row.pieces).sum::<i32>();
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
    let pool = &command.pool;
    let (_, warehouse) = stock::scope_of(pool)?;
    let key = store::key(scope, warehouse);
    let id = store::movement_key(&key, store::PLACEMENT, command.command_id);
    let side = |location: Option<Uuid>| {
        location.map_or_else(|| pool.clone(), |at| stock::located_id(pool, at))
    };
    let intent = doc! {
        "source": side(command.from), "destination": side(command.to),
        "quantity": command.pieces, "actor": scope.actor.to_string(),
    };
    let ledger = store::ledger(db);
    if let Some(row) = ledger
        .find_one(doc! {"_id": &id})
        .session(&mut *session)
        .await?
    {
        return if row.get_document("intent") == Ok(&intent) {
            Ok(false)
        } else {
            Err(Error::custom(Reject::Conflict))
        };
    }
    // Moves recorded before the locations were part of the stock.
    let side =
        |location: Option<Uuid>| location.map_or(Bson::Null, |at| Bson::String(at.to_string()));
    let earlier = db
        .collection::<Document>("shelf_moves")
        .find_one(doc! {"_id": {
            "tenantId": scope.tenant.to_string(), "organizationId": scope.organization.to_string(),
            "commandId": command.command_id.to_string(),
        }})
        .session(&mut *session)
        .await?;
    if let Some(row) = earlier {
        let same = doc! {
            "pool": pool, "from": side(command.from), "to": side(command.to),
            "pieces": command.pieces, "actor": scope.actor.to_string(),
        };
        return if row.get_document("intent") == Ok(&same) {
            Ok(false)
        } else {
            Err(Error::custom(Reject::Conflict))
        };
    }
    stock_admission::legacy(db, pool, session).await?;
    store::reject_reused_movement_id(&ledger, session, &key, command.command_id).await?;
    if let Some(location) = command.to {
        open_shelf(db, session, pool, location).await?;
    }
    if let Err(there) =
        stock::shelve(db, session, pool, command.from, command.to, command.pieces).await?
    {
        return Err(short(db, session, pool, command.from, there).await?);
    }
    ledger
        .insert_one(doc! {
            "_id": id, "intent": intent, "schemaVersion": stock::SCHEMA, "createdAt": DateTime::now(),
        })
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
    let mut filter = store::scoped_warehouse(&store::key(scope, warehouse));
    filter.extend(doc! {
        "_id.locationId": {"$exists": true}, "onHand": {"$gt": 0},
        // Old rows that could not join are reported, not shown.
        "schemaVersion": stock::LOCATED,
    });
    let mut cursor = store::balances(db)
        .find(filter)
        .session(&mut session)
        .await?;
    while let Some(row) = cursor.next(&mut session).await {
        let row = row?;
        let spot = stock::Spot::read(&row)?;
        let item = row
            .get_document("_id")
            .and_then(|id| id.get_document("item"))
            .map_err(Error::custom)?;
        if let Some(shelf) = contents
            .iter_mut()
            .find(|shelf| shelf.location_id == spot.location)
        {
            shelf.articles.push(ArticlePieces {
                sku: item
                    .get_str("catalogSku")
                    .map_err(Error::custom)?
                    .to_owned(),
                product_revision: item.get_str("productRevision").ok().map(str::to_owned),
                unit: unit_of(item)?.to_owned(),
                pieces: spot.physical,
            });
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
    pub unit: String,
    /// In steps of the unit.
    pub pieces: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_name_the_shelf_and_what_lies_there() {
        let detail = ShelfRefused::NotEnough {
            shelf: Some("A-1".into()),
            pieces: 2,
            unit: "EA".into(),
        }
        .detail();
        assert_eq!(detail, "Only 2 pieces lie on shelf A-1");
        let detail = ShelfRefused::NotEnough {
            shelf: None,
            pieces: 2_350,
            unit: "M".into(),
        }
        .detail();
        assert_eq!(detail, "Only 2.35 M lie on no shelf");
    }

    #[test]
    fn a_written_place_is_a_known_shelf_or_a_new_one() {
        let mut layout = Layout::first(Uuid::from_u128(1), Uuid::from_u128(2));
        let location = |code: &str, name: &str, active| Location {
            id: Uuid::new_v4(),
            code: code.into(),
            name: name.into(),
            parent_id: None,
            active,
            capacity: None,
        };
        layout
            .locations
            .push(location("A-01", "Regal A links", true));
        layout.locations.push(location("OLD", "Altes Regal", false));
        let names = [
            "a-01",
            "regal a LINKS",
            "Regal Süd 3",
            "REGAL SÜD 3",
            "Lager",
            "old",
            "???",
        ];
        let planned = plan_in(&layout, &names);
        let place = |code: &str, name: &str, new| {
            Planned::Place(Place {
                code: code.into(),
                name: name.into(),
                new,
            })
        };
        assert_eq!(
            planned,
            [
                place("A-01", "Regal A links", false),
                place("A-01", "Regal A links", false),
                place("REGAL-SUED-3", "Regal Süd 3", true),
                place("REGAL-SUED-3", "Regal Süd 3", true),
                Planned::Nowhere,
                Planned::Impossible,
                Planned::Impossible,
            ]
        );
        let many: Vec<String> = (0..MAX_LOCATIONS).map(|n| format!("R{n}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let refused = plan_in(&layout, &many)
            .iter()
            .filter(|planned| **planned == Planned::Impossible)
            .count();
        assert_eq!(refused, layout.locations.len());
    }
}
