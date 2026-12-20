use std::num::NonZeroU16;

use super::{
    CallBudget, ModelDescriptor, ModelProvider, ModelRequest, ProviderError, ProviderOutput,
    ProviderResponse,
};

const GENERATION: &str = "Synthetic model response.";
const PROPOSAL: &str = r#"{"operation":"fixture.review","arguments":{"example":true}}"#;
const EMBEDDING: [f32; 2] = [1.0, 0.0];

/// Synthetic fixtures independent of user input. This provider never tokenizes,
/// calls a model or returns billable telemetry.
pub struct FakeProvider;

impl ModelProvider for FakeProvider {
    fn descriptor(&self) -> ModelDescriptor<'_> {
        ModelDescriptor {
            model_id: "fixture-v1",
            generation: true,
            structured_proposals: true,
            embedding_dimensions: NonZeroU16::new(2),
            embedding_any_size: false,
        }
    }

    async fn invoke(
        &self,
        request: ModelRequest<'_>,
        budget: CallBudget,
    ) -> Result<ProviderResponse, ProviderError> {
        let output = match request {
            ModelRequest::Generate { .. } | ModelRequest::Chat { .. }
                if GENERATION.len() <= budget.max_output_bytes =>
            {
                ProviderOutput::Generation(GENERATION.into())
            }
            ModelRequest::Propose {
                operation: "fixture.review",
                ..
            } if PROPOSAL.len() <= budget.max_output_bytes => {
                ProviderOutput::ProposalJson(PROPOSAL.into())
            }
            ModelRequest::Propose { operation, .. } if operation != "fixture.review" => {
                return Err(ProviderError::MalformedResult);
            }
            ModelRequest::Embed { .. } if size_of_val(&EMBEDDING) <= budget.max_output_bytes => {
                ProviderOutput::Embedding(EMBEDDING.to_vec())
            }
            _ => return Err(ProviderError::BudgetExceeded),
        };
        Ok(ProviderResponse {
            output,
            usage: None,
        })
    }
}
