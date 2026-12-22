//! Platform observations over the existing fixed-resource, metadata-only broker grant.

use super::{Diagnostics, FRESH_MS, Observation, PROBE_TIMEOUT, Readiness, platform_observation};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, Uri},
    response::{IntoResponse, Response},
};
use nabs_messaging::{AccountErrorKind, Connection, JetStream, State as BrokerState, stream};
use serde::Serialize;
use tokio::time::timeout;

const NATS_READ: &str = "platform.nats.read";
const STREAM: &str = "NABS_BUSINESS_EVENTS_V1";
const SUBJECT_FILTER: &str = "v1.business.*.*.event.*.*.*";
const CONSUMERS: [&str; 2] = ["article-receipts", "inventory-sales-v1"];

#[derive(Default, Serialize)]
pub(super) struct Counters {
    stream: Option<StreamCounters>,
    consumer: Option<ConsumerCounters>,
    pipeline_consumers: PipelineConsumers,
}

#[derive(Default, Serialize)]
struct PipelineConsumers {
    inventory_sales: Option<ConsumerCounters>,
}

#[derive(Serialize)]
struct StreamCounters {
    messages: u64,
    bytes: u64,
}

#[derive(Serialize)]
struct ConsumerCounters {
    pending: u64,
    ack_pending: usize,
    redelivered: usize,
}

#[derive(Serialize)]
struct StreamMetrics {
    #[serde(flatten)]
    counters: StreamCounters,
    storage: stream::StorageType,
    max_bytes: Option<i64>,
    subject_filter: Option<&'static str>,
    other_subject_filters: bool,
}

#[derive(Serialize)]
struct ConsumerMetrics {
    #[serde(flatten)]
    counters: ConsumerCounters,
    delivered_consumer_sequence: u64,
    ack_floor_consumer_sequence: u64,
}

#[derive(Serialize)]
struct AccountStorage {
    memory_bytes: u64,
    file_bytes: u64,
}

struct Sample {
    readiness: Readiness,
    account_storage: Option<AccountStorage>,
    stream: Option<StreamMetrics>,
    consumers: [Option<ConsumerMetrics>; 2],
}

impl Sample {
    fn unavailable() -> Self {
        Self {
            readiness: Readiness::Unreachable,
            account_storage: None,
            stream: None,
            consumers: [None, None],
        }
    }

    fn has_evidence(&self) -> bool {
        self.readiness != Readiness::Unreachable
            || self.stream.is_some()
            || self.consumers.iter().any(Option::is_some)
    }

    async fn read(broker: &Connection) -> Self {
        let context = broker.jetstream(PROBE_TIMEOUT);
        let ((readiness, account_storage), stream, receipts, inventory_sales) = tokio::join!(
            account(&context),
            timeout(PROBE_TIMEOUT, stream(&context)),
            timeout(PROBE_TIMEOUT, consumer(&context, CONSUMERS[0])),
            timeout(PROBE_TIMEOUT, consumer(&context, CONSUMERS[1]))
        );
        Self {
            readiness,
            account_storage,
            stream: stream.ok().flatten(),
            consumers: [receipts, inventory_sales].map(|result| result.ok().flatten()),
        }
    }

    fn application_health(self) -> (Observation, Counters) {
        let [receipts, inventory_sales] = self.consumers.map(|metrics| metrics.map(|m| m.counters));
        (
            Observation {
                service: "jetstream".into(),
                readiness: self.readiness,
            },
            Counters {
                stream: self.stream.map(|metrics| metrics.counters),
                consumer: receipts,
                pipeline_consumers: PipelineConsumers { inventory_sales },
            },
        )
    }
}

pub(super) async fn observe(broker: &Connection) -> (Observation, Counters) {
    let sample = if broker.state() == BrokerState::Connected {
        Sample::read(broker).await
    } else {
        Sample::unavailable()
    };
    sample.application_health()
}

async fn account(context: &JetStream) -> (Readiness, Option<AccountStorage>) {
    match timeout(PROBE_TIMEOUT, context.operations().query_account()).await {
        Ok(Ok(account)) => (
            Readiness::Ready,
            Some(AccountStorage {
                memory_bytes: account.memory,
                file_bytes: account.storage,
            }),
        ),
        Ok(Err(error))
            if matches!(
                error.kind(),
                AccountErrorKind::JetStreamUnavailable | AccountErrorKind::JetStream(_)
            ) =>
        {
            (Readiness::Unready, None)
        }
        _ => (Readiness::Unreachable, None),
    }
}

pub(super) async fn readiness(broker: &Connection) -> Readiness {
    if broker.state() != BrokerState::Connected {
        return Readiness::Unreachable;
    }
    let connections = broker.successful_connections();
    let (readiness, _) = account(&broker.jetstream(PROBE_TIMEOUT)).await;
    if broker.state() == BrokerState::Connected && broker.successful_connections() == connections {
        readiness
    } else {
        Readiness::Unreachable
    }
}

async fn stream(context: &JetStream) -> Option<StreamMetrics> {
    let stream = context.operations().get_stream(STREAM).await.ok()?;
    let info = stream.cached_info();
    if info.config.name != STREAM {
        return None;
    }
    // Project before serialization: stream config may contain arbitrary text and tenant subjects.
    let subjects = &info.config.subjects;
    Some(StreamMetrics {
        counters: StreamCounters {
            messages: info.state.messages,
            bytes: info.state.bytes,
        },
        storage: info.config.storage,
        max_bytes: (info.config.max_bytes > 0).then_some(info.config.max_bytes),
        subject_filter: subjects
            .iter()
            .any(|subject| subject == SUBJECT_FILTER)
            .then_some(SUBJECT_FILTER),
        other_subject_filters: subjects.iter().any(|subject| subject != SUBJECT_FILTER),
    })
}

