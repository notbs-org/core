//! Which optional functions a company uses. What is off does not appear in the Workspace, so a
//! company that does not record hours never sees them. Assembly has its own switch in
//! Manufacturing, whose data decides whether it is on by default.
use crate::store::bounded;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use mongodb::{
    Collection, Database,
    bson::{Document, doc},
    error::{ErrorKind, WriteFailure},
    options::{CollectionOptions, ReadConcern, WriteConcern},
};
use nabs_identity::{Auth, Scope};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

const MANAGE: &str = "registry.functions.manage";

/// The company's switches; everything but the warehouse is off until somebody switches it on.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Functions {
    pub(crate) revision: i32,
    pub(crate) working_time: bool,
    pub(crate) bank_statement: bool,
    /// Nobody else is to be invited, so the first setup does not ask for it.
    #[serde(default)]
    pub(crate) works_alone: bool,
    /// The company sees how full its machines are, from the hours of its calculations.
    #[serde(default)]
    pub(crate) workload: bool,
    /// The company keeps goods in stock; one that only sells services switches it off.
    #[serde(default = "on")]
    pub(crate) warehouse: bool,
}

fn on() -> bool {
    true
}

impl Default for Functions {
    fn default() -> Self {
        Self {
            revision: 0,
            working_time: false,
            bank_statement: false,
            works_alone: false,
            workload: false,
            warehouse: true,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    expected_revision: i32,
    working_time: bool,
    bank_statement: bool,
    #[serde(default)]
    works_alone: bool,
    #[serde(default)]
    workload: bool,
    #[serde(default = "on")]
    warehouse: bool,
}

#[derive(Deserialize, Serialize)]
struct Record {
    #[serde(rename = "_id")]
    id: Document,
    #[serde(flatten)]
    functions: Functions,
    changed_by: String,
}

#[derive(Clone)]
pub(crate) struct Store(Collection<Record>);

fn key(scope: Scope) -> Document {
    doc! {
        "tenantId": scope.tenant.to_string(),
        "organizationId": scope.organization.to_string(),
    }
}

impl Store {
    pub(crate) fn new(database: &Database) -> Self {
        Self(
            database.collection_with_options(
                "company_functions_v1",
                CollectionOptions::builder()
                    .read_concern(ReadConcern::majority())
                    .write_concern(WriteConcern::majority())
                    .build(),
            ),
        )
    }

    pub(crate) async fn of(&self, scope: Scope) -> Result<Functions, StatusCode> {
        let found = bounded(self.0.find_one(doc! { "_id": key(scope) }))
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        Ok(found.map(|record| record.functions).unwrap_or_default())
    }

    async fn save(&self, scope: Scope, change: Change) -> Result<Functions, StatusCode> {
        if change.expected_revision < 0 {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let functions = Functions {
            revision: change.expected_revision + 1,
            working_time: change.working_time,
            bank_statement: change.bank_statement,
            works_alone: change.works_alone,
            workload: change.workload,
            warehouse: change.warehouse,
        };
        let record = Record {
            id: key(scope),
            functions,
            changed_by: scope.actor.to_string(),
        };
        if change.expected_revision == 0 {
            return match bounded(self.0.insert_one(&record)).await {
                Ok(_) => Ok(functions),
                Err(error)
                    if matches!(error.kind.as_ref(),
                        ErrorKind::Write(WriteFailure::WriteError(error)) if error.code == 11000) =>
                {
                    Err(StatusCode::CONFLICT)
                }
                Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
            };
        }
        let known = doc! { "_id": key(scope), "revision": change.expected_revision };
        let replaced = bounded(self.0.replace_one(known, &record))
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if replaced.matched_count == 0 {
            return Err(StatusCode::CONFLICT);
        }
        Ok(functions)
    }
}

struct Api {
    auth: Auth,
    store: Store,
}

pub(crate) fn routes(auth: Auth, database: &Database) -> Router {
    Router::new()
        .route("/v1/registry/functions", get(read).put(write))
        .layer(DefaultBodyLimit::max(1024))
        .with_state(Arc::new(Api {
            auth,
            store: Store::new(database),
        }))
}

/// Any member: the Workspace shows only what the company uses.
async fn read(
    State(api): State<Arc<Api>>,
    headers: HeaderMap,
) -> Result<Json<Functions>, StatusCode> {
    let scope = crate::preferences::membership(&api.auth, &headers)?;
    api.store.of(scope).await.map(Json)
}

async fn write(
    State(api): State<Arc<Api>>,
    request: Request,
) -> Result<Json<Functions>, StatusCode> {
    let scope = api
        .auth
        .authorize(request.headers(), MANAGE)
        .map_err(crate::denial_status)?;
    let change = crate::request_json(request).await?;
    api.store.save(scope, change).await.map(Json)
}
