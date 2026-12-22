//! Diagnostic observations and the owner boundary for restarting and updating services.
mod catalog;
mod heartbeat;
mod jetstream;
mod mongo;
mod observation;
mod restart;
mod runtime;
mod versions;

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use http_body_util::Empty;
use hyper::{Request, body::Bytes};
use hyper_util::rt::TokioIo;
use nabs_identity::{Auth, Denial, ORGANIZATION_HEADER, TENANT_HEADER};
use nabs_messaging::{ConnectOptions, Connection};
use serde::Serialize;
use std::{
    env, fs,
    io::{self, Read},
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::timeout,
};

const PERMISSION: &str = "platform.health.read";
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const FRESH_MS: u64 = 10_000;

#[derive(Clone)]
struct Diagnostics {
    auth: Auth,
    broker: Connection,
    heartbeat: heartbeat::Observer,
    probes: Arc<Semaphore>,
    catalog: Option<Arc<catalog::Catalog>>,
    mongo: Option<mongo::Observer>,
    runtime: Option<Arc<runtime::Observer>>,
    versions: Arc<versions::Targets>,
}

#[derive(Clone, Copy)]
struct Target {
    id: &'static str,
    host: &'static str,
    port: u16,
    path: &'static str,
    healthy_status: StatusCode,
}

// This small adapter probes only services from the trusted Compose deployment.
// Neither a browser-supplied URL nor an upstream response body leaves it.
const MASTER_DATA: Target = Target {
    id: "master-data",
    host: "master-data",
    port: 8080,
    path: "/health/ready",
    healthy_status: StatusCode::NO_CONTENT,
};
const MANUFACTURING: Target = Target {
    id: "manufacturing",
    host: "manufacturing",
    port: 8090,
    path: "/health/ready",
    healthy_status: StatusCode::NO_CONTENT,
};
#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Readiness {
    Ready,
    Unready,
    Unreachable,
}

#[derive(Serialize)]
struct Observation {
    service: &'static str,
    readiness: Readiness,
}

#[derive(Serialize)]
struct Report {
    observed_at_unix_ms: u64,
    application_checks: [Observation; 3],
    jetstream: jetstream::Counters,
    article_relay_heartbeat: heartbeat::Report,
    /// Articles whose stock from an older release Inventory could not take over; null when
    /// Inventory does not answer.
    unjoined_articles: Option<u32>,
}

async fn answer(host: &str, port: u16, path: &str) -> Option<axum::http::response::Parts> {
    let stream = TcpStream::connect((host, port)).await.ok()?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .ok()?;
    let request = Request::get(path)
        .header(header::HOST, host)
        .header(header::CONNECTION, "close")
        .body(Empty::<Bytes>::new())
        .ok()?;
    let mut task = tokio::task::JoinSet::new();
    task.spawn(connection);
    Some(sender.send_request(request).await.ok()?.into_parts().0)
}

async fn http_probe(host: &str, port: u16, path: &str) -> Option<(StatusCode, Option<String>)> {
    let response = answer(host, port, path).await?;
    let advertised = response.headers.get_all("x-nabs-service-version");
    let mut values = advertised.iter();
    let version = match (values.next(), values.next()) {
        (Some(value), None) => value.to_str().ok().and_then(release_version),
        _ => None,
    };
    Some((response.status, version))
}

/// Inventory says when it is ready how much old stock it could not take over.
async fn unjoined_articles(targets: &versions::Targets) -> Option<u32> {
    let (host, port) = targets.address("inventory")?;
    let response = timeout(PROBE_TIMEOUT, answer(host, port, "/health/ready"));
    let response = response.await.ok()??;
    match response.headers.get("x-nabs-unjoined-articles") {
        _ if !response.status.is_success() => None,
        Some(count) => count.to_str().ok()?.parse().ok(),
        None => Some(0),
    }
}

fn release_version(value: &str) -> Option<String> {
    if value.len() > 32 {
        return None;
    }
    let version = nabs_messaging::Version::parse(value).ok()?;
    (version.pre.is_empty() && version.build.is_empty()).then(|| value.to_owned())
}

