//! Which kinds of notifications a person wants, and whether they want toasts and browser
//! notifications. Personal: one record per person and company, nothing else depends on it.
use super::CODE;
use crate::workspace::notice_codes;
use axum::http::StatusCode;
use mongodb::{
    Collection, Database,
    bson::{Document, doc},
    options::{CollectionOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, future::IntoFuture, time::Duration};
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub(super) struct Settings {
    records: Collection<Record>,
}

#[derive(Serialize, Deserialize, Default)]
struct Record {
    #[serde(rename = "_id")]
    id: Document,
    disabled: Vec<String>,
    toasts: bool,
    browser: bool,
}

/// A person's choice as the API shows it: every kind with on or off.
#[derive(Serialize)]
pub(super) struct View {
    kinds: Vec<Kind>,
    toasts: bool,
    browser: bool,
}

#[derive(Serialize)]
struct Kind {
    code: &'static str,
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Change {
    disabled: Vec<String>,
    toasts: bool,
    browser: bool,
}

/// Every kind a person can switch: the shortage and the derived ones.
pub(super) fn codes() -> impl Iterator<Item = &'static str> {
    std::iter::once(CODE).chain(notice_codes().iter().copied())
}

fn key(scope: Scope) -> Document {
    doc! {
        "tenant": scope.tenant.to_string(),
        "organization": scope.organization.to_string(),
        "actor": scope.actor.to_string(),
    }
}

impl Settings {
    pub(super) fn new(database: &Database) -> Self {
        Self {
            records: database.collection_with_options(
                "workspace_notification_settings_v1",
                CollectionOptions::builder()
                    .read_concern(ReadConcern::majority())
                    .write_concern(WriteConcern::majority())
                    .build(),
            ),
        }
    }

    /// The kinds the person switched off; none when they never chose.
    pub(super) async fn disabled(&self, scope: Scope) -> Result<BTreeSet<String>, StatusCode> {
        Ok(self.record(scope).await?.disabled.into_iter().collect())
    }

    async fn record(&self, scope: Scope) -> Result<Record, StatusCode> {
        let found = timeout(
            DEADLINE,
            self.records
                .find_one(doc! {"_id": key(scope)})
                .into_future(),
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        // New people get toasts; browser notifications only after they opt in.
        Ok(found.unwrap_or(Record {
            id: key(scope),
            disabled: Vec::new(),
            toasts: true,
            browser: false,
        }))
    }

    pub(super) async fn view(&self, scope: Scope) -> Result<View, StatusCode> {
        Ok(Self::show(self.record(scope).await?))
    }

    fn show(record: Record) -> View {
        View {
            kinds: codes()
                .map(|code| Kind {
                    code,
                    enabled: !record.disabled.iter().any(|off| off == code),
                })
                .collect(),
            toasts: record.toasts,
            browser: record.browser,
        }
    }

    pub(super) async fn save(&self, scope: Scope, change: Change) -> Result<View, StatusCode> {
        let known: BTreeSet<&str> = codes().collect();
        let disabled: BTreeSet<String> = change.disabled.into_iter().collect();
        if disabled.iter().any(|code| !known.contains(code.as_str())) {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        let record = Record {
            id: key(scope),
            disabled: disabled.into_iter().collect(),
            toasts: change.toasts,
            browser: change.browser,
        };
        timeout(
            DEADLINE,
            self.records
                .replace_one(doc! {"_id": key(scope)}, &record)
                .upsert(true)
                .into_future(),
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        Ok(Self::show(record))
    }
}
