//! The operator-owned observation file and signed log cursors over its windows.

use axum::{
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use nabs_identity::{ORGANIZATION_HEADER, TENANT_HEADER};
use ring::{hmac, rand::SystemRandom};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Semaphore;
use uuid::Uuid;

pub(super) const RUNTIME_READ: &str = "platform.runtime.read";
pub(super) const LOGS_READ: &str = "platform.logs.read";
const ARTIFACT_BYTES: u64 = 5 * 1024 * 1024;
pub(super) const FRESH_MS: u64 = 30_000;
pub(super) const RETENTION_MS: u64 = 24 * 60 * 60 * 1000;
pub(super) const MAX_TIMESTAMP: u64 = 253_402_300_799_999;
pub(super) const PAGE_LIMIT: usize = 100;

pub(super) struct Source {
    project: String,
    path: PathBuf,
    readers: Arc<Semaphore>,
    signing_key: hmac::Key,
}

impl Source {
    pub(super) fn at_path(project: String, path: PathBuf) -> io::Result<Self> {
        if project.is_empty()
            || project.len() > 63
            || matches!(project.as_str(), "nabs" | "nabs-preview")
            || !project.bytes().enumerate().all(|(index, byte)| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || (index > 0 && matches!(byte, b'-' | b'_'))
            })
        {
            return Err(io::Error::other("Invalid diagnostics project"));
        }
        Ok(Self {
            project,
            path,
            readers: Arc::new(Semaphore::new(2)),
            signing_key: hmac::Key::generate(hmac::HMAC_SHA256, &SystemRandom::new())
                .map_err(|_| io::Error::other("Cannot initialize diagnostics cursor key"))?,
        })
    }

    pub(super) async fn read<T: Send + 'static>(
        self: &Arc<Self>,
        decode: fn(&[u8], &str) -> Option<T>,
    ) -> Result<Option<T>, StatusCode> {
        let permit = Arc::clone(&self.readers)
            .try_acquire_owned()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let source = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let bytes = read_artifact(&source.path)?;
            decode(&bytes, &source.project)
        })
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    }

    fn signed_message(&self, actor: Uuid, scope: &str, payload: &[u8]) -> Vec<u8> {
        let mut message = Vec::with_capacity(17 + payload.len() + self.project.len() + scope.len());
        message.extend_from_slice(actor.as_bytes());
        message.extend_from_slice(payload);
        message.extend_from_slice(self.project.as_bytes());
        if !scope.is_empty() {
            message.push(0);
            message.extend_from_slice(scope.as_bytes());
        }
        message
    }

    fn encode_scoped_cursor(&self, actor: Uuid, scope: &str, anchor: Anchor) -> String {
        let mut data = Vec::with_capacity(65);
        data.push(anchor.direction as u8);
        data.extend_from_slice(anchor.generation.as_bytes());
        data.extend_from_slice(&anchor.position.to_be_bytes());
        data.extend_from_slice(&anchor.issued_at.to_be_bytes());
        let tag = hmac::sign(&self.signing_key, &self.signed_message(actor, scope, &data));
        data.extend_from_slice(tag.as_ref());
        URL_SAFE_NO_PAD.encode(data)
    }

    pub(super) fn decode_scoped_cursor(
        &self,
        actor: Uuid,
        scope: &str,
        token: &str,
        now: u64,
    ) -> Result<Anchor, StatusCode> {
        if token.len() != 87 {
            return Err(StatusCode::BAD_REQUEST);
        }
        let bytes: [u8; 65] = URL_SAFE_NO_PAD
            .decode(token)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(StatusCode::BAD_REQUEST)?;
        let (payload, tag) = bytes.split_at(33);
        // A cursor from a prior Diagnostics process has an obsolete signing key.
        hmac::verify(
            &self.signing_key,
            &self.signed_message(actor, scope, payload),
            tag,
        )
        .map_err(|_| StatusCode::GONE)?;
        let direction = match bytes[0] {
            0 => Direction::Before,
            1 => Direction::After,
            _ => return Err(StatusCode::BAD_REQUEST),
        };
        let anchor = Anchor {
            direction,
            generation: Uuid::from_bytes(*bytes[1..17].as_array().ok_or(StatusCode::BAD_REQUEST)?),
            position: u64::from_be_bytes(*bytes[17..25].as_array().ok_or(StatusCode::BAD_REQUEST)?),
            issued_at: u64::from_be_bytes(
                *bytes[25..33].as_array().ok_or(StatusCode::BAD_REQUEST)?,
            ),
        };
        if now
            .checked_sub(anchor.issued_at)
            .is_none_or(|age| age >= RETENTION_MS)
        {
            return Err(StatusCode::GONE);
        }
        Ok(anchor)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Window<T> {
    pub(super) generation: Uuid,
    pub(super) first: u64,
    pub(super) records: Vec<T>,
}

fn read_artifact(path: &Path) -> Option<Vec<u8>> {
    // The operator owns the mount; the application only reads its fixed regular file.
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > ARTIFACT_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > ARTIFACT_BYTES {
        return None;
    }
    Some(bytes)
}

#[derive(Clone, Copy)]
enum Direction {
    Before = 0,
    After = 1,
}

pub(super) struct Anchor {
    direction: Direction,
    generation: Uuid,
    position: u64,
    issued_at: u64,
}

#[derive(Serialize)]
pub(super) struct LogPage<'a, T> {
    records: &'a [T],
    before_cursor: Option<String>,
    after_cursor: String,
    gap_before: bool,
}

