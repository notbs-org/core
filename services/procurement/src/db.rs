//! Procurement's database: one connection, majority reads and writes, and write guards that
//! serialize the commands on one record.
use crate::{Scope, required};
use futures_util::future::BoxFuture;
use mongodb::{
    ClientSession, Database,
    bson::{DateTime, Document, doc},
    error::{
        Error as MongoError, ErrorKind, TRANSIENT_TRANSACTION_ERROR,
        UNKNOWN_TRANSACTION_COMMIT_RESULT, WriteFailure,
    },
    options::{
        Acknowledgment, CollectionOptions, ReadConcern, ReadPreference, SelectionCriteria,
        WriteConcern,
    },
};
use std::{io, time::Duration};
use tokio::time::{Instant, sleep_until};
use uuid::Uuid;

const GUARDS: &str = "write_guards";
const QUARANTINE: &str = "event_quarantine";
const RETRY_DELAY: Duration = Duration::from_millis(15);
pub(super) const DB_TIMEOUT: Duration = Duration::from_secs(3);

fn guard_key(scope: Scope, record: Uuid) -> Document {
    doc! {"_id": {
        "tenantId": scope.tenant_id.to_string(),
        "organizationId": scope.organization_id.to_string(),
        "recordId": record.to_string(),
    }}
}

fn primary() -> SelectionCriteria {
    SelectionCriteria::ReadPreference(ReadPreference::Primary)
}

fn majority_write() -> WriteConcern {
    WriteConcern::builder()
        .w(Acknowledgment::Majority)
        .w_timeout(DB_TIMEOUT)
        .build()
}

pub(super) fn majority_collection() -> CollectionOptions {
    CollectionOptions::builder()
        .read_concern(ReadConcern::majority())
        .selection_criteria(primary())
        .write_concern(majority_write())
        .build()
}

pub(super) async fn ensure_collection(db: &Database, name: &str) -> Result<(), MongoError> {
    match db
        .create_collection(name)
        .write_concern(majority_write())
        .await
    {
        Err(error) if matches!(&*error.kind, ErrorKind::Command(err) if err.code == 48) => Ok(()),
        result => result,
    }
}

#[derive(Clone)]
pub(super) struct WriteGuard(Database);

pub(super) enum TransactionError<F> {
    Rule(F),
    Database(MongoError),
}

type TransactionFuture<'a, T, F> = BoxFuture<'a, Result<T, TransactionError<F>>>;

impl<F> From<MongoError> for TransactionError<F> {
    fn from(error: MongoError) -> Self {
        Self::Database(error)
    }
}

impl WriteGuard {
    pub(super) async fn open(db: &Database) -> io::Result<Self> {
        // Initialize on upgrade as well as a fresh database; the guard has
        // only its built-in unique _id index.
        ensure_collection(db, GUARDS)
            .await
            .map_err(|_| io::Error::other("Cannot initialize Procurement proposal write guard"))?;
        Ok(Self(db.clone()))
    }

    pub(super) async fn write<T: Send, F: Copy + Send, C: Sync>(
        &self,
        target: (Scope, Uuid),
        deadline: Instant,
        unavailable: F,
        context: &C,
        apply: impl for<'a> Fn(&'a C, &'a mut ClientSession) -> TransactionFuture<'a, T, F> + Send,
    ) -> Result<T, F> {
        self.transact(
            Some(guard_key(target.0, target.1)),
            deadline,
            unavailable,
            context,
            apply,
        )
        .await
    }