async fn consumer(context: &JetStream, name: &str) -> Option<ConsumerMetrics> {
    let stream = context.operations().get_stream_no_info(STREAM).await.ok()?;
    let info = stream.consumer_info(name).await.ok()?;
    if info.stream_name != STREAM || info.name != name {
        return None;
    }
    Some(ConsumerMetrics {
        counters: ConsumerCounters {
            pending: info.num_pending,
            ack_pending: info.num_ack_pending,
            redelivered: info.num_redelivered,
        },
        delivered_consumer_sequence: info.delivered.consumer_sequence,
        ack_floor_consumer_sequence: info.ack_floor.consumer_sequence,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Reachability {
    Reachable,
    Unknown,
    Unavailable,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum ObserverConnection {
    Pending,
    Connected,
    Disconnected,
}

#[derive(Serialize)]
struct Server {
    state: Reachability,
    observer_connection: ObserverConnection,
    observer_successful_connections: u64,
}

#[derive(Serialize)]
struct Resource<T> {
    name: &'static str,
    metrics: Option<T>,
}

#[derive(Serialize)]
struct Snapshot {
    readiness: Readiness,
    account_storage: Option<AccountStorage>,
    stream: Resource<StreamMetrics>,
    consumers: [Resource<ConsumerMetrics>; 2],
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Unobserved {
    Unavailable,
}

#[derive(Serialize)]
struct UnsupportedEvidence {
    connections: Unobserved,
    traffic_rates: Unobserved,
    quarantine: Unobserved,
    correlation_history: Unobserved,
}

#[derive(Serialize)]
struct Report {
    observed_at_unix_ms: u64,
    expires_at_unix_ms: u64,
    server: Server,
    jetstream: Snapshot,
    unobserved: UnsupportedEvidence,
}

impl Report {
    async fn read(broker: &Connection, observed_at_unix_ms: u64) -> Self {
        let generation = broker.successful_connections();
        let started_connected = broker.state() == BrokerState::Connected;
        let mut sample = if started_connected {
            Sample::read(broker).await
        } else {
            Sample::unavailable()
        };
        let observer_connection = match broker.state() {
            BrokerState::Pending => ObserverConnection::Pending,
            BrokerState::Connected => ObserverConnection::Connected,
            BrokerState::Disconnected => ObserverConnection::Disconnected,
        };
        let observer_successful_connections = broker.successful_connections();
        let state = if !started_connected
            || !matches!(observer_connection, ObserverConnection::Connected)
            || generation != observer_successful_connections
        {
            // Never combine results across a disconnect/reconnect.
            sample = Sample::unavailable();
            Reachability::Unavailable
        } else if sample.has_evidence() {
            Reachability::Reachable
        } else {
            Reachability::Unknown
        };

        let [receipts, sales] = sample.consumers;
        Self {
            observed_at_unix_ms,
            expires_at_unix_ms: observed_at_unix_ms + FRESH_MS,
            server: Server {
                state,
                observer_connection,
                observer_successful_connections,
            },
            jetstream: Snapshot {
                readiness: sample.readiness,
                account_storage: sample.account_storage,
                stream: Resource {
                    name: STREAM,
                    metrics: sample.stream,
                },
                consumers: [
                    Resource {
                        name: CONSUMERS[0],
                        metrics: receipts,
                    },
                    Resource {
                        name: CONSUMERS[1],
                        metrics: sales,
                    },
                ],
            },
            unobserved: UnsupportedEvidence {
                connections: Unobserved::Unavailable,
                traffic_rates: Unobserved::Unavailable,
                quarantine: Unobserved::Unavailable,
                correlation_history: Unobserved::Unavailable,
            },
        }
    }
}

pub(super) async fn diagnostics(
    State(state): State<Diagnostics>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    platform_observation(&state, &headers, &uri, NATS_READ, async |observed_at| {
        Json(Report::read(&state.broker, observed_at).await).into_response()
    })
    .await
}

#[cfg(test)]
#[test]
fn pipeline_counts_leave_legacy_values_intact_and_distinguish_zero_from_absence() {
    let sample = Sample {
        stream: Some(StreamMetrics {
            counters: StreamCounters {
                messages: 12,
                bytes: 1024,
            },
            storage: stream::StorageType::File,
            max_bytes: Some(4096),
            subject_filter: Some(SUBJECT_FILTER),
            other_subject_filters: false,
        }),
        consumers: [
            Some(ConsumerMetrics {
                counters: ConsumerCounters {
                    pending: 1,
                    ack_pending: 2,
                    redelivered: 3,
                },
                delivered_consumer_sequence: 8,
                ack_floor_consumer_sequence: 3,
            }),
            Some(ConsumerMetrics {
                counters: ConsumerCounters {
                    pending: 0,
                    ack_pending: 4,
                    redelivered: 5,
                },
                delivered_consumer_sequence: 11,
                ack_floor_consumer_sequence: 2,
            }),
        ],
        ..Sample::unavailable()
    };
    let (_, counters) = sample.application_health();
    assert_eq!(
        serde_json::to_value(counters).unwrap(),
        serde_json::json!({
            "stream": {"messages": 12, "bytes": 1024},
            "consumer": {"pending": 1, "ack_pending": 2, "redelivered": 3},
            "pipeline_consumers": {
                "inventory_sales": {"pending": 0, "ack_pending": 4, "redelivered": 5}
            }
        })
    );
}
