//! The recurring invoices of a company. What is due is read from the next period; nothing runs
//! in the background.
use super::{Insert, Store, duplicate_key, newest_first, older, scoped};
use crate::domain::{invoice::Invoice, recurring::Recurring};
use futures_util::TryStreamExt;
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, Document, doc},
    error::Error,
    options::{CollectionOptions, IndexOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const RECURRING: &str = "recurring_invoices";

#[derive(Deserialize, Serialize)]
struct SavedRecurring {
    tenant_id: String,
    organization_id: String,
    recurring: Recurring,
}

pub(super) async fn indexes(db: &Database) -> Result<(), Error> {
    let recurring = db.collection::<SavedRecurring>(RECURRING);
    let id = doc! {"tenant_id": 1, "organization_id": 1, "recurring.id": 1};
    let next = doc! {"tenant_id": 1, "organization_id": 1, "recurring.next_period.from": 1};
    let unique = IndexOptions::builder().unique(true).build();
    recurring
        .create_indexes([
            IndexModel::builder().keys(id).options(unique).build(),
            IndexModel::builder().keys(next).build(),
            newest_first("recurring.created.at", "recurring.id"),
        ])
        .await?;
    Ok(())
}

fn filter(scope: Scope, id: Uuid) -> Document {
    let mut filter = scoped(scope);
    filter.insert("recurring.id", id.to_string());
    filter
}

/// The recurring invoice at the revision it was read.
fn at_revision(scope: Scope, id: Uuid, revision: u32) -> Document {
    let mut filter = filter(scope, id);
    filter.insert("recurring.revision", i64::from(revision));
    filter
}

impl Store {
    fn recurring_invoices(&self) -> Collection<SavedRecurring> {
        self.database().collection_with_options(
            RECURRING,
            CollectionOptions::builder()
                .read_concern(ReadConcern::majority())
                .write_concern(WriteConcern::majority())
                .build(),
        )
    }

    pub(crate) async fn recurring(
        &self,
        scope: Scope,
        id: Uuid,
    ) -> Result<Option<Recurring>, Error> {
        let found = self
            .recurring_invoices()
            .find_one(filter(scope, id))
            .await?;
        Ok(found.map(|saved| saved.recurring))
    }

    /// An order of a recurring invoice billed again after a cancellation: this is now the invoice
    /// of its last period.
    pub(super) async fn billed_again(
        &self,
        session: &mut ClientSession,
        scope: Scope,
        invoice: &Invoice,
    ) -> Result<(), Error> {
        let mut own = scoped(scope);
        own.insert(
            "recurring.last_invoice.order_id",
            invoice.order_id.to_string(),
        );
        self.recurring_invoices()
            .update_one(
                own,
                doc! {
                    "$set": {
                        "recurring.last_invoice.id": invoice.id.to_string(),
                        "recurring.last_invoice.invoice_number": &invoice.invoice_number,
                    },
                    "$inc": {"recurring.revision": 1},
                },
            )
            .session(session)
            .await?;
        Ok(())
    }

    /// A page, newest first, the cursor of the next one and how many there are; with `due` only
    /// those whose next period starts by that day (`YYYY-MM-DD`).
    pub(crate) async fn recurring_page(
        &self,
        scope: Scope,
        after: Option<Uuid>,
        limit: usize,
        due: Option<&str>,
    ) -> Result<(Vec<Recurring>, Option<Uuid>, u64), Error> {
        let mut query = scoped(scope);
        if let Some(today) = due {
            query.insert("recurring.next_period.from", doc! {"$lte": today});
        }
        let total = self
            .recurring_invoices()
            .count_documents(query.clone())
            .await?;
        if let Some(after) = after {
            let Some(last) = self.recurring(scope, after).await? else {
                return Ok((Vec::new(), None, total));
            };
            let position = older(
                ("recurring.created.at", &last.created.at),
                ("recurring.id", after),
            );
            query.insert("$and", vec![position]);
        }
        let mut items: Vec<Recurring> = self
            .recurring_invoices()
            .find(query)
            .sort(doc! {"recurring.created.at": -1, "recurring.id": -1})
            .limit(limit as i64 + 1)
            .await?
            .map_ok(|saved| saved.recurring)
            .try_collect()
            .await?;
        let more = items.len() > limit;
        items.truncate(limit);
        let next = items.last().filter(|_| more).map(|own| own.id);
        Ok((items, next, total))
    }

    pub(crate) async fn insert_recurring(
        &self,
        scope: Scope,
        recurring: &Recurring,
    ) -> Result<Insert, Error> {
        let saved = SavedRecurring {
            tenant_id: scope.tenant.to_string(),
            organization_id: scope.organization.to_string(),
            recurring: recurring.clone(),
        };
        match self.recurring_invoices().insert_one(&saved).await {
            Ok(_) => Ok(Insert::Created),
            Err(error) if duplicate_key(&error) => Ok(Insert::AlreadyExists),
            Err(error) => Err(error),
        }
    }

    /// Whether nobody billed or changed it since it was read. A later write in the same
    /// transaction fails when somebody does.
    pub(super) async fn is_current(
        &self,
        session: &mut ClientSession,
        scope: Scope,
        own: &Recurring,
    ) -> Result<bool, Error> {
        let found = self
            .recurring_invoices()
            .find_one(at_revision(scope, own.id, own.revision))
            .session(session)
            .await?;
        Ok(found.is_some())
    }

    /// Saves it over `revision`; `false` when it was billed or changed meanwhile.
    pub(crate) async fn replace_recurring(
        &self,
        session: Option<&mut ClientSession>,
        scope: Scope,
        revision: u32,
        recurring: &Recurring,
    ) -> Result<bool, Error> {
        let value = bson::to_document(recurring).map_err(Error::custom)?;
        let recurring_invoices = self.recurring_invoices();
        let update = recurring_invoices.update_one(
            at_revision(scope, recurring.id, revision),
            doc! {"$set": {"recurring": value}},
        );
        let result = match session {
            Some(session) => update.session(session).await?,
            None => update.await?,
        };
        Ok(result.matched_count == 1)
    }
}
