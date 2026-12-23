//! Service cases of delivered units: what is wrong, who looks after it and until when. A case
//! is open, in work or done; recording the work on the unit (see `changes`) closes it, so the
//! work is written down once and stays in the unit's life story.
use super::{SERIAL_NUMBERS, components, duplicate, instances::Instance, serial_number};
use crate::query::{Inventory, authorize, authorize_named};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use futures_util::TryStreamExt;
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, DateTime, Document, doc},
    error::Error,
    options::{IndexOptions, ReturnDocument},
};
use nabs_assistant_tools::{Column, ColumnType, Param, ParamType, Spec, Table, canonical};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{collections::HashMap, time::Duration};

const CASES: &str = "service_cases";
const SEQUENCES: &str = "service_case_sequences";
const READ: &str = "inventory.instance.read";
const WRITE: &str = "inventory.instance.change";
const INVALID: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;
const CONFLICT: StatusCode = StatusCode::CONFLICT;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const DB_TIME: Duration = Duration::from_secs(8);
const PAGE: i64 = 50;
const MOST_DUE: i64 = 200;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CaseState {
    #[default]
    Open,
    InWork,
    Done,
}

/// What kind of work a case asks for. While a commissioning case is open, the unit is being
/// commissioned; it is closed by the customer's acceptance, from which the warranty runs.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CaseKind {
    #[default]
    Fault,
    Commissioning,
}

/// What a person states about a case; everything but the problem can follow later.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
struct Facts {
    problem: String,
    /// Who reported it, for example the customer's contact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    contact: Option<String>,
    /// Who looks after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assignee: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    due_on: Option<String>,
}

