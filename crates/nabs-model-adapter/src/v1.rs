use std::{future::Future, num::NonZeroU16};

use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::time::{Instant, timeout_at};

mod fake;
mod openai;
pub use fake::FakeProvider;
pub use openai::{OpenAiConfigError, OpenAiProvider, TrustedHttps};

/// One configured model profile; its ID is independent of the provider protocol.
pub struct ModelDescriptor<'a> {
    pub model_id: &'a str,
    pub generation: bool,
    pub structured_proposals: bool,
    /// The vector size of an embedding model.
    pub embedding_dimensions: Option<NonZeroU16>,
    /// An embedding model whose vector size is not configured: any size up to
    /// [`MAX_EMBEDDING_DIMENSIONS`] is accepted, and the caller learns it from the answers.
    pub embedding_any_size: bool,
}

/// The largest vector an embedding model of unconfigured size may return.
pub const MAX_EMBEDDING_DIMENSIONS: u16 = 8192;

// Payload-bearing types deliberately do not implement Debug.
#[derive(Clone, Copy)]
pub enum ModelRequest<'a> {
    Generate {
        prompt: &'a str,
    },
    /// One system instruction and one user message, kept in separate roles so a
    /// caller can mark user and tool data as untrusted. Returns generated text.
    Chat {
        system: &'a str,
        user: &'a str,
    },
    /// A conversation of several messages, the system instruction first, in which the model may
    /// call the tools. Returns a [`Reply`], never forced into JSON.
    Converse {
        messages: &'a [ChatMessage<'a>],
        tools: &'a [ToolOffer],
    },
    Propose {
        prompt: &'a str,
        /// A single operation selected from approved metadata by the caller.
        operation: &'a str,
    },
    Embed {
        text: &'a str,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatRole {
    System,
    User,
    Assistant,
}

#[derive(Clone, Copy)]
pub struct ChatMessage<'a> {
    pub role: ChatRole,
    pub content: &'a str,
    /// The tools the assistant called in this message.
    pub calls: &'a [ToolCall],
    /// The results of the calls in the message before, one each and in their order.
    pub results: &'a [String],
}

impl<'a> ChatMessage<'a> {
    pub const fn new(role: ChatRole, content: &'a str) -> Self {
        Self {
            role,
            content,
            calls: &[],
            results: &[],
        }
    }
}

