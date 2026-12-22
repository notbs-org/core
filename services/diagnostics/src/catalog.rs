//! Deployment-configured service readiness. No targets come from HTTP callers.

use super::{Diagnostics, FRESH_MS, PROBE_TIMEOUT, Readiness, http_probe, jetstream};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, env, io, path::Path};
use tokio::time::timeout;

const CONFIG: &str = "NABS_DIAGNOSTICS_CATALOG_FILE";
pub(super) const PERMISSION: &str = "platform.services.read";
const LIMIT: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Catalog {
    pub(super) services: Vec<Service>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Service {
    pub(super) id: String,
    display_name: String,
    probe: Probe,
    #[serde(default)]
    runtime_service: Option<String>,
}

impl Service {
    pub(super) fn runtime_service(&self) -> &str {
        self.runtime_service.as_deref().unwrap_or(&self.id)
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Probe {
    Http {
        host: String,
        port: u16,
        path: String,
        ready_status: u16,
    },
    Jetstream {},
    Mongodb {},
    Diagnostics {},
    None {},
}

impl Probe {
    fn valid(&self) -> bool {
        let Self::Http {
            host,
            port,
            path,
            ready_status,
        } = self
        else {
            return true;
        };
        // Private HTTP by operator-selected DNS name or IPv4, direct connection only.
        // No URL authority, userinfo, escapes, query string or arbitrary request headers.
        host.len() <= 253
            && host.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            && *port != 0
            && path.len() <= 128
            && path.starts_with('/')
            && path[1..].split('/').all(|segment| {
                !segment.is_empty()
                    && segment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
            && (200..300).contains(ready_status)
    }

    async fn observe(&self, state: &Diagnostics) -> (Status, Option<String>, Option<u32>) {
        let (status, version) = match self {
            Self::None {} => (Status::Unknown, None),
            Self::Diagnostics {} => (Status::Ready, Some(env!("CARGO_PKG_VERSION").into())),
            Self::Jetstream {} => (jetstream::readiness(&state.broker).await.into(), None),
            Self::Mongodb {} => match &state.mongo {
                Some(mongo) => mongo.server().await,
                None => (Status::Unavailable, None),
            },
            Self::Http {
                host,
                port,
                path,
                ready_status,
            } => return observe_http(host, *port, path, *ready_status).await,
        };
        (status, version, None)
    }
}

async fn observe_http(
    host: &str,
    port: u16,
    path: &str,
    ready_status: u16,
) -> (Status, Option<String>, Option<u32>) {
    match timeout(PROBE_TIMEOUT, http_probe(host, port, path))
        .await
        .ok()
        .flatten()
    {
        Some(answer) if answer.status.as_u16() == ready_status => {
            (Status::Ready, answer.version, answer.unjoined_articles)
        }
        Some(_) => (Status::Unready, None, None),
        None => (Status::Unavailable, None, None),
    }
}

impl Catalog {
    pub(super) fn load() -> io::Result<Option<Self>> {
        let invalid = || io::Error::other(format!("{CONFIG} is not a valid service catalog"));
        let path = match env::var(CONFIG) {
            Ok(path) => path,
            Err(env::VarError::NotPresent) => return Ok(None),
            Err(_) => return Err(invalid()),
        };
        let text = super::read_config(Path::new(&path), 32 * 1024).map_err(|_| invalid())?;
        Self::parse(&text).map(Some).ok_or_else(invalid)
    }

    pub(super) fn parse(text: &str) -> Option<Self> {
        let mut catalog: Self = serde_json::from_str(text).ok()?;
        catalog.services.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        let mut runtime_services = BTreeSet::new();
        if catalog.services.len() > LIMIT
            || catalog
                .services
                .windows(2)
                .any(|pair| pair[0].id == pair[1].id)
            || catalog.services.iter().any(|entry| {
                !valid_id(&entry.id)
                    || entry.display_name.trim().is_empty()
                    || entry.display_name.chars().count() > 80
                    || entry.display_name.chars().any(char::is_control)
                    || !entry.probe.valid()
                    || !super::runtime::valid_service_name(entry.runtime_service())
                    || !runtime_services.insert(entry.runtime_service())
            })
        {
            return None;
        }
        Some(catalog)
    }

    pub(super) fn service(&self, id: &str) -> Option<&Service> {
        let index = self
            .services
            .binary_search_by(|entry| entry.id.as_str().cmp(id))
            .ok()?;
        self.services.get(index)
    }
}

pub(super) fn valid_id(id: &str) -> bool {
    let mut chars = id.bytes();
    id.len() <= 63
        && chars.next().is_some_and(|b| b.is_ascii_lowercase())
        && chars.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    Ready,
    Unready,
    Unavailable,
    Unknown,
}

impl From<Readiness> for Status {
    fn from(readiness: Readiness) -> Self {
        match readiness {
            Readiness::Ready => Self::Ready,
            Readiness::Unready => Self::Unready,
            Readiness::Unreachable => Self::Unavailable,
        }
    }
}

#[derive(Serialize)]
struct Observation<'a> {
    id: &'a str,
    display_name: &'a str,
    readiness: Status,
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unjoined_articles: Option<u32>,
}

#[derive(Serialize)]
struct Report<'a> {
    observed_at_unix_ms: u64,
    expires_at_unix_ms: u64,
    services: Vec<Observation<'a>>,
}

pub(super) async fn services(
    State(state): State<Diagnostics>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    super::platform_observation(&state, &headers, &uri, PERMISSION, async |observed_at| {
        let Some(catalog) = &state.catalog else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        let services = join_all(catalog.services.iter().map(|entry| async {
            let (readiness, version, unjoined_articles) = entry.probe.observe(&state).await;
            Observation {
                id: &entry.id,
                display_name: &entry.display_name,
                readiness,
                version,
                unjoined_articles,
            }
        }))
        .await;
        Json(Report {
            observed_at_unix_ms: observed_at,
            expires_at_unix_ms: observed_at + FRESH_MS,
            services,
        })
        .into_response()
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn inventory_has_stable_distinct_ids_and_bounded_trusted_targets() {
        let entry = |id, probe| json!({"id": id, "display_name": "A service", "probe": probe});
        let http = |host, path| json!({"kind": "http", "host": host, "port": 8080, "path": path, "ready_status": 204});
        let first = entry("z-data", http("owner.internal", "/health/ready"));
        let second = entry("a-worker", json!({"kind": "none"}));
        let parse = |rows| Catalog::parse(&json!({"services": rows}).to_string());
        let catalog = parse(vec![first.clone(), second]).unwrap();
        assert_eq!(catalog.services[0].id, "a-worker");
        assert!(parse(vec![first.clone(), first]).is_none());
        for probe in [
            http("user@owner.internal", "/health/ready"),
            http("owner.internal", "//external"),
            http("owner.internal", "/health/ready?next=1"),
            json!({"kind":"none","url":"https://external"}),
        ] {
            assert!(parse(vec![entry("data", probe)]).is_none());
        }
        assert!(parse(vec![entry("Bad ID", json!({"kind":"none"}))]).is_none());
    }

    #[tokio::test]
    async fn projects_only_usable_readiness_and_version_from_live_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            for response in [
                "HTTP/1.1 200 OK\r\nX-Nabs-Service-Version: 1.2.3\r\nX-Nabs-Unjoined-Articles: 2\r\nContent-Length: 6\r\n\r\nsecret",
                "HTTP/1.1 200 OK\r\nX-Nabs-Service-Version: secret\r\nContent-Length: 0\r\n\r\n",
                "HTTP/1.1 200 OK\r\nX-Nabs-Service-Version: 1.0.0\r\nX-Nabs-Service-Version: 2.0.0\r\nContent-Length: 0\r\n\r\n",
                "HTTP/1.1 302 Found\r\nLocation: /health/other\r\nContent-Length: 0\r\n\r\n",
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut input = [0; 512];
                let _ = socket.read(&mut input).await.unwrap();
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let observe = || observe_http("127.0.0.1", port, "/health/ready", 200);
        assert_eq!(
            observe().await,
            (Status::Ready, Some("1.2.3".into()), Some(2))
        );
        assert_eq!(observe().await, (Status::Ready, None, None));
        assert_eq!(observe().await, (Status::Ready, None, None));
        assert_eq!(observe().await, (Status::Unready, None, None));
        task.await.unwrap();
        assert_eq!(observe().await, (Status::Unavailable, None, None));
    }
}