    async fn transact<T: Send, F: Copy + Send, C: Sync>(
        &self,
        guard: Option<Document>,
        deadline: Instant,
        unavailable: F,
        context: &C,
        apply: impl for<'a> Fn(&'a C, &'a mut ClientSession) -> TransactionFuture<'a, T, F> + Send,
    ) -> Result<T, F> {
        let mut session = self
            .0
            .client()
            .start_session()
            .await
            .map_err(|_| unavailable)?;
        let mut delay = RETRY_DELAY;
        while Instant::now() < deadline {
            session
                .start_transaction()
                .read_concern(ReadConcern::snapshot())
                .selection_criteria(primary())
                .write_concern(majority_write())
                .max_commit_time(DB_TIMEOUT)
                .await
                .map_err(|_| unavailable)?;

            if let Some(key) = &guard {
                // This must be the FIRST operation. A real write (not a no-op)
                // conflicts with an edit/approval that changed the guard after
                // our snapshot. Only after it succeeds may we read latest terms.
                let result = self
                    .0
                    .collection::<Document>(GUARDS)
                    .update_one(key.clone(), doc! {"$inc": {"generation": 1_i64}})
                    .upsert(true)
                    .session(&mut session)
                    .await;
                if let Err(error) = result {
                    session.abort_transaction().await.map_err(|_| unavailable)?;
                    // Concurrent first use of this _id can race the upsert
                    // without the driver attaching a transient label.
                    if transient(&error) || duplicate_key(&error) {
                        retry(deadline, &mut delay).await;
                        continue;
                    }
                    return Err(unavailable);
                }
            }

            if Instant::now() >= deadline {
                session.abort_transaction().await.map_err(|_| unavailable)?;
                return Err(unavailable);
            }
            let value = match apply(context, &mut session).await {
                Ok(value) => value,
                Err(error) => {
                    session.abort_transaction().await.map_err(|_| unavailable)?;
                    match error {
                        TransactionError::Rule(failure) => return Err(failure),
                        TransactionError::Database(error) if transient(&error) => {
                            retry(deadline, &mut delay).await;
                            continue;
                        }
                        TransactionError::Database(_) => return Err(unavailable),
                    }
                }
            };
            if Instant::now() >= deadline {
                session.abort_transaction().await.map_err(|_| unavailable)?;
                return Err(unavailable);
            }

            // An uncertain commit may already have applied. Only retry the
            // commit on this session; never report success without confirmation
            // or run the operation again after an unresolved commit.
            let mut commit_uncertain = false;
            loop {
                match session.commit_transaction().await {
                    Ok(()) => return Ok(value),
                    Err(error) if error.contains_label(UNKNOWN_TRANSACTION_COMMIT_RESULT) => {
                        commit_uncertain = true;
                        retry(deadline, &mut delay).await;
                        if Instant::now() >= deadline {
                            return Err(unavailable);
                        }
                    }
                    Err(error) if !commit_uncertain && transient(&error) => {
                        retry(deadline, &mut delay).await;
                        break;
                    }
                    Err(_) => return Err(unavailable),
                }
            }
        }
        Err(unavailable)
    }
}

fn transient(error: &MongoError) -> bool {
    error.contains_label(TRANSIENT_TRANSACTION_ERROR)
}

pub(super) fn duplicate_key(error: &MongoError) -> bool {
    matches!(&*error.kind, ErrorKind::Write(WriteFailure::WriteError(err)) if err.code == 11000)
}

async fn retry(deadline: Instant, delay: &mut Duration) {
    sleep_until(deadline.min(Instant::now() + *delay)).await;
    *delay = (*delay * 2).min(Duration::from_millis(150));
}

/// The Procurement database.
#[derive(Clone)]
pub(super) struct Store(Database);

impl Store {
    pub(super) async fn open() -> io::Result<Self> {
        let client = crate::open_mongo(&required("PROCUREMENT_MONGO_URI")?)
            .await
            .map_err(|_| io::Error::other("Invalid Procurement database configuration"))?;
        Ok(Self(client.database("procurement")))
    }

    pub(super) async fn ready(&self) -> bool {
        self.0.run_command(doc! {"ping": 1}).await.is_ok()
    }

    pub(super) fn database(&self) -> &Database {
        &self.0
    }

    /// Keeps an event that can never be processed, so the consumer can move on.
    pub(super) async fn quarantine(
        &self,
        stream: &str,
        stream_sequence: u64,
        delivery_count: i64,
        reason: &'static str,
    ) -> Result<(), MongoError> {
        let key = doc! {"_id": format!("{stream}:{stream_sequence}")};
        let quarantine = self
            .0
            .collection_with_options::<Document>(QUARANTINE, majority_collection());
        quarantine
            .find_one_and_update(
                key.clone(),
                doc! {"$setOnInsert": {
                    "reason": reason,
                    "deliveryCount": delivery_count,
                    "recordedAt": DateTime::now(),
                    "schemaVersion": 1,
                }},
            )
            .upsert(true)
            .max_time(DB_TIMEOUT)
            .await?;
        // On replay $setOnInsert can be a no-op. Prove the reference is visible
        // to a majority read, not just matched by the upsert on this primary.
        quarantine
            .find_one(key)
            .projection(doc! {"_id": 1})
            .max_time(DB_TIMEOUT)
            .await?
            .map(|_| ())
            .ok_or_else(|| MongoError::custom("Quarantine record not visible"))
    }
}
