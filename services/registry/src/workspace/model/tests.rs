use super::*;
use nabs_model_adapter::v1::{ModelDescriptor, ProviderError, ProviderOutput, ProviderResponse};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::{advance, sleep};

struct Fake {
    result: Result<&'static str, ProviderError>,
    latency: Duration,
    text: bool,
    calls: AtomicUsize,
}

impl ModelProvider for Fake {
    fn descriptor(&self) -> ModelDescriptor<'_> {
        ModelDescriptor {
            model_id: "fixture",
            generation: self.text,
            structured_proposals: false,
            embedding_dimensions: None,
            embedding_any_size: false,
        }
    }

    async fn invoke(
        &self,
        _request: ModelRequest<'_>,
        _budget: CallBudget,
    ) -> Result<ProviderResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        sleep(self.latency).await;
        Ok(ProviderResponse {
            output: ProviderOutput::Generation(self.result?.into()),
            usage: None,
        })
    }
}

const QUESTION: &str = "Could you pull up SKU A-123 for me?";
const VALID: &str = r#"{"intent":"article_sku","sku":"A-123"}"#;
const ARTICLE: Catalog = Catalog::Article;

#[test]
fn public_demo_metering_requires_opt_in_private_https_and_a_ledger_within_the_ceiling() {
    let metered = serde_json::from_value::<Cost>(
        json!({"metered":{"input_micro_eur_per_million":120000,"output_micro_eur_per_million":180000}}),
    )
    .unwrap();
    let mut budget = BudgetConfig {
        monthly_limit_micro_eur: PUBLIC_DEMO_CEILING_MICRO_EUR,
        ledger_file: Some("/budget/ledger.json".into()),
        public_demo: true,
        allow_metered_public_demo: false,
    };
    assert!(budget.valid());
    assert!(budget.permits(Egress::LoopbackNoUpstream, Cost::Free));
    assert!(!budget.permits(Egress::TrustedHttps, metered));
    budget.allow_metered_public_demo = true;
    assert!(budget.valid());
    assert!(budget.permits(Egress::TrustedHttps, metered));
    assert!(!budget.permits(Egress::TrustedHttps, Cost::Free));
    assert!(!budget.permits(Egress::LoopbackNoUpstream, metered));

    budget.monthly_limit_micro_eur += 1;
    assert!(!budget.valid());
    budget.monthly_limit_micro_eur -= 1;
    budget.ledger_file = None;
    assert!(!budget.valid());
    budget.ledger_file = Some("/budget/ledger.json".into());
    budget.public_demo = false;
    assert!(!budget.valid());
}

