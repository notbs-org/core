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
use nabs_values::{Decimal, Money};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

pub(super) const CALCULATIONS: &str = "calculations";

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
    /// The actor's display name from the token at the time, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_by_name: Option<String>,
    /// When its version of the quotation was issued: nothing changes it after that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_at: Option<String>,
    /// People start new calculations from it; it is never offered itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub template: bool,
}

/// Where a calculation stands, by its quotation.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stage {
    /// No offer was written from it yet, or it is the next version of an issued quotation.
    InWork,
    /// The offer is written and waits to be issued.
    Offered,
    Issued,
    Accepted,
    Declined,
    Expired,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Sort {
    #[default]
    Updated,
    Subject,
    Customer,
    Price,
    Margin,
    Status,
}

/// Which calculations a list shows.
pub(crate) struct Wanted {
    pub text: Option<String>,
    pub status: Option<Stage>,
    pub without_customer: bool,
    /// Only the templates, else only the others.
    pub templates: bool,
    pub sort: Sort,
    pub descending: bool,
    pub offset: u32,
    pub limit: u32,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ListedCustomer {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    code: String,
    name: String,
}

/// A calculation in the list: what names it, what it comes to and where it stands.
#[derive(Deserialize, Serialize)]
pub(crate) struct Listed {
    #[serde(with = "uuid::serde::hyphenated")]
    quotation_id: Uuid,
    quotation_revision: u32,
    version: u32,
    revision: u32,
    status: Stage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    customer: Option<ListedCustomer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quotation_number: Option<String>,
    price: Money,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    margin: Option<Money>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    margin_percent: Option<Decimal>,
    /// The quotation was never issued: both can be deleted.
    discardable: bool,
    updated_at: String,
    updated_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_by_name: Option<String>,
}

/// The number, customer and subject of a quotation, as far as it has them.
#[derive(Clone, Serialize)]
pub(crate) struct QuotationName {
    /// Absent when it was never issued.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quotation_number: Option<String>,
    /// Absent while the customer is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub customer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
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
    /// made from, 0 for the first, which also says whether it is a template; `None` when somebody else saved meanwhile or it is frozen.
    pub(crate) async fn save_calculation(
        &self,
        (scope, actor_name): (Scope, Option<&str>),
        (quotation, version): (Uuid, u32),
        revision: u32,
        (state, template): (Calculation, bool),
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
                updated_by_name: actor_name.map(str::to_owned),
                frozen_at: None,
                template,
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
                    "updated_by_name": actor_name,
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
        copy.updated_by_name = None;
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

    /// Deletes the calculation of a quotation that was never issued, at this revision.
    pub(super) async fn delete_calculation(
        &self,
        session: &mut ClientSession,
        scope: Scope,
        quotation: Uuid,
        revision: u32,
    ) -> Result<bool, Error> {
        let mut key = key(scope, quotation, 1);
        key.insert("revision", i64::from(revision));
        let deleted = collection(&self.db)
            .delete_one(key)
            .session(session)
            .await?;
        Ok(deleted.deleted_count == 1)
    }

    /// A page of the calculations, one per quotation in its latest version, and how many match.
    pub(crate) async fn calculation_page(
        &self,
        scope: Scope,
        wanted: &Wanted,
    ) -> Result<(Vec<Listed>, u64), Error> {
        let missing = |field: &str| doc! { "$eq": [{ "$type": field }, "missing"] };
        // What is written now decides, else the version issued last.
        let status = doc! { "$switch": { "branches": [
            { "case": { "$eq": ["$quotation.calculation_only", true] }, "then": "in_work" },
            { "case": { "$and": [missing("$quotation.issuance"), { "$eq": ["$offer.lines", []] }] },
              "then": "in_work" },
            { "case": missing("$quotation.issuance"), "then": "offered" },
            { "case": { "$not": [missing("$quotation.draft")] }, "then": "in_work" },
            { "case": { "$not": [missing("$quotation.decision")] },
              "then": "$quotation.decision.outcome" },
            { "case": { "$lte": [{ "$toDate": "$quotation.issuance.valid_until" }, "$$NOW"] },
              "then": "expired" },
        ], "default": "issued" } };
        let mut filter = Document::new();
        if let Some(status) = wanted.status {
            filter.insert("status", bson::to_bson(&status).map_err(Error::custom)?);
        }
        if wanted.without_customer {
            filter.insert("customer", doc! { "$exists": false });
        }
        if let Some(text) = &wanted.text {
            let contains = super::contains(text);
            let fields = [
                "subject",
                "customer.name",
                "customer.code",
                "quotation_number",
            ];
            filter.insert(
                "$or",
                fields
                    .map(|field| doc! { field: contains.clone() })
                    .to_vec(),
            );
        }
        let by = match wanted.sort {
            Sort::Updated => doc! { "$toDate": "$updated_at" },
            Sort::Subject => doc! { "$toLower": "$subject" },
            Sort::Customer => doc! { "$toLower": "$customer.name" },
            Sort::Price => doc! { "$toDecimal": "$price.amount" },
            Sort::Margin => doc! { "$toDecimal": "$margin.amount" },
            Sort::Status => doc! { "$toString": "$status" },
        };
        let direction = if wanted.descending { -1 } else { 1 };
        let mut quotation = scoped(scope);
        quotation.insert("$expr", doc! { "$eq": ["$id", "$$id"] });
        let mut matching = scoped(scope);
        matching.insert(
            "template",
            if wanted.templates {
                doc! { "$eq": true }
            } else {
                doc! { "$ne": true }
            },
        );
        let pipeline = vec![
            doc! { "$match": matching },
            // The lines stay behind: a list needs what they come to.
            doc! { "$project": {
                "quotation_id": 1, "version": 1, "revision": 1, "updated_at": 1, "updated_by": 1,
                "updated_by_name": 1, "price": "$state.figures.price",
                "margin": "$state.figures.margin",
                "margin_percent": "$state.figures.margin_percent",
            } },
            doc! { "$sort": { "version": -1 } },
            doc! { "$group": { "_id": "$quotation_id", "latest": { "$first": "$$ROOT" } } },
            doc! { "$replaceRoot": { "newRoot": "$latest" } },
            doc! { "$lookup": {
                "from": "quotations", "let": { "id": "$quotation_id" }, "as": "quotation",
                "pipeline": [
                    { "$match": quotation },
                    { "$project": { "original_offer": 0, "original_input": 0, "history": 0 } },
                ],
            } },
            doc! { "$unwind": "$quotation" },
            doc! { "$set": {
                "offer": { "$ifNull": ["$quotation.draft.offer", "$quotation.offer"] },
            } },
            doc! { "$set": {
                "status": status,
                "subject": "$offer.subject",
                "customer": "$offer.customer",
                "quotation_number": "$quotation.issuance.quotation_number",
                "quotation_revision": "$quotation.revision",
                "discardable": missing("$quotation.issuance"),
            } },
            doc! { "$unset": ["quotation", "offer"] },
            doc! { "$match": filter },
            doc! { "$set": { "by": by } },
            doc! { "$facet": {
                "items": [
                    { "$sort": { "by": direction, "quotation_id": 1 } },
                    { "$skip": i64::from(wanted.offset) },
                    { "$limit": i64::from(wanted.limit) },
                ],
                "total": [{ "$count": "count" }],
            } },
        ];
        #[derive(Deserialize)]
        struct Count {
            count: i64,
        }
        #[derive(Deserialize)]
        struct Found {
            items: Vec<Listed>,
            total: Vec<Count>,
        }
        let mut cursor = collection(&self.db).aggregate(pipeline).await?;
        let Some(found) = cursor.try_next().await? else {
            return Ok((Vec::new(), 0));
        };
        let found: Found = bson::from_document(found).map_err(Error::custom)?;
        let total = found.total.first().map_or(0, |total| total.count);
        Ok((found.items, u64::try_from(total).unwrap_or_default()))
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
        let mut filter = scoped(scope);
        filter.insert("template", doc! { "$ne": true });
        let saved: Vec<SavedCalculation> = collection(&self.db)
            .find(filter)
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

    /// What names these quotations to a person.
    pub(crate) async fn quotation_names(
        &self,
        scope: Scope,
        ids: Vec<String>,
    ) -> Result<HashMap<Uuid, QuotationName>, Error> {
        let mut filter = scoped(scope);
        filter.insert("id", doc! { "$in": ids });
        let found: Vec<SavedQuotation> = self.quotations.find(filter).await?.try_collect().await?;
        Ok(found
            .iter()
            .map(|quotation| {
                let offer = quotation.offer();
                let name = QuotationName {
                    quotation_number: quotation.number().map(str::to_owned),
                    customer: offer.customer().map(|customer| customer.name().to_owned()),
                    subject: offer.subject().map(str::to_owned),
                };
                (quotation.id(), name)
            })
            .collect())
    }
}
