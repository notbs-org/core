//! Platform metadata only: no document reads or cross-owner business queries.

use super::{Diagnostics, FRESH_MS, PROBE_TIMEOUT, catalog, platform_observation, release_version};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use futures_util::{TryStreamExt, future::join_all};
use mongodb::{
    Client, Database, IndexModel,
    bson::{Bson, Document, doc},
    error::ErrorKind,
    options::{ClientOptions, ReadPreference, SelectionCriteria},
};
use nabs_service_runtime::mongo::Ping;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, env, io, path::Path, sync::Arc};
use tokio::{sync::Semaphore, time::timeout};

const CONFIG: &str = "NABS_DIAGNOSTICS_MONGODB_FILE";
const URI_FILE: &str = "NABS_DIAGNOSTICS_MONGODB_URI_FILE";
const PERMISSION: &str = "platform.database.read";
const COLLECTION_LIMIT: usize = 16;
const INDEX_LIMIT: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Allowlist {
    databases: Vec<AllowedDatabase>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowedDatabase {
    name: String,
    owner_service: String,
    collections: Vec<AllowedCollection>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowedCollection {
    name: String,
    #[serde(default)]
    index_names: BTreeSet<String>,
}

fn name(value: &str, limit: usize, allow_dot: bool) -> bool {
    !value.is_empty()
        && value.len() <= limit
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-') || (allow_dot && b == b'.')
        })
}

impl Allowlist {
    fn parse(text: &str) -> Option<Self> {
        let mut config: Self = serde_json::from_str(text).ok()?;
        if config.databases.len() > COLLECTION_LIMIT {
            return None;
        }
        config
            .databases
            .sort_unstable_by(|a, b| a.name.cmp(&b.name));
        if config.databases.windows(2).any(|p| p[0].name == p[1].name)
            || config
                .databases
                .iter()
                .map(|db| db.collections.len())
                .sum::<usize>()
                > COLLECTION_LIMIT
        {
            return None;
        }
        for database in &mut config.databases {
            database
                .collections
                .sort_unstable_by(|a, b| a.name.cmp(&b.name));
            if !name(&database.name, 63, false)
                || matches!(
                    database.name.to_ascii_lowercase().as_str(),
                    "admin" | "config" | "local"
                )
                || !catalog::valid_id(&database.owner_service)
                || database.collections.is_empty()
                || database
                    .collections
                    .windows(2)
                    .any(|p| p[0].name == p[1].name)
                || database.collections.iter().any(|entry| {
                    !name(&entry.name, 80, false)
                        || entry.index_names.len() > INDEX_LIMIT
                        || entry.index_names.iter().any(|index| !name(index, 80, true))
                })
            {
                return None;
            }
        }
        Some(config)
    }
}

#[derive(Clone)]
pub(super) struct Observer {
    client: Client,
    ping: Arc<Ping>,
    allowlist: Arc<Allowlist>,
    tasks: Arc<Semaphore>,
}

impl Observer {
    pub(super) async fn load() -> io::Result<Option<Self>> {
        let invalid = || io::Error::other(format!("{CONFIG} or {URI_FILE} is invalid"));
        let path = match (env::var(CONFIG), env::var(URI_FILE)) {
            (Err(env::VarError::NotPresent), Err(env::VarError::NotPresent)) => return Ok(None),
            (Ok(path), Ok(uri_path)) => (path, uri_path),
            _ => return Err(invalid()),
        };
        let text = super::read_config(Path::new(&path.0), 32 * 1024).map_err(|_| invalid())?;
        let allowlist = Allowlist::parse(&text).ok_or_else(invalid)?;
        let uri = super::read_config(Path::new(&path.1), 4096).map_err(|_| invalid())?;
        let mut options = timeout(
            PROBE_TIMEOUT,
            ClientOptions::parse(uri.trim()).into_future(),
        )
        .await
        .map_err(|_| invalid())?
        .map_err(|_| invalid())?;
        if options.credential.is_none() {
            return Err(invalid());
        }
        options.selection_criteria =
            Some(SelectionCriteria::ReadPreference(ReadPreference::Primary));
        options.server_selection_timeout = Some(PROBE_TIMEOUT);
        options.connect_timeout = Some(PROBE_TIMEOUT);
        options.retry_reads = Some(false);
        options.min_pool_size = Some(0);
        options.max_pool_size = Some(8);
        let client = Client::with_options(options).map_err(|_| invalid())?;
        Ok(Some(Self {
            ping: Arc::new(Ping::new(client.database("admin"))),
            client,
            allowlist: Arc::new(allowlist),
            tasks: Arc::new(Semaphore::new(COLLECTION_LIMIT + 1)),
        }))
    }

