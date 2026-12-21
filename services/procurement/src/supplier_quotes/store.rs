use super::{Calculation, Draft, Failure, Policy, SaveCommand, review::Token};
use crate::{
    Scope,
    db::{DB_TIMEOUT, duplicate_key, majority_collection},
    wire::Status,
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
struct Record {
    #[serde(with = "canonical_id")]
    tenant_id: Uuid,
    #[serde(with = "canonical_id")]
    organization_id: Uuid,
    #[serde(with = "canonical_id")]
    actor_id: Uuid,
    recorded_at: DateTime,
    schema_version: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review_token: Option<Token>,
    draft: Draft,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DraftView {
    Legacy,
    PolicyVersioned,
    ConfiguredUnits,
}

impl Record {
    fn into_draft(self, view: DraftView) -> Result<Draft, Failure> {
        let saved = &self.draft.calculation;
        match view {
            DraftView::Legacy if saved.saved_policy()? != Policy::HalfEven => {
                return Err(Failure::NotFound);
            }
            DraftView::Legacy => {}
            DraftView::PolicyVersioned => saved.validate_saved_rounding()?,
            DraftView::ConfiguredUnits => {
                if saved.pack_rule.is_some()
                    || saved.unit_roles.is_none()
                    || saved.saved_policy()? != Policy::HalfUp
                {
                    return Err(Failure::Unavailable);
                }
                saved.validate_saved_rounding()?;
            }
        }
        Ok(self.draft)
    }

    fn replay(self, actor_id: Uuid, command: &SaveCommand) -> Result<Draft, Failure> {
        if self.actor_id != actor_id {
            return Err(Failure::Conflict);
        }
        let saved = &self.draft.calculation;
        let policy = saved.saved_policy()?;
        let matches = match command {
            SaveCommand::Legacy(command) => {
                policy == Policy::HalfEven
                    && saved.terms == command.terms
                    && saved.pack_rule.as_ref().is_some_and(|rule| {
                        (rule.rule_id, rule.revision) == (command.rule_id, command.rule_revision)
                    })
            }
            SaveCommand::Reviewed(command) => {
                policy == Policy::HalfUp
                    && saved.terms == command.terms
                    && self.review_token == Some(command.review_token)
            }
        };
        if !matches {
            return Err(Failure::Conflict);
        }
        Ok(self.draft)
    }
}

fn key(scope: Scope, draft_id: Uuid) -> Document {
    doc! {
        "tenant_id": scope.tenant_id.to_string(),
        "organization_id": scope.organization_id.to_string(),
        "draft.draft_id": draft_id.to_string(),
    }
}

impl Store {
    pub(crate) async fn open(db: &Database) -> io::Result<Self> {
        Self::open_collection(db, "supplier_quote_drafts").await
    }

    pub(crate) async fn open_configured(db: &Database) -> io::Result<Self> {
        // Even older binaries must never read a configured-unit snapshot as rev2.
        let store = Self::open_collection(db, "configured_supplier_quote_drafts").await?;
        store
            .0
            .create_indexes([
                IndexModel::builder()
                    .keys(doc! {
                        "tenant_id": 1, "organization_id": 1,
                        "draft.calculation.terms.article_id": 1, "draft.draft_id": 1,
                    })
                    .options(
                        IndexOptions::builder()
                            .name("configured_quote_by_article".to_owned())
                            .build(),
                    )
                    .build(),
                IndexModel::builder()
                    .keys(doc! {
                        "tenant_id": 1, "organization_id": 1, "draft.calculation.terms.article_id": 1,
                        "draft.calculation.terms.supplier_id": 1, "draft.draft_id": 1,
                    })
                    .options(
                        IndexOptions::builder()
                            .name("configured_quote_by_article_supplier".to_owned())
                            .build(),
                    )
                    .build(),
            ])
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| {
                io::Error::other("Cannot initialize Procurement configured quote lookup indexes")
            })?;
        Ok(store)
    }

    async fn open_collection(db: &Database, name: &str) -> io::Result<Self> {
        let drafts = db.collection_with_options(name, majority_collection());
        drafts
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "tenant_id": 1, "organization_id": 1, "draft.draft_id": 1 })
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
            )
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| {
                io::Error::other("Cannot initialize Procurement supplier quote indexes")
            })?;
        Ok(Self(drafts))
    }

    async fn read(&self, scope: Scope, draft_id: Uuid) -> Result<Option<Record>, Failure> {
        let record = self
            .0
            .find_one(key(scope, draft_id))
            .max_time(DB_TIMEOUT)
            .await
            .map_err(|_| Failure::Unavailable)?;
        if record
            .as_ref()
            .is_some_and(|row| row.schema_version != SCHEMA_VERSION)
        {
            return Err(Failure::Unavailable);
        }
        Ok(record)
    }

    pub(crate) async fn get(
        &self,
        scope: Scope,
        draft_id: Uuid,
        view: DraftView,
    ) -> Result<Draft, Failure> {
        self.read(scope, draft_id)
            .await?
            .ok_or(Failure::NotFound)?
            .into_draft(view)
    }

    pub(crate) async fn replay(
        &self,
        scope: Scope,
        draft_id: Uuid,
        actor_id: Uuid,
        command: &SaveCommand,
    ) -> Result<Option<Draft>, Failure> {
        self.read(scope, draft_id)
            .await?
            .map(|row| row.replay(actor_id, command))
            .transpose()
    }

    pub(crate) async fn insert(
        &self,
        scope: Scope,
        draft_id: Uuid,
        actor_id: Uuid,
        calculation: Calculation,
        review_token: Option<Token>,
    ) -> Result<Draft, InsertFailure> {
        let record = Record {
            tenant_id: scope.tenant_id,
            organization_id: scope.organization_id,
            actor_id,
            recorded_at: DateTime::now(),
            schema_version: SCHEMA_VERSION,
            review_token,
            draft: Draft {
                draft_id,
                status: Status::Draft,
                calculation,
            },
        };
        // This document is both the write and the replay receipt.
        match self.0.insert_one(&record).await {
            Ok(_) => Ok(record.draft),
            Err(error) if duplicate_key(&error) => Err(InsertFailure::Duplicate),
            Err(_) => Err(InsertFailure::Unavailable),
        }
    }
}

