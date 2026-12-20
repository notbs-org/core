use crate::{
    Scope,
    material_plan::canonical_id,
    purchase_batch::{ConfirmationLine, IssueFailure},
    supplier_confirmation::{Command, DeliveryEvidence, Recorded, State, Target},
    terms_store::{
        DB_TIMEOUT, TransactionError, WriteGuard, ensure_collection, majority_collection,
        scoped_plan,
    },
};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{DateTime, Document, doc},
    error::Error as MongoError,
    options::IndexOptions,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, io};
use tokio::time::Instant;
use uuid::Uuid;

const CONFIRMATIONS: &str = "supplier_confirmation_revisions";

#[derive(Clone)]
pub(super) struct Store(Collection<Record>);

pub(super) enum Save {
    Created(Recorded),
    Replay(Recorded),
}

#[derive(Deserialize, Serialize)]
struct Record {
    schema_version: i32,
    scope: Document,
    target: Target,
    #[serde(with = "canonical_id")]
    actor_id: Uuid,
    command: Command,
    result: Recorded,
}

#[derive(Clone, Serialize)]
pub(super) struct CommitmentEvidence {
    revision: i32,
    confirmed_delivery_date: String,
    recorded_at: String,
    actor_id: Uuid,
    command_id: Uuid,
}

impl Record {
    fn check(&self) -> Result<(), IssueFailure> {
        if self.schema_version != 1 {
            return Err(IssueFailure::Unavailable);
        }
        Ok(())
    }

    fn commitment(
        self,
        scope: Scope,
        target: Target,
        line: &ConfirmationLine,
        issued_at: DateTime,
    ) -> Result<CommitmentEvidence, IssueFailure> {
        self.check()?;
        if self.scope != scoped_plan(scope, target.plan_id)
            || self.target != target
            || self.actor_id.is_nil()
        {
            return Err(IssueFailure::Unavailable);
        }
        self.command
            .validate(target)
            .and_then(|()| self.command.check_issued_line(line))
            .map_err(|_| IssueFailure::Unavailable)?;
        let DeliveryEvidence::Confirmed {
            confirmation_revision,
            confirmed_delivery_date,
            recorded_at,
        } = self
            .result
            .delivery_evidence(&self.command, &line.ordered_pieces, issued_at)?
        else {
            return Err(IssueFailure::Unavailable);
        };
        Ok(CommitmentEvidence {
            revision: confirmation_revision,
            confirmed_delivery_date,
            recorded_at,
            actor_id: self.actor_id,
            command_id: self.command.command_id,
        })
    }
}

fn line_selector(scope: Scope, target: Target) -> Document {
    doc! {
        "scope": scoped_plan(scope, target.plan_id),
        "target.purchase_order_id": target.purchase_order_id.to_string(),
        "target.purchase_line_id": target.purchase_line_id.to_string(),
    }
}

impl Store {
    pub(super) async fn open(db: &Database) -> io::Result<Self> {
        let initialize_error = |_| io::Error::other("Cannot initialize supplier confirmations");
        ensure_collection(db, CONFIRMATIONS)
            .await
            .map_err(initialize_error)?;
        let collection = db.collection_with_options(CONFIRMATIONS, majority_collection());
        let unique = |keys| {
            IndexModel::builder()
                .keys(keys)
                .options(IndexOptions::builder().unique(true).build())
                .build()
        };
        collection
            .create_indexes([
                unique(doc! {"scope": 1, "command.command_id": 1}),
                unique(doc! {"scope": 1, "target.purchase_order_id": 1, "target.purchase_line_id": 1, "result.revision": -1}),
            ])
            .max_time(DB_TIMEOUT)
            .await
            .map_err(initialize_error)?;
        Ok(Self(collection))
    }

    async fn latest(
        &self,
        scope: Scope,
        target: Target,
        session: Option<&mut ClientSession>,
    ) -> Result<Option<Record>, MongoError> {
        let find = self
            .0
            .find_one(line_selector(scope, target))
            .sort(doc! {"result.revision": -1})
            .max_time(DB_TIMEOUT);
        match session {
            Some(session) => find.session(session).await,
            None => find.await,
        }
    }

