//! Notes on a customer or supplier: what was said on the phone, and when to ask again. A note
//! with a day to be reminded on comes back on its author's start page. Notes are about people,
//! so they can be removed for good.
use super::{Workspace, owner::Owner, partner_file::READ};
use crate::store::bounded;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{post, put},
};
use futures_util::TryStreamExt;
use mongodb::{
    Collection, Database, IndexModel,
    bson::{Bson, Document, doc},
    error::{ErrorKind, WriteFailure},
    options::{CollectionOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use nabs_owner_http::problem::Problem;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use time::{Date, OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

/// Who may change a partner may also remove what others noted about it.
const REMOVE: &str = "master-data.partner.details.write";
pub(super) const MAX_TEXT: usize = 1000;
const MOST_NOTES: i64 = 200;
const MOST_REMINDERS: i64 = 50;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub(super) struct Note {
    #[serde(rename = "_id")]
    pub(super) id: String,
    tenant: String,
    organization: String,
    pub(super) partner: String,
    pub(super) partner_name: String,
    pub(super) person: String,
    pub(super) person_name: Option<String>,
    pub(super) at: String,
    pub(super) text: String,
    /// The day to come back to it; gone once that is done.
    pub(super) remind_on: Option<String>,
}

impl Note {
    /// The start of the note on one line, where the whole of it has no place.
    pub(super) fn short(&self, most: usize) -> String {
        let words: Vec<&str> = self.text.split_whitespace().collect();
        let line = words.join(" ");
        if line.chars().count() <= most {
            return line;
        }
        let start: String = line.chars().take(most).collect();
        format!("{} …", start.trim_end())
    }

    fn view(&self) -> Value {
        json!({
            "id": self.id, "text": self.text, "at": self.at, "remind_on": self.remind_on,
            "person": {"id": self.person, "name": self.person_name},
        })
    }
}

#[derive(Clone)]
pub(super) struct Store(Collection<Note>);

fn unavailable(_: mongodb::error::Error) -> StatusCode {
    tracing::warn!(event = "partner_note_store_unavailable");
    UNAVAILABLE
}

fn company(scope: Scope) -> Document {
    doc! {"tenant": scope.tenant.to_string(), "organization": scope.organization.to_string()}
}

impl Store {
    pub(super) fn new(database: &Database) -> Self {
        let options = CollectionOptions::builder()
            .read_concern(ReadConcern::majority())
            .write_concern(WriteConcern::majority())
            .build();
        Self(database.collection_with_options("workspace_partner_notes_v1", options))
    }

    pub(super) async fn indexes(&self) -> mongodb::error::Result<()> {
        let index = |keys| IndexModel::builder().keys(keys).build();
        self.0
            .create_indexes([
                index(doc! {"tenant": 1, "organization": 1, "partner": 1, "at": -1}),
                index(doc! {"tenant": 1, "organization": 1, "person": 1, "remind_on": 1}),
            ])
            .await?;
        Ok(())
    }

    /// The notes on a partner, the newest first.
    pub(super) async fn of(&self, scope: Scope, partner: Uuid) -> Result<Vec<Note>, StatusCode> {
        let mut filter = company(scope);
        filter.insert("partner", partner.to_string());
        self.find(filter, doc! {"at": -1, "_id": 1}, MOST_NOTES)
            .await
    }

    /// What the person wanted to be reminded of by today, the longest waiting first.
    pub(super) async fn due(&self, scope: Scope, today: &str) -> Result<Vec<Note>, StatusCode> {
        let mut filter = company(scope);
        filter.insert("person", scope.actor.to_string());
        filter.insert("remind_on", doc! {"$gt": "", "$lte": today});
        self.find(filter, doc! {"remind_on": 1, "_id": 1}, MOST_REMINDERS)
            .await
    }

    async fn find(
        &self,
        filter: Document,
        sort: Document,
        limit: i64,
    ) -> Result<Vec<Note>, StatusCode> {
        let found = bounded(self.0.find(filter).sort(sort).limit(limit))
            .await
            .map_err(unavailable)?;
        bounded(found.try_collect()).await.map_err(unavailable)
    }

    async fn one(&self, scope: Scope, id: Uuid) -> Result<Option<Note>, StatusCode> {
        let mut filter = company(scope);
        filter.insert("_id", id.to_string());
        bounded(self.0.find_one(filter)).await.map_err(unavailable)
    }

    /// Writes a new note; `false` when the ID is taken.
    async fn add(&self, note: &Note) -> Result<bool, StatusCode> {
        match bounded(self.0.insert_one(note)).await {
            Ok(_) => Ok(true),
            Err(error)
                if matches!(error.kind.as_ref(),
                    ErrorKind::Write(WriteFailure::WriteError(error)) if error.code == 11000) =>
            {
                Ok(false)
            }
            Err(error) => Err(unavailable(error)),
        }
    }
}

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
            Self::Said(status, title, detail) => {
                let code = title.to_lowercase().replace(' ', "-");
                Problem::new(status)
                    .with_type(format!("https://notbs.org/problems/{code}"), title)
                    .with_detail(detail)
                    .into_response()
            }
        }
    }
}

