//! Optional embedding model for document search.
//!
//! Documents calls an OpenAI-compatible `/v1/embeddings` endpoint (the model
//! gateway) itself, configured by the operator in a JSON file named by
//! `DOCUMENTS_EMBEDDING_CONFIG`. The bearer token, when needed, is read from
//! its own file; neither the token nor text is ever logged. Without the file,
//! search ranks by keywords only. The gateway is reached like for mail analysis
//! (see `model_endpoint`), by address or by a host name resolved before each call.
use crate::model_endpoint::{Endpoint, Gateway, Route, Shape, read_file};
use mongodb::bson::DateTime;
use nabs_model_adapter::v1::{
    CallBudget, MAX_EMBEDDING_DIMENSIONS, ModelOutcome, ModelOutput, ModelRequest,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    future::pending,
    io,
    num::{NonZeroU16, NonZeroU32},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU16, Ordering},
    },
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
    /// The vector size; learned from the model's first answer when not configured.
    #[serde(default)]
    dimensions: Option<NonZeroU16>,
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
    model: String,
    index_version: String,
    /// The vector size: configured, or that of the latest answer (0 until the first).
    dimensions: AtomicU16,
    /// The last answer and the last failure since the start, for the administration.
    recent: Mutex<Recent>,
}

/// When the model last made a vector and last failed. No text, no provider message.
#[derive(Clone, Copy, Default)]
pub(crate) struct Recent {
    pub(crate) success: Option<DateTime>,
    pub(crate) failure: Option<(Failure, DateTime)>,
}

/// Why one embedding could not be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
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
                shape: Shape::Embedding(config.dimensions),
            },
            invalid,
        )?;
        let largest = config
            .dimensions
            .map_or(MAX_EMBEDDING_DIMENSIONS, NonZeroU16::get);
        Ok(Self {
            gateway,
            budget: CallBudget {
                max_input_bytes: MAX_INPUT_BYTES,
                max_output_bytes: usize::from(largest) * size_of::<f32>(),
                max_input_tokens: config.max_input_tokens.get(),
                max_output_tokens: 1,
            },
            model: config.model,
            index_version: config.index_version,
            dimensions: AtomicU16::new(config.dimensions.map_or(0, NonZeroU16::get)),
            recent: Mutex::default(),
        })
    }

    /// The vector size the model makes now, once known.
    pub(crate) fn dimensions(&self) -> Option<u16> {
        Some(self.dimensions.load(Ordering::Relaxed)).filter(|size| *size > 0)
    }

    pub(crate) fn recent(&self) -> Recent {
        self.recent.lock().map(|recent| *recent).unwrap_or_default()
    }

    /// Identifies vectors of this size made by this model configuration: the index is tied
    /// to the model, the vector size and the operator's index version.
    pub(crate) fn key_for(&self, dimensions: usize) -> String {
        Sha256::digest(format!("{}\n{}\n{}", self.model, dimensions, self.index_version).as_bytes())
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// The key of the vectors the model makes now; without a configured size, one call
    /// learns it first.
    pub(crate) async fn key(&self, limit: Duration) -> Result<String, Failure> {
        let mut dimensions = usize::from(self.dimensions.load(Ordering::Relaxed));
        if dimensions == 0 {
            dimensions = self.embed("vector size", limit).await?.len();
        }
        Ok(self.key_for(dimensions))
    }

    pub(crate) async fn embed(&self, text: &str, limit: Duration) -> Result<Vec<f32>, Failure> {
        let result = self.call(text, limit).await;
        if let Ok(mut recent) = self.recent.lock() {
            match &result {
                Ok(_) => recent.success = Some(DateTime::now()),
                Err(failure) => recent.failure = Some((*failure, DateTime::now())),
            }
        }
        result
    }

    async fn call(&self, text: &str, limit: Duration) -> Result<Vec<f32>, Failure> {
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
                ModelOutput::Embedding(vector) => {
                    // At most MAX_EMBEDDING_DIMENSIONS, checked by the adapter.
                    let size = u16::try_from(vector.len()).map_err(|_| Failure::Rejected)?;
                    let previous = self.dimensions.swap(size, Ordering::Relaxed);
                    if previous != 0 && previous != size {
                        tracing::warn!(
                            previous,
                            size,
                            "The embedding model's vector size changed; passages are embedded again"
                        );
                    }
                    Ok(vector)
                }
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
        let a = r#"{"endpoint":"127.0.0.1:9","model":"embed-a","max_input_tokens":512}"#;
        let key = config(a).expect("valid").key_for(8);
        assert_eq!(key.len(), 32);
        // A configured size gives the same key as a learned one.
        let sized = a.replace("512}", "512,\"dimensions\":8}");
        assert_eq!(config(&sized).expect("valid").key_for(8), key);
        assert_ne!(config(a).expect("valid").key_for(16), key);
        for other in [
            a.replace("embed-a", "embed-b"),
            a.replace("512}", "512,\"index_version\":\"2\"}"),
        ] {
            assert_ne!(config(&other).expect("valid").key_for(8), key, "{other}");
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
