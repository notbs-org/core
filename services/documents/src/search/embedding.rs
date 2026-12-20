//! Optional embedding model for document search.
//!
//! Documents calls an OpenAI-compatible `/v1/embeddings` endpoint (the model
//! gateway) itself, configured by the operator in a JSON file named by
//! `DOCUMENTS_EMBEDDING_CONFIG`. The bearer token, when needed, is read from
//! its own file; neither the token nor text is ever logged. Without the file,
//! search ranks by keywords only. The gateway is reached like for mail analysis
//! (see `model_endpoint`), by address or by a host name resolved before each call.
use crate::model_endpoint::{Endpoint, Gateway, Route, Shape, read_file};
use nabs_model_adapter::v1::{CallBudget, ModelOutcome, ModelOutput, ModelRequest};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    future::pending,
    io,
    num::{NonZeroU16, NonZeroU32},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::Instant;

/// Text sent per call; chunks are smaller, questions are cut to this.
const MAX_INPUT_BYTES: usize = 8 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    endpoint: Endpoint,
    model: String,
    dimensions: u16,
    max_input_tokens: NonZeroU32,
    secret_file: Option<PathBuf>,
    /// Bump to rebuild every vector without changing the model.
    #[serde(default = "default_index_version")]
    index_version: String,
}

fn default_index_version() -> String {
    "1".into()
}

pub(crate) struct Embedder {
    gateway: Gateway,
    budget: CallBudget,
    key: String,
}

/// Why one embedding could not be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The endpoint is unreachable or slow: try again later.
    Unavailable,
    /// The endpoint answered, but not with a usable vector for this text.
    Rejected,
}

fn invalid(what: &str) -> io::Error {
    io::Error::other(format!("Invalid Documents embedding configuration: {what}"))
}

impl Embedder {
    pub(crate) fn from_env() -> io::Result<Option<Self>> {
        // Unset, empty or `off`: keywords only, as for the mail analysis.
        let Some(path) = std::env::var_os("DOCUMENTS_EMBEDDING_CONFIG")
            .filter(|path| !path.is_empty() && path != "off")
        else {
            return Ok(None);
        };
        let bytes = read_file(Path::new(&path), 16 * 1024, invalid)?;
        let config: Config = serde_json::from_slice(&bytes).map_err(|_| invalid("syntax"))?;
        Self::new(config).map(Some)
    }

    fn new(config: Config) -> io::Result<Self> {
        let dimensions = NonZeroU16::new(config.dimensions).ok_or_else(|| invalid("dimensions"))?;
        if config.index_version.is_empty()
            || config.index_version.len() > 64
            || !config
                .index_version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return Err(invalid("index_version"));
        }
        let gateway = Gateway::new(
            config.endpoint,
            Route {
                profile: "documents-embedding",
                model: config.model.clone(),
                max_input_tokens: config.max_input_tokens,
                secret_file: config.secret_file.as_deref(),
                shape: Shape::Embedding(dimensions),
            },
            invalid,
        )?;
        // The index is tied to the model, its dimension and the operator's index version.
        let key: String = Sha256::digest(
            format!(
                "{}\n{}\n{}",
                config.model, config.dimensions, config.index_version
            )
            .as_bytes(),
        )
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
        Ok(Self {
            gateway,
            budget: CallBudget {
                max_input_bytes: MAX_INPUT_BYTES,
                max_output_bytes: usize::from(config.dimensions) * size_of::<f32>(),
                max_input_tokens: config.max_input_tokens.get(),
                max_output_tokens: 1,
            },
            key,
        })
    }

    /// Identifies vectors made by this model configuration.
    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    pub(crate) async fn embed(&self, text: &str, limit: Duration) -> Result<Vec<f32>, Failure> {
        let mut end = text.len().min(MAX_INPUT_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        // The gateway's host name does not resolve yet: try again later.
        let adapter = self.gateway.connect().await.ok_or(Failure::Unavailable)?;
        let outcome = adapter
            .execute(
                ModelRequest::Embed { text: &text[..end] },
                self.budget,
                Instant::now() + limit,
                pending(),
            )
            .await;
        match outcome {
            Ok(ModelOutcome::Model(response)) => match response.output {
                ModelOutput::Embedding(vector) => Ok(vector),
                _ => Err(Failure::Rejected),
            },
            Ok(ModelOutcome::DeterministicFallback(_)) => Err(Failure::Unavailable),
            Err(_) => Err(Failure::Rejected),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(json: &str) -> io::Result<Embedder> {
        Embedder::new(serde_json::from_str(json).map_err(|_| invalid("syntax"))?)
    }

    #[test]
    fn the_index_key_follows_model_dimensions_and_version() {
        let a =
            r#"{"endpoint":"127.0.0.1:9","model":"embed-a","dimensions":8,"max_input_tokens":512}"#;
        let key = config(a).expect("valid").key().to_owned();
        assert_eq!(key.len(), 32);
        assert_eq!(config(a).expect("valid").key(), key);
        for other in [
            a.replace("embed-a", "embed-b"),
            a.replace("\"dimensions\":8", "\"dimensions\":16"),
            a.replace("512}", "512,\"index_version\":\"2\"}"),
        ] {
            assert_ne!(config(&other).expect("valid").key(), key, "{other}");
        }
    }

    #[test]
    fn rejects_unsafe_configuration() {
        for bad in [
            r#"{"endpoint":"10.0.0.1:9","model":"m","dimensions":8,"max_input_tokens":512}"#,
            r#"{"endpoint":"127.0.0.1:9","model":"m","dimensions":0,"max_input_tokens":512}"#,
            r#"{"endpoint":"127.0.0.1:9","model":" ","dimensions":8,"max_input_tokens":512}"#,
            r#"{"endpoint":"127.0.0.1:9","model":"m","dimensions":8,"max_input_tokens":512,"index_version":"a b"}"#,
            r#"{"endpoint":"127.0.0.1:9","model":"m","dimensions":8,"max_input_tokens":512,"secret_file":"relative"}"#,
            r#"{"endpoint":{"origin":"https://gateway.invalid","connect_ip":"10.0.0.1","ca_file":"/nonexistent"},"model":"m","dimensions":8,"max_input_tokens":512}"#,
            r#"{"endpoint":"127.0.0.1:9","model":"m","dimensions":8,"max_input_tokens":512,"api_key":"x"}"#,
        ] {
            assert!(config(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn reaches_the_gateway_by_address_or_by_name() {
        let https = |connect: &str| {
            format!(
                r#"{{"endpoint":{{"origin":"https://gateway.internal:4000",{connect}"ca_file":"/nonexistent/ca.der"}},"model":"m","dimensions":8,"max_input_tokens":512}}"#
            )
        };
        let error = |connect: &str| config(&https(connect)).err().expect(connect).to_string();
        assert!(error("").contains("connect_ip or connect_host"));
        // Either one is accepted; the files are checked next.
        for connect in [
            r#""connect_host":"model-gateway","#,
            r#""connect_ip":"10.0.0.5","#,
        ] {
            assert!(error(connect).contains("cannot be read"), "{connect}");
        }
    }
}
