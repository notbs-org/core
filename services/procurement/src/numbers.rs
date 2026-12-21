//! Purchase order numbers: one gap-free sequence per organization.
use crate::{
    Scope,
    db::{duplicate_key, ensure_collection, majority_collection},
};
use mongodb::{
    ClientSession, Collection, Database,
    bson::{Document, doc},
    error::Error as MongoError,
    options::ReturnDocument,
};
use serde::Deserialize;

const SEQUENCES: &str = "purchase_order_sequences";

#[derive(Clone)]
pub(super) struct Numbers {
    sequences: Collection<Sequence>,
}

#[derive(Deserialize)]
struct Sequence {
    last: i64,
}

fn sequence_key(scope: Scope) -> Document {
    doc! {"tenantId": scope.tenant_id.to_string(), "organizationId": scope.organization_id.to_string()}
}

impl Numbers {
    pub(super) async fn open(db: &Database) -> std::io::Result<Self> {
        // Provision the collection before any transaction uses it.
        ensure_collection(db, SEQUENCES).await.map_err(|_| {
            std::io::Error::other("Cannot initialize Procurement purchase sequences")
        })?;
        Ok(Self {
            sequences: db.collection_with_options(SEQUENCES, majority_collection()),
        })
    }

    /// Creates the scope's purchase order number row if missing. Call outside a transaction,
    /// so that first issuances in a scope contend on an existing row.
    pub(super) async fn ensure_numbers(&self, scope: Scope) -> Result<(), MongoError> {
        match self
            .sequences
            .update_one(
                doc! {"_id": sequence_key(scope)},
                doc! {"$setOnInsert": {"last": 0_i64}},
            )
            .upsert(true)
            .await
        {
            Err(error) if !duplicate_key(&error) => Err(error),
            _ => Ok(()),
        }
    }

    /// The next purchase order number of the scope.
    pub(super) async fn next_number(
        &self,
        scope: Scope,
        session: &mut ClientSession,
    ) -> Result<Option<String>, MongoError> {
        let sequence = self
            .sequences
            .find_one_and_update(
                doc! {"_id": sequence_key(scope), "last": {"$type": "long", "$gte": 0_i64, "$lt": i64::MAX}},
                doc! {"$inc": {"last": 1_i64}},
            )
            .return_document(ReturnDocument::After)
            .session(session)
            .await?;
        Ok(sequence.map(|sequence| format!("PO-{:08}", sequence.last)))
    }
}