const INVALID: Refused = Refused::Said(
    StatusCode::UNPROCESSABLE_ENTITY,
    "Invalid note",
    "A note has 1 to 1000 characters; the day to be reminded on is today or later.",
);

type Reply<T = Json<Value>> = Result<T, Refused>;

struct Caller {
    store: Store,
    scope: Scope,
    name: Option<String>,
}

/// Who may see the partner may note something about it.
fn caller(workspace: &Workspace, headers: &HeaderMap) -> Reply<Caller> {
    let named = workspace
        .auth
        .authorize_named(headers, READ)
        .map_err(crate::denial_status)?;
    Ok(Caller {
        store: workspace.owners.notes().ok_or(UNAVAILABLE)?.clone(),
        scope: named.scope,
        name: named.actor_name,
    })
}

/// The words of a note: lines stay, other control characters are refused.
pub(super) fn words(text: &str) -> Option<String> {
    let text = text.trim().replace("\r\n", "\n");
    ((1..=MAX_TEXT).contains(&text.chars().count())
        && !text.chars().any(|c| c.is_control() && c != '\n'))
    .then_some(text)
}

/// A day to be reminded on: from today on; somebody west of us may still live in yesterday.
pub(super) fn reminder(day: &str, now: OffsetDateTime) -> Option<String> {
    let date: Date = super::working_time::date(day)?;
    (date >= now.date().previous_day()? && date.year() <= now.year() + 10).then(|| date.to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Add {
    id: Uuid,
    text: String,
    #[serde(default)]
    remind_on: Option<String>,
}

fn remind_on(day: Option<String>, now: OffsetDateTime) -> Reply<Option<String>> {
    day.map(|day| reminder(&day, now).ok_or(INVALID))
        .transpose()
}

/// `GET /v1/workspace/partners/{id}/notes`: what was noted, the newest first.
async fn list(
    State(workspace): State<Arc<Workspace>>,
    Path(partner): Path<Uuid>,
    headers: HeaderMap,
) -> Reply {
    let caller = caller(&workspace, &headers)?;
    let notes = caller.store.of(caller.scope, partner).await?;
    Ok(Json(json!({
        "items": notes.iter().map(Note::view).collect::<Vec<_>>(),
    })))
}

/// `POST /v1/workspace/partners/{id}/notes`. Sent again after a lost answer it is one note.
async fn add(
    State(workspace): State<Arc<Workspace>>,
    Path(partner): Path<Uuid>,
    request: Request,
) -> Reply<(StatusCode, Json<Value>)> {
    let headers = request.headers().clone();
    let caller = caller(&workspace, &headers)?;
    let add: Add = crate::request_json(request).await?;
    let now = OffsetDateTime::now_utc();
    if add.id.is_nil() {
        return Err(INVALID);
    }
    let bearer = super::tasks::bearer(&headers)?;
    let path = format!("/v1/partners/{partner}");
    let known = (workspace.owners)
        .get(Owner::MasterData, &path, caller.scope, &bearer)
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;
    let note = Note {
        id: add.id.to_string(),
        tenant: caller.scope.tenant.to_string(),
        organization: caller.scope.organization.to_string(),
        partner: partner.to_string(),
        partner_name: known["name"].as_str().ok_or(UNAVAILABLE)?.to_owned(),
        person: caller.scope.actor.to_string(),
        person_name: caller.name,
        at: now
            .replace_nanosecond(0)
            .unwrap_or(now)
            .format(&Rfc3339)
            .map_err(|_| UNAVAILABLE)?,
        text: words(&add.text).ok_or(INVALID)?,
        remind_on: remind_on(add.remind_on, now)?,
    };
    if caller.store.add(&note).await? {
        return Ok((StatusCode::CREATED, Json(note.view())));
    }
    let same = |known: &Note| {
        (&known.partner, &known.person, &known.text) == (&note.partner, &note.person, &note.text)
    };
    match caller.store.one(caller.scope, add.id).await? {
        Some(known) if same(&known) => Ok((StatusCode::OK, Json(known.view()))),
        _ => Err(Refused::Said(
            StatusCode::CONFLICT,
            "Note already recorded",
            "This note exists with other words. Change it instead.",
        )),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    text: String,
    /// Without it the note reminds nobody any more.
    #[serde(default)]
    remind_on: Option<String>,
}

fn own(scope: Scope) -> Document {
    let mut own = company(scope);
    own.insert("person", scope.actor.to_string());
    own
}

/// Changes the note among `these`, or says that there is none.
async fn write(caller: &Caller, mut these: Document, id: Uuid, fields: Document) -> Reply<Note> {
    these.insert("_id", id.to_string());
    let changed = bounded(
        (caller.store.0)
            .find_one_and_update(these, doc! {"$set": fields})
            .return_document(mongodb::options::ReturnDocument::After),
    );
    Ok(changed
        .await
        .map_err(unavailable)?
        .ok_or(StatusCode::NOT_FOUND)?)
}

/// `PUT /v1/workspace/notes/{id}`: one's own note.
async fn change(
    State(workspace): State<Arc<Workspace>>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Reply {
    let headers = request.headers().clone();
    let caller = caller(&workspace, &headers)?;
    let change: Change = crate::request_json(request).await?;
    let text = words(&change.text).ok_or(INVALID)?;
    // A reminder that is already due may stay as it is while the words change.
    let known = caller.store.one(caller.scope, id).await?;
    let kept = known.is_some_and(|known| known.remind_on == change.remind_on);
    let remind = if kept {
        change.remind_on
    } else {
        remind_on(change.remind_on, OffsetDateTime::now_utc())?
    };
    let remind = remind.map_or(Bson::Null, Bson::String);
    let fields = doc! {"text": text, "remind_on": remind};
    let note = write(&caller, own(caller.scope), id, fields).await?;
    Ok(Json(note.view()))
}

/// `POST /v1/workspace/notes/{id}/done`: the reminder is dealt with, the note stays. Everybody
/// sees it in the partner file, so a colleague who called back can say so.
async fn done(
    State(workspace): State<Arc<Workspace>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Reply {
    let caller = caller(&workspace, &headers)?;
    let fields = doc! {"remind_on": Bson::Null};
    let note = write(&caller, company(caller.scope), id, fields).await?;
    Ok(Json(note.view()))
}

/// `DELETE /v1/workspace/notes/{id}`: one's own, or anybody's for who may change partners.
async fn remove(
    State(workspace): State<Arc<Workspace>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Reply<StatusCode> {
    let caller = caller(&workspace, &headers)?;
    let mut filter = company(caller.scope);
    filter.insert("_id", id.to_string());
    if workspace.auth.authorize(&headers, REMOVE).is_err() {
        filter.insert("person", caller.scope.actor.to_string());
    }
    let removed = bounded(caller.store.0.delete_one(filter))
        .await
        .map_err(unavailable)?;
    if removed.deleted_count == 0 {
        return Err(StatusCode::NOT_FOUND.into());
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn routes() -> Router<Arc<Workspace>> {
    Router::new()
        .route("/v1/workspace/partners/{id}/notes", post(add).get(list))
        .route("/v1/workspace/notes/{id}", put(change).delete(remove))
        .route("/v1/workspace/notes/{id}/done", post(done))
        .layer(DefaultBodyLimit::max(8 * 1024))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_keeps_its_lines_and_reminds_from_today_on() {
        assert_eq!(
            words(" Rückruf\r\nam Montag ").as_deref(),
            Some("Rückruf\nam Montag")
        );
        assert_eq!(words(" \n "), None);
        assert_eq!(words("a\u{7}"), None);
        assert_eq!(words(&"x".repeat(MAX_TEXT + 1)), None);
        let now = time::macros::datetime!(2026-12-28 08:00 UTC);
        for (day, kept) in [
            ("2026-12-28", true),
            ("2027-01-11", true),
            ("2026-12-20", false),
            ("2062-01-11", false),
            ("11.01.2027", false),
        ] {
            assert_eq!(reminder(day, now).is_some(), kept, "{day}");
        }
    }
}
