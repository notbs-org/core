//! Authorize business references through each owner's scoped APIs.
//!
//! A client-supplied `{kind, id}` is only a claim. Documents asks the owner of
//! that kind to read the record with the caller's own credentials and scope; a
//! read never confers attach permission. Without a configured attach check,
//! the owner can only authorize reads.
use crate::model::Entity;
use axum::http::{HeaderMap, StatusCode, header};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{Request, body::Bytes};
use hyper_util::rt::TokioIo;
use nabs_identity::Scope;
use serde::Deserialize;
use std::{collections::BTreeMap, io, time::Duration};
use tokio::{net::TcpStream, task::JoinSet, time::timeout};

const OWNER_TIMEOUT: Duration = Duration::from_secs(3);
/// Rendering a PDF takes longer than a status read.
const PRINT_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Allowed,
    /// The owner denies or does not know the record; callers must not tell which.
    Hidden,
    Unavailable,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    host: String,
    port: u16,
    path: String,
    #[serde(default)]
    attach_path: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Owners {
    by_kind: BTreeMap<String, Owner>,
}

pub(crate) fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

fn valid_path(path: &str) -> bool {
    path.starts_with("/v1/")
        && path.matches("{id}").count() == 1
        && path
            .replace("{id}", "")
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-_".contains(&b))
}

impl Owners {
    pub(crate) fn parse(json: &str) -> io::Result<Self> {
        let by_kind: BTreeMap<String, Owner> = serde_json::from_str(json)
            .map_err(|_| io::Error::other("Invalid Documents entity owner configuration"))?;
        for (kind, owner) in &by_kind {
            if !crate::model::valid_kind(kind)
                || !valid_host(&owner.host)
                || owner.port == 0
                || !valid_path(&owner.path)
                || owner
                    .attach_path
                    .as_ref()
                    .is_some_and(|path| !valid_path(path) || path == &owner.path)
            {
                return Err(io::Error::other(
                    "Invalid Documents entity owner configuration",
                ));
            }
        }
        Ok(Self { by_kind })
    }

    pub(crate) fn from_env() -> io::Result<Self> {
        let Ok(path) = std::env::var("DOCUMENTS_ENTITY_OWNERS") else {
            return Ok(Self {
                by_kind: BTreeMap::new(),
            });
        };
        let json = std::fs::read_to_string(path)
            .map_err(|_| io::Error::other("Cannot read the Documents entity owner file"))?;
        Self::parse(&json)
    }

    pub(crate) fn knows(&self, kind: &str) -> bool {
        self.by_kind.contains_key(kind)
    }

    pub(crate) async fn authorize(
        &self,
        headers: &HeaderMap,
        scope: Scope,
        entity: &Entity,
    ) -> Verdict {
        self.check(headers, scope, entity, false).await
    }

    async fn check(
        &self,
        headers: &HeaderMap,
        scope: Scope,
        entity: &Entity,
        attach: bool,
    ) -> Verdict {
        let Some(owner) = self.by_kind.get(&entity.kind) else {
            return Verdict::Hidden;
        };
        let Some(path) = (if attach {
            owner.attach_path.as_deref()
        } else {
            Some(owner.path.as_str())
        }) else {
            return Verdict::Hidden;
        };
        let path = path.replace("{id}", &entity.id.to_string());
        match read_status(&owner.host, owner.port, &path, headers, scope).await {
            Some(StatusCode::OK) if !attach => Verdict::Allowed,
            Some(StatusCode::NO_CONTENT) if attach => Verdict::Allowed,
            Some(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) => {
                Verdict::Hidden
            }
            _ => Verdict::Unavailable,
        }
    }

    pub(crate) async fn can_attach(
        &self,
        headers: &HeaderMap,
        scope: Scope,
        entity: &Entity,
    ) -> Verdict {
        match self.authorize(headers, scope, entity).await {
            Verdict::Allowed => self.check(headers, scope, entity, true).await,
            other => other,
        }
    }

