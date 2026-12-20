use super::*;
use nabs_model_adapter::v1::{ModelDescriptor, ProviderError, ProviderOutput, ProviderResponse};
use serde_json::json;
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
            organization: scope.organization,
        },
        scope,
    )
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
        "scope": {"tenant": scope.tenant, "organization": scope.organization},
        "egress": "loopback_no_upstream",
        "calls_per_minute": 12,
        "routes": {"assistant": "larger", "reasoning": "larger", "embedding": "vectors"},
        "profiles": {"larger": {"capability": "text"}, "vectors": {"capability": "embedding"}}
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
fn embedding_settings_validate_independently_of_chat_admission() {
    let (_, scope) = fixture();
    let config = json!({
        "scope": {"tenant": scope.tenant, "organization": scope.organization},
        "egress": "loopback_no_upstream",
        "calls_per_minute": 12,
        "routes": {"fast": "chat", "embedding": "vectors"},
        "profiles": {
            "chat": {"capability": "text", "openai": {
                "endpoint": "127.0.0.1:8123", "model": "chat-model", "max_input_tokens": 1024
            }},
            "vectors": {
                "capability": "embedding",
                "openai": {
                    "endpoint": "127.0.0.1:8123", "model": "vector-model", "max_input_tokens": 512
                },
                "embedding": {
                    "dimensions": 768, "max_batch_size": 8, "index_version": "v1",
                    "index": {"model_id": "vector-model", "dimensions": 768, "index_version": "v1"}
                }
            }
        }
    });
    let verify = |value, reason| {
        let built = serde_json::from_value::<Config>(value).unwrap().build();
        assert!(built.chat_status().usable);
        assert_eq!(
            serde_json::to_value(built.embedding).unwrap(),
            json!({"configured": true, "usable": false, "reason": reason})
        );
    };
    verify(config.clone(), "adapter_unavailable");
    for (field, value, reason) in [
        ("/embedding", json!(null), "missing_embedding_settings"),
        (
            "/embedding/dimensions",
            json!(0),
            "invalid_embedding_settings",
        ),
        (
            "/embedding/dimensions",
            json!(65536),
            "invalid_embedding_settings",
        ),
        (
            "/embedding/max_batch_size",
            json!(0),
            "invalid_embedding_settings",
        ),
        (
            "/embedding/max_batch_size",
            json!(33),
            "invalid_embedding_settings",
        ),
        (
            "/embedding/index_version",
            json!(""),
            "invalid_embedding_settings",
        ),
        ("/embedding/index", json!(null), "incompatible_index"),
        (
            "/embedding/index/dimensions",
            json!(256),
            "incompatible_index",
        ),
        (
            "/embedding/index/index_version",
            json!("v2"),
            "incompatible_index",
        ),
        (
            "/embedding/index/model_id",
            json!("other"),
            "incompatible_index",
        ),
        (
            "/openai/model",
            json!("chat-model"),
            "invalid_embedding_settings",
        ),
        (
            "/openai/max_input_tokens",
            json!(8192),
            "adapter_unavailable",
        ),
        ("/openai/max_input_tokens", json!(32769), "invalid_provider"),
        (
            "/openai/endpoint",
            json!("192.0.2.1:8123"),
            "invalid_provider",
        ),
    ] {
        let mut candidate = config.clone();
        *candidate["profiles"]["vectors"].pointer_mut(field).unwrap() = value;
        verify(candidate, reason);
    }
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
