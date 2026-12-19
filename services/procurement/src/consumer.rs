use crate::{
    Scope, configured_scope,
    drafts::{Failure, Store},
    material_plan::{STREAM, decode, subject},
    query::exact_handoff::{self, Admission, InventoryBinding},
    required,
    terms_store::{WriteGuard, ensure_collection},
};
use axum::http::StatusCode;
use futures_util::StreamExt;
use nabs_messaging::{AckKind, ConnectOptions, Connection, consumer, stream};
use std::{future::Future, io, time::Duration};
use tokio::time::{sleep, timeout};

const DURABLE: &str = "procurement-material-plans-v1";
const EXACT_DURABLE: &str = "procurement-material-plans-v2";
const ACK_WAIT: Duration = Duration::from_secs(30);
const LEASE_INTERVAL: Duration = Duration::from_secs(10);
const LEASE_PUBLISH_TIMEOUT: Duration = Duration::from_secs(2);
const LEASE_RENEWALS: usize = 3;
const QUARANTINE_RETRY: Duration = Duration::from_secs(10);
const RETRY: [u64; 4] = [1, 2, 4, 8];

async fn connect(user: &str, inbox: &str) -> io::Result<Connection> {
    Connection::connect(
        &required("NATS_URL")?,
        ConnectOptions::with_user_and_password(user.into(), required("NATS_PASSWORD")?)
            .custom_inbox_prefix(inbox)
            .connection_timeout(Duration::from_secs(3)),
    )
    .await
    .map_err(broker_unavailable)
}

fn broker_unavailable<E>(_: E) -> io::Error {
    io::Error::other("Procurement broker operation unavailable")
}

fn durable_config(durable: &str, filter_subject: String) -> consumer::pull::Config {
    consumer::pull::Config {
        durable_name: Some(durable.into()),
        filter_subject,
        deliver_policy: consumer::DeliverPolicy::All,
        ack_policy: consumer::AckPolicy::Explicit,
        ack_wait: ACK_WAIT,
        max_ack_pending: 1,
        // Apply retry limits in the worker: keep redelivering if quarantine is unavailable.
        max_deliver: -1,
        ..Default::default()
    }
}

fn matches_policy(policy: &consumer::Config, durable: &str, filter: &str) -> bool {
    policy.durable_name.as_deref() == Some(durable)
        && policy.deliver_subject.is_none()
        && policy.filter_subject == filter
        && policy.filter_subjects.is_empty()
        && policy.deliver_policy == consumer::DeliverPolicy::All
        && policy.ack_policy == consumer::AckPolicy::Explicit
        && policy.ack_wait == ACK_WAIT
        && policy.max_ack_pending == 1
        && policy.max_deliver == -1
        && policy.backoff.is_empty()
        && !policy.headers_only
}

fn check_policy(
    info: &consumer::Info,
    stream: &str,
    durable: &str,
    subject: &str,
) -> io::Result<()> {
    if info.stream_name != stream
        || info.name != durable
        || !matches_policy(&info.config, durable, subject)
    {
        return Err(io::Error::other(
            "Procurement durable policy does not match configuration",
        ));
    }
    Ok(())
}

pub(super) async fn provision() -> io::Result<()> {
    let scope = configured_scope().map_err(io::Error::other)?;
    let filter = subject(scope).map_err(broker_unavailable)?;
    provision_v1(DURABLE, filter).await?;
    // Inventory's receipts of purchase orders raised for Sales orders, of every tenant.
    crate::order_purchasing::events::provision().await
}

async fn provision_v1(name: &str, filter: String) -> io::Result<()> {
    let broker = connect("provisioner", "_INBOX.procurement-inventory").await?;
    let jetstream = broker.jetstream(Duration::from_secs(5));
    let stream = jetstream
        .operations()
        .get_stream_no_info(STREAM)
        .await
        .map_err(broker_unavailable)?;
    let durable = stream
        .get_or_create_consumer(name, durable_config(name, filter.clone()))
        .await
        .map_err(broker_unavailable)?;
    check_policy(durable.cached_info(), STREAM, name, &filter)
}

fn retry_delay(delivered: i64) -> Option<Duration> {
    let attempt = usize::try_from(delivered.checked_sub(1)?).ok()?;
    RETRY.get(attempt).copied().map(Duration::from_secs)
}

async fn renew_lease(
    interval: Duration,
    publish_timeout: Duration,
    mut publish_progress: impl AsyncFnMut() -> bool,
) {
    let mut warned = false;
    for _ in 0..LEASE_RENEWALS {
        sleep(interval).await;
        if !matches!(timeout(publish_timeout, publish_progress()).await, Ok(true)) && !warned {
            tracing::warn!("Procurement delivery lease renewal unavailable");
            warned = true;
        }
    }
    tracing::warn!("Procurement store still pending after delivery lease renewal budget");
}