pub(super) struct CursorContext<'a> {
    pub(super) source: &'a Source,
    pub(super) actor: Uuid,
    pub(super) scope: &'a str,
    pub(super) now: u64,
}

impl<T> Window<T> {
    pub(super) fn valid_sequence(&self, timestamp: impl Fn(&T) -> u64) -> bool {
        self.first.checked_add(self.records.len() as u64).is_some()
            && self.records.is_sorted_by_key(timestamp)
    }

    pub(super) fn scoped_page(
        &self,
        context: CursorContext<'_>,
        anchor: Option<Anchor>,
        limit: usize,
        timestamp: impl Fn(&T) -> u64,
    ) -> Result<LogPage<'_, T>, StatusCode> {
        let CursorContext {
            source,
            actor,
            scope,
            now,
        } = context;
        let floor = self
            .records
            .partition_point(|record| timestamp(record) <= now.saturating_sub(RETENTION_MS));
        let end = self.records.len();
        let (start, stop) = match anchor {
            None => (end.saturating_sub(limit).max(floor), end),
            Some(anchor) => {
                let position = anchor
                    .position
                    .checked_sub(self.first)
                    .and_then(|pos| usize::try_from(pos).ok())
                    .filter(|&pos| pos >= floor && pos <= end)
                    .filter(|_| anchor.generation == self.generation)
                    .ok_or(StatusCode::GONE)?;
                match anchor.direction {
                    Direction::Before if position > floor => {
                        (position.saturating_sub(limit).max(floor), position)
                    }
                    Direction::Before => return Err(StatusCode::GONE),
                    Direction::After => (position, (position + limit).min(end)),
                }
            }
        };
        let cursor = |direction, position| {
            source.encode_scoped_cursor(
                actor,
                scope,
                Anchor {
                    direction,
                    generation: self.generation,
                    position: self.first + position as u64,
                    issued_at: now,
                },
            )
        };
        Ok(LogPage {
            records: &self.records[start..stop],
            before_cursor: (start > floor).then(|| cursor(Direction::Before, start)),
            after_cursor: cursor(Direction::After, stop),
            gap_before: start == floor,
        })
    }
}

pub(super) fn no_store(response: Response) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], response).into_response()
}

pub(super) fn has_scope(headers: &HeaderMap) -> bool {
    headers.contains_key(TENANT_HEADER) || headers.contains_key(ORGANIZATION_HEADER)
}
