//! Diagnostics owner endpoints for a trusted, read-only Platform observation.

mod artifact;
mod events;
#[cfg(test)]
mod tests;

use crate::{
    Diagnostics, PROBE_TIMEOUT, catalog,
    observation::{
        CursorContext, LOGS_READ, PAGE_LIMIT, RUNTIME_READ, Source, has_scope, no_store,
    },
    platform_denial, unix_ms,
};
use artifact::{Artifact, Instance, Scan, ServiceState, Versions};
use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use events::{EventCatalog, FeedContext, FeedState, LogReport};
use serde::{Deserialize, Deserializer, Serialize, de};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    env, fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::time::timeout;
use uuid::Uuid;

const PROJECT: &str = "NABS_DIAGNOSTICS_RUNTIME_PROJECT";
const EVENTS: &str = "NABS_DIAGNOSTICS_EVENT_CATALOG_FILE";
const ARTIFACT_PATH: &str = "/run/nabs/runtime-observation/observation-v2.json";

pub(super) struct Observer {
    source: Arc<Source>,
    events: EventCatalog,
}

impl Observer {
    pub(super) fn load(catalog: Option<&catalog::Catalog>) -> io::Result<Option<Self>> {
        match (env::var(PROJECT), env::var(EVENTS)) {
            (Err(env::VarError::NotPresent), Err(env::VarError::NotPresent)) => Ok(None),
            (Ok(project), events) if catalog.is_some() => {
                let events = match events {
                    Ok(path) => EventCatalog::load(Path::new(&path))?,
                    Err(env::VarError::NotPresent) => EventCatalog::default(),
                    Err(_) => return Err(io::Error::other(format!("{EVENTS} is invalid"))),
                };
                Ok(Some(Self {
                    source: Arc::new(Source::at_path(project, PathBuf::from(ARTIFACT_PATH))?),
                    events,
                }))
            }
            _ => Err(io::Error::other(format!(
                "{PROJECT} requires a configured service catalog"
            ))),
        }
    }

    async fn read(&self) -> Result<Option<Artifact>, StatusCode> {
        // The source retains its read permit until the blocking work finishes.
        timeout(PROBE_TIMEOUT, self.source.read(Artifact::decode))
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    }
}

pub(super) fn valid_service_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 63
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_' | b'.')
        })
}

// Reject duplicate keys instead of letting the last entry silently replace a
// service or code. Both Platform service maps and event policies are capped at 64.
struct ServiceMap<T>(BTreeMap<String, T>);

impl<T> Default for ServiceMap<T> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for ServiceMap<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Unique<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Unique<T> {
            type Value = ServiceMap<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a map of at most 64 distinct keys")
            }

            fn visit_map<M: de::MapAccess<'de>>(
                self,
                mut input: M,
            ) -> Result<Self::Value, M::Error> {
                let mut entries = BTreeMap::new();
                while let Some(key) = input.next_key::<String>()? {
                    if entries.len() == 64 {
                        return Err(de::Error::custom("observer map exceeds entry limit"));
                    }
                    let Entry::Vacant(slot) = entries.entry(key) else {
                        return Err(de::Error::custom("duplicate observer map key"));
                    };
                    slot.insert(input.next_value()?);
                }
                Ok(ServiceMap(entries))
            }
        }

        deserializer.deserialize_map(Unique(std::marker::PhantomData))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum RuntimeState {
    Fresh,
    Stale,
    Unavailable,
    Unsupported,
}

#[derive(Serialize)]
struct RuntimeReport<'a> {
    state: RuntimeState,
    observed_at_unix_ms: Option<u64>,
    expires_at_unix_ms: Option<u64>,
    services: Option<Vec<ServiceRuntime<'a>>>,
    versions: &'a Versions,
}

#[derive(Serialize)]
struct ServiceRuntime<'a> {
    id: &'a str,
    state: ServiceState,
    instances: &'a [Instance],
}

impl<'a> RuntimeReport<'a> {
    fn without_scan(state: RuntimeState) -> Self {
        Self {
            state,
            observed_at_unix_ms: None,
            expires_at_unix_ms: None,
            services: None,
            versions: &Versions::Unavailable,
        }
    }

