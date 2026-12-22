//! The builds the services run, read from their `GET /v1/version`. The targets come from
//! the deployment (`NABS_VERSION_TARGETS=name=host:port,...`), never from HTTP callers.

use super::PROBE_TIMEOUT;
use axum::{body::Bytes, http::header};
use futures_util::future::join_all;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::Request;
use hyper_util::rt::TokioIo;
use nabs_service_runtime::version::{PATH, Version};
use tokio::{net::TcpStream, time::timeout};

const CONFIG: &str = "NABS_VERSION_TARGETS";
/// The Compose profiles the installation runs; unset or empty: every module.
const PROFILES: &str = "NABS_PROFILES";
const LIMIT: usize = 32;
const MAX_BODY: usize = 4096;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Targets(Vec<Target>);

#[derive(Debug, PartialEq, Eq)]
struct Target {
    service: String,
    host: String,
    port: u16,
}

impl Targets {
    /// Unset or invalid configuration reports only Diagnostics itself.
    pub(super) fn from_env() -> Self {
        let parsed = std::env::var(CONFIG)
            .ok()
            .and_then(|text| Self::parse(&text))
            .map(|targets| targets.selected(std::env::var(PROFILES).ok().as_deref()));
        if parsed.is_none() && std::env::var_os(CONFIG).is_some() {
            tracing::warn!("{CONFIG} is invalid; reporting only the Diagnostics build");
        }
        parsed.unwrap_or_default()
    }

    /// Name, host and port of every service of the deployment.
    pub(super) fn all(&self) -> impl Iterator<Item = (&str, &str, u16)> {
        self.0
            .iter()
            .map(|target| (target.service.as_str(), target.host.as_str(), target.port))
    }

    /// Where the deployment says a service listens.
    pub(super) fn address(&self, service: &str) -> Option<(&str, u16)> {
        let target = self.0.iter().find(|target| target.service == service)?;
        Some((&target.host, target.port))
    }

    /// A module the company did not choose is not a fault: leave it out.
    fn selected(mut self, profiles: Option<&str>) -> Self {
        let profiles: Vec<&str> = profiles
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|profile| !profile.is_empty())
            .collect();
        if !profiles.is_empty() {
            self.0.retain(|target| {
                let profile = match target.service.as_str() {
                    "procurement" => "purchasing",
                    name @ ("sales" | "inventory" | "manufacturing") => name,
                    _ => return true,
                };
                profiles.contains(&profile)
            });
        }
        self
    }

    pub(super) fn parse(text: &str) -> Option<Self> {
        let targets = text
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                let (service, address) = entry.split_once('=')?;
                let (host, port) = address.rsplit_once(':')?;
                let port = port.parse::<u16>().ok().filter(|port| *port != 0)?;
                let valid_host = !host.is_empty()
                    && host.len() <= 253
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'));
                (super::catalog::valid_id(service) && valid_host).then(|| Target {
                    service: service.to_owned(),
                    host: host.to_owned(),
                    port,
                })
            })
            .collect::<Option<Vec<Target>>>()?;
        (targets.len() <= LIMIT).then_some(Self(targets))
    }

    /// Diagnostics first, then every service that answers with its own valid build.
    pub(super) async fn builds(&self) -> Vec<Version> {
        let own = Version::from_env("diagnostics");
        let others = join_all(self.0.iter().map(|target| async move {
            timeout(PROBE_TIMEOUT, read(&target.host, target.port))
                .await
                .ok()
                .flatten()
                .filter(|version| version.is_valid() && version.service == target.service)
        }))
        .await;
        std::iter::once(own)
            .chain(others.into_iter().flatten())
            .collect()
    }
}

async fn read(host: &str, port: u16) -> Option<Version> {
    let stream = TcpStream::connect((host, port)).await.ok()?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .ok()?;
    let request = Request::get(PATH)
        .header(header::HOST, host)
        .header(header::CONNECTION, "close")
        .body(Empty::<Bytes>::new())
        .ok()?;
    let mut task = tokio::task::JoinSet::new();
    task.spawn(connection);
    let response = sender.send_request(request).await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body = Limited::new(response.into_body(), MAX_BODY)
        .collect()
        .await
        .ok()?
        .to_bytes();
    serde_json::from_slice(&body).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn accepts_only_operator_style_targets() {
        let parsed = Targets::parse("sales=sales:8092, master-data=master-data:8080").unwrap();
        assert_eq!(parsed.0.len(), 2);
        assert_eq!(parsed.0[1].host, "master-data");
        assert_eq!(Targets::parse(""), Some(Targets::default()));
        for bad in [
            "sales",
            "sales=sales",
            "Sales=sales:8092",
            "sales=user@sales:8092",
            "sales=sales:0",
            "sales=sales/x:8092",
        ] {
            assert_eq!(Targets::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_module_that_was_not_chosen_is_left_out() {
        let names = |profiles| {
            let all = "registry=registry:8096,sales=sales:8092,procurement=procurement:8094";
            let targets = Targets::parse(all).unwrap().selected(profiles);
            targets
                .all()
                .map(|(name, ..)| name.to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(None), ["registry", "sales", "procurement"]);
        assert_eq!(names(Some("")), ["registry", "sales", "procurement"]);
        assert_eq!(
            names(Some("purchasing,diagnostics")),
            ["registry", "procurement"]
        );
    }

    #[tokio::test]
    async fn keeps_only_valid_answers_of_the_named_service() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            for body in [
                r#"{"service":"sales","commit":"0123456789abcdef0123456789abcdef01234567","built_at":"2026-12-15T09:30:00Z"}"#,
                r#"{"service":"inventory","commit":null,"built_at":null}"#,
                r#"{"service":"sales","commit":"main","built_at":null}"#,
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut input = [0; 512];
                let _ = socket.read(&mut input).await.unwrap();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let targets = Targets::parse(&format!("sales=127.0.0.1:{port}")).unwrap();
        let first = targets.builds().await;
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].service, "diagnostics");
        assert_eq!(first[1].built_at.as_deref(), Some("2026-12-15T09:30:00Z"));
        assert_eq!(targets.builds().await.len(), 1);
        assert_eq!(targets.builds().await.len(), 1);
        task.await.unwrap();
        assert_eq!(targets.builds().await.len(), 1);
    }
}
