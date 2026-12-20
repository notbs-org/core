//! Service-scoped event policy and projection for the v2 observer.

use super::{
    ServiceMap,
    artifact::{ServiceSample, ServiceState},
    valid_service_name,
};
use crate::{
    observation::{Anchor, CursorContext, FRESH_MS, LogPage, RETENTION_MS, Window},
    read_config,
};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::{io, path::Path};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct EventCatalog {
    services: ServiceMap<ServiceMap<EventPolicy>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventConfig {
    version: u8,
    services: ServiceMap<ServiceMap<EventPolicy>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventPolicy {
    severity: Severity,
    correlation: bool,
}

impl EventCatalog {
    pub(super) fn load(path: &Path) -> io::Result<Self> {
        let invalid = || io::Error::other("NABS_DIAGNOSTICS_EVENT_CATALOG_FILE is invalid");
        let raw = read_config(path, 64 * 1024).map_err(|_| invalid())?;
        Self::parse(&raw).ok_or_else(invalid)
    }

    pub(super) fn parse(text: &str) -> Option<Self> {
        let config: EventConfig = serde_json::from_str(text).ok()?;
        (config.version == 1
            && config.services.0.iter().all(|(name, codes)| {
                valid_service_name(name)
                    && !codes.0.is_empty()
                    && codes.0.keys().all(|code| valid_code(code))
            }))
        .then_some(Self {
            services: config.services,
        })
    }

    fn enrolled(&self, service: &str) -> bool {
        matches!(service, "manufacturing" | "article-relay")
            || self.services.0.contains_key(service)
    }

    fn allows(&self, event: &Event) -> bool {
        use Severity::*;
        let approved_legacy = matches!(
            (event.service.as_str(), event.code.as_str(), event.severity),
            ("manufacturing", "manufacturing_listening", Info)
                | ("manufacturing", "plan_read_unavailable", Error)
                | ("article-relay", "relay_connected", Info)
                | ("article-relay", "relay_delivery_delayed", Warning)
        );
        if approved_legacy && event.correlation_id.is_none() {
            return true;
        }
        self.services
            .0
            .get(&event.service)
            .and_then(|codes| codes.0.get(&event.code))
            .is_some_and(|policy| {
                policy.severity == event.severity
                    && event
                        .correlation_id
                        .as_deref()
                        .is_none_or(|value| policy.correlation && valid_correlation(value))
            })
    }
}

fn valid_code(code: &str) -> bool {
    let mut bytes = code.bytes();
    code.len() <= 63
        && bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn valid_correlation(value: &str) -> bool {
    value.len() == 36
        && Uuid::try_parse(value).is_ok_and(|id| {
            id.get_version() == Some(uuid::Version::Random)
                && id.get_variant() == uuid::Variant::RFC4122
                && id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) == value
        })
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FeedState {
    Available,
    Pending,
    Absent,
    Unavailable,
    Unsupported,
    #[serde(skip_deserializing)]
    Stale,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Gap {
    ObserverStarted,
    ReadFailed,
    InventoryUnavailable,
    SourceChanged,
    #[serde(rename = "poll_gap")]
    PollInterrupted,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Feed {
    state: FeedState,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    gap: Option<Gap>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    started_at_unix_ms: Option<u64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    through_unix_ms: Option<u64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    window: Option<Window<Event>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Severity {
    Debug,
    Info,
    Warning,
    Error,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Event {
    observed_at_unix_ms: u64,
    #[serde(skip_serializing)]
    service: String,
    replica: u32,
    severity: Severity,
    code: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    correlation_id: Option<String>,
}

#[derive(Serialize)]
pub(super) struct LogReport<'a> {
    id: &'a str,
    state: FeedState,
    expires_at_unix_ms: Option<u64>,
    gap: Option<Gap>,
    started_at_unix_ms: Option<u64>,
    through_unix_ms: Option<u64>,
    page: Option<LogPage<'a, Event>>,
}

impl<'a> LogReport<'a> {
    pub(super) fn without_page(
        id: &'a str,
        state: FeedState,
        expires_at_unix_ms: Option<u64>,
    ) -> Self {
        Self {
            id,
            state,
            expires_at_unix_ms,
            gap: None,
            started_at_unix_ms: None,
            through_unix_ms: None,
            page: None,
        }
    }

    pub(super) fn require_continuity(self, anchored: bool) -> Result<Self, StatusCode> {
        if anchored && self.page.is_none() {
            Err(StatusCode::GONE)
        } else {
            Ok(self)
        }
    }
}

pub(super) struct FeedContext<'a> {
    pub(super) id: &'a str,
    pub(super) service_name: &'a str,
    pub(super) sample: &'a ServiceSample,
    pub(super) policy: &'a EventCatalog,
    pub(super) observed: u64,
    pub(super) expires: u64,
}

impl Feed {
    pub(super) fn report<'a>(
        &'a self,
        feed: FeedContext<'a>,
        cursor: CursorContext<'_>,
        anchor: Option<Anchor>,
        limit: usize,
    ) -> Result<LogReport<'a>, StatusCode> {
        use FeedState::*;
        let mut reply = LogReport::without_page(feed.id, Unavailable, Some(feed.expires));
        if !feed.policy.enrolled(feed.service_name) || self.state == Unsupported {
            reply.state = Unsupported;
            return Ok(reply);
        }
        if self.state == Unavailable {
            reply.gap = self
                .gap
                .filter(|gap| matches!(gap, Gap::ReadFailed | Gap::InventoryUnavailable));
            return Ok(reply);
        }
        let (Some(start), Some(through), Some(window), Some(gap)) = (
            self.started_at_unix_ms,
            self.through_unix_ms,
            &self.window,
            self.gap,
        ) else {
            return Ok(reply);
        };
        let ordered = start <= through
            && (feed.observed.saturating_sub(FRESH_MS)..=feed.observed).contains(&through);
        let consistent = match self.state {
            Available => feed.sample.state == ServiceState::Present && start < through,
            Pending => feed.sample.state == ServiceState::Present && start == through,
            Absent => feed.sample.state == ServiceState::Absent,
            _ => false,
        };
        if !ordered
            || !consistent
            || window.generation.get_version() != Some(uuid::Version::Random)
            || window.generation.get_variant() != uuid::Variant::RFC4122
            || (self.state != Available && (window.first != 0 || !window.records.is_empty()))
            || !window.valid_sequence(|event| event.observed_at_unix_ms)
            || !window
                .records
                .iter()
                .all(|event| event.valid(&feed, start, through))
        {
            return Ok(reply);
        }
        reply.state = self.state;
        reply.gap = Some(gap);
        reply.started_at_unix_ms = Some(start);
        reply.through_unix_ms = Some(through);
        if self.state == Available {
            reply.page =
                Some(window.scoped_page(cursor, anchor, limit, |event| event.observed_at_unix_ms)?);
        }
        Ok(reply)
    }
}

impl Event {
    fn valid(&self, context: &FeedContext<'_>, start: u64, through: u64) -> bool {
        self.service == context.service_name
            && self.observed_at_unix_ms >= start
            && self.observed_at_unix_ms > through.saturating_sub(RETENTION_MS)
            && self.observed_at_unix_ms < through
            && context
                .sample
                .instances
                .binary_search_by_key(&self.replica, |instance| instance.replica())
                .is_ok()
            && context.policy.allows(self)
    }
}
