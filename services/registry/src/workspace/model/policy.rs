//! Editable assistant routing over the trusted startup profile inventory.
mod store;

use super::{
    AllowedScope, Assistant, Capability, Config, ConfigError, Egress, Lane, Ledger, Live, Role,
    admin::ProfileSelection,
};
use crate::workspace::assistant::Admission;
use mongodb::Database;
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io, sync::Arc};
use store::{Record, Store};
use uuid::Uuid;

const ROLES: [Role; 2] = [Role::Assistant, Role::Reasoning];
type Routes = BTreeMap<Role, String>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::workspace) struct Replace {
    expected_revision: String,
    enabled: bool,
    routes: Routes,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    enabled: bool,
    routes: Routes,
}

#[derive(Debug)]
pub(in crate::workspace) enum Failure {
    Malformed,
    Forbidden,
    Conflict,
    Invalid,
    Unavailable,
}

pub(in crate::workspace) struct Policy {
    scope: AllowedScope,
    generation: [u8; 32],
    store: Store,
    profiles: BTreeMap<String, Profile>,
    admission: Option<Arc<Admission>>,
}

struct Profile {
    capability: Capability,
    selectable: Option<Selectable>,
}

struct Selectable {
    lane: Arc<Lane<Live>>,
    selections: [ProfileSelection; ROLES.len()],
}

#[derive(Serialize)]
pub(in crate::workspace) struct Snapshot {
    revision: String,
    saved: Option<Selection>,
    active: Routes,
    state: State,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Disabled,
    Active,
    ReviewRequired,
}

#[derive(Serialize)]
struct AvailableProfile {
    profile_id: String,
    capability: Capability,
    eligible_roles: &'static [Role],
}

#[derive(Serialize)]
pub(in crate::workspace) struct View {
    #[serde(flatten)]
    snapshot: Snapshot,
    available_profiles: Vec<AvailableProfile>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

impl Policy {
    pub(super) fn new(
        config: &Config,
        ledger: &Result<Arc<Ledger>, ConfigError>,
        database: &Database,
        generation: [u8; 32],
        calls: Arc<super::Calls>,
    ) -> io::Result<Self> {
        let invalid = || io::Error::other("Invalid editable assistant host configuration");
        let settings = config.assistant.as_ref().ok_or_else(invalid)?;
        if !matches!(config.egress, Egress::LoopbackNoUpstream)
            || !config.routes.is_empty()
            || config.budget.as_ref().is_none_or(|budget| !budget.valid())
            || !settings.limits.valid()
            || !config.profiles.keys().all(|id| valid_id(id))
        {
            return Err(invalid());
        }
        config.validate_routes().map_err(|_| invalid())?;
        let profiles = config
            .profiles
            .iter()
            .map(|(id, profile)| {
                // Check the mock boundary before constructing an adapter or reading any
                // referenced files. Both editable roles use the same text lane contract.
                let selectable = (profile.capability == Capability::Text
                    && profile.loopback_mock
                    && profile
                        .openai
                        .as_ref()
                        .is_some_and(|openai| openai.secret_file.is_none()))
                .then(|| config.build_lane(Role::Assistant, id, profile, &settings.limits, ledger))
                .and_then(Result::ok)
                .map(|lane| Selectable {
                    lane: Arc::new(lane),
                    selections: ROLES.map(|role| ProfileSelection::for_id(config, role, Some(id))),
                });
                (
                    id.clone(),
                    Profile {
                        capability: profile.capability,
                        selectable,
                    },
                )
            })
            .collect();
        let admission = ledger.as_ref().ok().map(|ledger| {
            Arc::new(Admission::new(
                config.scope.clone(),
                settings.limits.clone(),
                ledger.clone(),
                calls.clone(),
            ))
        });
        Ok(Self {
            scope: config.scope.clone(),
            generation,
            store: Store::new(database),
            profiles,
            admission,
        })
    }

