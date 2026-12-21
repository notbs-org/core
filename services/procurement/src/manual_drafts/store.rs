use super::{Command, Draft, Failure};
use crate::{
    Scope,
    db::{DB_TIMEOUT, duplicate_key, majority_collection},
    partners::Supplier,
    wire::canonical_id,
};
use mongodb::{
    Collection, Database, IndexModel,
    bson::{DateTime, Document, doc},
    options::IndexOptions,
};
use serde::{Deserialize, Serialize};
use std::io;
use uuid::Uuid;

const SCHEMA_VERSION: i32 = 1;

#[derive(Clone)]
pub(crate) struct Store(Collection<Record>);

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(with = "canonical_id")]
    tenant_id: Uuid,
    #[serde(with = "canonical_id")]
    organization_id: Uuid,
    #[serde(with = "canonical_id")]
    draft_id: Uuid,
    #[serde(with = "canonical_id")]
    actor_id: Uuid,
    revision: i32,
    command: Command,
    supplier: Option<Supplier>,
    saved_at: DateTime,
    schema_version: i32,
}

impl Record {
    fn snapshot(self) -> Result<Draft, Failure> {
        if self.schema_version != SCHEMA_VERSION
            || self.command.expected_revision.checked_add(1) != Some(self.revision)
            || self.command.supplier_id() != self.supplier.as_ref().map(|supplier| supplier.id)
        {
            return Err(Failure::Unavailable);
        }
        Ok(self
            .command
            .snapshot(self.draft_id, self.revision, self.supplier))
    }
}

pub(crate) enum Decision {
    Replay(Box<Draft>),
    Create(i32),
}

pub(crate) enum Save {
    Created(Draft),
    Replay(Draft),
}

fn scoped_key(scope: Scope, field: &str, id: Uuid) -> Document {
    doc! {
        "tenantId": scope.tenant_id.to_string(),
        "organizationId": scope.organization_id.to_string(),
        field: id.to_string(),
    }
}

impl Store {
    pub(crate) async fn open(db: &Database) -> io::Result<Self> {
        let revisions =
            db.collection_with_options("manual_purchase_draft_revisions", majority_collection());
        let unique = |keys| {
            IndexModel::builder()
                .keys(keys)
                .options(IndexOptions::builder().unique(true).build())
                .build()
        };
        revisions
            .create_indexes([
                unique(doc! {"tenantId": 1, "organizationId": 1, "draftId": 1, "revision": -1}),
                unique(doc! {"tenantId": 1, "organizationId": 1, "command.command_id": 1}),
            ])
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| io::Error::other("Cannot initialize Procurement manual draft indexes"))?;
        Ok(Self(revisions))
    }

    async fn latest(&self, scope: Scope, draft_id: Uuid) -> Result<Option<Record>, Failure> {
        self.0
            .find_one(scoped_key(scope, "draftId", draft_id))
            .sort(doc! {"revision": -1})
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)
    }

    pub(crate) async fn get(&self, scope: Scope, draft_id: Uuid) -> Result<Draft, Failure> {
        self.latest(scope, draft_id)
            .await?
            .ok_or(Failure::NotFound)?
            .snapshot()
    }

    pub(crate) async fn decide(
        &self,
        scope: Scope,
        draft_id: Uuid,
        actor_id: Uuid,
        command: &Command,
    ) -> Result<Decision, Failure> {
        let latest = self.latest(scope, draft_id).await?;
        let saved = self
            .0
            .find_one(scoped_key(scope, "command.command_id", command.command_id))
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?;
        if let Some(saved) = saved {
            if saved.draft_id != draft_id || saved.actor_id != actor_id || saved.command != *command
            {
                return Err(Failure::Conflict);
            }
            return saved.snapshot().map(Box::new).map(Decision::Replay);
        }
        if latest.is_none() && command.expected_revision > 0 {
            return Err(Failure::NotFound);
        }
        let latest = latest.map_or(0, |record| record.revision);
        if latest != command.expected_revision {
            return Err(Failure::Conflict);
        }
        latest
            .checked_add(1)
            .map(Decision::Create)
            .ok_or(Failure::Conflict)
    }

    pub(crate) async fn append(
        &self,
        scope: Scope,
        draft_id: Uuid,
        actor_id: Uuid,
        command: Command,
        revision: i32,
        supplier: Option<Supplier>,
    ) -> Result<Save, Failure> {
        let record = Record {
            tenant_id: scope.tenant_id,
            organization_id: scope.organization_id,
            draft_id,
            actor_id,
            revision,
            command,
            supplier,
            saved_at: DateTime::now(),
            schema_version: SCHEMA_VERSION,
        };
        // The revision and receipt are the same immutable document. The scoped
        // unique indexes arbitrate concurrent edits and same-ID command retries.
        match self.0.insert_one(&record).await {
            Ok(_) => record.snapshot().map(Save::Created),
            Err(error) if duplicate_key(&error) => {
                match self
                    .decide(scope, draft_id, actor_id, &record.command)
                    .await?
                {
                    Decision::Replay(draft) => Ok(Save::Replay(*draft)),
                    // The winner might not have reached majority visibility yet.
                    _ => Err(Failure::Unavailable),
                }
            }
            Err(_) => Err(Failure::Unavailable),
        }
    }
}
