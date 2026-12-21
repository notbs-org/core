//! "Meine Aufgaben": open work derived from the records, by area (role). A person can take an
//! item over; it stays visible to the area. Absent people's items are open in the area again.
//! With one active person in an area, everything open there is simply theirs (#826).
mod arrange;
pub(super) mod notices;
mod sources;
mod store;
#[cfg(test)]
mod tests;
pub(super) mod today;

use super::Workspace;
use crate::access::{Access, MANAGE};
use arrange::{Company, Open, Sections};
use axum::{
    Json,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use nabs_identity::Scope;
use nabs_record_file::task::TakenOver;
use serde::Deserialize;
use serde_json::{Value, json};
use sources::{Failed, Now, SOURCES};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use time::{Date, Month, OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use store::Absent;
pub(super) use store::Store;

/// Take-overs and absences (Registry's database) and the company's users and roles.
#[derive(Default)]
pub(super) struct Tasks {
    pub(super) store: Option<Store>,
    pub(super) access: Option<Arc<Access>>,
}

fn now() -> Result<Now, StatusCode> {
    let at = OffsetDateTime::now_utc();
    let today = at.date();
    Ok(Now {
        today: today.to_string(),
        soon: (today + time::Duration::days(2)).to_string(),
        at: at
            .format(&Rfc3339)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
    })
}

fn bearer(headers: &HeaderMap) -> Result<HeaderValue, StatusCode> {
    let mut bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?
        .clone();
    bearer.set_sensitive(true);
    Ok(bearer)
}

/// A workspace slot: a burst of parallel sessions waits briefly instead of getting an empty
/// task list (429) while assistant questions hold the slots.
pub(super) async fn slot(
    workspace: &Workspace,
) -> Result<tokio::sync::SemaphorePermit<'_>, StatusCode> {
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        workspace.requests.acquire(),
    )
    .await
    .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

fn may(workspace: &Workspace, headers: &HeaderMap, permission: &str) -> bool {
    workspace.auth.authorize(headers, permission).is_ok()
}

/// Everything the caller's task list is made of.
struct Collected {
    scope: Scope,
    sections: Sections,
    incomplete: Vec<&'static str>,
    /// Kinds whose list covered the whole company, with the ids open now.
    complete: Vec<&'static str>,
    open_ids: Vec<String>,
    absent: BTreeMap<Uuid, Absent>,
    /// Every take-over of the company, also of absent people.
    taken: BTreeMap<String, TakenOver>,
    /// Blocked orders also told to sales (notifications only).
    blocked_for_sales: Vec<nabs_record_file::task::WorkItem>,
    /// What happened in the caller's areas, not done by them (notifications only).
    events: Vec<sources::Event>,
    company: Option<Company>,
}

async fn company(tasks: &Tasks, scope: Scope) -> Result<Option<Company>, StatusCode> {
    let Some(access) = &tasks.access else {
        return Ok(None);
    };
    let unavailable = |_| StatusCode::SERVICE_UNAVAILABLE;
    let members = access.members(scope).await.map_err(unavailable)?;
    // Users are not managed here yet (the identity policy's principals): no areas to share.
    if !members.iter().any(|member| member.subject == scope.actor) {
        return Ok(None);
    }
    let roles = access.roles(scope).await.map_err(unavailable)?;
    Ok(Some(Company { roles, members }))
}

/// The open items of every source the caller may read, before they are sorted into areas.
struct Gathered {
    scope: Scope,
    open: Vec<Open>,
    incomplete: Vec<&'static str>,
    complete: Vec<&'static str>,
    events: Vec<sources::Event>,
    company: Option<Company>,
    absent: BTreeMap<Uuid, Absent>,
    taken: BTreeMap<String, TakenOver>,
}

/// Reads the sources. `overview`: every source the caller may read, also where they do not do
/// the step themselves (the Today views); otherwise only sources with a step of theirs.
async fn gather(
    workspace: &Workspace,
    headers: &HeaderMap,
    overview: bool,
) -> Result<Gathered, StatusCode> {
    let scope = crate::preferences::membership(&workspace.auth, headers)?;
    let bearer = bearer(headers)?;
    let now = now()?;
    let tasks = &workspace.tasks;
    let wanted: Vec<&sources::Source> = SOURCES
        .iter()
        .filter(|source| {
            may(workspace, headers, source.read)
                && (overview
                    || source
                        .kinds
                        .iter()
                        .any(|kind| may(workspace, headers, kind.act)))
        })
        .collect();
    let reads = futures_util::future::join_all(
        wanted
            .iter()
            .map(|source| sources::read_source(source, &workspace.owners, scope, &bearer, &now)),
    );
    let (reads, company, taken, absent) = tokio::join!(
        reads,
        company(tasks, scope),
        async {
            match &tasks.store {
                Some(store) => store.taken(scope).await.map(Some),
                None => Ok(None),
            }
        },
        async {
            match &tasks.store {
                Some(store) => store.absent(scope, &now.today).await,
                None => Ok(BTreeMap::new()),
            }
        },
    );
    let unavailable = |_| StatusCode::SERVICE_UNAVAILABLE;
    let (company, absent) = (company?, absent.map_err(unavailable)?);
    let taken: BTreeMap<String, TakenOver> = taken
        .map_err(unavailable)?
        .unwrap_or_default()
        .into_iter()
        .map(|taken| (taken.task, taken.taken_over_by))
        .collect();
    let mut open: Vec<Open> = Vec::new();
    let mut incomplete = Vec::new();
    let mut complete = Vec::new();
    let mut events = Vec::new();
    for (source, read) in wanted.iter().zip(reads) {
        match read {
            Ok(found) => {
                if found.complete && !found.partial {
                    complete.extend(source.kinds.iter().map(|kind| kind.id));
                }
                if found.partial {
                    incomplete.push(source.name);
                }
                open.extend(found.open);
                events.extend(found.events);
            }
            Err(Failed::Unauthorized) => return Err(StatusCode::UNAUTHORIZED),
            Err(Failed::Denied) => {}
            Err(Failed::Unavailable) => incomplete.push(source.name),
        }
    }
    for (id, summary) in workspace.proposals.pending(scope) {
        open.push(sources::proposal(id, &summary, &now));
    }
    if let Ok(page) = sources::read(
        &workspace.owners,
        crate::workspace::owner::Owner::Documents,
        "/v1/documents/assistant/requests?open=true&limit=20",
        scope,
        &bearer,
    )
    .await
    {
        open.extend(sources::assistant_requests(&page, &now));
    }
    Ok(Gathered {
        scope,
        open,
        incomplete,
        complete,
        events,
        company,
        absent,
        taken,
    })
}

async fn collect(
    workspace: &Workspace,
    headers: &HeaderMap,
    notices: bool,
) -> Result<Collected, StatusCode> {
    let Gathered {
        scope,
        mut open,
        incomplete,
        complete,
        events,
        company,
        absent,
        taken,
    } = gather(workspace, headers, false).await?;
    let open_ids = open.iter().map(|open| open.item.id.clone()).collect();
    let away: BTreeSet<Uuid> = absent.keys().copied().collect();
    // A blocked order is purchasing's step; sales hears of it too.
    let blocked_for_sales = if notices && may(workspace, headers, notices::SALES_ACT) {
        open.iter()
            .filter(|open| open.item.kind == sources::ORDER_BLOCKED.id)
            .filter(|_| {
                company.as_ref().is_none_or(|company| {
                    arrange::in_area(company, "sales", notices::SALES_ACT, scope.actor, &away)
                })
            })
            .map(|open| open.item.clone())
            .collect()
    } else {
        Vec::new()
    };
    // Only the steps this person may do are their work (their own proposals always are).
    let mut acts: BTreeMap<&str, bool> = BTreeMap::new();
    open.retain(|open| {
        open.act.is_empty()
            || *acts
                .entry(open.act)
                .or_insert_with(|| may(workspace, headers, open.act))
    });
    // The inbox tells the area of an event, never the person who did it.
    let events = if notices {
        events
            .into_iter()
            .filter(|event| event.by.as_deref() != Some(scope.actor.to_string().as_str()))
            .filter(|event| {
                company.as_ref().is_none_or(|company| {
                    arrange::in_area(company, event.area, event.act, scope.actor, &away)
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    let sections = arrange::arrange(scope.actor, company.as_ref(), open, &taken, &away);
    Ok(Collected {
        scope,
        sections,
        incomplete,
        complete,
        open_ids,
        absent,
        taken,
        blocked_for_sales,
        events,
        company,
    })
}

fn absence(absent: &BTreeMap<Uuid, Absent>, person: Uuid) -> Value {
    match absent.get(&person) {
        Some(absent) => json!({"absent": true, "until": absent.until}),
        None => json!({"absent": false, "until": null}),
    }
}

/// `GET /v1/workspace/tasks`
pub(super) async fn list(
    State(workspace): State<Arc<Workspace>>,
    request: Request,
) -> Result<Json<Value>, StatusCode> {
    let _slot = slot(&workspace).await?;
    if request.uri().query().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let collected = collect(&workspace, request.headers(), false).await?;
    let sections = &collected.sections;
    let shared = [&sections.mine, &sections.unowned, &sections.others]
        .iter()
        .any(|section| section.iter().any(|shown| shown.shared));
    Ok(Json(json!({
        "mine": sections.mine,
        "unowned": sections.unowned,
        "others": sections.others,
        "shared": shared,
        "me": absence(&collected.absent, collected.scope.actor),
        "incomplete": collected.incomplete,
    })))
}

/// `<kind>:<canonical uuid>` of a known kind.
fn item_id(id: &str) -> Result<(&'static sources::Kind, Uuid), StatusCode> {
    let (kind, record) = id.split_once(':').ok_or(StatusCode::NOT_FOUND)?;
    let kind = sources::kind(kind).ok_or(StatusCode::NOT_FOUND)?;
    let record = Uuid::try_parse(record)
        .ok()
        .filter(|uuid| !uuid.is_nil() && uuid.to_string() == record)
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok((kind, record))
}

fn problem(status: StatusCode, title: &str, detail: &str) -> Response {
    nabs_owner_http::problem::Problem::new(status)
        .with_type("https://notbs.org/problems/workspace-task", title)
        .with_detail(detail)
        .into_response()
}

/// `POST /v1/workspace/tasks/{id}/take-over`: the caller does this item now. Anyone of the
/// area may take it over, also from a colleague; it stays visible to the whole area.
pub(super) async fn take_over(
    State(workspace): State<Arc<Workspace>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let (kind, _) = item_id(&id)?;
    let store = workspace
        .tasks
        .store
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let _slot = workspace
        .requests
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let mut collected = collect(&workspace, &headers, false).await?;
    let sections = &mut collected.sections;
    let Some(shown) = [
        &mut sections.mine,
        &mut sections.unowned,
        &mut sections.others,
    ]
    .into_iter()
    .flat_map(|section| section.iter_mut())
    .find(|shown| shown.item.id == id) else {
        return Err(StatusCode::NOT_FOUND);
    };
    if !shown.shared {
        return Ok(problem(
            StatusCode::CONFLICT,
            "Nothing to take over",
            "Nobody else works this area: the item is already yours.",
        ));
    }
    let named = workspace
        .auth
        .authorize_named(&headers, kind.act)
        .map_err(crate::denial_status)?;
    let taker = TakenOver {
        id: collected.scope.actor.to_string(),
        name: named.actor_name,
        at: now()?.at,
    };
    store
        .take_over(collected.scope, &shown.item, &taker)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    shown.item.taken_over_by = Some(taker);
    let body = serde_json::to_value(&*shown).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // A command may tidy up: take-overs of steps done meanwhile are forgotten.
    if store
        .forget_closed(collected.scope, &collected.complete, &collected.open_ids)
        .await
        .is_err()
    {
        tracing::warn!(
            event = "workspace_task_cleanup_failed",
            "Closed take-overs not removed"
        );
    }
    Ok(Json(body).into_response())
}

/// `DELETE /v1/workspace/tasks/{id}/take-over`: back to the area. The person who took it
/// over, or a user administrator, may release it.
pub(super) async fn release(
    State(workspace): State<Arc<Workspace>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    item_id(&id)?;
    let scope = crate::preferences::membership(&workspace.auth, &headers)?;
    let store = workspace
        .tasks
        .store
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let taken = store
        .taken(scope)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let Some(taken) = taken.into_iter().find(|taken| taken.task == id) else {
        return Ok(StatusCode::NO_CONTENT);
    };
    if taken.taken_over_by.id != scope.actor.to_string() && !may(&workspace, &headers, MANAGE) {
        return Err(StatusCode::FORBIDDEN);
    }
    store
        .release(scope, &id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TakenQuery {
    record_kind: String,
}

/// The read permission of a record kind; a reader of the records sees who took them over.
fn record_read(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "sales-order" => "sales.order.read",
        "sales-quotation" => "sales.quotation.read",
        "sales-invoice" => "sales.invoice.read",
        "order-purchase-order" => "procurement.purchase-order.read",
        "supplier-invoice" => "procurement.supplier-invoice.read",
        "mail" => "documents.mail.read",
        _ => return None,
    })
}

/// `GET /v1/workspace/tasks/taken-over?record_kind=…`: who took over open steps of records of
/// one kind, for boards and record files (assignee). Absent people are left out.
pub(super) async fn taken_over(
    State(workspace): State<Arc<Workspace>>,
    headers: HeaderMap,
    query: Result<Query<TakenQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Value>, StatusCode> {
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let read = record_read(&query.record_kind).ok_or(StatusCode::BAD_REQUEST)?;
    let scope = workspace
        .auth
        .authorize(&headers, read)
        .map_err(crate::denial_status)?;
    let Some(store) = &workspace.tasks.store else {
        return Ok(Json(json!({"items": []})));
    };
    let today = now()?.today;
    let unavailable = |_| StatusCode::SERVICE_UNAVAILABLE;
    let (taken, absent) = tokio::join!(store.taken(scope), store.absent(scope, &today));
    let (taken, absent) = (taken.map_err(unavailable)?, absent.map_err(unavailable)?);
    let items: Vec<_> = taken
        .into_iter()
        .filter(|taken| taken.record_kind == query.record_kind)
        .filter(|taken| {
            taken
                .taken_over_by
                .id
                .parse::<Uuid>()
                .is_ok_and(|person| !absent.contains_key(&person))
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Absence {
    absent: bool,
    #[serde(default)]
    until: Option<String>,
}

/// A valid `YYYY-MM-DD` not before today.
fn until(value: Option<String>, today: &str) -> Result<Option<String>, StatusCode> {
    let Some(value) = value else {
        return Ok(None);
    };
    let invalid = StatusCode::UNPROCESSABLE_ENTITY;
    let mut parts = value.splitn(3, '-');
    let (Some(year), Some(month), Some(day)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(invalid);
    };
    if year.len() != 4 || month.len() != 2 || day.len() != 2 {
        return Err(invalid);
    }
    let number = |part: &str| part.parse::<u8>().ok();
    let date = year
        .parse::<i32>()
        .ok()
        .zip(number(month).and_then(|m| Month::try_from(m).ok()))
        .zip(number(day))
        .and_then(|((year, month), day)| Date::from_calendar_date(year, month, day).ok())
        .ok_or(invalid)?;
    let canonical = date.to_string();
    if canonical != value || canonical.as_str() < today {
        return Err(invalid);
    }
    Ok(Some(canonical))
}

async fn set_absence(
    workspace: &Workspace,
    scope: Scope,
    person: Uuid,
    request: Request,
) -> Result<Json<Value>, StatusCode> {
    let store = workspace
        .tasks
        .store
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let Absence { absent, until: end } = crate::request_json(request).await?;
    let now = now()?;
    let end = until(end, &now.today)?;
    if !absent && end.is_some() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    store
        .set_absence(scope, person, absent, end.clone(), now.at)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(
        json!({"user_id": person, "absent": absent, "until": end}),
    ))
}

/// `GET /v1/workspace/absence`: whether the caller is marked absent.
pub(super) async fn my_absence(
    State(workspace): State<Arc<Workspace>>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let scope = crate::preferences::membership(&workspace.auth, &headers)?;
    let absent = match &workspace.tasks.store {
        Some(store) => store
            .absent(scope, &now()?.today)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        None => BTreeMap::new(),
    };
    Ok(Json(absence(&absent, scope.actor)))
}

/// `PUT /v1/workspace/absence`: the caller marks themselves absent (optionally until a day)
/// or back.
pub(super) async fn put_my_absence(
    State(workspace): State<Arc<Workspace>>,
    request: Request,
) -> Result<Json<Value>, StatusCode> {
    let scope = crate::preferences::membership(&workspace.auth, request.headers())?;
    set_absence(&workspace, scope, scope.actor, request).await
}

/// `GET /v1/workspace/absences`: who in the company is absent now.
pub(super) async fn absences(
    State(workspace): State<Arc<Workspace>>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let scope = crate::preferences::membership(&workspace.auth, &headers)?;
    let absent = match &workspace.tasks.store {
        Some(store) => store
            .absent(scope, &now()?.today)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        None => BTreeMap::new(),
    };
    let items: Vec<Value> = absent
        .iter()
        .map(|(person, absent)| json!({"user_id": person, "until": absent.until}))
        .collect();
    Ok(Json(json!({ "items": items })))
}

/// `PUT /v1/admin/users/{userId}/absence`: a user administrator marks a member absent or back.
pub(super) async fn put_user_absence(
    State(workspace): State<Arc<Workspace>>,
    Path(user): Path<String>,
    request: Request,
) -> Result<Json<Value>, StatusCode> {
    let scope = workspace
        .auth
        .authorize(request.headers(), MANAGE)
        .map_err(crate::denial_status)?;
    let person = Uuid::try_parse(&user)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == user)
        .ok_or(StatusCode::NOT_FOUND)?;
    let access = workspace
        .tasks
        .access
        .as_ref()
        .ok_or(StatusCode::NOT_FOUND)?;
    let members = access
        .members(scope)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if !members.iter().any(|member| member.subject == person) {
        return Err(StatusCode::NOT_FOUND);
    }
    set_absence(&workspace, scope, person, request).await
}