    pub(crate) async fn all_allowed(
        &self,
        headers: &HeaderMap,
        scope: Scope,
        entities: &[Entity],
        attach: bool,
    ) -> Verdict {
        if entities.is_empty() {
            return Verdict::Hidden;
        }
        let mut tasks = JoinSet::new();
        for entity in entities {
            let (owners, headers, entity) = (self.clone(), headers.clone(), entity.clone());
            tasks.spawn(async move {
                if attach {
                    owners.can_attach(&headers, scope, &entity).await
                } else {
                    owners.authorize(&headers, scope, &entity).await
                }
            });
        }
        let mut verdict = Verdict::Allowed;
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Verdict::Allowed) => {}
                Ok(Verdict::Hidden) => return Verdict::Hidden,
                _ => verdict = Verdict::Unavailable,
            }
        }
        verdict
    }
}

/// What a record's owner prints: the PDF at `{path}/pdf`, the EN 16931 XML of a sales invoice
/// at `{path}/xml`, the document that cancels it at `{path}/cancellation/pdf` or `…/xml`, a credit
/// note over a part of it at `{path}/credits/{credit_id}/pdf` or `…/xml`, or the delivery note of a sales order's shipment at
/// `{path}/shipments/{shipment_id}/delivery-note`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Print {
    Pdf,
    InvoiceXml,
    Cancellation,
    CancellationXml,
    Credit(uuid::Uuid),
    CreditXml(uuid::Uuid),
    DeliveryNote(uuid::Uuid),
}

impl Print {
    fn suffix(self) -> String {
        match self {
            Self::Pdf => "/pdf".into(),
            Self::InvoiceXml => "/xml".into(),
            Self::Cancellation => "/cancellation/pdf".into(),
            Self::CancellationXml => "/cancellation/xml".into(),
            Self::Credit(credit) => format!("/credits/{credit}/pdf"),
            Self::CreditXml(credit) => format!("/credits/{credit}/xml"),
            Self::DeliveryNote(shipment) => format!("/shipments/{shipment}/delivery-note"),
        }
    }

    fn is_xml(self) -> bool {
        matches!(
            self,
            Self::InvoiceXml | Self::CancellationXml | Self::CreditXml(_)
        )
    }

    pub(crate) fn media_type(self) -> &'static str {
        if self.is_xml() {
            "application/xml"
        } else {
            crate::content::PDF
        }
    }

    fn extension(self) -> &'static str {
        if self.is_xml() { "xml" } else { "pdf" }
    }

    /// The bytes must be what the media type claims: a PDF, or an XML e-invoice (CII or UBL,
    /// without a document type declaration) as the inbound mail filter accepts it.
    fn accepts(self, bytes: &[u8]) -> bool {
        if self.is_xml() {
            crate::mail_intake::classify(None, "application/xml", bytes)
                == Ok(crate::mail_intake::Kind::EInvoice)
        } else {
            bytes.starts_with(b"%PDF-")
        }
    }
}

/// A printable file of a record, read from its owner with the caller's own credentials. Only
/// `200` with the expected media type and content within the size limit counts.
pub(crate) enum Printable {
    File { file_name: String, bytes: Vec<u8> },
    Refused(Verdict),
}

