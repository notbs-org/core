//! Documents as they were issued. Whoever issues a quotation, an order or an invoice keeps the
//! exact bytes in its own database, written in the transaction that issues it, and serves those
//! bytes from then on: a later update or a changed company profile never changes them.

use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{Binary, DateTime, Document, doc, spec::BinarySubtype},
    error::{Error, ErrorKind, Result, WriteFailure},
    options::{CollectionOptions, IndexOptions, ReadConcern, WriteConcern},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const COLLECTION: &str = "issued_documents";
const STATE: &str = "issued_documents_state";

#[derive(Clone)]
pub struct IssuedDocuments {
    documents: Collection<Document>,
    state: Collection<Document>,
}

fn sha256(content: &[u8]) -> String {
    Sha256::digest(content)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn filter(tenant: Uuid, organization: Uuid, key: &str) -> Document {
    doc! {
        "tenant_id": tenant.to_string(),
        "organization_id": organization.to_string(),
        "key": key,
    }
}

fn record(tenant: Uuid, organization: Uuid, key: &str, content: Vec<u8>) -> Document {
    let mut record = filter(tenant, organization, key);
    record.insert("sha256", sha256(&content));
    record.insert(
        "content",
        Binary {
            subtype: BinarySubtype::Generic,
            bytes: content,
        },
    );
    record.insert("stored_at", DateTime::now());
    record
}

/// The bytes of a stored document, or an error when they are not the ones that were stored.
fn content(mut record: Document) -> Result<Vec<u8>> {
    let intact = record
        .get_binary_generic("content")
        .is_ok_and(|bytes| record.get_str("sha256") == Ok(sha256(bytes).as_str()));
    match record.remove("content") {
        Some(mongodb::bson::Bson::Binary(content)) if intact => Ok(content.bytes),
        _ => {
            tracing::error!(
                document = record.get_str("key").unwrap_or_default(),
                "a stored document does not match its checksum; restore it from a backup"
            );
            Err(Error::custom("Issued document is damaged"))
        }
    }
}

fn duplicate_key(error: &Error) -> bool {
    matches!(error.kind.as_ref(), ErrorKind::Write(WriteFailure::WriteError(error)) if error.code == 11000)
}

impl IssuedDocuments {
    /// Opens the collection and makes sure its index exists.
    pub async fn open(database: &Database) -> Result<Self> {
        let options = CollectionOptions::builder()
            .read_concern(ReadConcern::majority())
            .write_concern(WriteConcern::majority())
            .build();
        let documents = database.collection_with_options::<Document>(COLLECTION, options.clone());
        documents
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "tenant_id": 1, "organization_id": 1, "key": 1 })
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
            )
            .await?;
        Ok(Self {
            documents,
            state: database.collection_with_options(STATE, options),
        })
    }

    /// Stores a document in the transaction that issues it.
    pub async fn issue(
        &self,
        session: &mut ClientSession,
        (tenant, organization): (Uuid, Uuid),
        key: &str,
        content: Vec<u8>,
    ) -> Result<()> {
        self.documents
            .insert_one(record(tenant, organization, key, content))
            .session(session)
            .await?;
        Ok(())
    }

    /// The document as it was issued.
    pub async fn get(
        &self,
        (tenant, organization): (Uuid, Uuid),
        key: &str,
    ) -> Result<Option<Vec<u8>>> {
        self.documents
            .find_one(filter(tenant, organization, key))
            .await?
            .map(content)
            .transpose()
    }

    /// What follows `prefix` in the keys of the documents kept under it.
    pub async fn under(
        &self,
        (tenant, organization): (Uuid, Uuid),
        prefix: &str,
    ) -> Result<Vec<String>> {
        let mut keys = filter(tenant, organization, prefix);
        // "~" sorts after every character of a key.
        keys.insert("key", doc! { "$gt": prefix, "$lt": format!("{prefix}~") });
        let mut cursor = self
            .documents
            .find(keys)
            .projection(doc! { "_id": 0, "key": 1 })
            .await?;
        let mut found = Vec::new();
        while cursor.advance().await? {
            let row = cursor.deserialize_current()?;
            if let Some(rest) = row
                .get_str("key")
                .ok()
                .and_then(|key| key.strip_prefix(prefix))
            {
                found.push(rest.to_owned());
            }
        }
        Ok(found)
    }

    /// Keeps the document of a record that was issued before documents were stored. The first
    /// copy wins; whoever comes second gets that one.
    pub async fn keep(
        &self,
        scope @ (tenant, organization): (Uuid, Uuid),
        key: &str,
        content: Vec<u8>,
    ) -> Result<Vec<u8>> {
        match self
            .documents
            .insert_one(record(tenant, organization, key, content.clone()))
            .await
        {
            Ok(_) => Ok(content),
            Err(error) if duplicate_key(&error) => self
                .get(scope, key)
                .await?
                .ok_or_else(|| Error::custom("Issued document disappeared")),
            Err(error) => Err(error),
        }
    }

    /// Whether every record issued before documents were stored has its document.
    pub async fn complete(&self) -> Result<bool> {
        Ok(self
            .state
            .find_one(doc! { "_id": "complete" })
            .await?
            .is_some())
    }

    pub async fn mark_complete(&self) -> Result<()> {
        self.state
            .update_one(
                doc! { "_id": "complete" },
                doc! { "$setOnInsert": { "at": DateTime::now() } },
            )
            .upsert(true)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_document_is_refused() {
        let kept = record(
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            "a",
            b"%PDF".to_vec(),
        );
        assert_eq!(content(kept.clone()).unwrap(), b"%PDF");
        let mut damaged = kept;
        damaged.insert(
            "content",
            Binary {
                subtype: BinarySubtype::Generic,
                bytes: b"%PDX".to_vec(),
            },
        );
        assert!(content(damaged).is_err());
    }
}
