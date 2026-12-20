//! Platform #244 observation-v2.json wire types and inventory validation.

use super::{ServiceMap, events::Feed, valid_service_name};
use crate::observation::{FRESH_MS, MAX_TIMESTAMP};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

const EXACT_INT: u64 = (1 << 53) - 1;
const MAX_REPLICAS: usize = 128;
static IMAGE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\A(?:[a-z0-9.-]+(?::[0-9]{1,5})?/)?",
        r"(?:[a-z0-9]+(?:[._-]+[a-z0-9]+)*/)*[a-z0-9]+(?:[._-]+[a-z0-9]+)*",
        r"(?::(?<tag>[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,127}))?(?:@sha256:[a-f0-9]{64})?\z",
    ))
    .ok()
});

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Artifact {
    version: u8,
    project: String,
    state: ScanState,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    observed_at_unix_ms: Option<u64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    expires_at_unix_ms: Option<u64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    services: Option<ServiceMap<ServiceSample>>,
    pub(super) logs: ServiceMap<Feed>,
    pub(super) versions: Versions,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ScanState {
    Fresh,
    Unavailable,
}

pub(super) enum Scan<'a> {
    Invalid,
    Unavailable,
    Stale {
        observed: u64,
        expires: u64,
    },
    Fresh {
        observed: u64,
        expires: u64,
        services: &'a ServiceMap<ServiceSample>,
    },
}

impl Artifact {
    pub(super) fn decode(bytes: &[u8], project: &str) -> Option<Self> {
        let artifact: Self = serde_json::from_slice(bytes).ok()?;
        if artifact.version != 2 || artifact.project != project {
            return None;
        }
        match (
            &artifact.state,
            artifact.observed_at_unix_ms,
            artifact.expires_at_unix_ms,
            &artifact.services,
        ) {
            (ScanState::Unavailable, None, None, None) => Some(artifact),
            (ScanState::Fresh, Some(observed), Some(expires), Some(services))
                if observed < expires
                    && expires <= MAX_TIMESTAMP
                    && expires - observed <= FRESH_MS
                    && !services.0.is_empty()
                    && services.0.keys().eq(artifact.logs.0.keys())
                    && services
                        .0
                        .values()
                        .map(|sample| sample.instances.len())
                        .sum::<usize>()
                        <= MAX_REPLICAS =>
            {
                Some(artifact)
            }
            _ => None,
        }
    }

