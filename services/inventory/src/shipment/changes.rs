//! Each service entry is a new row. The unique revision serializes competing
//! changes, and its resulting parts let readers start at the latest entry.
use super::{
    SERIAL_NUMBERS, building,
    components::{self, Component, Detail},
    duplicate,
    instances::Instance,
};
use crate::{
    query::{Inventory, authorize},
    stock_admission,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{FutureExt, TryStreamExt};
use mongodb::{
    ClientSession, Database, IndexModel,
    bson::{self, DateTime, Document, doc},
    error::Error,
    options::IndexOptions,
};
use nabs_assistant_tools::canonical;
use nabs_identity::Scope;
use nabs_owner_http::problem::Problem;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Duration};

const CHANGES: &str = "instance_changes";
const READ: &str = "inventory.instance.read";
const WRITE: &str = "inventory.instance.change";
const INVALID: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;
const CONFLICT: StatusCode = StatusCode::CONFLICT;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const PAGE: usize = 25;

pub(crate) async fn indexes(db: &Database) -> Result<(), Error> {
    let unique = |field: &str| {
        IndexModel::builder()
            .keys(doc! {"tenant":1, "organization":1, "instance_id":1, field:1})
            .options(IndexOptions::builder().unique(true).build())
            .build()
    };
    db.collection::<Entry>(CHANGES)
        .create_indexes([
            unique("change.revision"),
            unique("change.command.command_id"),
        ])
        .await?;
    Ok(())
}

pub(super) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    router.route(
        "/v1/inventory/instances/{instance_id}/changes",
        get(history)
            .post(record)
            .layer(DefaultBodyLimit::max(32 * 1024)),
    )
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Command {
    command_id: String,
    expected_revision: u32,
    reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<Kind>,
    /// The day the work was done, when it differs from the day it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    performed_on: Option<String>,
    /// The service case this work closes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    case_id: Option<String>,
    /// The customer accepted the unit. Only this closes a commissioning, and the warranty runs
    /// from the day of the work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    accepted: bool,
    #[serde(default)]
    removed: Vec<Component>,
    #[serde(default)]
    installed: Vec<Component>,
    /// What is kept about the unit itself from now on; without it, that stays as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    details: Option<Vec<Detail>>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    /// A part that went in while the unit was built, also when it is written down later.
    Assembly,
    Maintenance,
    Repair,
    PartReplaced,
    Retrofit,
    Inspection,
    Commissioning,
    /// No work on the unit: a serial number or a detail was written down.
    Details,
}

impl Command {
    /// Checks that need no storage: text, date and the shape of a replacement.
    fn valid(&self, instance: &str, today: time::Date) -> bool {
        let replaced = !self.removed.is_empty() && !self.installed.is_empty();
        canonical(&self.command_id).is_some()
            && self
                .case_id
                .as_deref()
                .is_none_or(|id| canonical(id).is_some())
            && (!self.accepted || self.case_id.is_some())
            && !self.reason.trim().is_empty()
            && self.reason.chars().count() <= 500
            && !self.reason.chars().any(char::is_control)
            && self.removed.len() + self.installed.len() <= components::MAX
            && (self.kind != Some(Kind::PartReplaced) || replaced)
            && self.performed_on.as_deref().is_none_or(|day| {
                crate::consumer::valid_date(day) && day <= iso(today.next_day()).as_str()
            })
            && self
                .details
                .as_deref()
                .is_none_or(components::valid_details)
            && !self
                .installed
                .iter()
                .flat_map(|p| std::iter::once(p).chain(&p.components))
                .any(|p| p.instance_id.as_deref() == Some(instance))
    }
}

/// Tomorrow is accepted so a late entry from a timezone ahead of UTC still fits.
fn iso(day: Option<time::Date>) -> String {
    day.map_or_else(String::new, |d| {
        format!("{:04}-{:02}-{:02}", d.year(), u8::from(d.month()), d.day())
    })
}