impl Facts {
    fn checked(self) -> Option<Self> {
        let name = |value: Option<String>| match value.map(|value| value.trim().to_owned()) {
            Some(value) if value.is_empty() => Some(None),
            Some(value) if value.chars().count() > 120 || value.chars().any(char::is_control) => {
                None
            }
            value => Some(value),
        };
        let problem = self.problem.trim().to_owned();
        let plain = !problem.is_empty()
            && problem.chars().count() <= 500
            && !problem.chars().any(char::is_control);
        (plain
            && self
                .due_on
                .as_deref()
                .is_none_or(crate::consumer::valid_date))
        .then_some(())?;
        Some(Self {
            problem,
            contact: name(self.contact)?,
            assignee: name(self.assignee)?,
            due_on: self.due_on,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ServiceCase {
    id: String,
    number: String,
    revision: u32,
    #[serde(default)]
    kind: CaseKind,
    state: CaseState,
    instance_id: String,
    serial_number: String,
    sku: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    customer_id: Option<String>,
    #[serde(flatten)]
    facts: Facts,
    /// The received mail the case came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mail_id: Option<String>,
    created_at: String,
    created_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_by_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    done_at: Option<String>,
    /// The entry in the unit's history that closed the case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_revision: Option<u32>,
}

#[derive(Deserialize, Serialize)]
struct Stored {
    tenant: String,
    organization: String,
    case: ServiceCase,
}

fn cases(db: &Database) -> Collection<Stored> {
    db.collection(CASES)
}

pub(super) async fn indexes(db: &Database) -> Result<(), Error> {
    let keys = |keys: Document, unique: bool| {
        IndexModel::builder()
            .keys(keys)
            .options(IndexOptions::builder().unique(unique).build())
            .build()
    };
    cases(db)
        .create_indexes([
            keys(doc! {"tenant": 1, "organization": 1, "case.id": 1}, true),
            keys(
                doc! {"tenant": 1, "organization": 1, "case.number": 1},
                true,
            ),
            keys(
                doc! {"tenant": 1, "organization": 1, "case.instance_id": 1},
                false,
            ),
            keys(
                doc! {"tenant": 1, "organization": 1, "case.state": 1, "case.number": -1},
                false,
            ),
        ])
        .await?;
    Ok(())
}

pub(super) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    router
        .route(
            "/v1/inventory/service-cases",
            get(list)
                .post(create)
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route(
            "/v1/inventory/service-cases/{case_id}",
            get(one).put(change).layer(DefaultBodyLimit::max(8 * 1024)),
        )
}

fn scoped(scope: Scope) -> Document {
    doc! {"tenant": scope.tenant.to_string(), "organization": scope.organization.to_string()}
}

fn by_id(scope: Scope, id: &str) -> Document {
    let mut filter = scoped(scope);
    filter.insert("case.id", id);
    filter
}

fn now() -> Result<String, StatusCode> {
    DateTime::now()
        .try_to_rfc3339_string()
        .map_err(|_| UNAVAILABLE)
}

/// A person who may write cases also sees them.
fn writer(state: &Inventory, headers: &HeaderMap) -> Result<(Scope, Option<String>), StatusCode> {
    let (scope, name) = authorize_named(&state.auth, headers, WRITE)?;
    authorize(&state.auth, headers, READ)?;
    if scope.actor.is_nil() {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok((scope, name))
}

async fn bounded<T>(work: impl Future<Output = Result<T, StatusCode>>) -> Result<T, StatusCode> {
    tokio::time::timeout(DB_TIME, work)
        .await
        .map_err(|_| UNAVAILABLE)?
}

async fn find(db: &Database, scope: Scope, id: &str) -> Result<Option<ServiceCase>, StatusCode> {
    Ok(cases(db)
        .find_one(by_id(scope, id))
        .await
        .map_err(|_| UNAVAILABLE)?
        .map(|stored| stored.case))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Listing {
    #[serde(default)]
    instance_id: Option<String>,
    #[serde(default)]
    customer_id: Option<String>,
    /// `open` is everything not done yet.
    #[serde(default)]
    state: Option<Wanted>,
    /// Without it the newest case comes first.
    #[serde(default)]
    order: Option<Order>,
    #[serde(default)]
    number: Option<String>,
    /// The number of the last case read.
    #[serde(default)]
    after: Option<String>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Wanted {
    Open,
    Done,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Order {
    /// The most urgent first, cases without a date last.
    Due,
}

#[derive(Serialize)]
struct Page {
    items: Vec<ServiceCase>,
    next_after: Option<String>,
}

fn case_number(value: &str) -> bool {
    value
        .strip_prefix("SF-")
        .is_some_and(|digits| digits.len() == 8 && digits.bytes().all(|b| b.is_ascii_digit()))
}

async fn list(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Query(query): Query<Listing>,
) -> Result<Json<Page>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let mut filter = scoped(scope);
    for (field, id) in [
        ("case.instance_id", &query.instance_id),
        ("case.customer_id", &query.customer_id),
    ] {
        if let Some(id) = id {
            canonical(id).ok_or(StatusCode::BAD_REQUEST)?;
            filter.insert(field, id);
        }
    }
    match query.state {
        Some(Wanted::Open) => filter.insert("case.state", doc! {"$in": ["open", "in_work"]}),
        Some(Wanted::Done) => filter.insert("case.state", "done"),
        None => None,
    };
    let numbers = [&query.number, &query.after];
    if numbers.into_iter().flatten().any(|n| !case_number(n)) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some(Order::Due) = query.order {
        if numbers.iter().any(|number| number.is_some()) {
            return Err(StatusCode::BAD_REQUEST);
        }
        let items = bounded(by_due(&state.db, filter)).await?;
        return Ok(Json(Page {
            items,
            next_after: None,
        }));
    }
    match (&query.number, &query.after) {
        (Some(number), None) => filter.insert("case.number", number),
        (None, Some(after)) => filter.insert("case.number", doc! {"$lt": after}),
        (None, None) => None,
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    bounded(async {
        let found: Vec<Stored> = cases(&state.db)
            .find(filter)
            .sort(doc! {"case.number": -1})
            .limit(PAGE + 1)
            .await
            .map_err(|_| UNAVAILABLE)?
            .try_collect()
            .await
            .map_err(|_| UNAVAILABLE)?;
        let more = found.len() > PAGE as usize;
        let items: Vec<_> = found
            .into_iter()
            .take(PAGE as usize)
            .map(|stored| stored.case)
            .collect();
        let next_after = items
            .last()
            .filter(|_| more)
            .map(|case| case.number.clone());
        Ok(Json(Page { items, next_after }))
    })
    .await
}

async fn by_due(db: &Database, filter: Document) -> Result<Vec<ServiceCase>, StatusCode> {
    let found: Vec<Document> = cases(db)
        .aggregate([
            doc! {"$match": filter},
            doc! {"$set": {"due": {"$ifNull": ["$case.due_on", "9999"]}}},
            doc! {"$sort": {"due": 1, "case.number": 1}},
            doc! {"$limit": MOST_DUE},
        ])
        .await
        .map_err(|_| UNAVAILABLE)?
        .try_collect()
        .await
        .map_err(|_| UNAVAILABLE)?;
    found
        .into_iter()
        .map(|row| bson::from_document::<Stored>(row).map(|stored| stored.case))
        .collect::<Result<_, _>>()
        .map_err(|_| UNAVAILABLE)
}

async fn one(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ServiceCase>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    canonical(&id).ok_or(StatusCode::BAD_REQUEST)?;
    bounded(find(&state.db, scope, &id))
        .await?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

#[derive(Deserialize)]
struct Create {
    id: String,
    instance_id: String,
    #[serde(default)]
    kind: CaseKind,
    #[serde(default)]
    mail_id: Option<String>,
    #[serde(flatten)]
    facts: Facts,
}

async fn next_number(db: &Database, scope: Scope) -> Result<String, StatusCode> {
    let sequence = db
        .collection::<Document>(SEQUENCES)
        .find_one_and_update(
            doc! {"_id": crate::preview::scoped(scope.tenant, scope.organization)},
            doc! {"$inc": {"last": 1_i64}},
        )
        .upsert(true)
        .return_document(ReturnDocument::After)
        .await
        .map_err(|_| UNAVAILABLE)?
        .ok_or(UNAVAILABLE)?;
    let last = sequence.get_i64("last").map_err(|_| UNAVAILABLE)?;
    Ok(format!("SF-{last:08}"))
}

/// The same request again answers with the case it created.
fn replayed(case: ServiceCase, command: &Create) -> Result<ServiceCase, StatusCode> {
    (case.instance_id == command.instance_id
        && case.kind == command.kind
        && case.mail_id == command.mail_id
        && (case.revision > 1 || case.facts == command.facts))
        .then_some(case)
        .ok_or(CONFLICT)
}

async fn create(
    State(state): State<Inventory>,
    headers: HeaderMap,
    body: Result<Json<Create>, JsonRejection>,
) -> Result<(StatusCode, Json<ServiceCase>), StatusCode> {
    let (scope, name) = writer(&state, &headers)?;
    let Json(mut command) = body.map_err(|e| e.status())?;
    let ids = [
        Some(&command.id),
        Some(&command.instance_id),
        command.mail_id.as_ref(),
    ];
    if ids.into_iter().flatten().any(|id| canonical(id).is_none()) {
        return Err(INVALID);
    }
    command.facts = command.facts.checked().ok_or(INVALID)?;
    let db = &state.db;
    bounded(async {
        if let Some(case) = find(db, scope, &command.id).await? {
            return Ok((StatusCode::OK, Json(replayed(case, &command)?)));
        }
        let unit = db
            .collection::<Instance>(SERIAL_NUMBERS)
            .find_one(components::filter(scope, &command.instance_id))
            .await
            .map_err(|_| UNAVAILABLE)?
            .ok_or(StatusCode::NOT_FOUND)?;
        let (sku, number) = unit.names();
        let case = ServiceCase {
            id: command.id.clone(),
            number: next_number(db, scope).await?,
            revision: 1,
            kind: command.kind,
            state: CaseState::Open,
            instance_id: command.instance_id.clone(),
            serial_number: serial_number(number).ok_or(UNAVAILABLE)?,
            sku: sku.to_owned(),
            article_id: unit
                .article_version
                .as_ref()
                .map(|version| version.article_id.to_string()),
            customer_id: unit.customer_id.clone(),
            facts: command.facts.clone(),
            mail_id: command.mail_id.clone(),
            created_at: now()?,
            created_by: scope.actor.to_string(),
            created_by_name: name,
            done_at: None,
            work_revision: None,
        };
        let stored = Stored {
            tenant: scope.tenant.to_string(),
            organization: scope.organization.to_string(),
            case,
        };
        match cases(db).insert_one(&stored).await {
            Ok(_) => Ok((StatusCode::CREATED, Json(stored.case))),
            Err(error) if duplicate(&error) => {
                let case = find(db, scope, &command.id).await?.ok_or(CONFLICT)?;
                Ok((StatusCode::OK, Json(replayed(case, &command)?)))
            }
            Err(_) => Err(UNAVAILABLE),
        }
    })
    .await
}

#[derive(Deserialize)]
struct Change {
    expected_revision: u32,
    state: CaseState,
    #[serde(flatten)]
    facts: Facts,
}

/// Replaces what is known about a case that is not done. Done comes only from recorded work.
async fn change(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<Change>, JsonRejection>,
) -> Result<Json<ServiceCase>, StatusCode> {
    let (scope, _) = writer(&state, &headers)?;
    canonical(&id).ok_or(StatusCode::BAD_REQUEST)?;
    let Json(command) = body.map_err(|e| e.status())?;
    let facts = command.facts.checked().ok_or(INVALID)?;
    if command.state == CaseState::Done {
        return Err(INVALID);
    }
    bounded(async {
        let mut case = find(&state.db, scope, &id)
            .await?
            .ok_or(StatusCode::NOT_FOUND)?;
        if case.state == CaseState::Done {
            return Err(CONFLICT);
        }
        let same = case.state == command.state && case.facts == facts;
        if case.revision != command.expected_revision {
            // The answer to the same change got lost: it is already applied.
            return (same && case.revision == command.expected_revision.saturating_add(1))
                .then_some(Json(case))
                .ok_or(CONFLICT);
        }
        if same {
            return Ok(Json(case));
        }
        case.revision += 1;
        case.state = command.state;
        case.facts = facts;
        let mut filter = by_id(scope, &id);
        filter.insert("case.revision", i64::from(command.expected_revision));
        let stored = Stored {
            tenant: scope.tenant.to_string(),
            organization: scope.organization.to_string(),
            case,
        };
        let written = cases(&state.db)
            .replace_one(filter, &stored)
            .await
            .map_err(|_| UNAVAILABLE)?;
        (written.matched_count == 1)
            .then_some(Json(stored.case))
            .ok_or(CONFLICT)
    })
    .await
}

/// The recorded work that closes a case.
pub(super) struct Work<'a> {
    pub revision: u32,
    pub at: &'a str,
    pub day: &'a str,
    pub accepted: bool,
}

/// Closes a case of this unit with the recorded work, in the same transaction. A commissioning is
/// closed only by an acceptance, whose day the unit keeps. `false` when it is not an open case of
/// the unit that this work can close.
pub(super) async fn close(
    session: &mut ClientSession,
    db: &Database,
    scope: Scope,
    (case, instance): (&str, &str),
    work: Work<'_>,
) -> Result<bool, Error> {
    let mut filter = by_id(scope, case);
    filter.insert("case.instance_id", instance);
    filter.insert("case.state", doc! {"$ne": "done"});
    let commissioning = if work.accepted { "$eq" } else { "$ne" };
    filter.insert("case.kind", doc! {commissioning: "commissioning"});
    let closed = cases(db)
        .find_one_and_update(
            filter,
            doc! {
                "$set": {"case.state": "done", "case.done_at": work.at, "case.work_revision": i64::from(work.revision)},
                "$inc": {"case.revision": 1_i64},
            },
        )
        .session(&mut *session)
        .await?;
    if closed.is_none() {
        return Ok(false);
    }
    if work.accepted {
        db.collection::<Document>(SERIAL_NUMBERS)
            .update_one(
                components::filter(scope, instance),
                doc! {"$set": {"service.acceptedOn": work.day}},
            )
            .session(session)
            .await?;
    }
    Ok(true)
}

/// The units that are being commissioned.
pub(super) async fn commissioning(db: &Database, scope: Scope) -> Result<Vec<String>, Error> {
    let mut filter = scoped(scope);
    filter.insert("case.kind", "commissioning");
    filter.insert("case.state", doc! {"$in": ["open", "in_work"]});
    let units = cases(db).distinct("case.instance_id", filter).await?;
    Ok(units
        .iter()
        .filter_map(|id| id.as_str().map(str::to_owned))
        .collect())
}

/// How many cases are not done yet, per unit.
pub(super) async fn open_per_unit(
    db: &Database,
    scope: Scope,
    units: &[&str],
) -> Result<HashMap<String, u64>, Error> {
    let mut filter = scoped(scope);
    filter.insert("case.instance_id", doc! {"$in": units});
    filter.insert("case.state", doc! {"$in": ["open", "in_work"]});
    let mut cursor = db
        .collection::<Document>(CASES)
        .aggregate([
            doc! {"$match": filter},
            doc! {"$group": {"_id": "$case.instance_id", "open": {"$sum": 1_i64}}},
        ])
        .await?;
    let mut open = HashMap::new();
    while let Some(row) = cursor.try_next().await? {
        let count = row.get_i64("open").map_err(Error::custom)?;
        open.insert(
            row.get_str("_id").map_err(Error::custom)?.to_owned(),
            u64::try_from(count).map_err(Error::custom)?,
        );
    }
    Ok(open)
}

pub(crate) const TOOL: &str = "service_cases";

pub(crate) fn spec() -> Spec {
    Spec {
        name: TOOL.into(),
        description: "Service cases (Servicefälle) of delivered products, faults and commissioning (Inbetriebnahme): whose product it is, what is wrong, who looks after it and until when, and for a case that is done the work that closed it. By number such as SF-00000001, serial number, customer, kind or state; without a state open and done ones.".into(),
        permission: READ.into(),
        kind: "service_case".into(),
        parameters: vec![
            Param::new("number", ParamType::Text, "Case number, SF- and eight digits").maximum(11),
            Param::new("serial_number", ParamType::Text, "Serial number of the product").maximum(64),
            Param::new("customer_id", ParamType::Id, "Customer"),
            Param::new("kind", ParamType::Choice, "Faults or commissioning")
                .choices(&["fault", "commissioning"]),
            Param::new("state", ParamType::Choice, "open is everything not done yet")
                .choices(&["open", "done"]),
        ],
        columns: vec![
            Column::new("number", "Service case", ColumnType::Text),
            Column::new("kind", "Kind", ColumnType::Text),
            Column::new("state", "Status", ColumnType::Text),
            Column::new("serial_number", "Serial number", ColumnType::Text),
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("problem", "Problem", ColumnType::Text),
            Column::new("contact", "Reported by", ColumnType::Text),
            Column::new("assignee", "Looked after by", ColumnType::Text),
            Column::new("due_on", "Due", ColumnType::Date),
            Column::new("work", "Work done", ColumnType::Text),
            Column::new("done_on", "Done on", ColumnType::Date),
            Column::new("customer_id", "Customer ID", ColumnType::Id),
            Column::new("instance_id", "Instance ID", ColumnType::Id),
        ],
    }
}

/// The cases a question names, newest first, each with the work that closed it.
pub(crate) async fn read(
    db: &Database,
    scope: Scope,
    spec: &Spec,
    args: Map<String, Value>,
) -> Result<Table, Error> {
    let mut filter = scoped(scope);
    for (param, field) in [
        ("number", "case.number"),
        ("serial_number", "case.serial_number"),
        ("customer_id", "case.customer_id"),
        ("kind", "case.kind"),
    ] {
        if let Some(value) = args.get(param).and_then(Value::as_str) {
            filter.insert(field, value);
        }
    }
    match args.get("state").and_then(Value::as_str) {
        Some("open") => filter.insert("case.state", doc! {"$in": ["open", "in_work"]}),
        Some("done") => filter.insert("case.state", "done"),
        _ => None,
    };
    let total = cases(db).count_documents(filter.clone()).await?;
    let found: Vec<Stored> = cases(db)
        .find(filter)
        .sort(doc! {"case.number": -1})
        .limit(PAGE)
        .await?
        .try_collect()
        .await?;
    let done: Vec<(&str, u32)> = found
        .iter()
        .filter_map(|stored| Some((stored.case.instance_id.as_str(), stored.case.work_revision?)))
        .collect();
    let work = super::changes::work(db, scope, &done).await?;
    let rows = found
        .iter()
        .map(|stored| {
            let case = &stored.case;
            let state = match case.state {
                CaseState::Open => "open",
                CaseState::InWork => "in work",
                CaseState::Done => "done",
            };
            let mut row = Map::new();
            let mut set = |key: &str, value: Option<&str>| {
                if let Some(value) = value {
                    row.insert(key.into(), value.into());
                }
            };
            set("number", Some(&case.number));
            set(
                "kind",
                Some(match case.kind {
                    CaseKind::Fault => "fault",
                    CaseKind::Commissioning => "commissioning",
                }),
            );
            set("state", Some(state));
            set("serial_number", Some(&case.serial_number));
            set("sku", Some(&case.sku));
            set("problem", Some(&case.facts.problem));
            set("contact", case.facts.contact.as_deref());
            let open = case.state != CaseState::Done;
            set(
                "assignee",
                case.facts
                    .assignee
                    .as_deref()
                    .or(open.then_some("nobody yet")),
            );
            set("due_on", case.facts.due_on.as_deref());
            set("customer_id", case.customer_id.as_deref());
            set("instance_id", Some(&case.instance_id));
            if let Some((reason, day)) = case
                .work_revision
                .and_then(|revision| work.get(&(case.instance_id.clone(), revision)))
            {
                set("work", Some(reason));
                set("done_on", Some(day));
            }
            row
        })
        .collect();
    Ok(Table::new(spec, args, rows, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn facts(value: serde_json::Value) -> Option<Facts> {
        serde_json::from_value::<Facts>(value).unwrap().checked()
    }

    #[test]
    fn a_case_needs_only_what_is_wrong() {
        let least = facts(json!({"problem": " Belt stops ", "contact": " "})).unwrap();
        assert_eq!(
            (least.problem.as_str(), least.contact),
            ("Belt stops", None)
        );
        assert!(facts(json!({"problem": "Belt stops", "due_on": "2026-12-23"})).is_some());
        for bad in [
            json!({"problem": " "}),
            json!({"problem": "x".repeat(501)}),
            json!({"problem": "Belt", "due_on": "23.12.2026"}),
            json!({"problem": "Belt", "assignee": "x".repeat(121)}),
        ] {
            assert!(facts(bad.clone()).is_none(), "{bad}");
        }
        assert!(case_number("SF-00000012") && !case_number("SF-12") && !case_number("SO-00000012"));
    }
}
