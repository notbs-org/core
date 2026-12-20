use std::{
    future::pending,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use super::*;

const BUDGET: CallBudget = CallBudget {
    max_input_bytes: 128,
    max_output_bytes: 128,
    max_input_tokens: 32,
    max_output_tokens: 32,
};
const GENERATE: ModelRequest<'_> = ModelRequest::Generate {
    prompt: "Synthetic question",
};
const PROPOSE: ModelRequest<'_> = ModelRequest::Propose {
    prompt: "Synthetic review request",
    operation: "fixture.review",
};

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

#[tokio::test]
async fn disabled_is_default_and_returns_no_model_data() {
    let adapter = ModelAdapter::<FakeProvider>::default();
    assert!(matches!(
        adapter
            .execute(GENERATE, BUDGET, deadline(), pending())
            .await,
        Ok(ModelOutcome::DeterministicFallback(
            FallbackReason::Disabled
        ))
    ));
}

#[tokio::test]
async fn fake_returns_the_same_synthetic_outputs_without_usage() {
    let adapter = ModelAdapter::Enabled(FakeProvider);
    for prompt in ["First question", "Unrelated question"] {
        let Ok(ModelOutcome::Model(response)) = adapter
            .execute(
                ModelRequest::Generate { prompt },
                BUDGET,
                deadline(),
                pending(),
            )
            .await
        else {
            panic!("expected generation")
        };
        assert!(response.usage.is_none());
        assert!(
            matches!(response.output, ModelOutput::Generation(text) if text == "Synthetic model response.")
        );
    }

    let Ok(ModelOutcome::Model(response)) = adapter
        .execute(PROPOSE, BUDGET, deadline(), pending())
        .await
    else {
        panic!("expected synthetic proposal")
    };
    assert!(response.usage.is_none());
    let ModelOutput::Proposal(proposal) = response.output else {
        panic!("expected proposal data")
    };
    assert_eq!(proposal.operation, "fixture.review");
    assert_eq!(proposal.arguments.get("example"), Some(&Value::Bool(true)));

    let Ok(ModelOutcome::Model(response)) = adapter
        .execute(
            ModelRequest::Embed {
                text: "Synthetic input",
            },
            BUDGET,
            deadline(),
            pending(),
        )
        .await
    else {
        panic!("expected synthetic embedding")
    };
    assert!(response.usage.is_none());
    assert!(matches!(response.output, ModelOutput::Embedding(values) if values == [1.0, 0.0]));
}

struct TestProvider {
    output: Result<&'static str, ProviderError>,
    usage: Option<TokenUsage>,
    delay: Duration,
    started: AtomicUsize,
    dropped: AtomicUsize,
}

impl TestProvider {
    fn new(output: Result<&'static str, ProviderError>) -> Self {
        Self {
            output,
            usage: None,
            delay: Duration::ZERO,
            started: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
        }
    }
}

struct DropCounter<'a>(&'a AtomicUsize);

impl Drop for DropCounter<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl ModelProvider for &TestProvider {
    fn descriptor(&self) -> ModelDescriptor<'_> {
        ModelDescriptor {
            model_id: "test-proposals",
            generation: false,
            structured_proposals: true,
            embedding_dimensions: None,
            embedding_any_size: false,
        }
    }

    async fn invoke(
        &self,
        _request: ModelRequest<'_>,
        _budget: CallBudget,
    ) -> Result<ProviderResponse, ProviderError> {
        self.started.fetch_add(1, Ordering::Relaxed);
        let _dropped = DropCounter(&self.dropped);
        tokio::time::sleep(self.delay).await;
        Ok(ProviderResponse {
            output: ProviderOutput::ProposalJson(self.output?.into()),
            usage: self.usage,
        })
    }
}

