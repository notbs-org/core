//! Working time on orders, assembly orders, own assemblies or service cases: "I am working on
//! this now", until the person says something else. One piece of work runs at a time; starting
//! the next one ends it. It is there to know what an order cost, not to clock people in and
//! out: everybody corrects their own entries at any time, and names are shown only to people
//! with the right to see them.
use super::{Workspace, owner::Owner, owner::Owners};
use crate::{functions, store::bounded};
use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::TryStreamExt;
use mongodb::{
    Collection, Database, IndexModel,
    bson::{Document, doc},
    error::{ErrorKind, WriteFailure},
    options::{CollectionOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use nabs_owner_http::problem::Problem;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use time::{Date, OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

pub(super) const RECORD: &str = "registry.working-time.record";
pub(super) const READ_ALL: &str = "registry.working-time.read";
const CORRECT_ALL: &str = "registry.working-time.correct";
/// Work that ran longer was forgotten: its duration stays open until the person says it.
const FORGOTTEN_MINUTES: i64 = 12 * 60;
const MOST_MINUTES: i32 = 24 * 60;
const MOST_DAYS: i64 = 366;
const MOST_ENTRIES: i64 = 2000;
/// All time on the open orders, to compare it with what was planned.
const MOST_ON_ORDERS: i64 = 20_000;
/// The first correction and the latest ones are kept.
const MOST_CHANGES: usize = 20;
const MAX_TEXT: usize = 200;
const MOST_FAVOURITES: usize = 50;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum SubjectKind {
    SalesOrder,
    AssemblyOrder,
    ServiceCase,
    /// An article the company assembles itself, built without an order for it.
    Assembly,
    /// Kept from before, when own words could be recorded; nothing new is.
    Other,
}

impl SubjectKind {
    const fn read(self) -> &'static str {
        match self {
            Self::SalesOrder => "sales.order.read",
            Self::AssemblyOrder => "manufacturing.assembly-order.read",
            Self::ServiceCase => "inventory.instance.read",
            Self::Assembly => "master-data.article.read",
            Self::Other => RECORD,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Record {
    pub(super) id: String,
    pub(super) number: String,
}

/// What somebody works on, as its owner named it when the work was recorded.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Subject {
    pub(super) kind: SubjectKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) number: Option<String>,
    pub(super) label: String,
    /// The Sales order an assembly order builds for: its hours belong to that order too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) order: Option<Record>,
    /// The work step of the order, where the person said which.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) step: Option<Step>,
}

/// A work step as it was called when the work was recorded.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Step {
    pub(super) id: String,
    pub(super) title: String,
}

/// What a person names: a record by its ID or number.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Named {
    kind: SubjectKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    /// A work step of the Sales order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    step: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub(super) struct Running {
    pub(super) id: String,
    person_name: Option<String>,
    pub(super) subject: Subject,
    pub(super) day: String,
    pub(super) started_at: String,
    note: Option<String>,
    /// Counts the corrections, so that one does not undo another unseen.
    #[serde(default)]
    pub(super) revision: i32,
}

/// An entry as it was before a correction, and who corrected it when.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
struct Change {
    at: String,
    by: String,
    by_name: Option<String>,
    subject: Subject,
    day: String,
    minutes: Option<i32>,
    note: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub(super) struct Entry {
    #[serde(rename = "_id")]
    pub(super) id: String,
    tenant: String,
    organization: String,
    pub(super) person: String,
    pub(super) person_name: Option<String>,
    pub(super) subject: Subject,
    pub(super) day: String,
    /// `None`: it ran longer than a working day and nobody said for how long yet.
    pub(super) minutes: Option<i32>,
    /// From when to when it ran; gone once the person states the duration.
    pub(super) started_at: Option<String>,
    ended_at: Option<String>,
    pub(super) note: Option<String>,
    recorded_at: String,
    #[serde(default)]
    pub(super) revision: i32,
    /// What it said before, the oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    changes: Vec<Change>,
}

fn parsed(at: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(at, &Rfc3339).ok()
}

fn stamp(at: OffsetDateTime) -> Result<String, StatusCode> {
    at.replace_nanosecond(0)
        .unwrap_or(at)
        .format(&Rfc3339)
        .map_err(|_| UNAVAILABLE)
}

/// The nearest whole minutes from `start` to `end`, never less than none.
fn elapsed(start: &str, end: OffsetDateTime) -> i64 {
    parsed(start).map_or(0, |start| ((end - start).whole_seconds().max(0) + 30) / 60)
}

impl Running {
    pub(super) fn minutes(&self, now: OffsetDateTime) -> i64 {
        elapsed(&self.started_at, now)
    }

    /// The entry this work leaves when it ends; `None` for a start that was a slip.
    fn ended(self, scope: Scope, end: OffsetDateTime) -> Result<Option<Entry>, StatusCode> {
        let minutes = self.minutes(end);
        if minutes == 0 {
            return Ok(None);
        }
        let known = i32::try_from(minutes)
            .ok()
            .filter(|_| minutes < FORGOTTEN_MINUTES);
        Ok(Some(Entry {
            id: self.id,
            tenant: scope.tenant.to_string(),
            organization: scope.organization.to_string(),
            person: scope.actor.to_string(),
            person_name: self.person_name,
            subject: self.subject,
            day: self.day,
            minutes: known,
            ended_at: known.map(|_| stamp(end)).transpose()?,
            started_at: Some(self.started_at),
            note: self.note,
            recorded_at: stamp(end)?,
            revision: self.revision + 1,
            changes: Vec::new(),
        }))
    }

    fn view(&self, now: OffsetDateTime) -> Value {
        json!({
            "id": self.id, "subject": self.subject, "day": self.day,
            "started_at": self.started_at, "minutes": self.minutes(now), "note": self.note,
            "revision": self.revision,
        })
    }
}

impl Entry {
    /// Keeps what it says now, before `caller` corrects it.
    fn keep(&mut self, caller: &Caller) -> Result<(), StatusCode> {
        if self.changes.len() >= MOST_CHANGES {
            self.changes.remove(1);
        }
        self.changes.push(Change {
            at: stamp(caller.now)?,
            by: caller.scope.actor.to_string(),
            by_name: caller.name.clone(),
            subject: self.subject.clone(),
            day: self.day.clone(),
            minutes: self.minutes,
            note: self.note.clone(),
        });
        Ok(())
    }

    fn view(&self, named: bool) -> Value {
        let mut view = json!({
            "id": self.id, "subject": self.subject, "day": self.day, "minutes": self.minutes,
            "started_at": self.started_at, "ended_at": self.ended_at, "note": self.note,
            "revision": self.revision,
        });
        if !self.changes.is_empty() {
            view["changes"] = (self.changes.iter())
                .map(|was| {
                    json!({
                        "at": was.at, "by": {"id": was.by, "name": was.by_name},
                        "subject": was.subject, "day": was.day, "minutes": was.minutes,
                        "note": was.note,
                    })
                })
                .collect();
        }
        if named {
            view["person"] = json!({"id": self.person, "name": self.person_name});
        }
        view
    }
}

#[derive(Deserialize, Serialize)]
struct Current {
    #[serde(rename = "_id")]
    key: Document,
    #[serde(flatten)]
    running: Running,
}

/// What a person marked to record with one click, in the order they marked it.
#[derive(Deserialize)]
struct Favourites {
    subjects: Vec<Subject>,
}

#[derive(Clone)]
pub(super) struct Store {
    running: Collection<Current>,
    entries: Collection<Entry>,
    favourites: Collection<Favourites>,
    functions: functions::Store,
}

fn person(scope: Scope) -> Document {
    doc! {
        "tenant": scope.tenant.to_string(),
        "organization": scope.organization.to_string(),
        "person": scope.actor.to_string(),
    }
}

fn unavailable(_: mongodb::error::Error) -> StatusCode {
    tracing::warn!(event = "working_time_store_unavailable");
    UNAVAILABLE
}

fn taken(error: &mongodb::error::Error) -> bool {
    matches!(error.kind.as_ref(),
        ErrorKind::Write(WriteFailure::WriteError(error)) if error.code == 11000)
}

impl Store {
    pub(super) fn new(database: &Database) -> Self {
        let options = || {
            CollectionOptions::builder()
                .read_concern(ReadConcern::majority())
                .write_concern(WriteConcern::majority())
                .build()
        };
        Self {
            running: database.collection_with_options("workspace_working_now_v1", options()),
            entries: database.collection_with_options("workspace_working_time_v1", options()),
            favourites: database
                .collection_with_options("workspace_working_favourites_v1", options()),
            functions: functions::Store::new(database),
        }
    }

    pub(super) async fn indexes(&self) -> mongodb::error::Result<()> {
        let index = |keys| IndexModel::builder().keys(keys).build();
        self.entries
            .create_indexes([
                index(doc! {"tenant": 1, "organization": 1, "person": 1, "day": -1}),
                index(doc! {"tenant": 1, "organization": 1, "day": -1}),
                index(doc! {"tenant": 1, "organization": 1, "subject.id": 1}),
                index(doc! {"tenant": 1, "organization": 1, "subject.order.id": 1}),
            ])
            .await?;
        Ok(())
    }

    pub(super) async fn used(&self, scope: Scope) -> Result<bool, StatusCode> {
        Ok(self.functions.of(scope).await?.working_time)
    }

    /// Whether the company keeps goods in stock.
    pub(super) async fn warehouse(&self, scope: Scope) -> Result<bool, StatusCode> {
        Ok(self.functions.of(scope).await?.warehouse)
    }

    pub(super) async fn running(&self, scope: Scope) -> Result<Option<Running>, StatusCode> {
        Ok(bounded(self.running.find_one(doc! {"_id": person(scope)}))
            .await
            .map_err(unavailable)?
            .map(|current| current.running))
    }

    async fn favourites(&self, scope: Scope) -> Result<Vec<Subject>, StatusCode> {
        Ok(
            bounded(self.favourites.find_one(doc! {"_id": person(scope)}))
                .await
                .map_err(unavailable)?
                .map_or_else(Vec::new, |kept| kept.subjects),
        )
    }

    /// Adds a favourite at the end; marking it again changes nothing.
    async fn mark(&self, scope: Scope, subject: &Subject) -> Result<(), StatusCode> {
        let step = subject.step.as_ref().map(|step| step.id.as_str());
        let same = same(subject.kind, subject.id.as_deref(), &subject.label, step);
        let subject = mongodb::bson::to_bson(subject).map_err(|_| UNAVAILABLE)?;
        let known = doc! {"_id": person(scope), "subjects": {"$not": {"$elemMatch": same}}};
        let push = doc! {"$push": {"subjects": subject}};
        match bounded(self.favourites.update_one(known, push).upsert(true)).await {
            Ok(_) => Ok(()),
            // The person has favourites and this is one of them.
            Err(error) if taken(&error) => Ok(()),
            Err(error) => Err(unavailable(error)),
        }
    }

    async fn unmark(&self, scope: Scope, same: Document) -> Result<(), StatusCode> {
        bounded(self.favourites.update_one(
            doc! {"_id": person(scope)},
            doc! {"$pull": {"subjects": same}},
        ))
        .await
        .map_err(unavailable)?;
        Ok(())
    }

    /// Writes an entry once: the same work ending twice leaves one entry.
    async fn put(&self, entry: &Entry) -> Result<(), StatusCode> {
        match bounded(self.entries.insert_one(entry)).await {
            Ok(_) => Ok(()),
            Err(error) if taken(&error) => Ok(()),
            Err(error) => Err(unavailable(error)),
        }
    }

    /// Writes what a person adds. Sent again after a lost answer it is still one entry.
    async fn add(&self, entry: &Entry) -> Reply<()> {
        self.put(entry).await?;
        let filter = doc! {"_id": &entry.id};
        let kept = bounded(self.entries.find_one(filter))
            .await
            .map_err(unavailable)?;
        let said = |entry: &Entry| {
            (
                entry.tenant.clone(),
                entry.organization.clone(),
                entry.person.clone(),
                entry.subject.clone(),
                entry.day.clone(),
                entry.minutes,
                entry.note.clone(),
            )
        };
        if kept.is_some_and(|kept| said(&kept) == said(entry)) {
            return Ok(());
        }
        Err(Refused::Said(
            StatusCode::CONFLICT,
            "Already recorded",
            "This time is recorded with other details. Correct the entry instead.",
        ))
    }

    /// Puts `next` in the place of what runs now, which ends at `end`. The finished entry is
    /// written first, so that a crash in between loses no time.
    async fn switch(
        &self,
        scope: Scope,
        next: Option<Running>,
        end: OffsetDateTime,
        only: Option<&str>,
    ) -> Result<Option<Entry>, StatusCode> {
        for _ in 0..3 {
            let current = self.running(scope).await?;
            let key = person(scope);
            let next = next.clone().map(|running| Current {
                key: key.clone(),
                running,
            });
            let Some(current) = current else {
                let Some(next) = next else { return Ok(None) };
                match bounded(self.running.insert_one(&next)).await {
                    Ok(_) => return Ok(None),
                    Err(error) if taken(&error) => continue,
                    Err(error) => return Err(unavailable(error)),
                }
            };
            if only.is_some_and(|only| only != current.id) {
                return Err(StatusCode::CONFLICT);
            }
            let known = doc! {"_id": key, "id": &current.id, "started_at": &current.started_at};
            let entry = current.ended(scope, end)?;
            if let Some(entry) = &entry {
                self.put(entry).await?;
            }
            let changed = match next {
                Some(next) => {
                    bounded(self.running.replace_one(known, &next))
                        .await
                        .map_err(unavailable)?
                        .matched_count
                }
                None => {
                    bounded(self.running.delete_one(known))
                        .await
                        .map_err(unavailable)?
                        .deleted_count
                }
            };
            if changed == 1 {
                return Ok(entry);
            }
        }
        Err(StatusCode::CONFLICT)
    }

    async fn find(&self, filter: Document) -> Result<Vec<Entry>, StatusCode> {
        let found = bounded(
            self.entries
                .find(filter)
                .sort(doc! {"day": -1, "recorded_at": -1, "_id": 1})
                .limit(MOST_ENTRIES + 1),
        )
        .await
        .map_err(unavailable)?;
        bounded(found.try_collect()).await.map_err(unavailable)
    }

    pub(super) async fn on_record(&self, scope: Scope, id: &str) -> Result<Vec<Entry>, StatusCode> {
        let mut filter = on(id);
        filter.insert("tenant", scope.tenant.to_string());
        filter.insert("organization", scope.organization.to_string());
        self.find(filter).await
    }

    /// The time on these Sales orders, with that on their assembly orders; `None` when it is too
    /// much to compare.
    pub(super) async fn on_orders(
        &self,
        scope: Scope,
        orders: &[&str],
        everybody: bool,
    ) -> Result<Option<Vec<Entry>>, StatusCode> {
        let mut filter = person(scope);
        if everybody {
            filter.remove("person");
        }
        let orders = doc! {"$in": orders};
        filter.insert(
            "$or",
            vec![
                doc! {"subject.id": orders.clone()},
                doc! {"subject.order.id": orders},
            ],
        );
        let found = bounded(self.entries.find(filter).limit(MOST_ON_ORDERS + 1))
            .await
            .map_err(unavailable)?;
        let entries: Vec<Entry> = bounded(found.try_collect()).await.map_err(unavailable)?;
        Ok((entries.len() <= MOST_ON_ORDERS as usize).then_some(entries))
    }

    /// The person's own entries of the last days, the newest first.
    pub(super) async fn own(
        &self,
        scope: Scope,
        from: &str,
        to: &str,
    ) -> Result<Vec<Entry>, StatusCode> {
        let mut filter = person(scope);
        filter.insert("day", doc! {"$gte": from, "$lte": to});
        self.find(filter).await
    }
}

/// The same work among the favourites: a record by its ID, other work by its words.
fn same(kind: SubjectKind, id: Option<&str>, label: &str, step: Option<&str>) -> Document {
    let kind = mongodb::bson::to_bson(&kind).unwrap_or_default();
    match id {
        // `null` also finds those without a step.
        Some(id) => doc! {"kind": kind, "id": id, "step.id": step},
        None => doc! {"kind": kind, "label": label},
    }
}

/// Work on a record, or on an assembly order for it.
fn on(id: &str) -> Document {
    doc! {"$or": [{"subject.id": id}, {"subject.order.id": id}]}
}

/// A page translates a refusal by its type, "…/working-time-something-else-is-running".
fn problem(status: StatusCode, title: &str, detail: &str) -> Response {
    let code = title.to_lowercase().replace(' ', "-");
    let code = code.trim_start_matches("working-time-");
    Problem::new(status)
        .with_type(
            format!("https://notbs.org/problems/working-time-{code}"),
            title,
        )
        .with_detail(detail)
        .into_response()
}

/// A plain status, or a refusal the person can act on.
enum Refused {
    Status(StatusCode),
    Said(StatusCode, &'static str, &'static str),
}

impl From<StatusCode> for Refused {
    fn from(status: StatusCode) -> Self {
        Self::Status(status)
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        match self {
            Self::Status(status) => status.into_response(),
            Self::Said(status, title, detail) => problem(status, title, detail),
        }
    }
}

const INVALID: Refused = Refused::Said(
    StatusCode::UNPROCESSABLE_ENTITY,
    "Invalid working time",
    "Name a day up to today and between 1 minute and 24 hours; notes have at most 200 characters.",
);

const CHANGED: Refused = Refused::Said(
    StatusCode::CONFLICT,
    "Changed in the meantime",
    "This time was corrected in the meantime. Look at it again before changing it.",
);

type Reply<T = Json<Value>> = Result<T, Refused>;

struct Caller {
    store: Store,
    scope: Scope,
    name: Option<String>,
    now: OffsetDateTime,
}

/// The person, once the company uses working time and they may record theirs.
async fn caller(workspace: &Workspace, headers: &HeaderMap) -> Reply<Caller> {
    let named = workspace
        .auth
        .authorize_named(headers, RECORD)
        .map_err(crate::denial_status)?;
    let store = workspace.owners.time().ok_or(UNAVAILABLE)?.clone();
    if !store.used(named.scope).await? {
        return Err(Refused::Said(
            StatusCode::CONFLICT,
            "Working time is switched off",
            "This company does not record working time. An administrator can switch it on.",
        ));
    }
    Ok(Caller {
        store,
        scope: named.scope,
        name: named.actor_name,
        now: OffsetDateTime::now_utc(),
    })
}

fn said(text: Option<String>) -> Reply<Option<String>> {
    let Some(text) = text.map(|text| text.trim().to_owned()) else {
        return Ok(None);
    };
    if text.chars().count() > MAX_TEXT || text.chars().any(char::is_control) {
        return Err(INVALID);
    }
    Ok(Some(text).filter(|text| !text.is_empty()))
}

pub(super) fn date(day: &str) -> Option<Date> {
    let format = time::macros::format_description!("[year]-[month]-[day]");
    Date::parse(day, format)
        .ok()
        .filter(|date| date.to_string() == day)
}

/// The day of the person's work. Somebody east of us may already live in tomorrow.
fn worked_on(day: Option<String>, now: OffsetDateTime) -> Reply<String> {
    let Some(day) = day else {
        return Ok(nabs_company_day::day(now).to_string());
    };
    let tomorrow = now.date().next_day().ok_or(UNAVAILABLE)?;
    match date(&day) {
        // An older one is a year typed wrongly.
        Some(date) if date <= tomorrow && date.year() >= now.year() - 5 => Ok(day),
        _ => Err(INVALID),
    }
}

/// The record as its owner names it, read with the person's own rights.
pub(super) async fn resolve(
    owners: &Owners,
    mut named: Named,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Option<Subject>, StatusCode> {
    if let (None, Some(number)) = (named.id, &named.number) {
        named.id = numbered(owners, named.kind, number, scope, bearer).await?;
    }
    let (owner, path) = match (named.kind, named.id) {
        (SubjectKind::SalesOrder, Some(id)) => (Owner::Sales, format!("/v1/sales/orders/{id}")),
        (SubjectKind::AssemblyOrder, Some(id)) => (
            Owner::Manufacturing,
            format!("/v1/manufacturing/assembly-orders/{id}"),
        ),
        (SubjectKind::ServiceCase, Some(id)) => (
            Owner::Inventory,
            format!("/v1/inventory/service-cases/{id}"),
        ),
        (SubjectKind::Assembly, Some(id)) => (Owner::MasterData, format!("/v1/articles/{id}")),
        _ => return Ok(None),
    };
    let Some(found) = owners.get(owner, &path, scope, bearer).await? else {
        return Ok(None);
    };
    if named.kind == SubjectKind::Assembly && !built(owners, &found, scope, bearer).await? {
        return Ok(None);
    }
    let Some(mut subject) = recorded(named.kind, &found) else {
        return Ok(None);
    };
    if let (Some(step), Some(order)) = (named.step, named.id) {
        subject.step = step_of(owners, named.kind, order, step, scope, bearer).await?;
        if subject.step.is_none() {
            return Ok(None);
        }
    }
    Ok(Some(subject))
}

/// The step as Manufacturing calls it now; only a Sales order has work steps.
async fn step_of(
    owners: &Owners,
    kind: SubjectKind,
    order: Uuid,
    step: Uuid,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Option<Step>, StatusCode> {
    if kind != SubjectKind::SalesOrder {
        return Ok(None);
    }
    let path = format!("/v1/manufacturing/workload/orders/{order}/steps");
    let found = owners
        .get(Owner::Manufacturing, &path, scope, bearer)
        .await?;
    let id = step.to_string();
    Ok(found.and_then(|found| {
        let own = (found["steps"].as_array()?.iter()).find(|own| own["id"] == id)?;
        let title = own["title"].as_str()?.to_owned();
        Some(Step { id, title })
    }))
}

/// Whether the company assembles this article: it has a released bill of materials.
async fn built(
    owners: &Owners,
    article: &Value,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<bool, StatusCode> {
    let sku = article["sku"].as_str().ok_or(UNAVAILABLE)?;
    let path = format!("/v1/manufacturing/assemblable-articles?skus={sku}");
    let answer = owners
        .get(Owner::Manufacturing, &path, scope, bearer)
        .await?;
    Ok(answer.is_some_and(|answer| answer["items"][0]["assemblable"] == true))
}

/// The ID behind a record's number; its owner decides whether the person may see it.
async fn numbered(
    owners: &Owners,
    kind: SubjectKind,
    number: &str,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Option<Uuid>, StatusCode> {
    if number.is_empty()
        || !number
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Ok(None);
    }
    let (owner, path, key) = match kind {
        SubjectKind::SalesOrder => (
            Owner::Sales,
            "/v1/sales/order-directory/combined?order_number=",
            "/items/0/order/id",
        ),
        SubjectKind::AssemblyOrder => (
            Owner::Manufacturing,
            "/v1/manufacturing/assembly-orders?number=",
            "/items/0/id",
        ),
        SubjectKind::ServiceCase => (
            Owner::Inventory,
            "/v1/inventory/service-cases?number=",
            "/items/0/id",
        ),
        SubjectKind::Assembly => (Owner::MasterData, "/v1/articles:find-by-sku?sku=", "/id"),
        SubjectKind::Other => return Ok(None),
    };
    let page = match owners
        .get(owner, &format!("{path}{number}"), scope, bearer)
        .await
    {
        Err(StatusCode::FORBIDDEN) => None,
        page => page?,
    };
    Ok(page
        .as_ref()
        .and_then(|page| page.pointer(key)?.as_str())
        .and_then(|id| Uuid::try_parse(id).ok()))
}

/// What of an owner's record is kept with the working time.
pub(super) fn recorded(kind: SubjectKind, found: &Value) -> Option<Subject> {
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let short = |value: &Value| -> String {
        value
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(MAX_TEXT)
            .collect()
    };
    let (number, label, order) = match kind {
        SubjectKind::SalesOrder => (
            text(&found["order_number"])?,
            short(&found["customer"]["name"]),
            None,
        ),
        SubjectKind::AssemblyOrder => (
            text(&found["assembly_order_number"])?,
            short(&found["article_name"]),
            text(&found["sales_order_id"])
                .zip(text(&found["sales_order_number"]))
                .map(|(id, number)| Record { id, number }),
        ),
        SubjectKind::ServiceCase => (text(&found["number"])?, short(&found["problem"]), None),
        SubjectKind::Assembly => (text(&found["sku"])?, short(&found["name"]), None),
        SubjectKind::Other => return None,
    };
    Some(Subject {
        kind,
        id: Some(text(&found["id"])?),
        number: Some(number),
        label,
        order,
        step: None,
    })
}

async fn subject(
    workspace: &Workspace,
    headers: &HeaderMap,
    caller: &Caller,
    named: Named,
) -> Reply<Subject> {
    if named.kind == SubjectKind::Other {
        return Err(Refused::Said(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Name a record",
            "Working time belongs to an order, an assembly order, an own assembly or a service case.",
        ));
    }
    let bearer = super::tasks::bearer(headers)?;
    resolve(&workspace.owners, named, caller.scope, &bearer)
        .await?
        .ok_or(Refused::Said(
            StatusCode::NOT_FOUND,
            "Unknown record",
            "There is no such order, work step, assembly order, own assembly or service case.",
        ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    /// `all` or a person's ID; without it one's own.
    #[serde(default)]
    person: Option<String>,
}

/// The hours by work step, each step as its newest entry calls it.
fn by_step(entries: &[Entry]) -> Vec<Value> {
    let mut steps: Vec<(&Step, i64)> = Vec::new();
    for entry in entries {
        let Some(step) = &entry.subject.step else {
            continue;
        };
        let minutes = i64::from(entry.minutes.unwrap_or(0));
        match steps.iter_mut().find(|(own, _)| own.id == step.id) {
            Some((_, sum)) => *sum += minutes,
            None => steps.push((step, minutes)),
        }
    }
    (steps.into_iter())
        .map(|(step, minutes)| json!({"id": step.id, "title": step.title, "minutes": minutes}))
        .collect()
}

fn total(entries: &[Entry]) -> i64 {
    entries
        .iter()
        .filter_map(|entry| entry.minutes)
        .map(i64::from)
        .sum()
}

/// `GET /v1/workspace/working-time`: what runs now and the entries of some days.
async fn list(
    State(workspace): State<Arc<Workspace>>,
    Query(range): Query<Range>,
    headers: HeaderMap,
) -> Reply {
    let caller = caller(&workspace, &headers).await?;
    let today = nabs_company_day::day(caller.now);
    let to = match range.to {
        Some(day) => date(&day).ok_or(INVALID)?,
        None => today.next_day().ok_or(UNAVAILABLE)?,
    };
    let from = match range.from {
        Some(day) => date(&day).ok_or(INVALID)?,
        None => today - time::Duration::days(6),
    };
    if from > to || (to - from).whole_days() > MOST_DAYS {
        return Err(INVALID);
    }
    let own = person(caller.scope);
    let mut filter = own.clone();
    let others = range.person.is_some();
    if let Some(wanted) = range.person {
        workspace
            .auth
            .authorize(&headers, READ_ALL)
            .map_err(crate::denial_status)?;
        if wanted == "all" {
            filter.remove("person");
        } else {
            let id = Uuid::try_parse(&wanted).map_err(|_| INVALID)?;
            filter.insert("person", id.to_string());
        }
    }
    filter.insert(
        "day",
        doc! {"$gte": from.to_string(), "$lte": to.to_string()},
    );
    let mut entries = caller.store.find(filter).await?;
    let truncated = entries.len() > MOST_ENTRIES as usize;
    entries.truncate(MOST_ENTRIES as usize);
    let running = caller.store.running(caller.scope).await?;
    let favourites = caller.store.favourites(caller.scope).await?;
    Ok(Json(json!({
        "running": running.map(|running| running.view(caller.now)),
        "favourites": favourites,
        "items": entries.iter().map(|entry| entry.view(others)).collect::<Vec<_>>(),
        "minutes": total(&entries),
        "truncated": truncated,
    })))
}

/// What a command leaves: what runs now and the entry it ended, added or changed.
async fn left(caller: &Caller, entry: Option<&Entry>) -> Reply {
    let running = caller.store.running(caller.scope).await?;
    Ok(Json(json!({
        "running": running.map(|running| running.view(caller.now)),
        "entry": entry.map(|entry| entry.view(false)),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    id: Uuid,
    subject: Named,
    /// Already working on it for so long.
    #[serde(default)]
    minutes: Option<i32>,
    #[serde(default)]
    day: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

/// `POST /v1/workspace/working-time:start`: working on this from now on. What ran before ends.
async fn start(State(workspace): State<Arc<Workspace>>, request: Request) -> Reply {
    let headers = request.headers().clone();
    let caller = caller(&workspace, &headers).await?;
    let start: Start = crate::request_json(request).await?;
    let before = start.minutes.unwrap_or(0);
    if !(0..MOST_MINUTES).contains(&before) || start.id.is_nil() {
        return Err(INVALID);
    }
    let day = worked_on(start.day, caller.now)?;
    let note = said(start.note)?;
    let subject = subject(&workspace, &headers, &caller, start.subject).await?;
    if let Some(running) = caller.store.running(caller.scope).await?
        && (running.id == start.id.to_string() || running.subject == subject && before == 0)
    {
        return left(&caller, None).await;
    }
    let begun = caller.now - time::Duration::minutes(before.into());
    let next = Running {
        id: start.id.to_string(),
        person_name: caller.name.clone(),
        subject,
        day,
        started_at: stamp(begun)?,
        note,
        revision: 0,
    };
    let entry = caller
        .store
        .switch(caller.scope, Some(next), begun, None)
        .await?;
    left(&caller, entry.as_ref()).await
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stop {
    /// Ends only this work, not something begun since.
    #[serde(default)]
    id: Option<Uuid>,
}

/// `POST /v1/workspace/working-time:stop`: a break or the end of the day.
async fn stop(State(workspace): State<Arc<Workspace>>, request: Request) -> Reply {
    let headers = request.headers().clone();
    let caller = caller(&workspace, &headers).await?;
    let stop: Stop = if headers.contains_key(header::CONTENT_TYPE) {
        crate::request_json(request).await?
    } else {
        Stop::default()
    };
    let only = stop.id.map(|id| id.to_string());
    let entry = caller
        .store
        .switch(caller.scope, None, caller.now, only.as_deref())
        .await
        .map_err(|status| match status {
            StatusCode::CONFLICT => Refused::Said(
                status,
                "Something else is running",
                "Other work was begun in the meantime. Nothing was stopped.",
            ),
            status => status.into(),
        })?;
    left(&caller, entry.as_ref()).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Add {
    id: Uuid,
    subject: Named,
    minutes: i32,
    #[serde(default)]
    day: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

/// `POST /v1/workspace/working-time`: "three hours on it yesterday".
async fn add(
    State(workspace): State<Arc<Workspace>>,
    request: Request,
) -> Reply<(StatusCode, Json<Value>)> {
    let headers = request.headers().clone();
    let caller = caller(&workspace, &headers).await?;
    let add: Add = crate::request_json(request).await?;
    if !(1..=MOST_MINUTES).contains(&add.minutes) || add.id.is_nil() {
        return Err(INVALID);
    }
    let entry = Entry {
        id: add.id.to_string(),
        tenant: caller.scope.tenant.to_string(),
        organization: caller.scope.organization.to_string(),
        person: caller.scope.actor.to_string(),
        person_name: caller.name.clone(),
        subject: subject(&workspace, &headers, &caller, add.subject).await?,
        day: worked_on(add.day, caller.now)?,
        minutes: Some(add.minutes),
        started_at: None,
        ended_at: None,
        note: said(add.note)?,
        recorded_at: stamp(caller.now)?,
        revision: 0,
        changes: Vec::new(),
    };
    within_a_day(&caller, &entry).await?;
    caller.store.add(&entry).await?;
    Ok((StatusCode::CREATED, left(&caller, Some(&entry)).await?))
}

/// A day has 24 hours, however many entries it has.
async fn within_a_day(caller: &Caller, entry: &Entry) -> Reply<()> {
    let person = Uuid::try_parse(&entry.person).map_err(|_| UNAVAILABLE)?;
    let scope = Scope {
        actor: person,
        ..caller.scope
    };
    let day = caller.store.own(scope, &entry.day, &entry.day);
    let others = day.await?.into_iter().filter(|known| known.id != entry.id);
    let minutes = others.chain([entry.clone()]).filter_map(|one| one.minutes);
    if minutes.map(i64::from).sum::<i64>() <= i64::from(MOST_MINUTES) {
        return Ok(());
    }
    Err(Refused::Said(
        StatusCode::UNPROCESSABLE_ENTITY,
        "More than a day",
        "This day would have more than 24 hours. Check the day and the duration.",
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mark {
    subject: Named,
    favourite: bool,
}

/// `POST /v1/workspace/working-time:favourite`: keeps work at hand to record it with a click, or
/// no longer. What is no longer readable can still be taken off.
async fn favourite(State(workspace): State<Arc<Workspace>>, request: Request) -> Reply {
    let headers = request.headers().clone();
    let caller = caller(&workspace, &headers).await?;
    let mark: Mark = crate::request_json(request).await?;
    if mark.favourite {
        let subject = subject(&workspace, &headers, &caller, mark.subject).await?;
        if caller.store.favourites(caller.scope).await?.len() >= MOST_FAVOURITES {
            return Err(Refused::Said(
                StatusCode::CONFLICT,
                "Too many favourites",
                "Take one off the list first.",
            ));
        }
        caller.store.mark(caller.scope, &subject).await?;
    } else {
        let id = mark.subject.id.map(|id| id.to_string());
        let label = said(mark.subject.label)?;
        if id.is_some() == (mark.subject.kind == SubjectKind::Other)
            || id.is_none() && label.is_none()
        {
            return Err(INVALID);
        }
        let same = same(
            mark.subject.kind,
            id.as_deref(),
            label.as_deref().unwrap_or_default(),
            mark.subject.step.map(|step| step.to_string()).as_deref(),
        );
        caller.store.unmark(caller.scope, same).await?;
    }
    let favourites = caller.store.favourites(caller.scope).await?;
    Ok(Json(json!({"favourites": favourites})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Correction {
    #[serde(default)]
    subject: Option<Named>,
    /// How long it really was; 0 removes the entry.
    #[serde(default)]
    minutes: Option<i32>,
    #[serde(default)]
    day: Option<String>,
    #[serde(default)]
    note: Option<String>,
    /// The entry as the person saw it; refused when it was corrected since.
    #[serde(default)]
    expected_revision: Option<i32>,
}

/// The entry as it was read. One from before corrections were counted has no revision.
fn unchanged(filter: &mut Document, revision: i32) {
    let seen = if revision == 0 {
        doc! {"$in": [0, null]}
    } else {
        doc! {"$eq": revision}
    };
    filter.insert("revision", seen);
}

/// `POST /v1/workspace/working-time/{id}/correct`: the person's own entry, also the one running
/// now: its minutes then say how long it has been going on so far. Whoever may correct others
/// does so with their finished entries. An entry keeps what it said before.
async fn correct(
    State(workspace): State<Arc<Workspace>>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Reply {
    let headers = request.headers().clone();
    let caller = caller(&workspace, &headers).await?;
    let change: Correction = crate::request_json(request).await?;
    if change
        .minutes
        .is_some_and(|minutes| !(0..=MOST_MINUTES).contains(&minutes))
    {
        return Err(INVALID);
    }
    let day = match change.day {
        Some(day) => Some(worked_on(Some(day), caller.now)?),
        None => None,
    };
    let noted = change.note.is_some();
    let note = said(change.note)?;
    let subject = match change.subject {
        Some(named) => Some(subject(&workspace, &headers, &caller, named).await?),
        None => None,
    };
    let id = id.to_string();
    let store = &caller.store;
    let outdated = |revision| {
        change
            .expected_revision
            .is_some_and(|seen| seen != revision)
    };
    if let Some(mut running) = store
        .running(caller.scope)
        .await?
        .filter(|running| running.id == id)
    {
        if outdated(running.revision) {
            return Err(CHANGED);
        }
        let mut known = doc! {
            "_id": person(caller.scope), "id": &running.id, "started_at": &running.started_at,
        };
        unchanged(&mut known, running.revision);
        if change.minutes == Some(0) {
            let removed = bounded(store.running.delete_one(known))
                .await
                .map_err(unavailable)?;
            if removed.deleted_count == 0 {
                return Err(CHANGED);
            }
            return left(&caller, None).await;
        }
        running.revision += 1;
        if let Some(minutes) = change.minutes {
            running.started_at = stamp(caller.now - time::Duration::minutes(minutes.into()))?;
        }
        running.subject = subject.unwrap_or(running.subject);
        running.day = day.unwrap_or(running.day);
        if noted {
            running.note = note;
        }
        let key = person(caller.scope);
        let replaced = bounded(store.running.replace_one(known, &Current { key, running }))
            .await
            .map_err(unavailable)?;
        if replaced.matched_count == 0 {
            return Err(CHANGED);
        }
        return left(&caller, None).await;
    }
    let mut own = person(caller.scope);
    own.insert("_id", id);
    if (workspace.auth.authorize(&headers, CORRECT_ALL)).is_ok() {
        own.remove("person");
    }
    let Some(mut entry) = bounded(store.entries.find_one(own.clone()))
        .await
        .map_err(unavailable)?
    else {
        return Err(StatusCode::NOT_FOUND.into());
    };
    if outdated(entry.revision) {
        return Err(CHANGED);
    }
    unchanged(&mut own, entry.revision);
    // Somebody else's entry stays with no minutes, so that the person sees what became of it.
    let mine = entry.person == caller.scope.actor.to_string();
    if change.minutes == Some(0) && mine {
        let removed = bounded(store.entries.delete_one(own))
            .await
            .map_err(unavailable)?;
        if removed.deleted_count == 0 {
            return Err(CHANGED);
        }
        return left(&caller, None).await;
    }
    let before = (entry.day.clone(), entry.minutes);
    entry.keep(&caller)?;
    entry.revision += 1;
    if let Some(minutes) = change.minutes {
        entry.minutes = Some(minutes);
        entry.started_at = None;
        entry.ended_at = None;
    }
    entry.subject = subject.unwrap_or(entry.subject);
    entry.day = day.unwrap_or(entry.day);
    if noted {
        entry.note = note;
    }
    if entry.day != before.0 || entry.minutes > before.1 {
        within_a_day(&caller, &entry).await?;
    }
    let replaced = bounded(store.entries.replace_one(own, &entry))
        .await
        .map_err(unavailable)?;
    if replaced.matched_count == 0 {
        return Err(CHANGED);
    }
    left(&caller, Some(&entry)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Shown {
    #[serde(default)]
    entries: bool,
}

/// `GET /v1/workspace/working-time/records/{kind}/{id}`: the hours of a record. An order also
/// has those of its assembly orders. Who may read the record sees the sum; names need the
/// right to see everybody's working time, and so do the single entries.
async fn on_record(
    State(workspace): State<Arc<Workspace>>,
    Path((kind, id)): Path<(SubjectKind, Uuid)>,
    Query(shown): Query<Shown>,
    headers: HeaderMap,
) -> Reply {
    let caller = caller(&workspace, &headers).await?;
    let authorized = |permission| workspace.auth.authorize(&headers, permission);
    authorized(kind.read()).map_err(crate::denial_status)?;
    if kind == SubjectKind::Other {
        return Err(StatusCode::NOT_FOUND.into());
    }
    if shown.entries {
        authorized(READ_ALL).map_err(crate::denial_status)?;
    }
    let id = id.to_string();
    let entries = caller.store.on_record(caller.scope, &id).await?;
    let mut current = on(&id);
    current.insert("_id.tenant", caller.scope.tenant.to_string());
    current.insert("_id.organization", caller.scope.organization.to_string());
    let running: Vec<Current> = bounded(
        bounded(caller.store.running.find(current).limit(MOST_ENTRIES))
            .await
            .map_err(unavailable)?
            .try_collect(),
    )
    .await
    .map_err(unavailable)?;
    let own = caller.scope.actor.to_string();
    let mut view = json!({
        "minutes": total(&entries),
        "own_minutes": entries.iter().filter(|entry| entry.person == own)
            .filter_map(|entry| entry.minutes).map(i64::from).sum::<i64>(),
        "running": running.len(),
        "steps": by_step(&entries),
    });
    if authorized(READ_ALL).is_ok() {
        let mut people: BTreeMap<&str, (Option<&str>, i64)> = BTreeMap::new();
        for entry in &entries {
            let sum = people.entry(&entry.person).or_default();
            sum.0 = sum.0.or(entry.person_name.as_deref());
            sum.1 += i64::from(entry.minutes.unwrap_or(0));
        }
        view["people"] = people
            .into_iter()
            .map(|(id, (name, minutes))| json!({"id": id, "name": name, "minutes": minutes}))
            .collect();
    }
    if shown.entries {
        view["entries"] = entries.iter().map(|entry| entry.view(true)).collect();
    }
    Ok(Json(view))
}

pub(super) fn routes() -> Router<Arc<Workspace>> {
    Router::new()
        .route("/v1/workspace/working-time", get(list).post(add))
        .route("/v1/workspace/working-time:start", post(start))
        .route("/v1/workspace/working-time:stop", post(stop))
        .route("/v1/workspace/working-time:favourite", post(favourite))
        .route("/v1/workspace/working-time/{id}/correct", post(correct))
        .route(
            "/v1/workspace/working-time/records/{kind}/{id}",
            get(on_record),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> Scope {
        Scope {
            tenant: Uuid::from_u128(1),
            organization: Uuid::from_u128(2),
            actor: Uuid::from_u128(3),
        }
    }

    fn running() -> Running {
        Running {
            id: Uuid::from_u128(4).to_string(),
            person_name: Some("Lars Lager".into()),
            subject: Subject {
                kind: SubjectKind::Other,
                id: None,
                number: None,
                label: "Werkstatt".into(),
                order: None,
                step: None,
            },
            day: "2026-12-24".into(),
            started_at: "2026-12-24T08:00:00Z".into(),
            note: None,
            revision: 0,
        }
    }

    fn after(seconds: i64) -> Option<Entry> {
        let end = parsed("2026-12-24T08:00:00Z").unwrap() + time::Duration::seconds(seconds);
        running().ended(scope(), end).unwrap()
    }

    #[test]
    fn work_ends_with_whole_minutes_and_a_slip_leaves_nothing() {
        assert_eq!(after(-60), None);
        assert_eq!(after(20), None);
        assert_eq!(after(84 * 60 + 10).unwrap().minutes, Some(84));
        assert_eq!(
            after(3600).unwrap().ended_at.as_deref(),
            Some("2026-12-24T09:00:00Z")
        );
    }

    #[test]
    fn forgotten_work_waits_for_its_duration() {
        let entry = after(15 * 3600).unwrap();
        assert_eq!((entry.minutes, entry.ended_at), (None, None));
        assert_eq!(after(12 * 3600 - 60).unwrap().minutes, Some(719));
    }

    #[test]
    fn a_day_is_a_real_one_up_to_tomorrow() {
        let now = parsed("2026-12-24T23:30:00Z").unwrap();
        let on = |day: &str| worked_on(Some(day.into()), now).ok();
        assert_eq!(on("2026-12-25").as_deref(), Some("2026-12-25"));
        assert_eq!(on("2026-12-26"), None);
        assert_eq!(on("1900-01-01"), None);
        assert_eq!(on("2026-02-30"), None);
        assert_eq!(on("24.12.2026"), None);
    }

    #[test]
    fn the_hours_of_an_assembly_order_belong_to_its_sales_order() {
        let found = json!({
            "id": "a", "assembly_order_number": "AO-00000007", "article_name": "Packstation",
            "sales_order_id": "s", "sales_order_number": "SO-00000012",
        });
        let subject = recorded(SubjectKind::AssemblyOrder, &found).unwrap();
        assert_eq!(subject.order.unwrap().number, "SO-00000012");
        assert_eq!(subject.label, "Packstation");
        assert_eq!(recorded(SubjectKind::SalesOrder, &json!({"id": "s"})), None);
    }

    #[test]
    fn an_assembly_built_beforehand_goes_by_its_article() {
        let found = json!({"id": "a", "sku": "BG-4002", "name": "Antriebseinheit"});
        let subject = recorded(SubjectKind::Assembly, &found).unwrap();
        assert_eq!(subject.number.as_deref(), Some("BG-4002"));
        assert_eq!(
            (subject.label.as_str(), subject.order),
            ("Antriebseinheit", None)
        );
    }

    #[test]
    fn the_hours_of_a_step_add_up_under_its_newest_name() {
        let on = |step: Option<(&str, &str)>, minutes| {
            let mut entry = after(3600).unwrap();
            entry.subject.step = step.map(|(id, title)| Step {
                id: id.into(),
                title: title.into(),
            });
            entry.minutes = minutes;
            entry
        };
        let entries = [
            on(Some(("a", "Milling")), Some(90)),
            on(None, Some(30)),
            on(Some(("b", "Turning")), None),
            on(Some(("a", "Mill")), Some(60)),
        ];
        assert_eq!(
            json!(by_step(&entries)),
            json!([
                {"id": "a", "title": "Milling", "minutes": 150},
                {"id": "b", "title": "Turning", "minutes": 0},
            ])
        );
    }
}