#[derive(Deserialize, Serialize)]
struct InstanceChange {
    revision: u32,
    changed_by: String,
    changed_at: String,
    command: Command,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Entry {
    tenant: String,
    organization: String,
    instance_id: String,
    change: InstanceChange,
    resulting: Vec<Component>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    resulting_details: Vec<Detail>,
}

/// A unit as it is after its last entry.
pub(super) struct Current {
    pub(super) revision: u32,
    pub(super) parts: Vec<Component>,
    pub(super) details: Vec<Detail>,
}

impl Current {
    pub(super) fn of(latest: Option<Entry>, delivered: Vec<Component>) -> Self {
        latest.map_or(
            Self {
                revision: 0,
                parts: delivered,
                details: Vec::new(),
            },
            |entry| Self {
                revision: entry.change.revision,
                parts: entry.resulting,
                details: entry.resulting_details,
            },
        )
    }
}

fn filter(scope: Scope, id: &str) -> Document {
    doc! {"tenant":scope.tenant.to_string(),"organization":scope.organization.to_string(),"instance_id":id}
}

/// Match against the last recorded state, even when it contains no parts.
/// Only units without a change fall back to their delivered components.
pub(super) fn latest_parts(scope: Scope) -> Document {
    doc! {"$lookup": {
        "from": CHANGES,
        "localField": "instanceId",
        "foreignField": "instance_id",
        "pipeline": [
            {"$match": {"tenant": scope.tenant.to_string(), "organization": scope.organization.to_string()}},
            {"$sort": {"change.revision": -1}},
            {"$limit": 1},
            {"$project": {"_id": 0, "resulting": 1}},
        ],
        "as": "latest",
    }}
}

pub(super) async fn current(
    db: &Database,
    scope: Scope,
    id: &str,
    delivered: Vec<Component>,
) -> Result<Current, Error> {
    let latest = db
        .collection::<Entry>(CHANGES)
        .find_one(filter(scope, id))
        .sort(doc! {"change.revision":-1})
        .await?;
    Ok(Current::of(latest, delivered))
}

/// The same inside a transaction.
pub(super) async fn current_in(
    session: &mut ClientSession,
    db: &Database,
    scope: Scope,
    id: &str,
    delivered: Vec<Component>,
) -> Result<Current, Error> {
    let latest = db
        .collection::<Entry>(CHANGES)
        .find_one(filter(scope, id))
        .sort(doc! {"change.revision":-1})
        .session(session)
        .await?;
    Ok(Current::of(latest, delivered))
}

/// What was in a unit after each entry, oldest first, with the day of the work; building the
/// unit has none.
pub(super) async fn after_each(
    db: &Database,
    scope: Scope,
    id: &str,
) -> Result<Vec<(Option<String>, Vec<Component>)>, Error> {
    let entries: Vec<Entry> = db
        .collection(CHANGES)
        .find(filter(scope, id))
        .sort(doc! {"change.revision": 1})
        .await?
        .try_collect()
        .await?;
    Ok(entries
        .into_iter()
        .map(|entry| {
            let worked = entry.change.command.kind != Some(Kind::Assembly);
            (worked.then(|| day(&entry.change)), entry.resulting)
        })
        .collect())
}

/// The last entry of each of these units.
pub(super) async fn latest(
    db: &Database,
    scope: Scope,
    ids: &[&str],
) -> Result<HashMap<String, Entry>, Error> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let found: Vec<Document> = db
        .collection::<Entry>(CHANGES)
        .aggregate([
            doc! {"$match": {"tenant": scope.tenant.to_string(), "organization": scope.organization.to_string(), "instance_id": {"$in": ids}}},
            doc! {"$sort": {"instance_id": 1, "change.revision": -1}},
            doc! {"$group": {"_id": "$instance_id", "last": {"$first": "$$ROOT"}}},
            doc! {"$replaceRoot": {"newRoot": "$last"}},
        ])
        .await?
        .try_collect()
        .await?;
    found
        .into_iter()
        .map(|entry| {
            let entry: Entry = bson::from_document(entry)?;
            Ok((entry.instance_id.clone(), entry))
        })
        .collect()
}

/// What is kept about each of these units now, in words.
pub(super) async fn details(
    db: &Database,
    scope: Scope,
    ids: &[&str],
) -> Result<HashMap<String, String>, Error> {
    Ok(latest(db, scope, ids)
        .await?
        .into_iter()
        .map(|(id, entry)| (id, components::in_words(&entry.resulting_details)))
        .filter(|(_, words)| !words.is_empty())
        .collect())
}

