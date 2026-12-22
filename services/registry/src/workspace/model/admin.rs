//! Allowlisted operator views; provider credentials and file locations stay in bootstrap.
use super::{
    ASSISTANT_INPUT_TOKEN_CEILING, AllowedScope, BudgetConfig, Capability, CapabilityStatus,
    Config, ConfigError, Configuration, Cost, DEADLINE, Egress, FAST_INPUT_TOKEN_CEILING, Ledger,
    Observation, PUBLIC_DEMO_CEILING_MICRO_EUR, Profile, Recent, Role, policy::Snapshot,
};
use crate::workspace::usage::{BalanceUnknown, MonthlyBalance};
use nabs_model_adapter::v1::{
    CallBudget, FallbackReason, ModelAdapter, ModelOutcome, ModelRequest, OpenAiProvider,
};
use serde::Serialize;
use std::{future::pending, sync::Arc};
use tokio::time::Instant;

const ROLES: [Role; 3] = [Role::Assistant, Role::Reasoning, Role::Fast];

pub(in crate::workspace) struct OperatorModel {
    pub(in crate::workspace) scope: AllowedScope,
    endpoint_policy: Egress,
    profiles: [ProfileSelection; ROLES.len()],
    budget: Option<OperatorBudget>,
}

impl OperatorModel {
    pub(super) fn new(config: &Config, ledger: Result<Arc<Ledger>, ConfigError>) -> Self {
        Self {
            scope: config.scope.clone(),
            endpoint_policy: config.egress,
            profiles: ROLES.map(|role| {
                ProfileSelection::for_id(config, role, config.routes.get(&role).map(String::as_str))
            }),
            budget: config
                .budget
                .as_ref()
                .map(|config| OperatorBudget::new(config, ledger)),
        }
    }
}

impl Configuration {
    /// The budget ledger and its monthly limit in micro-EUR, when a budget is configured and
    /// its ledger is open.
    pub(in crate::workspace) fn spend_ledger(&self) -> Option<(Arc<Ledger>, Option<u64>)> {
        let budget = self.operator.budget.as_ref()?;
        let ledger = budget.ledger.as_ref().ok()?;
        Some((Arc::clone(ledger), budget.limit))
    }

    pub(in crate::workspace) fn operator_status(
        &self,
        snapshot: Option<&Snapshot>,
    ) -> impl Serialize + '_ {
        let profiles = self.operator.profiles.each_ref().map(|startup| {
            let selection = self.effective_selection(startup, snapshot);
            let status = self.selected_status(selection);
            SelectedProfile {
                selection,
                connection_test_available: status.usable && selection.probe.is_some(),
                status,
                recent: self.calls.recent(startup.role),
            }
        });
        EffectiveModel {
            endpoint_policy: self.operator.endpoint_policy,
            profiles,
            budget: BudgetStatus::new(self.operator.budget.as_ref()),
        }
    }

    fn effective_selection<'a>(
        &'a self,
        startup: &'a ProfileSelection,
        snapshot: Option<&Snapshot>,
    ) -> &'a ProfileSelection {
        snapshot
            .and_then(|snapshot| self.policy.as_ref()?.selection(snapshot, startup.role))
            .unwrap_or(startup)
    }

    fn selected_status(&self, selection: &ProfileSelection) -> CapabilityStatus {
        let reason = match selection.role {
            Role::Fast => self.chat_status().reason,
            Role::Assistant | Role::Reasoning if self.policy.is_some() => None,
            Role::Assistant | Role::Reasoning => self.assistant_status().reason,
        };
        CapabilityStatus::new(selection.profile_id.is_some(), reason)
    }

    pub(in crate::workspace) fn connection_test(
        &self,
        role: Role,
        snapshot: Option<&Snapshot>,
    ) -> Option<&Probe> {
        let startup = self
            .operator
            .profiles
            .iter()
            .find(|item| item.role == role)?;
        let selection = self.effective_selection(startup, snapshot);
        self.selected_status(selection).usable.then_some(())?;
        selection.probe.as_ref()
    }
}

#[derive(Serialize)]
struct EffectiveModel<'a> {
    endpoint_policy: Egress,
    profiles: [SelectedProfile<'a>; ROLES.len()],
    budget: BudgetStatus,
}

#[derive(Serialize)]
struct SelectedProfile<'a> {
    #[serde(flatten)]
    selection: &'a ProfileSelection,
    #[serde(flatten)]
    status: CapabilityStatus,
    connection_test_available: bool,
    #[serde(flatten)]
    recent: Recent,
}

#[derive(Serialize)]
pub(super) struct ProfileSelection {
    role: Role,
    profile_id: Option<String>,
    capability: Option<Capability>,
    provider: Option<ProviderProfile>,
    #[serde(skip)]
    probe: Option<Probe>,
}

impl ProfileSelection {
    pub(super) fn for_id(config: &Config, role: Role, profile_id: Option<&str>) -> Self {
        let profile = profile_id.and_then(|id| config.profiles.get(id));
        let json_mode = matches!(role, Role::Assistant | Role::Reasoning)
            && profile.is_some_and(|profile| profile.json_mode);
        Self {
            role,
            profile_id: profile_id.map(str::to_owned),
            capability: profile.map(|profile| profile.capability),
            provider: profile.and_then(|profile| {
                let openai = profile.openai.as_ref()?;
                Some(ProviderProfile {
                    protocol: "openai_compatible",
                    model: openai.model.clone(),
                    max_input_tokens: openai.max_input_tokens.get(),
                    json_mode,
                    secret_reference: openai.secret_file.as_ref().map(|_| "operator_file"),
                })
            }),
            probe: profile_id.zip(profile).and_then(|(id, profile)| {
                Probe::for_selection(config, role, id, profile, json_mode)
            }),
        }
    }
}