#[tokio::test]
async fn rejects_unsupported_capability_and_input_budget_before_dispatch() {
    let provider = TestProvider::new(Err(ProviderError::Unavailable));
    let adapter = ModelAdapter::Enabled(&provider);
    assert!(matches!(
        adapter
            .execute(GENERATE, BUDGET, deadline(), pending())
            .await,
        Err(ModelError::UnsupportedCapability)
    ));
    let budget = CallBudget {
        max_input_bytes: 1,
        ..BUDGET
    };
    assert!(matches!(
        adapter
            .execute(PROPOSE, budget, deadline(), pending())
            .await,
        Err(ModelError::BudgetExceeded)
    ));
    assert_eq!(provider.started.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn rejects_malformed_proposals_and_operation_substitution() {
    for output in [
        "invalid JSON",
        r#"["fixture.review",{}]"#,
        r#"{"operation":"fixture.review","arguments":[]}"#,
        r#"{"operation":"fixture.review","arguments":{},"approved":true}"#,
        r#"{"operation":"fixture.other","arguments":{}}"#,
    ] {
        let provider = TestProvider::new(Ok(output));
        assert!(matches!(
            ModelAdapter::Enabled(&provider)
                .execute(PROPOSE, BUDGET, deadline(), pending())
                .await,
            Err(ModelError::MalformedResult)
        ));
    }
}

#[tokio::test]
async fn rejects_output_over_byte_or_reported_token_budget() {
    let mut provider = TestProvider::new(Ok(r#"{"operation":"fixture.review","arguments":{}}"#));
    let budget = CallBudget {
        max_output_bytes: 4,
        ..BUDGET
    };
    assert!(matches!(
        ModelAdapter::Enabled(&provider)
            .execute(PROPOSE, budget, deadline(), pending())
            .await,
        Err(ModelError::BudgetExceeded)
    ));
    provider.usage = Some(TokenUsage {
        input_tokens: 1,
        output_tokens: 33,
    });
    assert!(matches!(
        ModelAdapter::Enabled(&provider)
            .execute(PROPOSE, BUDGET, deadline(), pending())
            .await,
        Err(ModelError::BudgetExceeded)
    ));
    assert!(matches!(
        ModelAdapter::Enabled(FakeProvider)
            .execute(GENERATE, budget, deadline(), pending())
            .await,
        Err(ModelError::BudgetExceeded)
    ));
}

#[tokio::test]
async fn unavailable_and_provider_timeout_are_distinct_fallback_reasons() {
    for (error, reason) in [
        (ProviderError::Unavailable, FallbackReason::Unavailable),
        (ProviderError::TimedOut, FallbackReason::TimedOut),
    ] {
        let provider = TestProvider::new(Err(error));
        assert!(matches!(
            ModelAdapter::Enabled(&provider).execute(PROPOSE, BUDGET, deadline(), pending()).await,
            Ok(ModelOutcome::DeterministicFallback(actual)) if actual == reason
        ));
        assert_eq!(provider.started.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_drops_in_flight_work_and_expired_calls_do_not_start() {
    let mut provider = TestProvider::new(Err(ProviderError::Unavailable));
    provider.delay = Duration::from_secs(60);
    let adapter = ModelAdapter::Enabled(&provider);
    assert!(matches!(
        adapter
            .execute(PROPOSE, BUDGET, Instant::now(), pending())
            .await,
        Ok(ModelOutcome::DeterministicFallback(
            FallbackReason::TimedOut
        ))
    ));
    assert_eq!(provider.started.load(Ordering::Relaxed), 0);
    assert!(matches!(
        adapter
            .execute(PROPOSE, BUDGET, deadline(), pending())
            .await,
        Ok(ModelOutcome::DeterministicFallback(
            FallbackReason::TimedOut
        ))
    ));
    assert_eq!(provider.started.load(Ordering::Relaxed), 1);
    assert_eq!(provider.dropped.load(Ordering::Relaxed), 1);
}

#[tokio::test(start_paused = true)]
async fn cancellation_drops_in_flight_work_and_never_switches_to_fallback() {
    let mut provider = TestProvider::new(Err(ProviderError::Unavailable));
    provider.delay = Duration::from_secs(60);
    let adapter = ModelAdapter::Enabled(&provider);
    assert!(matches!(
        adapter
            .execute(PROPOSE, BUDGET, deadline(), std::future::ready(()))
            .await,
        Err(ModelError::Cancelled)
    ));
    assert_eq!(provider.started.load(Ordering::Relaxed), 0);
    assert!(matches!(
        adapter
            .execute(
                PROPOSE,
                BUDGET,
                deadline(),
                tokio::time::sleep(Duration::from_secs(1))
            )
            .await,
        Err(ModelError::Cancelled)
    ));
    assert_eq!(provider.started.load(Ordering::Relaxed), 1);
    assert_eq!(provider.dropped.load(Ordering::Relaxed), 1);
}