/// The units that service gave a part with a serial number starting like this, also when it was
/// taken out since, or that have such a detail now; each with what was found.
pub(super) async fn holding(
    db: &Database,
    scope: Scope,
    text: &str,
    starts: &Document,
) -> Result<HashMap<String, String>, Error> {
    const MOST: i64 = 500;
    let anywhere: Vec<Document> = [
        "resulting.serial_number",
        "resulting.components.serial_number",
        "resulting.details.name",
        "resulting.details.value",
        "resulting.components.details.name",
        "resulting.components.details.value",
        "resulting_details.name",
        "resulting_details.value",
    ]
    .into_iter()
    .map(|field| doc! {field: starts})
    .collect();
    let entries: Vec<Entry> = db
        .collection(CHANGES)
        .find(doc! {
            "tenant": scope.tenant.to_string(), "organization": scope.organization.to_string(),
            "$or": anywhere,
        })
        .sort(doc! {"change.changed_at": -1})
        .limit(MOST)
        .max_time(Duration::from_secs(5))
        .await?
        .try_collect()
        .await?;
    let ids: Vec<&str> = entries
        .iter()
        .map(|entry| entry.instance_id.as_str())
        .collect();
    let latest = latest(db, scope, &ids).await?;
    let mut found = HashMap::new();
    for entry in &entries {
        let now = latest.get(&entry.instance_id);
        let what = components::number_like(&entry.resulting, text).or_else(|| {
            let now = now.filter(|now| now.change.revision == entry.change.revision)?;
            components::detail_like(&now.resulting_details, &now.resulting, text)
        });
        if let Some(what) = what {
            found.entry(entry.instance_id.clone()).or_insert(what);
        }
    }
    Ok(found)
}

/// What was done in the named history entries of the units, and on which day.
pub(super) async fn work(
    db: &Database,
    scope: Scope,
    entries: &[(&str, u32)],
) -> Result<HashMap<(String, u32), (String, String)>, Error> {
    if entries.is_empty() {
        return Ok(HashMap::new());
    }
    let wanted: Vec<Document> = entries
        .iter()
        .map(|(id, revision)| {
            let mut one = filter(scope, id);
            one.insert("change.revision", i64::from(*revision));
            one
        })
        .collect();
    let found: Vec<Entry> = db
        .collection(CHANGES)
        .find(doc! {"$or": wanted})
        .await?
        .try_collect()
        .await?;
    Ok(found
        .into_iter()
        .map(|entry| {
            let change = entry.change;
            let day = day(&change);
            (
                (entry.instance_id, change.revision),
                (change.command.reason, day),
            )
        })
        .collect())
}

/// The day the work was done, as the person gave it or else as it was recorded.
fn day(change: &InstanceChange) -> String {
    let given = change.command.performed_on.clone();
    given.unwrap_or_else(|| change.changed_at.chars().take(10).collect())
}