impl Owners {
    pub(crate) async fn printable(
        &self,
        headers: &HeaderMap,
        scope: Scope,
        entity: &Entity,
        print: Print,
        max_bytes: usize,
    ) -> Printable {
        let Some(owner) = self.by_kind.get(&entity.kind) else {
            return Printable::Refused(Verdict::Hidden);
        };
        let Some(bearer) = headers.get(header::AUTHORIZATION) else {
            return Printable::Refused(Verdict::Hidden);
        };
        let path = format!(
            "{}{}",
            owner.path.replace("{id}", &entity.id.to_string()),
            print.suffix()
        );
        let Ok(request) = Request::get(path)
            .header(header::HOST, &owner.host)
            .header(header::CONNECTION, "close")
            .header(header::AUTHORIZATION, bearer)
            .header("X-Nabs-Tenant", scope.tenant.to_string())
            .header("X-Nabs-Organization", scope.organization.to_string())
            .body(Empty::<Bytes>::new())
        else {
            return Printable::Refused(Verdict::Unavailable);
        };
        let (host, port) = (owner.host.clone(), owner.port);
        let fetched = timeout(PRINT_TIMEOUT, async move {
            let socket = TcpStream::connect((host.as_str(), port)).await.ok()?;
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(socket))
                    .await
                    .ok()?;
            let mut task = JoinSet::new();
            task.spawn(connection);
            let response = sender.send_request(request).await.ok()?;
            let status = response.status();
            if status != StatusCode::OK {
                return Some((status, None));
            }
            let typed = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .is_some_and(|value| value.trim() == print.media_type());
            let name = response
                .headers()
                .get(header::CONTENT_DISPOSITION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split_once("filename=\""))
                .and_then(|(_, rest)| rest.split_once('"'))
                .map(|(name, _)| name.to_owned());
            let body = Limited::new(response.into_body(), max_bytes)
                .collect()
                .await
                .ok()?
                .to_bytes();
            Some((status, typed.then(|| (name, body.to_vec()))))
        })
        .await
        .ok()
        .flatten();
        match fetched {
            Some((StatusCode::OK, Some((name, bytes)))) if print.accepts(&bytes) => {
                let file_name = name
                    .filter(|name| {
                        (1..=100).contains(&name.len())
                            && name
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                    })
                    .unwrap_or_else(|| format!("{}.{}", entity.kind, print.extension()));
                Printable::File { file_name, bytes }
            }
            Some((
                StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::NOT_FOUND
                | StatusCode::CONFLICT,
                _,
            )) => Printable::Refused(Verdict::Hidden),
            _ => Printable::Refused(Verdict::Unavailable),
        }
    }
}

async fn read_status(
    host: &str,
    port: u16,
    path: &str,
    headers: &HeaderMap,
    scope: Scope,
) -> Option<StatusCode> {
    let bearer = headers.get(header::AUTHORIZATION)?;
    let request = Request::get(path)
        .header(header::HOST, host)
        .header(header::CONNECTION, "close")
        .header(header::AUTHORIZATION, bearer)
        .header("X-Nabs-Tenant", scope.tenant.to_string())
        .header("X-Nabs-Organization", scope.organization.to_string())
        .body(Empty::<Bytes>::new())
        .ok()?;
    timeout(OWNER_TIMEOUT, async move {
        let socket = TcpStream::connect((host, port)).await.ok()?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
            .await
            .ok()?;
        let mut task = JoinSet::new();
        task.spawn(connection);
        // The status alone is the verdict: no redirects and no body is read.
        let response = sender.send_request(request).await.ok()?;
        Some(response.status())
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_well_formed_owner_configuration() {
        let ok = r#"{"article":{"host":"master-data","port":8080,"path":"/v1/articles/{id}"}}"#;
        let owners = Owners::parse(ok).expect("valid");
        assert!(owners.knows("article") && !owners.knows("order"));
        for bad in [
            r#"{"Article":{"host":"h","port":1,"path":"/v1/a/{id}"}}"#,
            r#"{"article":{"host":"h/x","port":1,"path":"/v1/a/{id}"}}"#,
            r#"{"article":{"host":"h","port":1,"path":"/v1/a/"}}"#,
            r#"{"article":{"host":"h","port":1,"path":"/other/{id}"}}"#,
            r#"{"article":{"host":"h","port":1,"path":"/v1/{id}/{id}"}}"#,
            r#"{"article":{"host":"h","port":1,"path":"/v1/a/{id}?x=1"}}"#,
            r#"{"article":{"host":"h","port":1,"path":"/v1/a/{id}","extra":1}}"#,
            r#"{"article":{"host":"h","port":1,"path":"/v1/a/{id}","attach_path":"/v1/a/{id}"}}"#,
            r#"{"article":{"host":"h","port":1,"path":"/v1/a/{id}","attach_path":"/v1/a/{id}?attach"}}"#,
            "not json",
        ] {
            assert!(Owners::parse(bad).is_err(), "{bad}");
        }
    }
}