    pub(super) fn scan(&self, now: u64) -> Scan<'_> {
        let (Some(observed), Some(expires), Some(services)) = (
            self.observed_at_unix_ms,
            self.expires_at_unix_ms,
            &self.services,
        ) else {
            return Scan::Unavailable;
        };
        if observed > now
            || !services.0.iter().all(|(name, sample)| {
                valid_service_name(name) && sample.valid(observed, now.min(expires))
            })
        {
            return Scan::Invalid;
        }
        if now >= expires {
            Scan::Stale { observed, expires }
        } else {
            Scan::Fresh {
                observed,
                expires,
                services,
            }
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ServiceSample {
    pub(super) state: ServiceState,
    pub(super) instances: Vec<Instance>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ServiceState {
    Present,
    Absent,
    Unavailable,
    #[serde(skip_deserializing)]
    Unsupported,
}

impl ServiceSample {
    fn valid(&self, observed: u64, latest: u64) -> bool {
        (self.state == ServiceState::Present) == !self.instances.is_empty()
            && self
                .instances
                .windows(2)
                .all(|pair| pair[0].replica() < pair[1].replica())
            && self
                .instances
                .iter()
                .all(|replica| replica.valid(observed, latest))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub(super) enum Instance {
    Unavailable(UnavailableInstance),
    Observed(Box<ObservedInstance>),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UnavailableInstance {
    replica: u32,
    state: Unavailable,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Unavailable {
    Unavailable,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ObservedInstance {
    replica: u32,
    state: InstanceState,
    observed_at_unix_ms: u64,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    started_at_unix_ms: Option<u64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    uptime_ms: Option<u64>,
    restart_count: Measurement<u64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    configured_image: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    configured_image_tag: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    image_config_digest: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    metrics_at_unix_ms: Option<u64>,
    cpu_percent: Measurement<f64>,
    memory_bytes: Measurement<u64>,
    memory_limit_bytes: Measurement<u64>,
    writable_layer_bytes: Measurement<u64>,
    volume_mount_count: u16,
    volume_used_bytes: Measurement<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum InstanceState {
    Created,
    Running,
    Paused,
    Restarting,
    Removing,
    Exited,
    Dead,
    Unsupported,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, bound(deserialize = "T: Deserialize<'de>"))]
struct Measurement<T> {
    state: MeasurementState,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    value: Option<T>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum MeasurementState {
    Available,
    Unavailable,
    Unsupported,
    Exited,
}

impl<T: Copy> Measurement<T> {
    fn valid(&self, valid_value: impl FnOnce(T) -> bool) -> bool {
        match self.value {
            Some(value) => self.state == MeasurementState::Available && valid_value(value),
            None => self.state != MeasurementState::Available,
        }
    }
}

pub(super) fn valid_replica(replica: u32) -> bool {
    (1..=999_999).contains(&replica)
}

impl Instance {
    pub(super) fn replica(&self) -> u32 {
        match self {
            Self::Unavailable(value) => value.replica,
            Self::Observed(value) => value.replica,
        }
    }

    fn valid(&self, observed: u64, latest: u64) -> bool {
        valid_replica(self.replica())
            && match self {
                Self::Unavailable(_) => true,
                Self::Observed(value) => value.valid(observed, latest),
            }
    }
}

impl ObservedInstance {
    fn valid(&self, observed: u64, latest: u64) -> bool {
        let inspected = self.observed_at_unix_ms;
        let running = self.state == InstanceState::Running;
        let started = self.started_at_unix_ms;
        let count = |value| value <= EXACT_INT;
        (observed..=latest).contains(&inspected)
            && started.is_none_or(|start| start > 0 && start <= inspected)
            && self.uptime_ms
                == started
                    .filter(|_| running)
                    .and_then(|start| inspected.checked_sub(start))
            && self.restart_count.valid(count)
            && self.volume_mount_count <= 256
            && self.volume_used_bytes.state == MeasurementState::Unsupported
            && self.volume_used_bytes.value.is_none()
            && self.writable_layer_bytes.valid(count)
            && self.valid_image()
            && self.valid_metrics(latest)
    }

    fn valid_image(&self) -> bool {
        if let Some(reference) = &self.configured_image {
            let Some(captures) = IMAGE
                .as_ref()
                .and_then(|pattern| pattern.captures(reference))
            else {
                return false;
            };
            if reference.len() > 255
                || captures.name("tag").map(|tag| tag.as_str())
                    != self.configured_image_tag.as_deref()
            {
                return false;
            }
        } else if self.configured_image_tag.is_some() {
            return false;
        }
        self.image_config_digest
            .as_deref()
            .is_none_or(|digest| digest.strip_prefix("sha256:").is_some_and(hex_digest))
    }

    fn valid_metrics(&self, latest: u64) -> bool {
        let states = [
            self.cpu_percent.state,
            self.memory_bytes.state,
            self.memory_limit_bytes.state,
        ];
        let missing = match self.state {
            InstanceState::Exited | InstanceState::Dead => MeasurementState::Exited,
            InstanceState::Unsupported => MeasurementState::Unsupported,
            _ => MeasurementState::Unavailable,
        };
        let valid_states = match self.metrics_at_unix_ms {
            Some(stamp) => {
                self.state == InstanceState::Running
                    && stamp <= latest
                    && self.started_at_unix_ms.is_some_and(|start| start <= stamp)
                    && states.iter().all(|state| {
                        matches!(
                            state,
                            MeasurementState::Available | MeasurementState::Unavailable
                        )
                    })
            }
            None => states.iter().all(|state| *state == missing),
        };
        valid_states
            && self
                .cpu_percent
                .valid(|value| value.is_finite() && value >= 0.0)
            && self.memory_bytes.valid(|value| value <= EXACT_INT)
            && self.memory_limit_bytes.valid(|value| value <= EXACT_INT)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Versions {
    NotConfigured,
    Unavailable,
    #[serde(skip_deserializing)]
    Stale,
    Available {
        observed_at_unix_ms: u64,
        installed: ReleaseIdentity,
        candidate: Candidate,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReleaseIdentity {
    platform_version: String,
    manifest_sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Candidate {
    NotConfigured,
    Unavailable,
    Verified {
        platform_version: String,
        manifest_sha256: String,
        relation: Relation,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Relation {
    Newer,
    Same,
    Older,
    VersionConflict,
}

fn hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_release(version: &str, digest: &str) -> bool {
    (1..=128).contains(&version.len())
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        && hex_digest(digest)
}

impl Versions {
    pub(super) fn current(&self, now: u64) -> &Self {
        let Self::Available {
            observed_at_unix_ms,
            installed,
            candidate,
        } = self
        else {
            return self;
        };
        let valid_candidate = match candidate {
            Candidate::Verified {
                platform_version,
                manifest_sha256,
                ..
            } => valid_release(platform_version, manifest_sha256),
            _ => true,
        };
        if *observed_at_unix_ms > now.min(MAX_TIMESTAMP)
            || !valid_release(&installed.platform_version, &installed.manifest_sha256)
            || !valid_candidate
        {
            &Self::Unavailable
        } else if now - *observed_at_unix_ms >= FRESH_MS {
            &Self::Stale
        } else {
            self
        }
    }
}