pub(in crate::workspace) struct Probe {
    adapter: ModelAdapter<OpenAiProvider>,
    max_input_tokens: u32,
}

impl Probe {
    fn for_selection(
        config: &Config,
        role: Role,
        id: &str,
        profile: &Profile,
        json_mode: bool,
    ) -> Option<Self> {
        let openai = profile.openai.as_ref()?;
        if !profile.loopback_mock
            || profile.cost != Some(Cost::Free)
            || openai.secret_file.is_some()
            || !matches!(config.egress, Egress::LoopbackNoUpstream)
        {
            return None;
        }
        let ceiling = match role {
            Role::Fast => FAST_INPUT_TOKEN_CEILING,
            _ => ASSISTANT_INPUT_TOKEN_CEILING,
        };
        // The adapter enforces literal loopback and never follows redirects.
        let mut provider = openai.provider(id, config.egress, ceiling).ok()?;
        if json_mode {
            provider = provider.with_json_mode();
        }
        Some(Self {
            adapter: ModelAdapter::Enabled(provider),
            max_input_tokens: openai.max_input_tokens.get(),
        })
    }

    pub(in crate::workspace) async fn run(&self) -> Observation {
        let result = self
            .adapter
            .execute(
                ModelRequest::Generate {
                    prompt: "Registry synthetic connection test. Return {\"ok\":true}.",
                },
                CallBudget {
                    max_input_bytes: 64,
                    max_output_bytes: 128,
                    max_input_tokens: self.max_input_tokens,
                    max_output_tokens: 32,
                },
                Instant::now() + DEADLINE,
                pending(),
            )
            .await;
        match result {
            Ok(ModelOutcome::Model(_)) => Observation::Responded,
            Ok(ModelOutcome::DeterministicFallback(FallbackReason::TimedOut)) => {
                Observation::TimedOut
            }
            Ok(ModelOutcome::DeterministicFallback(_)) => Observation::Unavailable,
            Err(_) => Observation::Rejected,
        }
    }
}

#[derive(Serialize)]
struct ProviderProfile {
    protocol: &'static str,
    model: String,
    max_input_tokens: u32,
    json_mode: bool,
    secret_reference: Option<&'static str>,
}

struct OperatorBudget {
    limit: Option<u64>,
    demo_ceiling: Option<u64>,
    ledger: Result<Arc<Ledger>, Unknown>,
}

impl OperatorBudget {
    fn new(config: &BudgetConfig, ledger: Result<Arc<Ledger>, ConfigError>) -> Self {
        let valid = config.valid();
        Self {
            limit: valid.then_some(config.monthly_limit_micro_eur),
            demo_ceiling: config.public_demo.then_some(PUBLIC_DEMO_CEILING_MICRO_EUR),
            ledger: ledger.map_err(|error| match error {
                ConfigError::MissingLedger => Unknown::LedgerMissing,
                ConfigError::LedgerLocked => Unknown::LedgerLocked,
                ConfigError::LedgerUnsettled => Unknown::LedgerUnsettled,
                _ if !valid => Unknown::InvalidBudget,
                _ => Unknown::LedgerUnavailable,
            }),
        }
    }
}

#[derive(Serialize)]
struct BudgetStatus {
    currency: &'static str,
    limit: Option<String>,
    demo_ceiling: Option<String>,
    #[serde(flatten)]
    accounting: Accounting,
}

impl BudgetStatus {
    fn new(budget: Option<&OperatorBudget>) -> Self {
        let accounting = match budget {
            None => Accounting::NotConfigured,
            Some(budget) => match &budget.ledger {
                Ok(ledger) => match ledger.monthly_balance() {
                    Ok(balance) => Accounting::from(balance),
                    Err(reason) => Accounting::Unknown {
                        reason: Unknown::Balance(reason),
                    },
                },
                Err(reason) => Accounting::Unknown { reason: *reason },
            },
        };
        Self {
            currency: "EUR",
            limit: budget.and_then(|budget| budget.limit).map(eur),
            demo_ceiling: budget.and_then(|budget| budget.demo_ceiling).map(eur),
            accounting,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Accounting {
    NotConfigured,
    Known {
        month: String,
        spent: String,
        reserved: String,
        available: String,
        warning: bool,
    },
    Unknown {
        reason: Unknown,
    },
}

impl From<MonthlyBalance> for Accounting {
    fn from(balance: MonthlyBalance) -> Self {
        Self::Known {
            month: balance.month,
            spent: eur(balance.spent),
            reserved: eur(balance.reserved),
            available: eur(balance.available),
            warning: balance.warning,
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Unknown {
    InvalidBudget,
    LedgerMissing,
    LedgerLocked,
    LedgerUnavailable,
    LedgerUnsettled,
    #[serde(untagged)]
    Balance(BalanceUnknown),
}

fn eur(micro_eur: u64) -> String {
    format!("{}.{:06}", micro_eur / 1_000_000, micro_eur % 1_000_000)
}
