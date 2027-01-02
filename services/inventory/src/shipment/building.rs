//! The product file of a unit built here starts with its assembly, so people can write down the
//! parts while they build. A numbered assembly built beforehand has a file of its own; it is tied
//! to a machine only when it goes in, and brings its parts along.
use super::{
    SERIAL_NUMBERS, articles, changes,
    components::{self, Component, Detail},
    duplicate,
    instances::{Instance, Key},
};
use crate::{
    assembly::{self, Planned},
    order_receipt::{self, ArticleVersion},
    query::{Inventory, authorize},
    values::amount,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use futures_util::TryStreamExt;
use mongodb::{
    ClientSession, Collection, Database,
    bson::{DateTime, doc},
    error::{Error, Result},
};
use nabs_assistant_tools::canonical;
use nabs_identity::Scope;
use nabs_values::Quantity;
use serde::Serialize;
use std::{
    collections::{BTreeSet, HashMap},
    time::Duration,
};
use uuid::Uuid;

/// Numbered assemblies inside each other; far beyond a real machine.
const LEVELS: usize = 10;
const MOST_INSIDE: usize = 200;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

fn units(db: &Database) -> Collection<Instance> {
    db.collection(SERIAL_NUMBERS)
}

fn ids(parts: &[Component]) -> BTreeSet<&str> {
    components::every(parts)
        .filter_map(|part| part.instance_id.as_deref())
        .collect()
}

/// The assembly order a unit is built by.
pub(crate) struct Order<'a> {
    pub(crate) scope: Scope,
    pub(crate) id: &'a str,
    pub(crate) sales_order: Uuid,
    pub(crate) line: Uuid,
    pub(crate) sku: &'a str,
    pub(crate) version: Option<&'a ArticleVersion>,
}

