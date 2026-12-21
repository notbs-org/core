//! The business Workspace's inbox: Inventory's frozen shortages (a projection of its NATS
//! notifications) and, with `include=all`, what the Workspace derives from the caller's areas'
//! open work and the owners' logs (task take-overs, blocked and at-risk orders, high-priority
//! mail, finished exports). Personal read/done state is kept here for both.
mod receiver;
mod settings;
mod store;

use crate::workspace::{Notice, Notices};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode},
    routing::{get, put},
};
use mongodb::{Database, bson::DateTime};
use nabs_identity::{Auth, Scope};
use nabs_record_file::{RecordRef, Title};
use serde::{Deserialize, Serialize};
use std::{io, sync::Arc, time::Duration};
use tokio::{
    sync::{Semaphore, SemaphorePermit, watch},
    task::JoinHandle,
    time::Instant,
};
use uuid::Uuid;

const DEADLINE: Duration = Duration::from_secs(3);
const READY_FOR: Duration = Duration::from_secs(4);
const CODE: &str = "inventory.material-shortage";
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

struct WorkspaceInbox {
    auth: Auth,
    store: store::Store,
    settings: settings::Settings,
    enabled: Option<Enabled>,
    notices: Option<Notices>,
    requests: Semaphore,
}

struct Enabled {
    producer: Scope,
    ready: watch::Receiver<Option<Instant>>,
}

pub(super) fn load(
    auth: Auth,
    database: Database,
    notices: Option<Notices>,
) -> io::Result<(Router, Option<JoinHandle<()>>)> {
    let store = store::Store::new(&database);
    let settings = settings::Settings::new(&database);
    let (enabled, worker) = match receiver::Config::load()? {
        Some(config) => {
            let (health, ready) = watch::channel(None);
            let producer = config.producer;
            let worker = tokio::spawn(receiver::run(config, store.clone(), health));
            (Some(Enabled { producer, ready }), Some(worker))
        }
        None => {
            if notices.is_some() {
                let store = store.clone();
                tokio::spawn(async move {
                    if store.initialize_personal().await.is_err() {
                        tracing::warn!(event = "workspace_inbox_personal_index_failed");
                    }
                });
            }
            (None, None)
        }
    };
    let state = Arc::new(WorkspaceInbox {
        auth,
        store,
        settings,
        enabled,
        notices,
        requests: Semaphore::new(8),
    });
    Ok((
        Router::new()
            .route("/v1/workspace/notifications", get(list))
            .route("/v1/workspace/notifications/count", get(count))
            .route("/v1/workspace/notifications/{id}/state", put(advance))
            .layer(DefaultBodyLimit::max(256))
            .route(
                "/v1/workspace/notifications/settings",
                get(read_settings).put(save_settings),
            )
            .layer(DefaultBodyLimit::max(4096))
            .with_state(state),
        worker,
    ))
}

impl WorkspaceInbox {
    fn access(
        &self,
        headers: &HeaderMap,
    ) -> Result<(&store::Store, Scope, SemaphorePermit<'_>), StatusCode> {
        let scope = self
            .auth
            .authorize(headers, "inventory.material-plan.read")
            .map_err(super::denial_status)?;
        self.auth
            .authorize(headers, "manufacturing.plan.read")
            .map_err(super::denial_status)?;
        let enabled = self.enabled.as_ref().ok_or(UNAVAILABLE)?;
        if scope.tenant != enabled.producer.tenant
            || scope.organization != enabled.producer.organization
        {
            return Err(StatusCode::FORBIDDEN);
        }
        if !enabled
            .ready
            .borrow()
            .is_some_and(|at| at.elapsed() < READY_FOR)
        {
            return Err(UNAVAILABLE);
        }
        let slot = self
            .requests
            .try_acquire()
            .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
        Ok((&self.store, scope, slot))
    }

    /// The shortages for an `include=all` reader: `None` when the projection is off or the
    /// reader may not see it; unavailable while it catches up (never a silent gap).
    fn shortages(&self, headers: &HeaderMap) -> Result<Option<Scope>, StatusCode> {
        let Some(enabled) = &self.enabled else {
            return Ok(None);
        };
        let permitted = ["inventory.material-plan.read", "manufacturing.plan.read"]
            .iter()
            .map(|permission| self.auth.authorize(headers, permission).ok())
            .collect::<Option<Vec<Scope>>>();
        let Some(scope) = permitted.and_then(|scopes| scopes.first().copied()) else {
            return Ok(None);
        };
        if scope.tenant != enabled.producer.tenant
            || scope.organization != enabled.producer.organization
        {
            return Ok(None);
        }
        if !enabled
            .ready
            .borrow()
            .is_some_and(|at| at.elapsed() < READY_FOR)
        {
            return Err(UNAVAILABLE);
        }
        Ok(Some(scope))
    }

