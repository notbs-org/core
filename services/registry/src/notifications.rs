//! The business Workspace's inbox: what the Workspace derives from the caller's areas' open
//! work and the owners' logs (task take-overs, blocked and at-risk orders, high-priority mail,
//! finished exports). Personal read/done state is kept here.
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
use tokio::{sync::Semaphore, task::JoinHandle};
use uuid::Uuid;

const DEADLINE: Duration = Duration::from_secs(3);
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

struct WorkspaceInbox {
    auth: Auth,
    store: store::Store,
    settings: settings::Settings,
    notices: Option<Notices>,
    requests: Semaphore,
}

pub(super) fn load(
    auth: Auth,
    database: Database,
    notices: Option<Notices>,
) -> io::Result<(Router, Option<JoinHandle<()>>)> {
    let store = store::Store::new(&database);
    let settings = settings::Settings::new(&database);
    let worker = notices.is_some().then(|| {
        let store = store.clone();
        tokio::spawn(async move {
            if store.initialize().await.is_err() {
                tracing::warn!(event = "workspace_inbox_personal_index_failed");
            }
        })
    });
    let state = Arc::new(WorkspaceInbox {
        auth,
        store,
        settings,
        notices,
        requests: Semaphore::new(super::READ_SLOTS),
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
    /// The caller's scope and the notices derived for them.
    async fn everything(&self, headers: &HeaderMap) -> Result<(Scope, Vec<Notice>), StatusCode> {
        let notices = self.notices.as_ref().ok_or(UNAVAILABLE)?;
        let scope = crate::preferences::membership(&self.auth, headers)?;
        let disabled = self.settings.disabled(scope).await?;
        let mut derived = notices.derive(headers, retention()).await?;
        // Kinds the person switched off stay out of the list and the count.
        derived.retain(|notice| !disabled.contains(notice.code));
        Ok((scope, derived))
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PageQuery {
    #[serde(default = "page_size")]
    limit: u32,
    cursor: Option<String>,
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
    items: Vec<RecordNotification>,
    next_cursor: Option<String>,
}

#[derive(Serialize)]
struct Count {
    total: usize,
    unread: usize,
    truncated: bool,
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

/// Newest first (by when they leave the inbox, which is their occurrence plus the retention),
/// ties by descending id.
async fn list(
    State(inbox): State<Arc<WorkspaceInbox>>,
    headers: HeaderMap,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Page>, StatusCode> {
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let _slot = super::read_slot(&inbox.requests).await?;
    if !(1..=50).contains(&query.limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let cursor = query
        .cursor
        .as_deref()
        .map(store::Position::parse)
        .transpose()?;
    let (scope, derived) = inbox.everything(&headers).await?;
    let limit = query.limit as usize;
    let mut keyed: Vec<(store::Key, Notice)> = derived
        .into_iter()
        .map(|notice| (store::Key::new(expires_at(&notice), notice.id), notice))
        .filter(|(key, _)| cursor.as_ref().is_none_or(|cursor| cursor.before(key)))
        .collect();
    keyed.sort_by(|(a, _), (b, _)| b.cmp(a));
    let more = keyed.len() > limit;
    keyed.truncate(limit);
    let next_cursor = keyed.last().filter(|_| more).map(|(key, _)| key.encode());
    let states = inbox
        .store
        .states(scope, keyed.iter().map(|(key, _)| key))
        .await?;
    let items = keyed
        .into_iter()
        .map(|(_, notice)| {
            let state = states
                .get(&notice.id.to_string())
                .copied()
                .unwrap_or(PersonalState::Unread);
            RecordNotification::new(notice, state)
        })
        .collect::<Result<_, _>>()?;
    Ok(Json(Page { items, next_cursor }))
}

async fn count(
    State(inbox): State<Arc<WorkspaceInbox>>,
    headers: HeaderMap,
) -> Result<Json<Count>, StatusCode> {
    let _slot = super::read_slot(&inbox.requests).await?;
    let (scope, derived) = inbox.everything(&headers).await?;
    let keys: Vec<store::Key> = derived
        .iter()
        .map(|notice| store::Key::new(expires_at(notice), notice.id))
        .collect();
    let states = inbox.store.states(scope, keys.iter()).await?;
    let read = keys
        .iter()
        .filter(|key| states.contains_key(key.id()))
        .count();
    let total = keys.len().min(store::COUNT_LIMIT);
    Ok(Json(Count {
        total,
        unread: (keys.len() - read).min(total),
        truncated: keys.len() > store::COUNT_LIMIT,
    }))
}

async fn advance(
    State(inbox): State<Arc<WorkspaceInbox>>,
    Path(id): Path<String>,
    request: Request,
) -> Result<StatusCode, StatusCode> {
    let headers = request.headers().clone();
    let id = canonical_id(&id)?;
    let change: Change = super::request_json(request).await?;
    let _slot = super::read_slot(&inbox.requests).await?;
    let (scope, derived) = inbox.everything(&headers).await?;
    let notice = derived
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
