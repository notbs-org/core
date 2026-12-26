//! The log of invoice exports for the tax advisor. A run keeps its period, who made it, the
//! account settings and which invoices it holds, so its files can be downloaded again exactly
//! and a period is not exported twice unnoticed. Nothing here is a posting.
use super::{Store, duplicate_key, scoped};
use mongodb::{
    Collection, Database, IndexModel,
    bson::doc,
    error::Error,
    options::{CollectionOptions, IndexOptions, ReadConcern, WriteConcern},
};
use nabs_booking_batch::Settings;
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const EXPORTS: &str = "invoice_exports";

/// What to do with invoices an earlier export of an overlapping period already holds.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Overlap {
    /// Export only invoices no earlier export holds.
    SkipExported,
    /// Export every invoice of the period again.
    Repeat,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub(crate) struct Exported {
    #[serde(with = "uuid::serde::hyphenated")]
    pub invoice_id: Uuid,
    pub document_number: String,
    /// The document is the cancellation of the invoice, not the invoice itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancellation: bool,
    /// The document is this credit note over a part of the invoice.
    #[serde(
        default,
        with = "uuid::serde::hyphenated::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub credit_id: Option<Uuid>,
    /// No document but the cash discount granted with this payment.
    #[serde(
        default,
        with = "uuid::serde::hyphenated::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub cash_discount_payment_id: Option<Uuid>,
    /// The discount was taken back with its payment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reversed: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct ExportRun {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    pub from: String,
    pub to: String,
    pub created_at: String,
    #[serde(with = "uuid::serde::hyphenated")]
    pub created_by: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_name: Option<String>,
    pub settings: Settings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlap: Option<Overlap>,
    /// Earlier exports whose period overlaps this one.
    pub earlier_exports: Vec<String>,
    pub documents: Vec<Exported>,
}

#[derive(Deserialize, Serialize)]
struct SavedExport {
    tenant_id: String,
    organization_id: String,
    run: ExportRun,
}

pub(super) async fn indexes(db: &Database) -> Result<(), Error> {
    let collection = db.collection::<SavedExport>(EXPORTS);
    collection
        .create_index(
            IndexModel::builder()
                .keys(doc! {"tenant_id":1,"organization_id":1,"run.id":1})
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .await?;
    collection
        .create_index(
            IndexModel::builder()
                .keys(doc! {"tenant_id":1,"organization_id":1,"run.created_at":-1})
                .build(),
        )
        .await?;
    Ok(())
}

pub(crate) enum Saved {
    Created,
    /// A run with this ID exists already.
    Exists(Box<ExportRun>),
}

impl ExportRun {
    /// The invoices, credit notes and cancellations, without the cash discounts.
    pub(crate) fn papers(&self) -> usize {
        let documents = self.documents.iter();
        documents
            .filter(|own| own.cash_discount_payment_id.is_none())
            .count()
    }
}

impl Store {
    fn exports(&self) -> Collection<SavedExport> {
        self.database().collection_with_options(
            EXPORTS,
            CollectionOptions::builder()
                .read_concern(ReadConcern::majority())
                .write_concern(WriteConcern::majority())
                .build(),
        )
    }

    pub(crate) async fn export(&self, scope: Scope, id: Uuid) -> Result<Option<ExportRun>, Error> {
        let mut query = scoped(scope);
        query.insert("run.id", id.to_string());
        Ok(self.exports().find_one(query).await?.map(|saved| saved.run))
    }

    /// Newest first.
    pub(crate) async fn exports_page(
        &self,
        scope: Scope,
        limit: i64,
    ) -> Result<Vec<ExportRun>, Error> {
        self.runs(scope, doc! {}, limit).await
    }

    /// Exports whose period overlaps `from`–`to` (ISO dates), newest first.
    pub(crate) async fn overlapping_exports(
        &self,
        scope: Scope,
        from: &str,
        to: &str,
    ) -> Result<Vec<ExportRun>, Error> {
        self.runs(
            scope,
            doc! {"run.from":{"$lte":to},"run.to":{"$gte":from}},
            200,
        )
        .await
    }

    async fn runs(
        &self,
        scope: Scope,
        extra: mongodb::bson::Document,
        limit: i64,
    ) -> Result<Vec<ExportRun>, Error> {
        let mut query = scoped(scope);
        query.extend(extra);
        let mut cursor = self
            .exports()
            .find(query)
            .sort(doc! {"run.created_at":-1})
            .limit(limit)
            .await?;
        let mut runs = Vec::new();
        while cursor.advance().await? {
            runs.push(cursor.deserialize_current()?.run);
        }
        Ok(runs)
    }

    pub(crate) async fn save_export(&self, scope: Scope, run: &ExportRun) -> Result<Saved, Error> {
        let saved = SavedExport {
            tenant_id: scope.tenant.to_string(),
            organization_id: scope.organization.to_string(),
            run: run.clone(),
        };
        match self.exports().insert_one(&saved).await {
            Ok(_) => Ok(Saved::Created),
            Err(error) if duplicate_key(&error) => self
                .export(scope, run.id)
                .await?
                .map(|run| Saved::Exists(Box::new(run)))
                .ok_or_else(|| Error::custom("Export vanished after a duplicate key")),
            Err(error) => Err(error),
        }
    }
}