    async fn reachable(&self) -> bool {
        timeout(PROBE_TIMEOUT, self.ping.check())
            .await
            .is_ok_and(|result| result.is_ok())
    }

    async fn bounded<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Option<T> {
        // The driver discourages cancellation mid-operation. Keep the permit with the
        // work even if an HTTP caller leaves or hits its deadline.
        let permit = self.tasks.clone().try_acquire_owned().ok()?;
        let task = tokio::spawn(async move {
            let _permit = permit;
            work.await
        });
        timeout(PROBE_TIMEOUT, task).await.ok()?.ok()
    }

    async fn version(&self) -> Option<String> {
        let admin = self.client.database("admin");
        self.bounded(async move {
            let info = admin.run_command(doc! { "buildInfo": 1 }).await.ok()?;
            release_version(info.get_str("version").ok()?)
        })
        .await
        .flatten()
    }

    pub(super) async fn server(&self) -> (catalog::Status, Option<String>) {
        if self.reachable().await {
            (catalog::Status::Ready, self.version().await)
        } else {
            (catalog::Status::Unavailable, None)
        }
    }

    async fn database(&self, entry: &AllowedDatabase, reachable: bool) -> DatabaseObservation {
        let database = self.client.database(&entry.name);
        let collections = join_all(entry.collections.iter().map(|allowed| async {
            let evidence = if reachable {
                self.bounded(read_collection(database.clone(), allowed.clone()))
                    .await
            } else {
                None
            };
            CollectionObservation {
                name: allowed.name.clone(),
                evidence: evidence.unwrap_or_default(),
            }
        }))
        .await;
        let storage_bytes = collections.iter().try_fold(0_u64, |total, collection| {
            total.checked_add(collection.evidence.stats.as_ref()?.storage_bytes)
        });
        DatabaseObservation {
            name: entry.name.clone(),
            owner_service: entry.owner_service.clone(),
            storage_bytes,
            collections,
        }
    }

    async fn report(&self, observed_at: u64) -> Report {
        let reachable = self.reachable().await;
        let (version, databases) = tokio::join!(
            async {
                if reachable {
                    self.version().await
                } else {
                    None
                }
            },
            join_all(
                self.allowlist
                    .databases
                    .iter()
                    .map(|db| self.database(db, reachable))
            )
        );
        Report {
            observed_at_unix_ms: observed_at,
            expires_at_unix_ms: observed_at + FRESH_MS,
            server: ServerObservation {
                readiness: if reachable {
                    catalog::Status::Ready
                } else {
                    catalog::Status::Unavailable
                },
                version,
            },
            databases,
        }
    }
}

async fn read_collection(database: Database, allowed: AllowedCollection) -> CollectionEvidence {
    let indexes = match read_indexes(&database, &allowed).await {
        Ok(Some(indexes)) => indexes,
        Err(error) if matches!(error.kind.as_ref(), ErrorKind::Command(command) if command.code == 26) =>
        {
            return CollectionEvidence {
                state: CollectionState::Missing,
                ..CollectionEvidence::default()
            };
        }
        _ => return CollectionEvidence::default(),
    };
    // collStats is a metadata command; MongoDB can return zeros for a missing
    // namespace. Check the index inventory first and reject a zero-index stats
    // reply in case the collection disappeared between the two commands.
    let stats = database
        .run_command(doc! { "collStats": &allowed.name, "scale": 1, "maxTimeMS": 2000 })
        .await
        .ok()
        .and_then(|document| Stats::from_document(&document));
    CollectionEvidence {
        state: CollectionState::Observed,
        stats,
        indexes: Some(indexes),
    }
}

