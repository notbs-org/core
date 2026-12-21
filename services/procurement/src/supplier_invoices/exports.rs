//! The log of supplier invoice exports for the tax advisor: period, who made it, the account
//! settings and which invoices it holds, so its files can be downloaded again exactly and a
//! period is not exported twice unnoticed. Nothing here is a posting.
use super::store::Failure;
use crate::{
    Scope,
    db::{DB_TIMEOUT, ensure_collection, majority_collection},
    wire::canonical_id,
};
use futures_util::TryStreamExt;
use mongodb::{
    Collection, Database, IndexModel,
    bson::{DateTime, Document, doc},
    error::{ErrorKind, WriteFailure},
};
use nabs_booking_batch::Settings;
use serde::{Deserialize, Serialize};
use std::io;
use uuid::Uuid;

const EXPORTS: &str = "supplier_invoice_exports";

/// What to do with invoices an earlier export of an overlapping period already holds.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Overlap {
    /// Export only invoices no earlier export holds.
    SkipExported,
    /// Export every invoice of the period again.
    Repeat,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Exported {
    #[serde(with = "canonical_id")]
    pub invoice_id: Uuid,
    pub document_number: String,
    pub partner_name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Run {
    #[serde(rename = "_id", with = "canonical_id")]
    pub id: Uuid,
    pub tenant_id: String,
    pub organization_id: String,
    pub from: String,
    pub to: String,
    pub created_at: DateTime,
    #[serde(with = "canonical_id")]
    pub created_by: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_name: Option<String>,
    pub settings: Settings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlap: Option<Overlap>,
    /// Earlier exports whose period overlaps this one.
    pub earlier_exports: Vec<String>,
    pub documents: Vec<Exported>,
    /// Invoices of the period still waiting for approval when the run was made; not exported.
    pub undecided: u64,
    /// Invoices of the period left out because they are not in EUR.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_in_eur: Vec<Exported>,
}

#[derive(Clone)]
pub(crate) struct Exports(Collection<Run>);

pub(crate) enum Saved {
    Created,
    /// A run with this ID exists already.
    Exists(Box<Run>),
}

fn scoped(scope: Scope) -> Document {
    doc! {
        "tenant_id": scope.tenant_id.to_string(),
        "organization_id": scope.organization_id.to_string(),
    }
}

impl Exports {
    pub(crate) async fn open(db: &Database) -> io::Result<Self> {
        let failed = |_| io::Error::other("Cannot initialize Procurement invoice exports");
        ensure_collection(db, EXPORTS).await.map_err(failed)?;
        let collection: Collection<Run> =
            db.collection_with_options(EXPORTS, majority_collection());
        collection
            .create_index(
                IndexModel::builder()
                    .keys(doc! {"tenant_id": 1, "organization_id": 1, "created_at": -1})
                    .build(),
            )
            .max_time(DB_TIMEOUT)
            .await
            .map_err(failed)?;
        Ok(Self(collection))
    }

    pub(crate) async fn get(&self, scope: Scope, id: Uuid) -> Result<Option<Run>, Failure> {
        let mut filter = scoped(scope);
        filter.insert("_id", id.to_string());
        self.0
            .find_one(filter)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)
    }

    /// Newest first; `extra` narrows the runs.
    pub(crate) async fn list(
        &self,
        scope: Scope,
        extra: Document,
        limit: i64,
    ) -> Result<Vec<Run>, Failure> {
        let mut filter = scoped(scope);
        filter.extend(extra);
        self.0
            .find(filter)
            .sort(doc! {"created_at": -1})
            .limit(limit)
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?
            .try_collect()
            .await
            .map_err(|_| Failure::Unavailable)
    }

    /// Runs whose period overlaps `from`–`to` (ISO dates), newest first.
    pub(crate) async fn overlapping(
        &self,
        scope: Scope,
        from: &str,
        to: &str,
    ) -> Result<Vec<Run>, Failure> {
        self.list(
            scope,
            doc! {"from": {"$lte": to}, "to": {"$gte": from}},
            200,
        )
        .await
    }

    pub(crate) async fn save(&self, scope: Scope, run: &Run) -> Result<Saved, Failure> {
        match self.0.insert_one(run).await {
            Ok(_) => Ok(Saved::Created),
            Err(error) if matches!(&*error.kind, ErrorKind::Write(WriteFailure::WriteError(e)) if e.code == 11000) => {
                self.get(scope, run.id)
                    .await?
                    .map(|run| Saved::Exists(Box::new(run)))
                    .ok_or(Failure::Unavailable)
            }
            Err(_) => Err(Failure::Unavailable),
        }
    }
}