    fn observed(artifact: &'a Artifact, catalog: &'a catalog::Catalog, now: u64) -> Self {
        let mut report = Self::without_scan(RuntimeState::Unavailable);
        report.versions = artifact.versions.current(now);
        let (state, observed, expires, services) = match artifact.scan(now) {
            Scan::Invalid => return Self::without_scan(RuntimeState::Unavailable),
            Scan::Unavailable => return report,
            Scan::Stale { observed, expires } => (RuntimeState::Stale, observed, expires, None),
            Scan::Fresh {
                observed,
                expires,
                services,
            } => {
                let rows = catalog
                    .services
                    .iter()
                    .map(|service| {
                        let sample = services.0.get(service.runtime_service());
                        ServiceRuntime {
                            id: &service.id,
                            state: sample.map_or(ServiceState::Unsupported, |sample| sample.state),
                            instances: sample.map_or(&[], |sample| sample.instances.as_slice()),
                        }
                    })
                    .collect();
                (RuntimeState::Fresh, observed, expires, Some(rows))
            }
        };
        report.state = state;
        report.observed_at_unix_ms = Some(observed);
        report.expires_at_unix_ms = Some(expires);
        report.services = services;
        report
    }
}

pub(super) async fn inventory(
    State(state): State<Diagnostics>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    // Runtime details name services, so catalog access is required as well.
    let auth = state
        .auth
        .authorize_platform(&headers, RUNTIME_READ)
        .and_then(|()| state.auth.authorize_platform(&headers, catalog::PERMISSION));
    let response = match auth {
        Err(denial) => platform_denial(denial),
        Ok(()) if uri.query().is_some() || has_scope(&headers) => {
            StatusCode::BAD_REQUEST.into_response()
        }
        Ok(()) => match inventory_response(&state).await {
            Ok(response) => response,
            Err(status) => status.into_response(),
        },
    };
    no_store(response)
}

async fn inventory_response(state: &Diagnostics) -> Result<Response, StatusCode> {
    let (Some(observer), Some(catalog)) = (&state.runtime, &state.catalog) else {
        return Ok(Json(RuntimeReport::without_scan(RuntimeState::Unsupported)).into_response());
    };
    let Some(artifact) = observer.read().await? else {
        return Ok(Json(RuntimeReport::without_scan(RuntimeState::Unavailable)).into_response());
    };
    let now = unix_ms().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(RuntimeReport::observed(&artifact, catalog, now)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogQuery {
    service: String,
    limit: Option<usize>,
    cursor: Option<String>,
}

pub(super) async fn logs(
    State(state): State<Diagnostics>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let response = match state.auth.platform_actor(&headers, LOGS_READ) {
        Err(denial) => platform_denial(denial),
        Ok(_) if has_scope(&headers) => StatusCode::BAD_REQUEST.into_response(),
        Ok(actor) => match logs_response(&state, &uri, actor).await {
            Ok(response) => response,
            Err(status) => status.into_response(),
        },
    };
    no_store(response)
}

async fn logs_response(
    state: &Diagnostics,
    uri: &Uri,
    actor: Uuid,
) -> Result<Response, StatusCode> {
    if uri.query().is_none_or(|query| query.len() > 512) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let Query(query) = Query::<LogQuery>::try_from_uri(uri).map_err(|_| StatusCode::BAD_REQUEST)?;
    let limit = query.limit.unwrap_or(PAGE_LIMIT);
    if !catalog::valid_id(&query.service) || !(1..=PAGE_LIMIT).contains(&limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let service = state
        .catalog
        .as_ref()
        .and_then(|catalog| catalog.service(&query.service))
        .ok_or(StatusCode::NOT_FOUND)?;
    let anchored = query.cursor.is_some();
    let Some(observer) = &state.runtime else {
        let report = LogReport::without_page(&service.id, FeedState::Unsupported, None);
        return Ok(Json(report.require_continuity(anchored)?).into_response());
    };
    let artifact = observer.read().await?;
    let now = unix_ms().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let context = CursorContext {
        source: &observer.source,
        actor,
        scope: &service.id,
        now,
    };
    let anchor = query
        .cursor
        .as_deref()
        .map(|cursor| {
            observer
                .source
                .decode_scoped_cursor(actor, &service.id, cursor, now)
        })
        .transpose()?;
    let report = match artifact
        .as_ref()
        .map(|artifact| (artifact.scan(now), &artifact.logs))
    {
        Some((
            Scan::Fresh {
                observed,
                expires,
                services,
            },
            logs,
        )) => {
            let service_name = service.runtime_service();
            match services.0.get(service_name).zip(logs.0.get(service_name)) {
                Some((sample, feed)) => feed.report(
                    FeedContext {
                        id: &service.id,
                        service_name,
                        sample,
                        policy: &observer.events,
                        observed,
                        expires,
                    },
                    context,
                    anchor,
                    limit,
                )?,
                None => LogReport::without_page(&service.id, FeedState::Unsupported, Some(expires)),
            }
        }
        Some((Scan::Stale { expires, .. }, _)) => {
            LogReport::without_page(&service.id, FeedState::Stale, Some(expires))
        }
        _ => LogReport::without_page(&service.id, FeedState::Unavailable, None),
    };
    Ok(Json(report.require_continuity(anchored)?).into_response())
}