async fn read_indexes(
    database: &Database,
    allowed: &AllowedCollection,
) -> mongodb::error::Result<Option<Vec<Index>>> {
    let collection = database.collection::<Document>(&allowed.name);
    let mut cursor = collection
        .list_indexes()
        .max_time(PROBE_TIMEOUT)
        .batch_size(65)
        .await?;
    let mut indexes = Vec::new();
    while let Some(model) = cursor.try_next().await? {
        let Some(index) = Index::project(model, &allowed.index_names) else {
            return Ok(None);
        };
        if indexes.len() == INDEX_LIMIT {
            return Ok(None);
        }
        indexes.push(index);
    }
    if indexes.is_empty() {
        return Ok(None);
    }
    indexes.sort_unstable_by(|a, b| {
        a.name
            .is_none()
            .cmp(&b.name.is_none())
            .then_with(|| a.cmp(b))
    });
    Ok(Some(indexes))
}

#[derive(Serialize)]
struct Stats {
    documents: u64,
    data_bytes: u64,
    storage_bytes: u64,
    index_bytes: u64,
}

impl Stats {
    fn from_document(document: &Document) -> Option<Self> {
        let count = |field| match document.get(field)? {
            Bson::Int32(value) => u64::try_from(*value).ok(),
            Bson::Int64(value) => u64::try_from(*value).ok(),
            _ => None,
        };
        if count("nindexes")? == 0 {
            return None;
        }
        Some(Self {
            documents: count("count")?,
            data_bytes: count("size")?,
            storage_bytes: count("storageSize")?,
            index_bytes: count("totalIndexSize")?,
        })
    }
}

#[derive(Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct Index {
    name: Option<String>,
    key_count: usize,
    unique: bool,
    sparse: bool,
    hidden: bool,
}

impl Index {
    fn project(model: IndexModel, approved: &BTreeSet<String>) -> Option<Self> {
        let options = model.options?;
        let name = options.name?;
        let key_count = model.keys.len();
        if !(1..=32).contains(&key_count) {
            return None;
        }
        let primary = name == "_id_";
        Some(Self {
            unique: primary || options.unique.unwrap_or(false),
            name: (primary || approved.contains(&name)).then_some(name),
            key_count,
            sparse: options.sparse.unwrap_or(false),
            hidden: options.hidden.unwrap_or(false),
        })
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "snake_case")]
enum CollectionState {
    Observed,
    Missing,
    #[default]
    Unavailable,
}

#[derive(Serialize)]
struct CollectionObservation {
    name: String,
    #[serde(flatten)]
    evidence: CollectionEvidence,
}

#[derive(Default, Serialize)]
struct CollectionEvidence {
    state: CollectionState,
    stats: Option<Stats>,
    indexes: Option<Vec<Index>>,
}

#[derive(Serialize)]
struct DatabaseObservation {
    name: String,
    owner_service: String,
    storage_bytes: Option<u64>,
    collections: Vec<CollectionObservation>,
}

#[derive(Serialize)]
struct ServerObservation {
    readiness: catalog::Status,
    version: Option<String>,
}

#[derive(Serialize)]
struct Report {
    observed_at_unix_ms: u64,
    expires_at_unix_ms: u64,
    server: ServerObservation,
    databases: Vec<DatabaseObservation>,
}

pub(super) async fn databases(
    State(state): State<Diagnostics>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    platform_observation(&state, &headers, &uri, PERMISSION, async |observed_at| {
        let Some(observer) = &state.mongo else {
            // Not set up here, which is no failure.
            return StatusCode::NOT_FOUND.into_response();
        };
        Json(observer.report(observed_at).await).into_response()
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_missing_namespace_stats_and_keeps_real_zero_count() {
        let mut reply = doc! {
            "nindexes": 0, "count": 0_i64, "size": 0, "storageSize": 0, "totalIndexSize": 0,
        };
        assert!(Stats::from_document(&reply).is_none());
        reply.insert("nindexes", 1);
        assert_eq!(Stats::from_document(&reply).unwrap().documents, 0);
    }
}
