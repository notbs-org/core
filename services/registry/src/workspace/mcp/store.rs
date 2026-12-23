//! The switch of each company and the programs that registered.
use axum::http::StatusCode;
use mongodb::{
    Collection, Database,
    bson::{DateTime, Document, doc},
    options::{CollectionOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, future::IntoFuture, time::Duration};
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(3);
/// A program nobody signed in with is forgotten after this many milliseconds: a day.
const UNUSED: i64 = 24 * 60 * 60 * 1000;
/// And one that was used, after this long without use. Its sign-ins ended long before.
const FORGOTTEN: i64 = 90 * UNUSED;
/// Programs one person may bring in, so that nobody fills the installation's list alone.
const PER_PERSON: u64 = 20;

pub(super) struct Store {
    switches: Collection<Switch>,
    programs: Collection<Program>,
}

#[derive(Serialize, Deserialize)]
struct Switch {
    #[serde(rename = "_id")]
    id: Document,
    enabled: bool,
    /// Whether programs may also prepare changes; only with `enabled`.
    #[serde(default)]
    proposals: bool,
    changed_by: String,
    changed_at: DateTime,
}

#[derive(Serialize, Deserialize)]
struct Program {
    #[serde(rename = "_id")]
    id: String,
    name: String,
    registered_at: DateTime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    used_at: Option<DateTime>,
    /// The account that used it first, for the limit per person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_used_by: Option<String>,
}

/// What the company allows its people's programs.
#[derive(Clone, Copy, Default)]
pub(super) struct Allowed {
    pub(super) reads: bool,
    pub(super) proposals: bool,
}

/// The outcome of [`Store::used`].
pub(super) enum Used {
    /// The program's name; none for a client an operator set up in Keycloak.
    Program(Option<String>),
    /// The person already brought in as many programs as one may.
    TooMany,
}

fn key(scope: Scope) -> Document {
    doc! {
        "tenant": scope.tenant.to_string(),
        "organization": scope.organization.to_string(),
    }
}

async fn within<T>(
    operation: impl IntoFuture<Output = mongodb::error::Result<T>>,
) -> Result<T, StatusCode> {
    timeout(DEADLINE, operation.into_future())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

impl Store {
    pub(super) fn new(database: &Database) -> Self {
        let options = CollectionOptions::builder()
            .read_concern(ReadConcern::majority())
            .write_concern(WriteConcern::majority())
            .build();
        Self {
            switches: database.collection_with_options("mcp_access_v1", options.clone()),
            programs: database.collection_with_options("mcp_programs_v1", options),
        }
    }

    /// Off until an administrator switched it on.
    pub(super) async fn allowed(&self, scope: Scope) -> Result<Allowed, StatusCode> {
        let found = within(self.switches.find_one(doc! {"_id": key(scope)})).await?;
        Ok(found.map_or_else(Allowed::default, |switch| Allowed {
            reads: switch.enabled,
            proposals: switch.enabled && switch.proposals,
        }))
    }

    pub(super) async fn switch(&self, scope: Scope, allowed: Allowed) -> Result<(), StatusCode> {
        let switch = Switch {
            id: key(scope),
            enabled: allowed.reads,
            proposals: allowed.proposals,
            changed_by: scope.actor.to_string(),
            changed_at: DateTime::now(),
        };
        within(
            self.switches
                .replace_one(doc! {"_id": key(scope)}, switch)
                .upsert(true),
        )
        .await
        .map(drop)
    }

    /// Whether any company of the installation has it on.
    pub(super) async fn anywhere(&self) -> Result<bool, StatusCode> {
        within(self.switches.find_one(doc! {"enabled": true}))
            .await
            .map(|found| found.is_some())
    }

    pub(super) async fn known(&self, id: &str) -> Result<bool, StatusCode> {
        within(self.programs.find_one(doc! {"_id": id}))
            .await
            .map(|found| found.is_some())
    }

    pub(super) async fn count(&self) -> Option<u64> {
        within(self.programs.count_documents(doc! {})).await.ok()
    }

    pub(super) async fn add(&self, id: &str, name: &str) -> Result<(), StatusCode> {
        let program = Program {
            id: id.to_owned(),
            name: name.to_owned(),
            registered_at: DateTime::now(),
            used_at: None,
            first_used_by: None,
        };
        within(
            self.programs
                .replace_one(doc! {"_id": id}, program)
                .upsert(true),
        )
        .await
        .map(drop)
    }

    pub(super) async fn remove(&self, id: &str) -> Result<(), StatusCode> {
        within(self.programs.delete_one(doc! {"_id": id}))
            .await
            .map(drop)
    }

    /// A program that registers again before anyone used it starts its day anew.
    pub(super) async fn renew(&self, id: &str) -> Result<(), StatusCode> {
        within(self.programs.update_one(
            doc! {"_id": id, "used_at": {"$exists": false}},
            doc! {"$set": {"registered_at": DateTime::now()}},
        ))
        .await
        .map(drop)
    }

    /// Programs nobody signed in with within a day, or used for 90 days.
    pub(super) async fn unused(&self) -> Result<Vec<String>, StatusCode> {
        let before = |age| DateTime::from_millis(DateTime::now().timestamp_millis() - age);
        let filter = doc! {"$or": [
            {"used_at": {"$exists": false}, "registered_at": {"$lt": before(UNUSED)}},
            {"used_at": {"$lt": before(FORGOTTEN)}},
        ]};
        self.listed(filter)
            .await
            .map(|programs| programs.into_iter().map(|program| program.id).collect())
    }

    /// Note that a person's program is in use.
    pub(super) async fn used(&self, id: &str, subject: &str) -> Result<Used, StatusCode> {
        let Some(program) = within(self.programs.find_one(doc! {"_id": id})).await? else {
            return Ok(Used::Program(None));
        };
        let mut change = doc! {"used_at": DateTime::now()};
        if program.used_at.is_none() {
            let theirs = doc! {"first_used_by": subject};
            if within(self.programs.count_documents(theirs)).await? >= PER_PERSON {
                return Ok(Used::TooMany);
            }
            change.insert("first_used_by", subject);
        }
        within(
            self.programs
                .update_one(doc! {"_id": id}, doc! {"$set": change}),
        )
        .await?;
        Ok(Used::Program(Some(program.name)))
    }

    pub(super) async fn names(&self, ids: &[&str]) -> Result<HashMap<String, String>, StatusCode> {
        self.listed(doc! {"_id": {"$in": ids}})
            .await
            .map(|programs| {
                programs
                    .into_iter()
                    .map(|program| (program.id, program.name))
                    .collect()
            })
    }

    async fn listed(&self, filter: Document) -> Result<Vec<Program>, StatusCode> {
        use futures_util::TryStreamExt;
        let cursor = within(self.programs.find(filter).limit(200)).await?;
        timeout(DEADLINE, cursor.try_collect())
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    }
}