async fn finish_store<T>(operation: impl Future<Output = T>, lease: impl Future<Output = ()>) -> T {
    // MongoDB 3.10 does not support cancelling in-flight operations by dropping their futures.
    // Even after the best-effort lease expires, keep this worker on this delivery until the
    // operation resolves. No detached task, next pull, or timeout-driven quarantine.
    tokio::pin!(operation);
    tokio::select! {
        biased;
        result = &mut operation => result,
        () = lease => operation.await,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Ack,
    Retry(Duration),
    Quarantine(&'static str),
}

fn record_action(delivered: i64, result: Result<(), Failure>) -> Action {
    match result {
        Ok(()) => Action::Ack,
        Err(Failure::ConflictingMessage) => Action::Quarantine("conflicting-message"),
        Err(Failure::ConflictingPlan) => Action::Quarantine("conflicting-plan"),
        Err(Failure::Unavailable) => {
            retry_delay(delivered).map_or(Action::Quarantine("retry-exhausted"), Action::Retry)
        }
    }
}

async fn persist_delivery(
    store: &Store,
    stream: &str,
    stream_sequence: u64,
    delivered: i64,
    record: impl Future<Output = Action>,
) -> AckKind {
    let action = record.await;
    let reason = match action {
        Action::Ack => return AckKind::Ack,
        Action::Retry(delay) => return AckKind::Nak(Some(delay)),
        Action::Quarantine(reason) => reason,
    };
    match store
        .quarantine(stream, stream_sequence, delivered, reason)
        .await
    {
        Ok(()) => {
            tracing::warn!(
                reason,
                stream_sequence,
                "Procurement quarantined Inventory evidence"
            );
            AckKind::Term
        }
        Err(_) => {
            tracing::warn!("Procurement quarantine unavailable; delivery retained for retry");
            AckKind::Nak(Some(QUARANTINE_RETRY))
        }
    }
}

pub(super) async fn consume() -> io::Result<()> {
    let scope = configured_scope().map_err(io::Error::other)?;
    let filter = subject(scope).map_err(broker_unavailable)?;
    let store = Store::open().await?;
    let broker = connect("procurement_inventory", "_INBOX.procurement-inventory").await?;
    consume_from(&broker, &store, scope, &filter, PlanConsumer::V1).await
}

pub(super) async fn consume_exact() -> io::Result<()> {
    let scope = configured_scope().map_err(io::Error::other)?;
    let filter = exact_handoff::subject(scope).map_err(broker_unavailable)?;
    let store = Store::open().await?;
    let db = store.database();
    for collection in [crate::drafts::DRAFTS, crate::drafts::INBOX] {
        ensure_collection(db, collection).await.map_err(|_| {
            io::Error::other("Could not initialize Procurement exact admission collections")
        })?;
    }
    let guard = WriteGuard::open(db).await?;
    let broker = connect(
        "procurement_exact_inventory",
        "_INBOX.procurement_exact_inventory",
    )
    .await?;
    consume_from(
        &broker,
        &store,
        scope,
        &filter,
        PlanConsumer::Exact(Admission { db, guard: &guard }),
    )
    .await
}

enum PlanConsumer<'a> {
    V1,
    Exact(Admission<'a>),
}

impl PlanConsumer<'_> {
    fn binding(&self) -> (&'static str, &'static str) {
        match self {
            Self::V1 => (STREAM, DURABLE),
            Self::Exact(_) => (exact_handoff::STREAM, EXACT_DURABLE),
        }
    }

    async fn record(
        &self,
        store: &Store,
        scope: Scope,
        filter: &str,
        message: &nabs_messaging::Message,
        delivered: i64,
    ) -> Action {
        const INVALID: Action = Action::Quarantine("invalid-or-forbidden-envelope");
        let subject = message.subject.as_str();
        let Some(headers) = message.headers.as_ref() else {
            return INVALID;
        };
        let body = &message.payload;
        // Only quarantine writes are retried beyond the final business attempt.
        let exhausted = delivered > RETRY.len() as i64 + 1;
        match self {
            Self::V1 => {
                let Some(event) = decode(scope, filter, subject, Some(headers), body) else {
                    return INVALID;
                };
                if exhausted {
                    return Action::Quarantine("retry-exhausted");
                }
                record_action(delivered, store.record(&event).await)
            }
            Self::Exact(_) if exhausted => Action::Quarantine("retry-exhausted"),
            Self::Exact(admission) => {
                // This stream/durable must be provisioned with an exclusive
                // Inventory publisher ACL on the exact tenant subject.
                let binding = InventoryBinding {
                    scope,
                    publisher: "nabs.inventory",
                };
                match admission.register(binding, subject, headers, body).await {
                    Ok(()) => Action::Ack,
                    Err(StatusCode::CONFLICT) => Action::Quarantine("conflicting-exact-plan"),
                    Err(StatusCode::SERVICE_UNAVAILABLE) => {
                        record_action(delivered, Err(Failure::Unavailable))
                    }
                    Err(_) => INVALID,
                }
            }
        }
    }
}

async fn consume_from(
    broker: &Connection,
    store: &Store,
    scope: Scope,
    filter: &str,
    plans: PlanConsumer<'_>,
) -> io::Result<()> {
    let (stream_name, durable_name) = plans.binding();
    let jetstream = broker.jetstream(Duration::from_secs(5));
    let stream: stream::Stream<()> = jetstream
        .operations()
        .get_stream_no_info(stream_name)
        .await
        .map_err(broker_unavailable)?;
    let durable: consumer::PullConsumer = stream
        .get_consumer(durable_name)
        .await
        .map_err(broker_unavailable)?;
    check_policy(durable.cached_info(), stream_name, durable_name, filter)?;
    let mut messages = durable
        .stream()
        .max_messages_per_batch(1)
        .messages()
        .await
        .map_err(broker_unavailable)?;
    while let Some(message) = messages.next().await {
        let message = message.map_err(broker_unavailable)?;
        let info = message.info().map_err(broker_unavailable)?;
        if info.stream != stream_name
            || info.consumer != durable_name
            || info.stream_sequence == 0
            || info.delivered < 1
        {
            return Err(io::Error::other("Unexpected Procurement delivery metadata"));
        }
        let ack = finish_store(
            persist_delivery(
                store,
                stream_name,
                info.stream_sequence,
                info.delivered,
                plans.record(store, scope, filter, &message, info.delivered),
            ),
            // Progress uses the same scoped reply subject as the final ACK, NAK or TERM.
            renew_lease(LEASE_INTERVAL, LEASE_PUBLISH_TIMEOUT, async || {
                message.ack_with(AckKind::Progress).await.is_ok()
            }),
        )
        .await;
        match ack {
            AckKind::Ack => message.double_ack().await,
            other => message.ack_with(other).await,
        }
        .map_err(broker_unavailable)?;
    }
    Err(io::Error::other("Procurement consumer stream ended"))
}

#[cfg(test)]
pub(crate) async fn exact_receipt_ack(
    observer: &crate::query::exact_write::observation::Observer,
    store: &Store,
    scope: Scope,
    sequence: u64,
    delivered: i64,
    message: &nabs_messaging::Message,
) -> AckKind {
    use crate::query::exact_write::observation::{Failure as ReceiptFailure, Outcome};
    let record = async {
        if delivered > RETRY.len() as i64 + 1 {
            return Action::Quarantine("retry-exhausted");
        }
        let Some(headers) = message.headers.as_ref() else {
            return Action::Quarantine("invalid-exact-receipt");
        };
        match observer
            .record(scope, message.subject.as_str(), headers, &message.payload)
            .await
        {
            Ok(Outcome::Recorded | Outcome::Replay) => Action::Ack,
            Ok(Outcome::Conflict) => Action::Quarantine("conflicting-exact-receipt"),
            Err(ReceiptFailure::Invalid) => Action::Quarantine("invalid-exact-receipt"),
            Err(ReceiptFailure::Unavailable) => record_action(delivered, Err(Failure::Unavailable)),
        }
    };
    persist_delivery(store, exact_handoff::STREAM, sequence, delivered, record).await
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use futures_util::poll;
    use nabs_messaging::consumer::IntoConsumerConfig;
    use std::{cell::Cell, future::pending};
    use tokio::sync::oneshot;

    #[test]
    fn refuses_durable_with_nonmatching_delivery_policy() {
        let filter = "v1.business.ddcae139-c1e8-47d2-8b48-349cb6f30ce5.inventory.event.material-plan.netted.v1";
        let policy = durable_config(DURABLE, filter.into()).into_consumer_config();
        assert!(matches_policy(&policy, DURABLE, filter));
        for invalid in [
            consumer::Config {
                filter_subject: "v1.business.*.inventory.event.material-plan.netted.v1".into(),
                ..policy.clone()
            },
            consumer::Config {
                filter_subjects: vec![filter.into()],
                ..policy.clone()
            },
            consumer::Config {
                ack_policy: consumer::AckPolicy::None,
                ..policy.clone()
            },
            consumer::Config {
                max_deliver: 3,
                ..policy.clone()
            },
            consumer::Config {
                deliver_subject: Some("_INBOX.other".into()),
                ..policy.clone()
            },
        ] {
            assert!(!matches_policy(&invalid, DURABLE, filter));
        }
    }

    #[test]
    fn business_retry_backoff_is_bounded() {
        assert_eq!(retry_delay(0), None);
        assert_eq!(retry_delay(1), Some(Duration::from_secs(1)));
        assert_eq!(retry_delay(4), Some(Duration::from_secs(8)));
        assert_eq!(retry_delay(5), None);
        assert_eq!(retry_delay(6), None);
    }

    #[test]
    fn only_completed_success_can_ack_and_only_definite_failures_can_quarantine() {
        assert_eq!(record_action(5, Ok(())), Action::Ack);
        assert_eq!(
            record_action(4, Err(Failure::Unavailable)),
            Action::Retry(Duration::from_secs(8))
        );
        assert_eq!(
            record_action(5, Err(Failure::Unavailable)),
            Action::Quarantine("retry-exhausted")
        );
        assert_eq!(
            record_action(1, Err(Failure::ConflictingPlan)),
            Action::Quarantine("conflicting-plan")
        );
        assert_eq!(
            record_action(1, Err(Failure::ConflictingMessage)),
            Action::Quarantine("conflicting-message")
        );
    }

    #[tokio::test]
    async fn ending_the_lease_does_not_end_the_store_operation() {
        let (finish, operation) = oneshot::channel();
        let (expire, lease) = oneshot::channel();
        let delivery = finish_store(operation, async { lease.await.unwrap() });
        tokio::pin!(delivery);
        assert!(poll!(&mut delivery).is_pending());
        expire.send(()).unwrap();
        assert!(poll!(&mut delivery).is_pending());
        // The operation still owns the receiver, and its late result is authoritative.
        finish.send(Ok(())).unwrap();
        assert_eq!(record_action(5, delivery.await.unwrap()), Action::Ack);
    }

    #[tokio::test]
    async fn store_completion_does_not_wait_for_a_stalled_lease_publish() {
        let (finish, operation) = oneshot::channel();
        let renewing = Cell::new(false);
        let delivery = finish_store(operation, async {
            renewing.set(true);
            pending().await
        });
        tokio::pin!(delivery);
        assert!(poll!(&mut delivery).is_pending());
        assert!(renewing.get());
        finish.send(()).unwrap();
        delivery.await.unwrap();
    }

    #[tokio::test]
    async fn lease_publish_timeout_does_not_start_unbounded_renewals() {
        let publishes = Cell::new(0);
        renew_lease(Duration::ZERO, Duration::ZERO, async || {
            publishes.set(publishes.get() + 1);
            pending().await
        })
        .await;
        assert_eq!(publishes.get(), LEASE_RENEWALS);
    }
    pub(crate) async fn exercise_exact_broker(store: &Store, guard: &WriteGuard, scope: Scope) {
        use crate::exact_handoff_broker::connect;
        use mongodb::bson::{Document, doc};

        let filter = exact_handoff::subject(scope).unwrap();
        let connection = connect("procurement_exact_inventory").await;
        let provisioner = connect("provisioner").await;
        let js = provisioner.jetstream(Duration::from_secs(3));
        let stream = js
            .operations()
            .get_stream_no_info(exact_handoff::STREAM)
            .await
            .unwrap();
        let original = stream.get_raw_message(1).await.unwrap();
        // Both the consumer and the fixture provisioner are barred from publishing
        // even a copy claiming the Inventory publisher's exact source and route.
        for denied in [&connection, &provisioner] {
            let denied = denied.jetstream(Duration::from_secs(2));
            if let Ok(pending) = denied
                .operations()
                .publish_with_headers(
                    filter.clone(),
                    original.headers.clone(),
                    original.payload.clone(),
                )
                .await
            {
                assert!(
                    pending.await.is_err(),
                    "only Inventory can publish to the v2 route"
                );
            }
        }

        let worker = consume_from(
            &connection,
            store,
            scope,
            &filter,
            PlanConsumer::Exact(Admission {
                db: store.database(),
                guard,
            }),
        );
        let acknowledged = async {
            loop {
                let policy = stream.consumer_info(EXACT_DURABLE).await.unwrap();
                if policy.ack_floor.stream_sequence == 5 && policy.num_ack_pending == 0 {
                    break;
                }
                sleep(Duration::from_millis(100)).await;
            }
        };
        tokio::select! {
            result = worker => panic!("exact durable ended prematurely: {result:?}"),
            result = timeout(Duration::from_secs(15), acknowledged) => result.expect("exact durable drained"),
        }

        let quarantine = store
            .database()
            .collection::<Document>("material_plan_quarantine");
        for sequence in 3..=5 {
            let record = quarantine
                .find_one(doc! {"_id": format!("{}:{sequence}", exact_handoff::STREAM)})
                .await
                .unwrap()
                .expect("invalid event quarantined before termination");
            assert_eq!(
                record.get_str("reason"),
                Ok("invalid-or-forbidden-envelope")
            );
            assert_eq!(record.len(), 5, "safe metadata only");
        }
    }
}