    fn validate(&self, selection: &Selection) -> Result<(), Failure> {
        if !selection.routes.keys().all(|role| ROLES.contains(role)) {
            return Err(Failure::Malformed);
        }
        if (selection.enabled && !selection.routes.contains_key(&Role::Assistant))
            || !selection.routes.values().all(|id| {
                valid_id(id)
                    && self
                        .profiles
                        .get(id)
                        .is_some_and(|profile| profile.selectable.is_some())
            })
        {
            return Err(Failure::Invalid);
        }
        Ok(())
    }

    fn snapshot(&self, record: Option<Record>) -> Snapshot {
        let mut token = Sha256::new();
        token.update(b"workspace-model-policy-v1");
        token.update(self.generation);
        if let Some(record) = &record {
            token.update(record.revision.as_bytes());
        }
        let revision = hex::encode(token.finalize());
        let (saved, state, active) = match record {
            None => (None, State::Disabled, Routes::new()),
            Some(record) => {
                let selection = record.selection;
                let (state, active) = if record.generation != hex::encode(self.generation)
                    || self.validate(&selection).is_err()
                {
                    (State::ReviewRequired, Routes::new())
                } else if selection.enabled {
                    (State::Active, selection.routes.clone())
                } else {
                    (State::Disabled, Routes::new())
                };
                (Some(selection), state, active)
            }
        };
        Snapshot {
            revision,
            saved,
            state,
            active,
        }
    }

    pub(in crate::workspace) async fn read(&self, scope: Scope) -> Result<Snapshot, Failure> {
        self.check_scope(scope)?;
        self.store
            .read(scope)
            .await
            .map(|record| self.snapshot(record))
    }

    pub(in crate::workspace) async fn replace(
        &self,
        scope: Scope,
        command: Replace,
    ) -> Result<Snapshot, Failure> {
        self.check_scope(scope)?;
        if command.expected_revision.len() != 64
            || !command
                .expected_revision
                .bytes()
                .all(|byte| b"0123456789abcdef".contains(&byte))
        {
            return Err(Failure::Malformed);
        }
        let selection = Selection {
            enabled: command.enabled,
            routes: command.routes,
        };
        let current = self.store.read(scope).await?;
        let expected = current.as_ref().map(|record| record.revision);
        if self.snapshot(current).revision != command.expected_revision {
            return Err(Failure::Conflict);
        }
        self.validate(&selection)?;
        let record = Record::new(
            scope,
            Uuid::new_v4(),
            hex::encode(self.generation),
            selection,
        );
        self.store.replace(scope, expected, &record).await?;
        Ok(self.snapshot(Some(record)))
    }

    fn check_scope(&self, scope: Scope) -> Result<(), Failure> {
        self.scope
            .includes(scope)
            .then_some(())
            .ok_or(Failure::Forbidden)
    }

    pub(in crate::workspace) fn view(&self, snapshot: Snapshot) -> View {
        View {
            snapshot,
            available_profiles: self
                .profiles
                .iter()
                .map(|(id, profile)| AvailableProfile {
                    profile_id: id.clone(),
                    capability: profile.capability,
                    eligible_roles: if profile.selectable.is_some() {
                        &ROLES
                    } else {
                        &[]
                    },
                })
                .collect(),
        }
    }

    fn selected(&self, snapshot: &Snapshot, role: Role) -> Option<&Selectable> {
        self.profiles
            .get(snapshot.active.get(&role)?)?
            .selectable
            .as_ref()
    }

    pub(super) fn selection(&self, snapshot: &Snapshot, role: Role) -> Option<&ProfileSelection> {
        let profile = self.selected(snapshot, role)?;
        let index = ROLES.iter().position(|candidate| *candidate == role)?;
        profile.selections.get(index)
    }

    pub(in crate::workspace) fn assistant(&self, snapshot: &Snapshot) -> Option<Assistant<Live>> {
        let standard = self.selected(snapshot, Role::Assistant)?.lane.clone();
        let deep = self
            .selected(snapshot, Role::Reasoning)
            .map(|profile| profile.lane.clone());
        Some(Assistant::with_routes(
            self.admission.clone()?,
            standard,
            deep,
        ))
    }
}