async fn unit(db: &Database, scope: Scope, id: &str) -> Result<Instance, StatusCode> {
    canonical(id).ok_or(StatusCode::BAD_REQUEST)?;
    db.collection::<Instance>(SERIAL_NUMBERS)
        .find_one(components::filter(scope, id))
        .await
        .map_err(|_| UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    #[serde(default)]
    after_revision: u32,
}

#[derive(Serialize)]
struct History {
    revision: u32,
    delivered_components: Vec<Component>,
    current_components: Vec<Component>,
    /// What is kept about the unit itself, such as its software version.
    details: Vec<Detail>,
    /// The numbered units among the current parts and inside them, each with its own parts.
    units: Vec<building::Inside>,
    items: Vec<InstanceChange>,
    next_after_revision: Option<u32>,
}

async fn history(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(page): Query<Page>,
) -> Result<Json<History>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let db = &state.db;
    tokio::time::timeout(Duration::from_secs(8), async {
        let initial = unit(db, scope, &id).await?.components;
        let Current {
            revision,
            parts,
            details,
        } = current(db, scope, &id, initial.clone())
            .await
            .map_err(|_| UNAVAILABLE)?;
        let mut query = filter(scope, &id);
        query.insert(
            "change.revision",
            doc! {"$gt":i64::from(page.after_revision), "$lte":i64::from(revision)},
        );
        let mut cursor = db
            .collection::<Entry>(CHANGES)
            .find(query)
            .sort(doc! {"change.revision":1})
            .limit(PAGE as i64)
            .await
            .map_err(|_| UNAVAILABLE)?;
        let mut items = vec![];
        while cursor.advance().await.map_err(|_| UNAVAILABLE)? {
            items.push(
                cursor
                    .deserialize_current()
                    .map_err(|_| UNAVAILABLE)?
                    .change,
            );
        }
        let next_after_revision = items
            .last()
            .map(|item| item.revision)
            .filter(|last| *last < revision);
        let units = building::inside(db, scope, &parts)
            .await
            .map_err(|_| UNAVAILABLE)?;
        Ok(Json(History {
            revision,
            delivered_components: initial,
            current_components: parts,
            details,
            units,
            items,
            next_after_revision,
        }))
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

fn apply(mut parts: Vec<Component>, command: &Command) -> Result<Vec<Component>, StatusCode> {
    // What comes in stands where the first part went out, so the list keeps its order.
    let mut place = None;
    for remove in &command.removed {
        if !remove.quantity.value.is_positive()
            || (remove.numbered() && crate::values::counted(&remove.quantity, 1) != Some(1))
        {
            return Err(INVALID);
        }
        let mut left = remove.quantity.value;
        place = place.or_else(|| parts.iter().position(|part| part.same(remove)));
        // Of several alike, first the one with the details that were named.
        for exact in [true, false] {
            for part in parts
                .iter_mut()
                .filter(|part| part.same(remove) && (part.details == remove.details) == exact)
            {
                let take = left.min(part.quantity.value);
                left = left.checked_sub(&take).map_err(|_| INVALID)?;
                part.quantity.value = part
                    .quantity
                    .value
                    .checked_sub(&take)
                    .map_err(|_| INVALID)?;
            }
        }
        if !left.is_zero() {
            return Err(CONFLICT);
        }
        parts.retain(|part| !part.quantity.value.is_zero());
    }
    for add in &command.installed {
        let taken = |part: &Component| {
            (add.instance_id.is_some() && part.instance_id == add.instance_id)
                || (add.serial_number.is_some()
                    && part.serial_number == add.serial_number
                    && part.article_id == add.article_id)
        };
        if parts
            .iter()
            .flat_map(|p| std::iter::once(p).chain(&p.components))
            .any(taken)
        {
            return Err(CONFLICT);
        }
        if let Some(part) = parts
            .iter_mut()
            .find(|p| p.same(add) && p.details == add.details)
        {
            part.quantity = part
                .quantity
                .checked_add(&add.quantity)
                .map_err(|_| INVALID)?;
        } else {
            let at = place.map_or(parts.len(), |at| at.min(parts.len()));
            parts.insert(at, add.clone());
            place = place.map(|at| at + 1);
        }
    }
    components::flatten(&parts.iter().collect::<Vec<_>>())?;
    Ok(parts)
}

async fn replay(
    db: &Database,
    scope: Scope,
    id: &str,
    command: &Command,
) -> Result<Option<InstanceChange>, StatusCode> {
    let mut query = filter(scope, id);
    query.insert("change.command.command_id", &command.command_id);
    let Some(entry) = db
        .collection::<Entry>(CHANGES)
        .find_one(query)
        .await
        .map_err(|_| UNAVAILABLE)?
    else {
        return Ok(None);
    };
    if entry.change.changed_by != scope.actor.to_string() || &entry.change.command != command {
        return Err(CONFLICT);
    }
    Ok(Some(entry.change))
}

/// Writes the entry, ties the units that went in or came out, and closes its case, together.
/// `built` are the delivered parts when a part of the assembly was written down afterwards.
async fn append(
    db: &Database,
    scope: Scope,
    entry: &Entry,
    built: Option<&[Component]>,
) -> Result<(), Error> {
    let built = built
        .map(bson::to_bson)
        .transpose()
        .map_err(Error::custom)?;
    let context = (db, scope, entry, built.as_ref());
    stock_admission::transaction(db, context, |session, (db, scope, entry, built)| {
        async move {
            db.collection::<Entry>(CHANGES)
                .insert_one(*entry)
                .session(&mut *session)
                .await?;
            let change = &entry.change;
            // The unit itself names its last entry, so a shipment at the same moment starts over.
            let mut set = doc! {"revision": i64::from(change.revision)};
            if let Some(built) = built {
                set.insert("components", (*built).clone());
            }
            db.collection::<Document>(SERIAL_NUMBERS)
                .update_one(
                    components::filter(*scope, &entry.instance_id),
                    doc! {"$set": set},
                )
                .session(&mut *session)
                .await?;
            let command = &change.command;
            building::link(
                session,
                db,
                *scope,
                &entry.instance_id,
                (&command.removed, &command.installed),
            )
            .await?;
            let Some(case) = command.case_id.as_deref() else {
                return Ok(());
            };
            let day = command
                .performed_on
                .as_deref()
                .unwrap_or(&change.changed_at[..10]);
            let work = super::cases::Work {
                revision: change.revision,
                at: &change.changed_at,
                day,
                accepted: command.accepted,
            };
            let closed =
                super::cases::close(session, db, *scope, (case, &entry.instance_id), work).await?;
            // An error rolls the entry back.
            closed.then_some(()).ok_or_else(|| Error::custom(NotOpen))
        }
        .boxed()
    })
    .await
}

struct NotOpen;

/// A refusal; where the status does not say enough, with the reason.
struct Refusal(Box<Problem>);

impl From<StatusCode> for Refusal {
    fn from(status: StatusCode) -> Self {
        Self(Box::new(Problem::new(status)))
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        if self.0.detail.is_none() {
            // Left to the route's own words for this status.
            return StatusCode::from_u16(self.0.status)
                .unwrap_or(UNAVAILABLE)
                .into_response();
        }
        self.0.into_response()
    }
}

fn because(code: &str, title: &str, detail: String) -> Refusal {
    Refusal(Box::new(
        Problem::new(CONFLICT)
            .with_type(format!("https://notbs.org/problems/{code}"), title)
            .with_detail(detail),
    ))
}

async fn record(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<Command>, JsonRejection>,
) -> Result<(StatusCode, Json<InstanceChange>), Refusal> {
    let scope = authorize(&state.auth, &headers, WRITE)?;
    let reader = authorize(&state.auth, &headers, READ)?;
    if scope.actor.is_nil()
        || (reader.tenant, reader.organization, reader.actor)
            != (scope.tenant, scope.organization, scope.actor)
    {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let Json(command) = body.map_err(|e| e.status())?;
    if !command.valid(&id, time::OffsetDateTime::now_utc().date()) {
        return Err(INVALID.into());
    }
    let db = &state.db;
    tokio::time::timeout(Duration::from_secs(10), async {
        let unit = unit(db, scope, &id).await?;
        if let Some(existing) = replay(db, scope, &id, &command).await? {
            return Ok((StatusCode::OK, Json(existing)));
        }
        let Current {
            revision,
            parts,
            details,
        } = current(db, scope, &id, unit.components.clone())
            .await
            .map_err(|_| UNAVAILABLE)?;
        if revision != command.expected_revision {
            return Ok(replay(db, scope, &id, &command)
                .await?
                .map(|entry| (StatusCode::OK, Json(entry)))
                .ok_or(CONFLICT)?);
        }
        let added: Vec<_> = command.installed.iter().collect();
        let noted: Vec<_> = if command.kind == Some(Kind::Details) {
            parts
                .iter()
                .flat_map(|p| std::iter::once(p).chain(&p.components))
                .collect()
        } else {
            Vec::new()
        };
        let versions = components::verify(db, &headers, scope, &added, &noted).await?;
        let assembling = command.kind == Some(Kind::Assembly);
        if assembling
            && let Some(order) = &unit.assembly_order_id
            && let Some((sku, version, low)) =
                building::unfitting(db, scope, order, &added, &versions)
                    .await
                    .map_err(|_| UNAVAILABLE)?
        {
            return Err(because(
                "inventory-version-does-not-fit",
                "Version does not fit",
                format!("{sku} {version} does not fit; the bill of materials takes {low}"),
            ));
        }
        // What was in it when it left the house is a fact: a part noted later joins it.
        let built = if assembling && unit.shipped_at.is_some() {
            if !command.removed.is_empty() {
                return Err(INVALID.into());
            }
            Some(apply(unit.components, &command)?)
        } else {
            None
        };
        let resulting = apply(parts, &command)?;
        let resulting_details = command.details.clone().unwrap_or(details);
        let entry = Entry {
            tenant: scope.tenant.to_string(),
            organization: scope.organization.to_string(),
            instance_id: id.clone(),
            change: InstanceChange {
                revision: revision.checked_add(1).ok_or(CONFLICT)?,
                changed_by: scope.actor.to_string(),
                changed_at: DateTime::now()
                    .try_to_rfc3339_string()
                    .map_err(|_| UNAVAILABLE)?,
                command,
            },
            resulting,
            resulting_details,
        };
        match append(db, scope, &entry, built.as_deref()).await {
            Ok(()) => Ok((StatusCode::CREATED, Json(entry.change))),
            Err(error) if error.get_custom::<NotOpen>().is_some() => Err(CONFLICT.into()),
            Err(error) if duplicate(&error) => Ok(replay(db, scope, &id, &entry.change.command)
                .await?
                .map(|entry| (StatusCode::OK, Json(entry)))
                .ok_or(CONFLICT)?),
            Err(error) => Err(match error.get_custom::<building::Refused>() {
                Some(building::Refused::Elsewhere) => because(
                    "inventory-unit-installed-elsewhere",
                    "Built in elsewhere",
                    "This assembly is in another unit. Take it out there first.".into(),
                ),
                Some(building::Refused::Circle) => because(
                    "inventory-unit-inside-itself",
                    "Inside itself",
                    "This assembly contains the unit it should go into.".into(),
                ),
                None => UNAVAILABLE.into(),
            }),
        }
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const A: &str = "0b5b7f39-8c1e-4f43-9a0e-3c2f1a6b9d01";
    const V1: &str = "0b5b7f39-8c1e-4f43-9a0e-3c2f1a6b9d02";
    const V2: &str = "0b5b7f39-8c1e-4f43-9a0e-3c2f1a6b9d03";

    fn part(version: &str, serial: &str) -> serde_json::Value {
        json!({"article_id": A, "version_id": version, "quantity": {"value": "1", "unit": "EA"},
               "serial_number": serial})
    }

    fn command(fields: serde_json::Value) -> Command {
        let mut body = json!({"command_id": A, "expected_revision": 0, "reason": "Visit"});
        body.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn a_replacement_names_both_parts_and_a_past_day() {
        let today = time::Date::from_calendar_date(2026, time::Month::December, 18).unwrap();
        let swap = json!({"kind": "part_replaced", "removed": [part(V1, "D-17")],
                          "installed": [part(V2, "D-42")]});
        assert!(command(swap.clone()).valid(V1, today));
        assert!(
            !command(json!({"kind": "part_replaced", "removed": [part(V1, "D-17")]}))
                .valid(V1, today)
        );
        assert!(
            command(json!({"kind": "maintenance", "performed_on": "2026-12-19"})).valid(V1, today)
        );
        for day in ["2026-12-20", "2026-02-30", "18.12.2026"] {
            assert!(
                !command(json!({"performed_on": day})).valid(V1, today),
                "{day}"
            );
        }
        // An acceptance belongs to a case.
        assert!(!command(json!({"accepted": true})).valid(V1, today));
        assert!(command(json!({"accepted": true, "case_id": A})).valid(V1, today));
        let cabinet = json!({"article_id": V2, "version_id": V2, "quantity": {"value": "1", "unit": "EA"},
                             "serial_number": "C-1", "components": [part(V1, "D-17")]});
        let delivered: Vec<Component> = serde_json::from_value(json!([cabinet])).unwrap();
        // The drive inside the cabinet keeps its number: a second D-17 is a conflict.
        let again = command(json!({"installed": [part(V1, "D-17")]}));
        assert_eq!(apply(delivered.clone(), &again), Err(CONFLICT));
        let mut fresh = cabinet.clone();
        fresh["components"] = json!([part(V2, "D-42")]);
        let rebuilt = command(json!({"removed": [{"article_id": V2, "version_id": V2,
            "quantity": {"value": "1", "unit": "EA"}, "serial_number": "C-1"}], "installed": [fresh]}));
        let now = apply(delivered, &rebuilt).unwrap();
        assert_eq!(now[0].components[0].serial_number.as_deref(), Some("D-42"));
        let deeper = json!({"installed": [{"article_id": A, "version_id": V1,
            "quantity": {"value": "1", "unit": "EA"}, "serial_number": "X", "components": [now[0].clone()]}]});
        assert_eq!(apply(vec![], &command(deeper)), Err(INVALID));
    }
}
