//! Calculations live in a collection of their own, one per quotation and version, so nothing
//! that reads quotations, orders or events ever loads one.
use super::{SavedQuotation, Store, duplicate_key, scoped};
use crate::domain::{calculation::Calculation, similar::Earlier};
use futures_util::TryStreamExt;
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, Document, doc},
    error::Error,
    options::{IndexOptions, ReturnDocument},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

const CALCULATIONS: &str = "calculations";

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct SavedCalculation {
    tenant_id: String,
    organization_id: String,
    #[serde(with = "uuid::serde::hyphenated")]
    pub quotation_id: Uuid,
    pub version: u32,
    /// Counts up with every save, for optimistic locking.
    pub revision: u32,
    pub state: Calculation,
    pub updated_at: String,
    pub updated_by: String,
    /// When its version of the quotation was issued: nothing changes it after that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_at: Option<String>,
}

pub(super) async fn open(db: &Database) -> Result<(), Error> {
    collection(db)
        .create_index(
            IndexModel::builder()
                .keys(
                    doc! { "tenant_id": 1, "organization_id": 1, "quotation_id": 1, "version": 1 },
                )
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .await?;
    Ok(())
}

fn collection(db: &Database) -> Collection<SavedCalculation> {
    db.collection(CALCULATIONS)
}

fn key(scope: Scope, quotation: Uuid, version: u32) -> Document {
    let mut key = scoped(scope);
    key.insert("quotation_id", quotation.to_string());
    key.insert("version", i64::from(version));
    key
}

fn timestamp(now: OffsetDateTime) -> Result<String, Error> {
    now.format(&Rfc3339).map_err(Error::custom)
}

impl Store {
    pub(crate) async fn calculation(
        &self,
        scope: Scope,
        quotation: Uuid,
        version: u32,
    ) -> Result<Option<SavedCalculation>, Error> {
        collection(&self.db)
            .find_one(key(scope, quotation, version))
            .await
    }

    /// Saves the calculation of a version that is still written. `revision` is the state it was
    /// made from, 0 for the first; `None` when somebody else saved meanwhile or it is frozen.
    pub(crate) async fn save_calculation(
        &self,
        scope: Scope,
        (quotation, version): (Uuid, u32),
        revision: u32,
        state: Calculation,
    ) -> Result<Option<SavedCalculation>, Error> {
        let now = timestamp(OffsetDateTime::now_utc())?;
        if revision == 0 {
            let saved = SavedCalculation {
                tenant_id: scope.tenant.to_string(),
                organization_id: scope.organization.to_string(),
                quotation_id: quotation,
                version,
                revision: 1,
                state,
                updated_at: now,
                updated_by: scope.actor.to_string(),
                frozen_at: None,
            };
            return match collection(&self.db).insert_one(&saved).await {
                Ok(_) => Ok(Some(saved)),
                Err(error) if duplicate_key(&error) => Ok(None),
                Err(error) => Err(error),
            };
        }
        let mut filter = key(scope, quotation, version);
        filter.insert("revision", i64::from(revision));
        filter.insert("frozen_at", doc! { "$exists": false });
        collection(&self.db)
            .find_one_and_update(
                filter,
                doc! { "$set": {
                    "state": bson::to_bson(&state).map_err(Error::custom)?,
                    "revision": i64::from(revision) + 1,
                    "updated_at": now,
                    "updated_by": scope.actor.to_string(),
                } },
            )
            .return_document(ReturnDocument::After)
            .await
    }

    /// The next version starts from the calculation of the version before, if it has one.
    pub(super) async fn copy_calculation(
        &self,
        scope: Scope,
        quotation: Uuid,
        (from, to): (u32, u32),
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        let Some(mut copy) = self.calculation(scope, quotation, from).await? else {
            return Ok(());
        };
        copy.version = to;
        copy.revision = 1;
        copy.frozen_at = None;
        copy.updated_at = timestamp(now)?;
        copy.updated_by = scope.actor.to_string();
        // One left behind by a start that did not get through is replaced.
        collection(&self.db)
            .replace_one(key(scope, quotation, to), &copy)
            .upsert(true)
            .await?;
        Ok(())
    }

    pub(super) async fn drop_calculation(
        &self,
        scope: Scope,
        quotation: Uuid,
        version: u32,
    ) -> Result<(), Error> {
        let mut key = key(scope, quotation, version);
        key.insert("frozen_at", doc! { "$exists": false });
        collection(&self.db).delete_one(key).await?;
        Ok(())
    }

    /// Issuing a version closes its calculation in the same transaction.
    pub(super) async fn freeze_calculation(
        &self,
        session: &mut ClientSession,
        scope: Scope,
        quotation: Uuid,
        version: u32,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        collection(&self.db)
            .update_one(
                key(scope, quotation, version),
                doc! { "$set": { "frozen_at": timestamp(now)? } },
            )
            .session(session)
            .await?;
        Ok(())
    }

    /// The calculations saved last, one per quotation in its latest version, for finding
    /// similar work.
    pub(crate) async fn recent_calculations(
        &self,
        scope: Scope,
        limit: i64,
    ) -> Result<Vec<Earlier>, Error> {
        let saved: Vec<SavedCalculation> = collection(&self.db)
            .find(scoped(scope))
            .sort(doc! { "updated_at": -1 })
            .limit(limit)
            .await?
            .try_collect()
            .await?;
        let mut latest: Vec<Earlier> = Vec::with_capacity(saved.len());
        for saved in saved {
            let earlier = Earlier {
                quotation_id: saved.quotation_id,
                version: saved.version,
                state: saved.state,
            };
            match latest
                .iter_mut()
                .find(|known| known.quotation_id == earlier.quotation_id)
            {
                Some(known) if known.version < earlier.version => *known = earlier,
                Some(_) => {}
                None => latest.push(earlier),
            }
        }
        Ok(latest)
    }

    /// The number and the customer of these quotations, to name them.
    pub(crate) async fn quotation_names(
        &self,
        scope: Scope,
        ids: Vec<String>,
    ) -> Result<HashMap<Uuid, (Option<String>, String)>, Error> {
        let mut filter = scoped(scope);
        filter.insert("id", doc! { "$in": ids });
        let found: Vec<SavedQuotation> = self.quotations.find(filter).await?.try_collect().await?;
        Ok(found
            .iter()
            .map(|quotation| {
                let customer = quotation.offer().customer().name().to_owned();
                (
                    quotation.id(),
                    (quotation.number().map(str::to_owned), customer),
                )
            })
            .collect())
    }
}
