//! Read attachments of received mail through the Documents owner, with the caller's credentials.
use crate::{Scope, owner_http};
use axum::http::{HeaderValue, StatusCode};
use nabs_owner_http::hyper_transport::Peer;
use std::{env, io, sync::Arc};
use tokio::sync::Semaphore;
use uuid::Uuid;

const MAX_IN_FLIGHT: usize = 4;

pub(super) struct DocumentsOwner {
    peer: Peer,
    slots: Semaphore,
}

impl DocumentsOwner {
    pub(super) fn from_env() -> io::Result<Option<Arc<Self>>> {
        const SETTING: &str = "NABS_PROCUREMENT_DOCUMENTS_AUTHORITY";
        let authority = match env::var(SETTING) {
            Ok(value) => value,
            Err(env::VarError::NotPresent) => return Ok(None),
            Err(_) => {
                return Err(io::Error::other(format!(
                    "{SETTING} must be a private HTTP authority"
                )));
            }
        };
        let peer = Peer::new(&authority, &authority, owner_http::OWNER_TIMEOUT)
            .map_err(|_| io::Error::other(format!("{SETTING} must be a private HTTP authority")))?;
        Ok(Some(Arc::new(Self {
            peer,
            slots: Semaphore::new(MAX_IN_FLIGHT),
        })))
    }

    /// The bytes of an accepted attachment of a received mail, with its media type, read with
    /// the caller's credentials (`documents.mail.read`).
    pub(super) async fn mail_attachment(
        &self,
        scope: Scope,
        bearer: &HeaderValue,
        mail: Uuid,
        index: u32,
        media_types: &[&str],
        max_bytes: usize,
    ) -> Result<(String, Vec<u8>), StatusCode> {
        let _permit = self
            .slots
            .try_acquire()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let path = format!("/v1/documents/mail/{mail}/attachments/{index}");
        owner_http::get_file_from(&self.peer, bearer, scope, path, media_types, max_bytes)
            .await
            .map_err(|error| match error {
                owner_http::Failure::Unauthenticated => StatusCode::UNAUTHORIZED,
                owner_http::Failure::Forbidden => StatusCode::FORBIDDEN,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            })?
            .ok_or(StatusCode::NOT_FOUND)
    }
}