async fn observe(target: Target) -> Observation {
    let status = timeout(
        PROBE_TIMEOUT,
        http_probe(target.host, target.port, target.path),
    )
    .await
    .ok()
    .flatten()
    .map(|(code, _)| code);
    let readiness = match status {
        Some(code) if code == target.healthy_status => Readiness::Ready,
        Some(_) => Readiness::Unready,
        None => Readiness::Unreachable,
    };
    Observation {
        service: target.id,
        readiness,
    }
}

async fn health(State(state): State<Diagnostics>, headers: HeaderMap) -> Response {
    let response = match state.auth.authorize_platform(&headers, PERMISSION) {
        Ok(()) => match state.probes.try_acquire() {
            Ok(_permit) => report(&state).await,
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        Err(denial) => platform_denial(denial),
    };
    ([(header::CACHE_CONTROL, "no-store")], response).into_response()
}

fn platform_denial(denial: Denial) -> Response {
    match denial {
        Denial::Unauthenticated => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response(),
        _ => StatusCode::FORBIDDEN.into_response(),
    }
}

async fn platform_observation(
    state: &Diagnostics,
    headers: &HeaderMap,
    uri: &Uri,
    permission: &str,
    observe: impl AsyncFnOnce(u64) -> Response,
) -> Response {
    let response = match state.auth.authorize_platform(headers, permission) {
        Err(denial) => platform_denial(denial),
        Ok(())
            if uri.query().is_some()
                || headers.contains_key(TENANT_HEADER)
                || headers.contains_key(ORGANIZATION_HEADER) =>
        {
            StatusCode::BAD_REQUEST.into_response()
        }
        Ok(()) => match (state.probes.try_acquire(), unix_ms()) {
            (Ok(_permit), Some(observed_at)) => observe(observed_at).await,
            _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
    };
    ([(header::CACHE_CONTROL, "no-store")], response).into_response()
}

fn unix_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
}

async fn report(state: &Diagnostics) -> Response {
    let (master_data, manufacturing, (jetstream_health, jetstream), unjoined_articles) = tokio::join!(
        observe(MASTER_DATA),
        observe(MANUFACTURING),
        jetstream::observe(&state.broker),
        unjoined_articles(&state.versions)
    );
    match unix_ms() {
        Some(observed_at_unix_ms) => Json(Report {
            observed_at_unix_ms,
            application_checks: [master_data, manufacturing, jetstream_health],
            jetstream,
            article_relay_heartbeat: state.heartbeat.report(&state.broker),
            unjoined_articles,
        })
        .into_response(),
        None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

fn required(name: &str) -> io::Result<String> {
    env::var(name).map_err(|_| io::Error::other(format!("{name} is required")))
}

fn read_config(path: &Path, limit: u64) -> io::Result<String> {
    // Error messages name the configuration setting at the call site, never its contents.
    let mut text = String::new();
    fs::File::open(path)?
        .take(limit + 1)
        .read_to_string(&mut text)?;
    if u64::try_from(text.len()).is_ok_and(|bytes| bytes <= limit) {
        Ok(text)
    } else {
        Err(io::Error::other("configuration exceeds size limit"))
    }
}

#[tokio::main]
async fn main() -> io::Result<()> {
    tracing_subscriber::fmt().json().init();
    let auth = Auth::load(
        &required("NABS_IDENTITY_POLICY")?,
        &required("NABS_ISSUER_JWKS")?,
    )?;
    let catalog = catalog::Catalog::load()?.map(Arc::new);
    let runtime = runtime::Observer::load(catalog.as_deref())?.map(Arc::new);
    let mongo = mongo::Observer::load().await?;
    let restart = restart::routes(auth.clone());
    let (broker, heartbeat) = heartbeat::Observer::connect(
        &required("NATS_URL")?,
        ConnectOptions::with_user_and_password(
            "platform_diagnostics".into(),
            required("NATS_PASSWORD")?,
        )
        .custom_inbox_prefix("_INBOX.platform-diagnostics")
        .connection_timeout(PROBE_TIMEOUT)
        .retry_on_initial_connect(),
    )
    .await
    .map_err(io::Error::other)?;
    let listener =
        TcpListener::bind(env::var("NABS_BIND").unwrap_or_else(|_| "127.0.0.1:8091".into()))
            .await?;
    tracing::info!("Application diagnostics listening");
    axum::serve(
        listener,
        Router::new()
            .route("/health/live", get(|| async { StatusCode::NO_CONTENT }))
            .merge(nabs_service_runtime::version::router("diagnostics"))
            .route("/v1/admin/application-health", get(health))
            .route("/v1/admin/services", get(catalog::services))
            .route("/v1/admin/databases", get(mongo::databases))
            .route("/v1/admin/nats", get(jetstream::diagnostics))
            .route("/v1/admin/runtime", get(runtime::inventory))
            .route("/v1/admin/diagnostic-logs", get(runtime::logs))
            .with_state(Diagnostics {
                auth,
                broker,
                heartbeat,
                probes: Arc::new(Semaphore::new(4)),
                catalog,
                mongo,
                runtime,
                versions: Arc::new(versions::Targets::from_env()),
            })
            .merge(restart)
            .layer(axum::middleware::map_response(
                nabs_owner_http::problem::fill_empty_errors,
            )),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn health_response_serializes_unavailable_measurements_as_null() {
        let report = Report {
            observed_at_unix_ms: 42,
            application_checks: [
                Observation {
                    service: "master-data",
                    readiness: Readiness::Ready,
                },
                Observation {
                    service: "manufacturing",
                    readiness: Readiness::Unready,
                },
                Observation {
                    service: "jetstream",
                    readiness: Readiness::Unreachable,
                },
            ],
            jetstream: jetstream::Counters::default(),
            article_relay_heartbeat: heartbeat::Report::default(),
            unjoined_articles: Some(2),
        };
        assert_eq!(
            serde_json::to_value(report).unwrap(),
            json!({
                "observed_at_unix_ms": 42,
                "application_checks": [
                    {"service": "master-data", "readiness": "ready"},
                    {"service": "manufacturing", "readiness": "unready"},
                    {"service": "jetstream", "readiness": "unreachable"}
                ],
                "jetstream": {
                    "stream": null, "consumer": null,
                    "pipeline_consumers": {"inventory_sales": null}
                },
                "article_relay_heartbeat": {
                    "state": "unavailable", "interval_seconds": null, "instance_id": null, "age_seconds": null
                },
                "unjoined_articles": 2
            })
        );
    }

    #[tokio::test]
    async fn reads_what_stock_inventory_could_not_take_over() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let targets = versions::Targets::parse(&format!("inventory=127.0.0.1:{port}")).unwrap();
        let task = tokio::spawn(async move {
            for answer in [
                "204 No Content\r\nX-Nabs-Unjoined-Articles: 2",
                "204 No Content",
                "503 Service Unavailable\r\nContent-Length: 0",
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let _ = socket.read(&mut [0; 512]).await.unwrap();
                let answer = format!("HTTP/1.1 {answer}\r\n\r\n");
                socket.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        assert_eq!(unjoined_articles(&targets).await, Some(2));
        assert_eq!(unjoined_articles(&targets).await, Some(0));
        assert_eq!(unjoined_articles(&targets).await, None);
        task.await.unwrap();
        assert_eq!(unjoined_articles(&versions::Targets::default()).await, None);
    }

    #[tokio::test]
    async fn distinguishes_error_responses_from_disconnected_services() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = Target {
            host: "127.0.0.1",
            port: listener.local_addr().unwrap().port(),
            ..MASTER_DATA
        };
        let job = tokio::spawn(async move {
            for wire in [
                b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".as_slice(),
                b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .as_slice(),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut input = [0u8; 512];
                let _ = socket.read(&mut input).await.unwrap();
                socket.write_all(wire).await.unwrap();
            }
        });
        assert_eq!(observe(target).await.readiness, Readiness::Ready);
        assert_eq!(observe(target).await.readiness, Readiness::Unready);
        job.await.unwrap();
        assert_eq!(observe(target).await.readiness, Readiness::Unreachable);
    }
}