/// Starts the file of a unit; false when its serial number is in use for the article.
pub(crate) async fn start(
    session: &mut ClientSession,
    db: &Database,
    order: &Order<'_>,
    (id, serial): (Uuid, &str),
    built_at: Option<DateTime>,
) -> Result<bool> {
    let unit = Instance {
        key: Key::new(order.scope, order.sku, serial),
        instance_id: id.to_string(),
        shipment_id: None,
        sales_order_id: Some(order.sales_order.to_string()),
        line_id: Some(order.line.to_string()),
        shipped_at: None,
        shipped_by: None,
        customer_id: None,
        article_version: order.version.cloned(),
        components: Vec::new(),
        assembly_order_id: Some(order.id.to_owned()),
        started_at: Some(DateTime::now()),
        built_at,
        installed_in: None,
        service: None,
        tool: None,
        warranty_end: None,
    };
    match units(db).insert_one(&unit).session(session).await {
        Ok(_) => Ok(true),
        Err(error) if duplicate(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Marks a unit finished, with a file of its own when none was started; false when its serial
/// number is in use for the article.
pub(crate) async fn finish(
    session: &mut ClientSession,
    db: &Database,
    order: &Order<'_>,
    serial: &str,
    at: DateTime,
) -> Result<bool> {
    let started = units(db)
        .update_one(
            doc! {
                "_id": super::serial_key(order.scope, order.sku, serial),
                "assemblyOrderId": order.id, "builtAt": {"$exists": false},
            },
            doc! {"$set": {"builtAt": at}},
        )
        .session(&mut *session)
        .await?;
    Ok(started.matched_count == 1
        || start(session, db, order, (Uuid::new_v4(), serial), Some(at)).await?)
}

/// Where a finished unit is that cannot go back to being built.
pub(crate) enum Gone {
    Shipped,
    Installed,
}

/// A finished unit is being built again: its serial number and its file stay.
pub(crate) async fn reopen(
    session: &mut ClientSession,
    db: &Database,
    order: &Order<'_>,
    serial: &str,
) -> Result<Option<Gone>> {
    let id = doc! {
        "_id": super::serial_key(order.scope, order.sku, serial), "assemblyOrderId": order.id,
    };
    let unit = units(db)
        .find_one(id.clone())
        .session(&mut *session)
        .await?;
    match unit {
        Some(unit) if unit.shipped_at.is_some() => return Ok(Some(Gone::Shipped)),
        Some(unit) if unit.installed_in.is_some() => return Ok(Some(Gone::Installed)),
        _ => {}
    }
    units(db)
        .update_one(id, doc! {"$unset": {"builtAt": ""}})
        .session(session)
        .await?;
    Ok(None)
}

/// The serial numbers the order started and has not finished, oldest first.
pub(crate) async fn unfinished(
    session: &mut ClientSession,
    db: &Database,
    scope: Scope,
    order: &str,
) -> Result<Vec<String>> {
    let mut filter = components::scoped(scope);
    filter.insert("assemblyOrderId", order);
    filter.insert("builtAt", doc! {"$exists": false});
    let found: Vec<Instance> = units(db)
        .find(filter)
        .sort(doc! {"startedAt": 1, "_id": 1})
        .session(&mut *session)
        .await?
        .stream(session)
        .try_collect()
        .await?;
    Ok(found
        .into_iter()
        .map(|unit| unit.key.serial_number)
        .collect())
}

/// Whether this order started a unit under this ID, and the same one.
pub(crate) async fn started(
    session: &mut ClientSession,
    db: &Database,
    scope: Scope,
    order: &str,
    id: Uuid,
) -> Result<Option<bool>> {
    Ok(units(db)
        .find_one(components::filter(scope, &id.to_string()))
        .session(session)
        .await?
        .map(|unit| unit.assembly_order_id.as_deref() == Some(order)))
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct UnitView {
    instance_id: String,
    serial_number: String,
    finished: bool,
}

/// The units with a file that the order started or finished, oldest first.
pub(crate) async fn of_order(db: &Database, scope: Scope, order: &str) -> Result<Vec<UnitView>> {
    let mut filter = components::scoped(scope);
    filter.insert("assemblyOrderId", order);
    let found: Vec<Instance> = units(db)
        .find(filter)
        .sort(doc! {"startedAt": 1, "_id": 1})
        .limit(200)
        .await?
        .try_collect()
        .await?;
    Ok(found
        .into_iter()
        .map(|unit| UnitView {
            finished: unit.built_at.is_some(),
            instance_id: unit.instance_id,
            serial_number: unit.key.serial_number,
        })
        .collect())
}

/// A unit goes into one other unit at a time, and never into itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Refused {
    Elsewhere,
    Circle,
}

/// Ties the units that went into `parent` to it and frees those that came out.
pub(super) async fn link(
    session: &mut ClientSession,
    db: &Database,
    scope: Scope,
    parent: &str,
    (removed, installed): (&[Component], &[Component]),
) -> Result<()> {
    let (out, into) = (ids(removed), ids(installed));
    for id in out.difference(&into) {
        let mut filter = components::filter(scope, id);
        filter.insert("installedIn", parent);
        units(db)
            .update_one(filter, doc! {"$unset": {"installedIn": ""}})
            .session(&mut *session)
            .await?;
    }
    let new: Vec<_> = into.difference(&out).copied().collect();
    if new.is_empty() {
        return Ok(());
    }
    let mut above = Some(parent.to_owned());
    for _ in 0..=LEVELS {
        let Some(id) = above else { break };
        if new.contains(&id.as_str()) {
            return Err(Error::custom(Refused::Circle));
        }
        above = units(db)
            .find_one(components::filter(scope, &id))
            .session(&mut *session)
            .await?
            .and_then(|unit| unit.installed_in);
    }
    if above.is_some() {
        return Err(Error::custom(Refused::Circle));
    }
    for id in new {
        let mut filter = components::filter(scope, id);
        filter.insert("installedIn", doc! {"$exists": false});
        let tied = units(db)
            .update_one(filter, doc! {"$set": {"installedIn": parent}})
            .session(&mut *session)
            .await?;
        if tied.matched_count != 1 {
            return Err(Error::custom(Refused::Elsewhere));
        }
    }
    Ok(())
}

/// The first part whose version the bill of materials of the unit does not take: its article
/// number, its version and the one that is planned. An article that is not planned may go in.
pub(super) async fn unfitting(
    db: &Database,
    scope: Scope,
    order: &str,
    parts: &[&Component],
    versions: &HashMap<String, ArticleVersion>,
) -> Result<Option<(String, String, String)>> {
    let planned = assembly::planned(db, scope, order).await?;
    for part in parts {
        let Some(version) = versions.get(&part.version_id) else {
            continue;
        };
        let mut wanted = None;
        let mut fits = false;
        for line in &planned {
            if let Some(low) = &line.version
                && low.article_id == version.article_id
            {
                wanted = Some((line.sku.clone(), low.label.clone()));
                fits |= line.takes(version)?;
            }
        }
        if let Some((sku, low)) = wanted.filter(|_| !fits) {
            return Ok(Some((sku, version.label.clone(), low)));
        }
    }
    Ok(None)
}

/// A numbered unit inside another one, as it is now.
#[derive(Serialize)]
pub(super) struct Inside {
    pub(super) instance_id: String,
    pub(super) serial_number: String,
    pub(super) sku: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    pub(super) components: Vec<Component>,
    details: Vec<Detail>,
}

/// Every unit inside these parts, level by level.
pub(super) async fn inside(
    db: &Database,
    scope: Scope,
    parts: &[Component],
) -> Result<Vec<Inside>> {
    let mut found: Vec<Inside> = Vec::new();
    let mut wanted: BTreeSet<String> = ids(parts).into_iter().map(str::to_owned).collect();
    for _ in 0..LEVELS {
        if wanted.is_empty() || found.len() >= MOST_INSIDE {
            break;
        }
        let mut filter = components::scoped(scope);
        filter.insert(
            "instanceId",
            doc! {"$in": wanted.iter().collect::<Vec<_>>()},
        );
        let level: Vec<Instance> = units(db).find(filter).await?.try_collect().await?;
        let names: Vec<&str> = level.iter().map(|unit| unit.instance_id.as_str()).collect();
        let mut latest = changes::latest(db, scope, &names).await?;
        wanted.clear();
        for unit in level {
            let now = changes::Current::of(latest.remove(&unit.instance_id), unit.components);
            wanted.extend(ids(&now.parts).into_iter().map(str::to_owned));
            found.push(Inside {
                instance_id: unit.instance_id,
                serial_number: unit.key.serial_number,
                sku: unit.key.sku,
                version: unit.article_version.map(|version| version.label),
                components: now.parts,
                details: now.details,
            });
        }
        wanted.retain(|id| !found.iter().any(|unit| unit.instance_id == *id));
    }
    Ok(found)
}

/// The outermost unit above each of these: its ID, serial number and article number.
pub(super) async fn outermost(
    db: &Database,
    scope: Scope,
    parents: impl IntoIterator<Item = String>,
) -> Result<HashMap<String, (String, String, String)>> {
    let mut known: HashMap<String, Instance> = HashMap::new();
    let mut wanted: BTreeSet<String> = parents.into_iter().collect();
    let asked = wanted.clone();
    for _ in 0..=LEVELS {
        if wanted.is_empty() {
            break;
        }
        let mut filter = components::scoped(scope);
        filter.insert(
            "instanceId",
            doc! {"$in": wanted.iter().collect::<Vec<_>>()},
        );
        let level: Vec<Instance> = units(db).find(filter).await?.try_collect().await?;
        wanted = level
            .iter()
            .filter_map(|unit| unit.installed_in.clone())
            .filter(|id| !known.contains_key(id))
            .collect();
        known.extend(
            level
                .into_iter()
                .map(|unit| (unit.instance_id.clone(), unit)),
        );
    }
    Ok(asked
        .into_iter()
        .filter_map(|id| {
            let mut unit = known.get(&id)?;
            for _ in 0..=LEVELS {
                match unit
                    .installed_in
                    .as_ref()
                    .and_then(|above| known.get(above))
                {
                    Some(above) => unit = above,
                    None => break,
                }
            }
            let (sku, number) = unit.names();
            Some((id, (unit.instance_id.clone(), number.into(), sku.into())))
        })
        .collect())
}

pub(super) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    router.route(
        "/v1/inventory/instances/{instance_id}/parts-to-record",
        get(to_record),
    )
}

#[derive(Serialize)]
struct ToRecord {
    items: Vec<PartToRecord>,
}

/// A planned part whose serial number or lot belongs in the file, with what is at hand.
#[derive(Serialize)]
struct PartToRecord {
    article_id: Uuid,
    version_id: Uuid,
    /// The lowest version that fits.
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    sku: String,
    name: String,
    quantity: Quantity,
    recorded: Quantity,
    serial_numbered: bool,
    lot_tracked: bool,
    /// Finished units in house that fit and are in no other unit.
    units: Vec<AtHand>,
    /// The lots that arrived last.
    lots: Vec<String>,
}

#[derive(Serialize)]
struct AtHand {
    instance_id: String,
    serial_number: String,
    version_id: String,
    version: String,
}

/// What people may want to write down for a unit built here. Nothing waits for it.
async fn to_record(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> std::result::Result<Json<ToRecord>, StatusCode> {
    let scope = authorize(&state.auth, &headers, "inventory.instance.read")?;
    canonical(&id).ok_or(StatusCode::BAD_REQUEST)?;
    let db = &state.db;
    tokio::time::timeout(Duration::from_secs(8), async {
        let unit = units(db)
            .find_one(components::filter(scope, &id))
            .await
            .map_err(|_| UNAVAILABLE)?
            .ok_or(StatusCode::NOT_FOUND)?;
        let Some(order) = unit.assembly_order_id else {
            return Ok(Json(ToRecord { items: Vec::new() }));
        };
        let planned = assembly::planned(db, scope, &order)
            .await
            .map_err(|_| UNAVAILABLE)?;
        let skus = planned.iter().map(|line| line.sku.clone()).collect();
        let known = articles::known(&headers, scope, skus).await?;
        let now = changes::current(db, scope, &id, unit.components)
            .await
            .map_err(|_| UNAVAILABLE)?;
        let mut items = Vec::new();
        for line in planned {
            let Some(article) = known
                .get(&line.sku)
                .filter(|article| article.serial_numbered || article.lot_tracked)
            else {
                continue;
            };
            if let Some(item) = part_to_record(db, scope, &line, article, &now.parts)
                .await
                .map_err(|_| UNAVAILABLE)?
            {
                items.push(item);
            }
        }
        Ok(Json(ToRecord { items }))
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

async fn part_to_record(
    db: &Database,
    scope: Scope,
    line: &Planned,
    article: &articles::Known,
    parts: &[Component],
) -> Result<Option<PartToRecord>> {
    let version = line.version.as_ref();
    let (Some(article_id), Some(version_id)) = (
        article.article,
        version
            .map(|version| version.version_id)
            .or(article.version),
    ) else {
        return Ok(None);
    };
    let Some(quantity) = amount(line.per_unit, &line.unit) else {
        return Ok(None);
    };
    let mut recorded = Quantity {
        value: nabs_values::Decimal::ZERO,
        unit: quantity.unit.clone(),
    };
    let id = article_id.to_string();
    // A part somebody noted in another unit does not count toward this quantity.
    for part in parts
        .iter()
        .filter(|part| part.article_id == id && part.quantity.unit == quantity.unit)
    {
        recorded = recorded
            .checked_add(&part.quantity)
            .map_err(|_| Error::custom("parts in different units"))?;
    }
    let mut at_hand = Vec::new();
    if article.serial_numbered {
        let mut filter = components::scoped(scope);
        filter.insert("_id.sku", &line.sku);
        for (field, there) in [
            ("shippedAt", false),
            ("installedIn", false),
            ("builtAt", true),
        ] {
            filter.insert(field, doc! {"$exists": there});
        }
        let free: Vec<Instance> = units(db)
            .find(filter)
            .sort(doc! {"builtAt": 1, "_id": 1})
            .limit(50)
            .await?
            .try_collect()
            .await?;
        for unit in free {
            if let Some(version) = unit.article_version
                && line.takes(&version)?
            {
                at_hand.push(AtHand {
                    instance_id: unit.instance_id,
                    serial_number: unit.key.serial_number,
                    version_id: version.version_id.to_string(),
                    version: version.label,
                });
            }
        }
    }
    let lots = if article.lot_tracked {
        order_receipt::lots(db, scope, &line.sku).await?
    } else {
        Vec::new()
    };
    Ok(Some(PartToRecord {
        article_id,
        version_id,
        version: version.map(|version| version.label.clone()),
        sku: line.sku.clone(),
        name: article.name.clone(),
        quantity,
        recorded,
        serial_numbered: article.serial_numbered,
        lot_tracked: article.lot_tracked,
        units: at_hand,
        lots,
    }))
}