pub(crate) enum InsertFailure {
    Duplicate,
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supplier_quotes::Command;
    use serde_json::{Value, json};

    fn examples() -> Value {
        serde_json::from_str(include_str!(
            "../../../../contracts/examples/procurement/supplier-quote-policy-versioned.json"
        ))
        .unwrap()
    }

    fn record(snapshot: &Value) -> Record {
        let draft: Draft = serde_json::from_value(snapshot.clone()).unwrap();
        let rule = draft.calculation.pack_rule.as_ref().unwrap();
        Record {
            tenant_id: rule.tenant_id,
            organization_id: rule.organization_id,
            actor_id: Uuid::nil(),
            recorded_at: DateTime::from_millis(0),
            schema_version: SCHEMA_VERSION,
            review_token: None,
            draft,
        }
    }

    #[test]
    fn versioned_read_returns_both_frozen_snapshots_and_legacy_never_returns_revision_two() {
        let examples = examples();
        let historical = &examples["historical_half_even_draft"];
        let half_up = &examples["half_up_reader_example"];
        for snapshot in [historical, half_up] {
            let result = record(snapshot)
                .into_draft(DraftView::PolicyVersioned)
                .unwrap();
            assert_eq!(serde_json::to_value(result).unwrap(), *snapshot);
        }
        let legacy = record(historical).into_draft(DraftView::Legacy).unwrap();
        assert_eq!(serde_json::to_value(legacy).unwrap(), *historical);
        assert_eq!(
            record(half_up).into_draft(DraftView::Legacy).unwrap_err(),
            Failure::NotFound
        );
        let saved = record(half_up);
        let rule = saved.draft.calculation.pack_rule.as_ref().unwrap();
        let command = Command {
            terms: saved.draft.calculation.terms.clone(),
            rule_id: rule.rule_id,
            rule_revision: rule.revision,
        };
        assert_eq!(
            saved
                .replay(Uuid::nil(), &SaveCommand::Legacy(command))
                .unwrap_err(),
            Failure::Conflict
        );
    }

    #[test]
    fn versioned_read_rejects_unknown_or_inconsistent_frozen_evidence() {
        let examples = examples();
        let half_up = &examples["half_up_reader_example"];
        for (field, invalid) in [
            ("/rounding/policy", json!("other")),
            ("/rounding/revision", json!(3)),
            ("/rounding/mode", json!("half-even")),
            ("/rounding/scale", json!(3)),
            ("/rounded_net/currency", json!("CHF")),
            ("/rounded_net/amount", json!("1.00")),
            ("/unrounded_net/decimal", json!("1.004")),
            ("/unrounded_net/denominator", json!("0")),
        ] {
            let mut snapshot = half_up.clone();
            *snapshot["calculation"].pointer_mut(field).unwrap() = invalid;
            assert_eq!(
                record(&snapshot)
                    .into_draft(DraftView::PolicyVersioned)
                    .unwrap_err(),
                Failure::Unavailable,
                "{field}"
            );
        }
    }
}