/// A tool the model may call, with the JSON schema of its arguments.
pub struct ToolOffer {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl ToolOffer {
    /// About what the tool adds to the input, in bytes.
    pub fn size(&self) -> usize {
        self.name.len() + self.description.len() + self.parameters.to_string().len()
    }
}

/// A call the model wrote. The caller checks the name and the arguments.
#[derive(Clone, PartialEq)]
pub struct ToolCall {
    pub name: String,
    /// `None` when nobody can read them.
    pub arguments: Option<Map<String, Value>>,
}

impl ToolCall {
    fn size(&self) -> usize {
        self.name.len()
            + self.arguments.as_ref().map_or(0, |arguments| {
                Value::from(arguments.clone()).to_string().len()
            })
    }
}

/// What the model said in a conversation, or the tools it calls. Neither when it said nothing.
pub struct Reply {
    pub text: String,
    pub calls: Vec<ToolCall>,
    /// It ran into the output limit and stops halfway.
    pub cut: bool,
}

#[derive(Clone, Copy)]
pub struct CallBudget {
    pub max_input_bytes: usize,
    pub max_output_bytes: usize,
    pub max_input_tokens: u32,
    pub max_output_tokens: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

pub struct ModelResponse {
    pub output: ModelOutput,
    /// Actual provider-reported counts, or `None` when unknown. Cost is unknown in v1.
    pub usage: Option<TokenUsage>,
}

pub enum ModelOutput {
    Generation(String),
    Reply(Reply),
    Proposal(UntrustedProposal),
    Embedding(Vec<f32>),
}

/// Structurally checked data. The owner must validate the arguments and authorize
/// any subsequent command, including exact-action approval where required.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UntrustedProposal {
    pub operation: String,
    pub arguments: Map<String, Value>,
}

pub struct ProviderResponse {
    pub output: ProviderOutput,
    pub usage: Option<TokenUsage>,
}

pub enum ProviderOutput {
    Generation(String),
    Reply(Reply),
    ProposalJson(String),
    Embedding(Vec<f32>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelError {
    UnsupportedCapability,
    InvalidRequest,
    BudgetExceeded,
    MalformedResult,
    Refused,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackReason {
    Disabled,
    Unavailable,
    TimedOut,
}

pub enum ModelOutcome {
    Model(ModelResponse),
    /// Continue with the existing deterministic workflow. Carries no model data.
    DeterministicFallback(FallbackReason),
}

/// Payload-free dependency errors; providers must redact diagnostics at their boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderError {
    UnsupportedCapability,
    Unavailable,
    /// The endpoint has too much to do or a passing fault; the same request may work soon.
    Overloaded,
    /// The endpoint did not accept the request as it was written.
    Rejected,
    TimedOut,
    BudgetExceeded,
    /// Reported counts exceeded the endpoint's declared bounds; metering still
    /// needs the counts even though the generated output cannot be used.
    UsageOutsideBounds(TokenUsage),
    MalformedResult,
    Refused,
}

pub trait ModelProvider {
    fn descriptor(&self) -> ModelDescriptor<'_>;

    /// Enforce byte and token limits before/during provider work, including any
    /// adapter-added input. Reject budgets that cannot be enforced. The future
    /// must cooperate with cancellation by releasing local work when dropped.
    fn invoke(
        &self,
        request: ModelRequest<'_>,
        budget: CallBudget,
    ) -> impl Future<Output = Result<ProviderResponse, ProviderError>> + Send;
}

#[derive(Default)]
pub enum ModelAdapter<P> {
    #[default]
    Disabled,
    Enabled(P),
}

impl<P: ModelProvider> ModelAdapter<P> {
    /// Run one call. The caller supplies its absolute deadline and a future that
    /// resolves when cancelled. No retry or secondary provider is invoked.
    pub async fn execute(
        &self,
        request: ModelRequest<'_>,
        budget: CallBudget,
        deadline: Instant,
        cancelled: impl Future<Output = ()>,
    ) -> Result<ModelOutcome, ModelError> {
        tokio::select! {
            biased;
            () = cancelled => Err(ModelError::Cancelled),
            outcome = self.execute_until(request, budget, deadline) => outcome,
        }
    }

    async fn execute_until(
        &self,
        request: ModelRequest<'_>,
        budget: CallBudget,
        deadline: Instant,
    ) -> Result<ModelOutcome, ModelError> {
        let Self::Enabled(provider) = self else {
            return Ok(ModelOutcome::DeterministicFallback(
                FallbackReason::Disabled,
            ));
        };
        let descriptor = provider.descriptor();
        request.check(&descriptor, budget)?;
        if Instant::now() >= deadline {
            return Ok(ModelOutcome::DeterministicFallback(
                FallbackReason::TimedOut,
            ));
        }
        let response = timeout_at(deadline, provider.invoke(request, budget)).await;
        if Instant::now() >= deadline {
            return Ok(ModelOutcome::DeterministicFallback(
                FallbackReason::TimedOut,
            ));
        }
        let response = match response {
            Ok(Ok(response)) => response,
            Ok(Err(
                ProviderError::Unavailable | ProviderError::Overloaded | ProviderError::Rejected,
            )) => {
                return Ok(ModelOutcome::DeterministicFallback(
                    FallbackReason::Unavailable,
                ));
            }
            Err(_) | Ok(Err(ProviderError::TimedOut)) => {
                return Ok(ModelOutcome::DeterministicFallback(
                    FallbackReason::TimedOut,
                ));
            }
            Ok(Err(ProviderError::UnsupportedCapability)) => {
                return Err(ModelError::UnsupportedCapability);
            }
            Ok(Err(ProviderError::BudgetExceeded | ProviderError::UsageOutsideBounds(_))) => {
                return Err(ModelError::BudgetExceeded);
            }
            Ok(Err(ProviderError::MalformedResult)) => return Err(ModelError::MalformedResult),
            Ok(Err(ProviderError::Refused)) => return Err(ModelError::Refused),
        };
        response
            .validate(request, &descriptor, budget)
            .map(ModelOutcome::Model)
    }
}

impl ModelRequest<'_> {
    /// The input in bytes, as far as the caller gives it.
    pub fn size(&self) -> usize {
        match *self {
            Self::Generate { prompt } => prompt.len(),
            Self::Chat { system, user } => system.len().saturating_add(user.len()),
            Self::Converse { messages, tools } => {
                let said = messages.iter().map(|message| {
                    message.content.len()
                        + message.calls.iter().map(ToolCall::size).sum::<usize>()
                        + message.results.iter().map(String::len).sum::<usize>()
                });
                said.sum::<usize>() + tools.iter().map(ToolOffer::size).sum::<usize>()
            }
            Self::Propose { prompt, operation } => prompt.len().saturating_add(operation.len()),
            Self::Embed { text } => text.len(),
        }
    }

    fn check(
        &self,
        descriptor: &ModelDescriptor<'_>,
        budget: CallBudget,
    ) -> Result<(), ModelError> {
        let (input, operation) = match *self {
            Self::Generate { prompt } if descriptor.generation => (prompt, None),
            Self::Chat { system, user } if descriptor.generation => {
                if system.trim().is_empty() {
                    return Err(ModelError::InvalidRequest);
                }
                (user, None)
            }
            Self::Converse { messages, .. } if descriptor.generation => {
                let last = messages.last().ok_or(ModelError::InvalidRequest)?;
                let result = last.results.last().map(String::as_str);
                (result.unwrap_or(last.content), None)
            }
            Self::Propose { prompt, operation } if descriptor.structured_proposals => {
                (prompt, Some(operation))
            }
            Self::Embed { text } => {
                // The largest answer this model may give.
                let dimensions = match descriptor.embedding_dimensions {
                    Some(size) => size.get(),
                    None if descriptor.embedding_any_size => MAX_EMBEDDING_DIMENSIONS,
                    None => return Err(ModelError::UnsupportedCapability),
                };
                if usize::from(dimensions) * size_of::<f32>() > budget.max_output_bytes {
                    return Err(ModelError::BudgetExceeded);
                }
                (text, None)
            }
            _ => return Err(ModelError::UnsupportedCapability),
        };
        if self.size() > budget.max_input_bytes || budget.max_output_bytes == 0 {
            return Err(ModelError::BudgetExceeded);
        }
        if input.trim().is_empty() || operation.is_some_and(|name| name.trim().is_empty()) {
            return Err(ModelError::InvalidRequest);
        }
        Ok(())
    }
}

impl ProviderResponse {
    fn validate(
        self,
        request: ModelRequest<'_>,
        descriptor: &ModelDescriptor<'_>,
        budget: CallBudget,
    ) -> Result<ModelResponse, ModelError> {
        let output_bytes = match &self.output {
            ProviderOutput::Generation(text) | ProviderOutput::ProposalJson(text) => text.len(),
            ProviderOutput::Reply(reply) => {
                reply.text.len() + reply.calls.iter().map(ToolCall::size).sum::<usize>()
            }
            ProviderOutput::Embedding(values) => size_of_val(values.as_slice()),
        };
        if output_bytes > budget.max_output_bytes
            || self.usage.is_some_and(|usage| {
                usage.input_tokens > budget.max_input_tokens
                    || usage.output_tokens > budget.max_output_tokens
            })
        {
            return Err(ModelError::BudgetExceeded);
        }
        let output = match (request, self.output) {
            (
                ModelRequest::Generate { .. } | ModelRequest::Chat { .. },
                ProviderOutput::Generation(text),
            ) => ModelOutput::Generation(text),
            (ModelRequest::Converse { .. }, ProviderOutput::Reply(reply)) => {
                ModelOutput::Reply(reply)
            }
            (ModelRequest::Propose { operation, .. }, ProviderOutput::ProposalJson(json)) => {
                // Serde also accepts positional arrays for structs; v1 requires named fields.
                if !json.trim_start().starts_with('{') {
                    return Err(ModelError::MalformedResult);
                }
                let proposal: UntrustedProposal =
                    serde_json::from_str(&json).map_err(|_| ModelError::MalformedResult)?;
                if proposal.operation != operation {
                    return Err(ModelError::MalformedResult);
                }
                ModelOutput::Proposal(proposal)
            }
            (ModelRequest::Embed { .. }, ProviderOutput::Embedding(values))
                if match descriptor.embedding_dimensions {
                    Some(size) => usize::from(size.get()) == values.len(),
                    None => {
                        descriptor.embedding_any_size
                            && (1..=usize::from(MAX_EMBEDDING_DIMENSIONS)).contains(&values.len())
                    }
                } && values.iter().all(|value| value.is_finite()) =>
            {
                ModelOutput::Embedding(values)
            }
            _ => return Err(ModelError::MalformedResult),
        };
        Ok(ModelResponse {
            output,
            usage: self.usage,
        })
    }
}

#[cfg(test)]
mod tests;