#[tokio::test]
async fn provider_neutral_supplier_quote_fixture_cannot_resolve_or_authorize_terms() {
    const QUESTION: &str = "Review supplier quote: 2 cases of 12, EUR .45 per 100";
    const PROPOSAL: &str = r#"{"intent":"supplier_quote","quantity":{"value":"2","unit":"CASE"},"reported_pack_size":"12","price_amount":"0.45","currency":"EUR","price_basis_value":"100","price_basis_unit":null}"#;
    for (response, expected) in [
        (PROPOSAL, Ok(())),
        (r#"{"intent":"reorder"}"#, Err(Clarification::Reorder)),
        (
            r#"{"intent":"supplier_quote","supplier_id":"72b1be8d-8070-4b28-a03e-b4067a76c063"}"#,
            Err(Clarification::ModelInvalid),
        ),
        (
            r#"{"intent":"supplier_quote","price_basis_unit":"EA"}"#,
            Err(Clarification::ModelInvalid),
        ),
        (
            r#"{"intent":"supplier_quote","quantity":{"value":"2","unit":"CASE","rule_revision":1}}"#,
            Err(Clarification::ModelInvalid),
        ),
    ] {
        let (allowed, scope) = fixture();
        let router = Router::new(allowed, Some(fake(Ok(response), Duration::ZERO)), 1);
        assert_eq!(
            router
                .classify(scope, QUESTION, Catalog::Quote)
                .await
                .map(|intent| {
                    let Intent::Quote(commercial) = intent else {
                        panic!("wrong proposal type");
                    };
                    assert_eq!(commercial.price_basis_unit, None);
                    assert_eq!(commercial.reported_pack_size.as_deref(), Some("12"));
                }),
            expected,
        );
    }
}

fn fixture() -> (AllowedScope, Scope) {
    let scope = Scope {
        actor: Uuid::from_u128(1),
        tenant: Uuid::from_u128(2),
        organization: Uuid::from_u128(3),
    };
    (
        AllowedScope {
            tenant: scope.tenant,
            organizations: [scope.organization].into(),
        },
        scope,
    )
}

#[test]
fn only_listed_companies_of_the_tenant_may_use_a_model() {
    let (_, scope) = fixture();
    let second = Uuid::from_u128(4);
    let model = |organizations: Value| {
        serde_json::from_value::<Config>(json!({
            "scope": {"tenant": scope.tenant, "organizations": organizations},
            "egress": "loopback_no_upstream",
            "calls_per_minute": 12,
        }))
    };
    let allowed = model(json!([scope.organization, second])).unwrap().scope;
    let of = |tenant, organization| Scope {
        tenant,
        organization,
        ..scope
    };
    assert!(allowed.includes(scope));
    assert!(allowed.includes(of(scope.tenant, second)));
    assert!(!allowed.includes(of(scope.tenant, Uuid::from_u128(5))));
    // A company of another tenant is never included, whatever its ID.
    assert!(!allowed.includes(of(Uuid::from_u128(9), scope.organization)));
    // Nobody is released by leaving the list out, empty or with the nil ID.
    assert!(model(Value::Null).is_err());
    for organizations in [json!([]), json!([scope.organization, Uuid::nil()])] {
        assert!(matches!(
            model(organizations).unwrap().validate_routes(),
            Err(ConfigError::Policy)
        ));
    }
}

fn fake(result: Result<&'static str, ProviderError>, latency: Duration) -> Fake {
    Fake {
        result,
        latency,
        text: true,
        calls: AtomicUsize::new(0),
    }
}

#[test]
fn operator_routes_validate_capability_and_never_promote_nonfast_profiles() {
    let (_, scope) = fixture();
    let value = json!({
        "scope": {"tenant": scope.tenant, "organizations": [scope.organization]},
        "egress": "loopback_no_upstream",
        "calls_per_minute": 12,
        "routes": {"assistant": "larger", "reasoning": "larger"},
        "profiles": {"larger": {"capability": "text"}, "vectors": {"capability": "structured_proposal"}}
    });
    let parse = |value| serde_json::from_value::<Config>(value).unwrap();
    let unrouted = parse(value.clone()).build();
    assert_eq!(
        serde_json::to_value(unrouted.chat_status()).unwrap(),
        json!({"configured": false, "usable": false, "reason": "unrouted"})
    );
    assert!(matches!(unrouted.fast.unwrap().health(), Health::Unrouted));
    let mut missing = value.clone();
    missing["routes"]["fast"] = json!("missing");
    assert!(matches!(
        parse(missing).build().fast,
        Err(ConfigError::MissingProfile)
    ));
    let mut invalid = value.clone();
    invalid["routes"]["fast"] = json!("vectors");
    assert!(matches!(
        parse(invalid).build().fast,
        Err(ConfigError::UnsupportedCapability)
    ));
    let mut remote = value;
    remote["routes"]["fast"] = json!("larger");
    remote["profiles"]["larger"]["openai"] = json!({
        "endpoint": "192.0.2.1:8123", "model": "fixture", "max_input_tokens": 1024
    });
    assert!(matches!(
        parse(remote).build().fast,
        Err(ConfigError::InvalidProvider)
    ));
}

#[test]
fn an_embedding_route_or_profile_from_an_earlier_release_is_ignored() {
    let (_, scope) = fixture();
    let mut model = json!({
        "scope": {"tenant": scope.tenant, "organizations": [scope.organization]},
        "egress": "loopback_no_upstream",
        "calls_per_minute": 12,
        "routes": {"fast": "chat", "embedding": "vectors"},
        "profiles": {
            "chat": {"capability": "text", "openai": {
                "endpoint": "127.0.0.1:8123", "model": "chat-model", "max_input_tokens": 1024
            }},
            "vectors": {"capability": "embedding", "embedding": {"dimensions": 768}}
        }
    });
    // Documents embeds for search itself; the Registry would reject the old fields.
    assert!(serde_json::from_value::<Config>(model.clone()).is_err());
    assert!(drop_embedding(&mut model));
    assert!(!drop_embedding(&mut model));
    let built = serde_json::from_value::<Config>(model).unwrap().build();
    assert!(built.chat_status().usable);
}

#[test]
fn calls_keep_the_last_success_and_the_last_error_per_route() {
    let calls = Calls::default();
    let recent = |role| serde_json::to_value(calls.recent(role)).unwrap();
    assert_eq!(
        recent(Role::Assistant),
        json!({"last_success_at": null, "last_error": null})
    );
    calls.record(Role::Assistant, Observation::Responded);
    calls.record(Role::Assistant, Observation::TimedOut);
    let assistant = recent(Role::Assistant);
    assert!(assistant["last_success_at"].is_string());
    assert_eq!(assistant["last_error"]["kind"], "timed_out");
    assert!(assistant["last_error"]["at"].is_string());
    assert_eq!(
        recent(Role::Fast),
        json!({"last_success_at": null, "last_error": null})
    );
}

#[test]
fn operator_status_lists_assistant_reasoning_and_fast_with_their_recent_calls() {
    let (_, scope) = fixture();
    let built = serde_json::from_value::<Config>(json!({
        "scope": {"tenant": scope.tenant, "organizations": [scope.organization]},
        "egress": "loopback_no_upstream",
        "calls_per_minute": 12,
        "routes": {"fast": "chat"},
        "profiles": {"chat": {"capability": "text", "openai": {
            "endpoint": "127.0.0.1:8123", "model": "chat-model", "max_input_tokens": 1024
        }}}
    }))
    .unwrap()
    .build();
    built.calls.record(Role::Fast, Observation::Unavailable);
    let status = serde_json::to_value(built.operator_status(None)).unwrap();
    let profiles = status["profiles"].as_array().unwrap();
    let roles: Vec<_> = profiles.iter().map(|profile| &profile["role"]).collect();
    assert_eq!(roles, ["assistant", "reasoning", "fast"]);
    assert_eq!(profiles[0]["reason"], "unrouted");
    assert_eq!(profiles[2]["usable"], true);
    assert_eq!(profiles[2]["last_success_at"], json!(null));
    assert_eq!(profiles[2]["last_error"]["kind"], "unavailable");
    assert!(profiles[2].get("embedding_dimensions").is_none());
}

#[tokio::test(start_paused = true)]
async fn scoped_calls_charge_worst_case_even_on_failure_and_recover_next_window() {
    let (allowed, scope) = fixture();
    let router = Router::new(
        allowed,
        Some(fake(Err(ProviderError::Unavailable), Duration::ZERO)),
        1,
    );
    for foreign in [
        Scope {
            tenant: Uuid::from_u128(7),
            ..scope
        },
        Scope {
            organization: Uuid::from_u128(7),
            ..scope
        },
    ] {
        assert_eq!(
            router.classify(foreign, QUESTION, ARTICLE).await,
            Err(Clarification::ModelDisabled)
        );
    }
    assert_eq!(
        router.classify(scope, QUESTION, ARTICLE).await,
        Err(Clarification::ModelUnavailable)
    );
    let other_actor = Scope {
        actor: Uuid::from_u128(8),
        ..scope
    };
    assert_eq!(
        router.classify(other_actor, QUESTION, ARTICLE).await,
        Err(Clarification::ModelBudget)
    );
    advance(WINDOW).await;
    assert_eq!(
        router.classify(other_actor, QUESTION, ARTICLE).await,
        Err(Clarification::ModelUnavailable)
    );
    let ModelAdapter::Enabled(provider) = &router.adapter else {
        panic!("fixture disabled")
    };
    assert_eq!(provider.calls.load(Ordering::Relaxed), 2);
}

#[tokio::test(start_paused = true)]
async fn drop_releases_the_single_slot_without_refunding_and_timeout_does_not_retry() {
    let (allowed, scope) = fixture();
    let router = Router::new(allowed, Some(fake(Ok(VALID), DEADLINE * 2)), 2);
    let mut first = Box::pin(router.classify(scope, QUESTION, ARTICLE));
    tokio::select! {
        biased;
        _ = &mut first => panic!("provider should still be in flight"),
        () = tokio::task::yield_now() => {}
    }
    assert_eq!(
        router.classify(scope, QUESTION, ARTICLE).await,
        Err(Clarification::ModelBudget)
    );
    drop(first);
    assert_eq!(
        router.classify(scope, QUESTION, ARTICLE).await,
        Err(Clarification::ModelTimedOut)
    );
    assert_eq!(
        router.classify(scope, QUESTION, ARTICLE).await,
        Err(Clarification::ModelBudget)
    );
    let ModelAdapter::Enabled(provider) = &router.adapter else {
        panic!("fixture disabled")
    };
    assert_eq!(provider.calls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn disabled_and_incompatible_profiles_never_call_a_provider() {
    let (allowed, scope) = fixture();
    let disabled = Router::<Fake>::new(allowed, None, 1);
    assert_eq!(
        disabled.classify(scope, QUESTION, ARTICLE).await,
        Err(Clarification::ModelDisabled)
    );
    let (allowed, _) = fixture();
    let incompatible = Router::new(
        allowed,
        Some(Fake {
            text: false,
            ..fake(Ok(VALID), Duration::ZERO)
        }),
        1,
    );
    assert_eq!(
        incompatible.classify(scope, QUESTION, ARTICLE).await,
        Err(Clarification::ModelInvalid)
    );
    let ModelAdapter::Enabled(provider) = &incompatible.adapter else {
        panic!("fixture disabled")
    };
    assert_eq!(provider.calls.load(Ordering::Relaxed), 0);
}