    /// Everything for an `include=all` reader: their scope, the shortages they may see and
    /// the derived notices.
    async fn everything(
        &self,
        notices: &Notices,
        headers: &HeaderMap,
    ) -> Result<(Scope, bool, Vec<Notice>), StatusCode> {
        let scope = crate::preferences::membership(&self.auth, headers)?;
        let disabled = self.settings.disabled(scope).await?;
        let shortages = self.shortages(headers)?.is_some() && !disabled.contains(CODE);
        let mut derived = notices.derive(headers, retention()).await?;
        // Kinds the person switched off stay out of the list and the count.
        derived.retain(|notice| !disabled.contains(notice.code));
        Ok((scope, shortages, derived))
    }
}

fn retention() -> time::Duration {
    time::Duration::try_from(store::RETENTION).unwrap_or(time::Duration::days(30))
}

/// When a derived notice leaves the inbox (its occurrence plus the retention).
fn expires_at(notice: &Notice) -> DateTime {
    let millis = notice
        .occurred_at
        .unix_timestamp_nanos()
        .div_euclid(1_000_000);
    DateTime::from_millis(i64::try_from(millis).unwrap_or(i64::MAX))
        .saturating_add_duration(store::RETENTION)
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Include {
    /// Also what the Workspace derives from open work (see the module docs).
    All,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CountQuery {
    include: Option<Include>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PageQuery {
    #[serde(default = "page_size")]
    limit: u32,
    cursor: Option<String>,
    include: Option<Include>,
}

fn page_size() -> u32 {
    25
}

fn canonical_id(value: &str) -> Result<Uuid, StatusCode> {
    Uuid::try_parse(value)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == value)
        .ok_or(StatusCode::BAD_REQUEST)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    items: Vec<Item>,
    next_cursor: Option<String>,
}

#[derive(Serialize)]
struct Count {
    total: usize,
    unread: usize,
    truncated: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Notification {
    id: String,
    code: &'static str,
    category: &'static str,
    severity: &'static str,
    occurred_at: String,
    correlation_id: String,
    parameters: Parameters,
    evidence: Evidence,
    state: PersonalState,
}

/// One inbox entry: a shortage, or a derived notice about a record.
#[derive(Serialize)]
#[serde(untagged)]
enum Item {
    Shortage(Notification),
    Record(RecordNotification),
}

/// A derived notice: a title key with parameters (the UI localizes) and the record to open.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecordNotification {
    id: String,
    code: &'static str,
    category: &'static str,
    severity: &'static str,
    occurred_at: String,
    title: Title,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<Title>,
    record: RecordRef,
    state: PersonalState,
}

impl RecordNotification {
    fn new(notice: Notice, state: PersonalState) -> Result<Self, StatusCode> {
        Ok(Self {
            id: notice.id.to_string(),
            code: notice.code,
            category: notice.category,
            severity: notice.severity,
            occurred_at: notice
                .occurred_at
                .format(&time::format_description::well_known::Rfc3339)
                .map_err(|_| UNAVAILABLE)?,
            title: notice.title,
            detail: notice.detail,
            record: notice.record,
            state,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Parameters {
    uncovered_materials: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Evidence {
    kind: &'static str,
    order_id: String,
    line_id: String,
    plan_id: String,
    path: String,
}

#[derive(Serialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum PersonalState {
    Unread,
    Read,
    Acknowledged,
}

impl TryFrom<i32> for PersonalState {
    type Error = StatusCode;

    fn try_from(value: i32) -> Result<Self, StatusCode> {
        match value {
            0 => Ok(Self::Unread),
            1 => Ok(Self::Read),
            2 => Ok(Self::Acknowledged),
            _ => Err(UNAVAILABLE),
        }
    }
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Advance {
    Read = 1,
    Acknowledged = 2,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    state: Advance,
}

async fn list(
    State(inbox): State<Arc<WorkspaceInbox>>,
    headers: HeaderMap,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Page>, StatusCode> {
    if let (Ok(Query(query)), Some(notices)) = (&query, &inbox.notices)
        && query.include == Some(Include::All)
    {
        return list_all(&inbox, notices, &headers, query).await;
    }
    let (store, scope, _slot) = inbox.access(&headers)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    if !(1..=50).contains(&query.limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let cursor = query
        .cursor
        .as_deref()
        .map(store::Position::parse)
        .transpose()?;
    let (items, next_cursor) = store.page(scope, query.limit, cursor).await?;
    Ok(Json(Page {
        items: items.into_iter().map(Item::Shortage).collect(),
        next_cursor,
    }))
}

/// Shortages and derived notices in one order: newest first (by when they leave the inbox,
/// which is their occurrence plus the same retention), ties by descending id.
async fn list_all(
    inbox: &WorkspaceInbox,
    notices: &Notices,
    headers: &HeaderMap,
    query: &PageQuery,
) -> Result<Json<Page>, StatusCode> {
    let _slot = inbox
        .requests
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    if !(1..=50).contains(&query.limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let cursor = query
        .cursor
        .as_deref()
        .map(store::Position::parse)
        .transpose()?;
    let (scope, shortages, derived) = inbox.everything(notices, headers).await?;
    let limit = query.limit as usize;
    let mut keyed: Vec<(store::Key, Item)> = Vec::new();
    if shortages {
        for (key, item) in inbox
            .store
            .keyed_page(scope, query.limit, cursor.as_ref())
            .await?
        {
            keyed.push((key, Item::Shortage(item)));
        }
    }
    let derived: Vec<(store::Key, Notice)> = derived
        .into_iter()
        .map(|notice| (store::Key::new(expires_at(&notice), notice.id), notice))
        .filter(|(key, _)| cursor.as_ref().is_none_or(|cursor| cursor.before(key)))
        .collect();
    let states = inbox
        .store
        .states(scope, derived.iter().map(|(key, _)| key))
        .await?;
    for (key, notice) in derived {
        let state = states
            .get(&notice.id.to_string())
            .copied()
            .unwrap_or(PersonalState::Unread);
        keyed.push((key, Item::Record(RecordNotification::new(notice, state)?)));
    }
    keyed.sort_by(|(a, _), (b, _)| b.cmp(a));
    let more = keyed.len() > limit;
    keyed.truncate(limit);
    let next_cursor = keyed.last().filter(|_| more).map(|(key, _)| key.encode());
    Ok(Json(Page {
        items: keyed.into_iter().map(|(_, item)| item).collect(),
        next_cursor,
    }))
}

async fn count(
    State(inbox): State<Arc<WorkspaceInbox>>,
    headers: HeaderMap,
    query: Result<Query<CountQuery>, QueryRejection>,
) -> Result<Json<Count>, StatusCode> {
    let all = match (&query, &inbox.notices) {
        (Ok(Query(query)), Some(notices)) if query.include == Some(Include::All) => notices,
        _ => {
            let (store, scope, _slot) = inbox.access(&headers)?;
            query.map_err(|_| StatusCode::BAD_REQUEST)?;
            return store.count(scope).await.map(Json);
        }
    };
    let _slot = inbox
        .requests
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let (scope, shortages, derived) = inbox.everything(all, &headers).await?;
    let mut count = if shortages {
        inbox.store.count(scope).await?
    } else {
        Count {
            total: 0,
            unread: 0,
            truncated: false,
        }
    };
    let keys: Vec<store::Key> = derived
        .iter()
        .map(|notice| store::Key::new(expires_at(notice), notice.id))
        .collect();
    let states = inbox.store.states(scope, keys.iter()).await?;
    let read = keys
        .iter()
        .filter(|key| states.contains_key(key.id()))
        .count();
    let total = count.total + keys.len();
    count.unread += keys.len() - read;
    count.truncated |= total > store::COUNT_LIMIT;
    count.total = total.min(store::COUNT_LIMIT);
    count.unread = count.unread.min(count.total);
    Ok(Json(count))
}

async fn advance(
    State(inbox): State<Arc<WorkspaceInbox>>,
    Path(id): Path<String>,
    request: Request,
) -> Result<StatusCode, StatusCode> {
    let headers = request.headers().clone();
    let Some(notices) = &inbox.notices else {
        let (store, scope, _slot) = inbox.access(&headers)?;
        let id = canonical_id(&id)?;
        let change: Change = super::request_json(request).await?;
        store.advance(scope, id, change.state).await?;
        return Ok(StatusCode::NO_CONTENT);
    };
    let id = canonical_id(&id)?;
    let change: Change = super::request_json(request).await?;
    // A shortage first, if the caller sees them; else one of their derived notices.
    if let Ok((store, scope, _slot)) = inbox.access(&headers) {
        match store.advance(scope, id, change.state).await {
            Err(StatusCode::NOT_FOUND) => {}
            other => return other.map(|()| StatusCode::NO_CONTENT),
        }
    }
    let _slot = inbox
        .requests
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let scope = crate::preferences::membership(&inbox.auth, &headers)?;
    let notice = notices
        .derive(&headers, retention())
        .await?
        .into_iter()
        .find(|notice| notice.id == id)
        .ok_or(StatusCode::NOT_FOUND)?;
    inbox
        .store
        .mark(scope, &id.to_string(), expires_at(&notice), change.state)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/workspace/notifications/settings`
async fn read_settings(
    State(inbox): State<Arc<WorkspaceInbox>>,
    headers: HeaderMap,
) -> Result<Json<settings::View>, StatusCode> {
    let scope = crate::preferences::membership(&inbox.auth, &headers)?;
    inbox.settings.view(scope).await.map(Json)
}

/// `PUT /v1/workspace/notifications/settings`
async fn save_settings(
    State(inbox): State<Arc<WorkspaceInbox>>,
    request: Request,
) -> Result<Json<settings::View>, StatusCode> {
    let scope = crate::preferences::membership(&inbox.auth, request.headers())?;
    let change: settings::Change = super::request_json(request).await?;
    inbox.settings.save(scope, change).await.map(Json)
}
