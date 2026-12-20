//! The company's Manufacturing settings: whether it assembles to order. Until a permitted person
//! switches it, assembly is on exactly when a bill of materials is released, so a company that
//! released one can assemble without first finding the switch, and a trading company sees
//! nothing of assembly. While it is off no article is assemblable and no assembly order is
//! created. Every write carries the expected revision (0 for the first one).
use crate::{
    App,
    structure::{self, Api, Reply, model::Status, store},
};
use axum::{
    Json, Router,
    extract::{Request, State},
    http::HeaderMap,
    routing::get,
};
use mongodb::{
    Collection, Database,
    bson::{DateTime, doc},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};

const WRITE: &str = "manufacturing.settings.write";
/// Who works with assembly orders reads whether assembly is on.
const READ: &str = "manufacturing.assembly-order.read";

pub(crate) fn routes() -> Router<App> {
    Router::new().route("/v1/manufacturing/settings", get(read).put(write))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Key {
    tenant_id: String,
    organization_id: String,
}

impl Key {
    fn new(scope: Scope) -> Self {
        Self {
            tenant_id: scope.tenant.to_string(),
            organization_id: scope.organization.to_string(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Saved {
    #[serde(rename = "_id")]
    key: Key,
    revision: u32,
    assembly: bool,
    updated_at: String,
    updated_by: String,
}

pub(crate) fn collection(db: &Database) -> Collection<Saved> {
    db.collection("settings")
}

fn selector(scope: Scope) -> Reply<mongodb::bson::Document> {
    let key = mongodb::bson::to_bson(&Key::new(scope))
        .map_err(|_| Api::from(axum::http::StatusCode::SERVICE_UNAVAILABLE))?;
    Ok(doc! {"_id": key})
}

async fn current(app: &App, scope: Scope) -> Reply<Option<Saved>> {
    Ok(app.settings.find_one(selector(scope)?).await?)
}

/// Whether the company assembles to order: as switched, else as soon as a bill of materials is
/// released.
pub(crate) async fn assembly(app: &App, scope: Scope) -> Reply<bool> {
    match current(app, scope).await? {
        Some(saved) => Ok(saved.assembly),
        None => released_boms(app, scope).await,
    }
}

/// Whether any bill of materials is released, in the structure or the legacy catalog.
async fn released_boms(app: &App, scope: Scope) -> Reply<bool> {
    let mut filter = store::base(scope);
    filter.insert("status", Status::Released.name());
    if app.boms.find_one(filter).await?.is_some() {
        return Ok(true);
    }
    Ok(structure::recipes(app, scope, Vec::new())
        .await?
        .values()
        .any(|document| document.status == Status::Released))
}

#[derive(Serialize)]
struct View {
    revision: u32,
    /// The company assembles to order.
    assembly: bool,
    /// At least one bill of materials is released; without one nothing is assembled.
    released_boms: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_by: Option<String>,
}

async fn view(app: &App, scope: Scope, saved: Option<Saved>) -> Reply<Json<View>> {
    let released_boms = released_boms(app, scope).await?;
    Ok(Json(match saved {
        Some(saved) => View {
            revision: saved.revision,
            assembly: saved.assembly,
            released_boms,
            updated_at: Some(saved.updated_at),
            updated_by: Some(saved.updated_by),
        },
        None => View {
            revision: 0,
            assembly: released_boms,
            released_boms,
            updated_at: None,
            updated_by: None,
        },
    }))
}

fn reader(app: &App, headers: &HeaderMap) -> Reply<Scope> {
    structure::require(app, headers, READ).or_else(|_| structure::require(app, headers, WRITE))
}

async fn read(State(app): State<App>, headers: HeaderMap) -> Reply<Json<View>> {
    let scope = reader(&app, &headers)?;
    structure::within(async { view(&app, scope, current(&app, scope).await?).await }).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Put {
    expected_revision: u32,
    assembly: bool,
}

async fn write(State(app): State<App>, request: Request) -> Reply<Json<View>> {
    let scope = structure::require(&app, request.headers(), WRITE)?;
    let put: Put = structure::body(request).await?;
    let changed = || Api::conflict("settings_changed", "The settings have a newer revision");
    structure::within(async {
        let existing = current(&app, scope).await?;
        let revision = existing.as_ref().map_or(0, |saved| saved.revision);
        if revision != put.expected_revision {
            return Err(changed());
        }
        let updated_at = DateTime::now()
            .try_to_rfc3339_string()
            .map_err(|_| Api::from(axum::http::StatusCode::SERVICE_UNAVAILABLE))?;
        let saved = Saved {
            key: Key::new(scope),
            revision: revision + 1,
            assembly: put.assembly,
            updated_at,
            updated_by: scope.actor.to_string(),
        };
        let written = if existing.is_none() {
            match app.settings.insert_one(&saved).await {
                Ok(_) => true,
                Err(error) if crate::assembly::duplicate(&error) => false,
                Err(error) => return Err(error.into()),
            }
        } else {
            let mut filter = selector(scope)?;
            filter.insert("revision", i64::from(revision));
            app.settings
                .replace_one(filter, &saved)
                .await?
                .matched_count
                == 1
        };
        if !written {
            return Err(changed());
        }
        view(&app, scope, Some(saved)).await
    })
    .await
}