    /// The latest confirmed delivery date of every confirmed line of these issued orders,
    /// keyed by purchase order and line.
    pub(super) async fn confirmed_dates(
        &self,
        scope: Scope,
        orders: &[(Uuid, Uuid)],
    ) -> Result<HashMap<(Uuid, Uuid), String>, IssueFailure> {
        let mut dates = HashMap::new();
        if orders.is_empty() {
            return Ok(dates);
        }
        let scopes: Vec<Document> = orders
            .iter()
            .map(|(plan, _)| scoped_plan(scope, *plan))
            .collect();
        let ids: Vec<String> = orders.iter().map(|(_, order)| order.to_string()).collect();
        let mut cursor = self
            .0
            .find(doc! {"scope": {"$in": scopes}, "target.purchase_order_id": {"$in": ids}})
            .sort(doc! {"result.revision": -1})
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| IssueFailure::Unavailable)?;
        while cursor
            .advance()
            .await
            .map_err(|_| IssueFailure::Unavailable)?
        {
            let record: Record = cursor
                .deserialize_current()
                .map_err(|_| IssueFailure::Unavailable)?;
            record.check()?;
            let key = (
                record.target.purchase_order_id,
                record.target.purchase_line_id,
            );
            dates
                .entry(key)
                .or_insert_with(|| record.result.confirmed_delivery_date().to_owned());
        }
        Ok(dates)
    }

    pub(super) async fn state(&self, scope: Scope, target: Target) -> Result<State, IssueFailure> {
        let record = self
            .latest(scope, target, None)
            .await
            .map_err(|_| IssueFailure::Unavailable)?;
        state(record)
    }

    pub(super) async fn original_and_latest(
        &self,
        scope: Scope,
        target: Target,
        line: &ConfirmationLine,
        issued_at: DateTime,
    ) -> Result<Option<(CommitmentEvidence, CommitmentEvidence)>, IssueFailure> {
        let Some(record) = self
            .latest(scope, target, None)
            .await
            .map_err(|_| IssueFailure::Unavailable)?
        else {
            return Ok(None);
        };
        let latest = record.commitment(scope, target, line, issued_at)?;
        if latest.revision == 1 {
            return Ok(Some((latest.clone(), latest)));
        }
        // Read the head first. Revision 1 is immutable; later appends cannot
        // change the original evidence relative to the head just observed.
        let mut selector = line_selector(scope, target);
        selector.insert("result.revision", 1);
        let first = self
            .0
            .find_one(selector)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| IssueFailure::Unavailable)?
            .ok_or(IssueFailure::Unavailable)?
            .commitment(scope, target, line, issued_at)?;
        if first.revision != 1 {
            return Err(IssueFailure::Unavailable);
        }
        Ok(Some((first, latest)))
    }

    pub(super) async fn delivery_evidence(
        &self,
        scope: Scope,
        target: Target,
        ordered_pieces: &str,
        issued_at: DateTime,
    ) -> Result<DeliveryEvidence, IssueFailure> {
        let Some(record) = self
            .latest(scope, target, None)
            .await
            .map_err(|_| IssueFailure::Unavailable)?
        else {
            return Ok(DeliveryEvidence::Unknown);
        };
        record.check()?;
        if record.scope != scoped_plan(scope, target.plan_id) || record.target != target {
            return Err(IssueFailure::Unavailable);
        }
        record
            .result
            .delivery_evidence(&record.command, ordered_pieces, issued_at)
    }

    // The caller has verified the evidence and exact line against immutable issuance.
    pub(super) async fn save(
        &self,
        guard: &WriteGuard,
        identity: nabs_identity::Scope,
        target: Target,
        command: Command,
        deadline: Instant,
    ) -> Result<Save, IssueFailure> {
        guard
            .write(
                (identity.into(), target.plan_id),
                deadline,
                IssueFailure::Unavailable,
                &(self, identity, target, command),
                |(store, identity, target, command), session| {
                    Box::pin(store.apply(*identity, *target, command, session))
                },
            )
            .await
    }

    async fn apply(
        &self,
        identity: nabs_identity::Scope,
        target: Target,
        command: &Command,
        session: &mut ClientSession,
    ) -> Result<Save, TransactionError<IssueFailure>> {
        let scope = scoped_plan(identity.into(), target.plan_id);
        let mut stored_command = command.clone();
        let mail_source = stored_command.mail_source.take();
        let pdf_source = stored_command.pdf_source.take();
        if let Some(record) = self
            .0
            .find_one(doc! {"scope": &scope, "command.command_id": command.command_id.to_string()})
            .max_time(DB_TIMEOUT)
            .session(&mut *session)
            .await?
        {
            record.check().map_err(TransactionError::Rule)?;
            if record.actor_id != identity.actor
                || record.target != target
                || record.command != stored_command
                || record.result.mail_source != mail_source
                || record.result.pdf_source != pdf_source
            {
                return Err(TransactionError::Rule(IssueFailure::Conflict));
            }
            return Ok(Save::Replay(record.result));
        }
        let latest = self
            .latest(identity.into(), target, Some(&mut *session))
            .await?;
        let result = state(latest)
            .and_then(|state| state.record(command, DateTime::now()))
            .map_err(TransactionError::Rule)?;
        // One append commits the new state, provenance and exact command receipt.
        // Use the canonical command representation for both storage and replay comparison.
        let record = Record {
            schema_version: 1,
            scope,
            target,
            actor_id: identity.actor,
            command: stored_command,
            result,
        };
        self.0.insert_one(&record).session(session).await?;
        Ok(Save::Created(record.result))
    }
}

fn state(record: Option<Record>) -> Result<State, IssueFailure> {
    match record {
        Some(record) => {
            record.check()?;
            Ok(record.result.state())
        }
        None => Ok(State::default()),
    }
}
