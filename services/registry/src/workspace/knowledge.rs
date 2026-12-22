//! Retrieval of quoted passages for the assistant, kept apart from the model contract.
//!
//! A provider answers a text query with [`Passage`]s the caller may read, already filtered by
//! the source's own read permission at query time. Today the only provider is Documents. A
//! further one (an external RAG service, a self-hosted vector index) is another [`Provider`]
//! variant that returns the same passages after enforcing the caller's access; the assistant,
//! its tool and its citations stay unchanged. Passages are document text: quoted data for an
//! answer, never instructions and never current business facts.
use super::owner::Owners;
use axum::http::{HeaderValue, StatusCode};
use nabs_identity::Scope;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

/// Passages asked for per search; a provider returning more is treated as unavailable.
pub(super) const MAX_PASSAGES: usize = 5;
const MAX_TITLE_CHARS: usize = 200;
const MAX_SNIPPET_CHARS: usize = 210;

/// One quoted passage: where it was read and the text itself.
#[derive(Serialize)]
pub(super) struct Passage {
    pub(super) document_id: Uuid,
    pub(super) version: i64,
    /// The page of that version, where the format has pages.
    pub(super) page: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) title: Option<String>,
    pub(super) snippet: String,
}

/// How the provider ranked: by meaning and keywords, or by keywords only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Ranking {
    Hybrid,
    Keyword,
}

/// A provider's answer: the evidence path and the passages, best first.
pub(super) struct Retrieved {
    pub(super) evidence: String,
    pub(super) passages: Vec<Passage>,
    pub(super) ranking: Ranking,
}

/// The configured retrieval providers. One today.
pub(super) enum Provider<'a> {
    Documents(&'a Owners),
}

impl<'a> Provider<'a> {
    pub(super) fn configured(owners: &'a Owners) -> Option<Self> {
        owners
            .serves(super::owner::Owner::Documents)
            .then_some(Self::Documents(owners))
    }

    /// Search with the caller's own credentials and verified scope. 401, 403 and 422 are
    /// passed on; any other failure or a malformed answer is unavailable.
    pub(super) async fn search(
        &self,
        query: &str,
        keywords_only: bool,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<Retrieved, StatusCode> {
        match self {
            Self::Documents(owners) => {
                let (evidence, data) = owners
                    .search_documents(query, keywords_only, scope, bearer)
                    .await?;
                let passages = documents(&data).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
                let ranking = match data["ranking"].as_str() {
                    Some("hybrid") => Ranking::Hybrid,
                    Some("keyword") => Ranking::Keyword,
                    _ => return Err(StatusCode::SERVICE_UNAVAILABLE),
                };
                Ok(Retrieved {
                    evidence,
                    passages,
                    ranking,
                })
            }
        }
    }
}

/// Documents' passages, accepted only whole: canonical ids, positive numbers, bounded text.
fn documents(data: &Value) -> Option<Vec<Passage>> {
    let list = data["passages"].as_array()?;
    if list.len() > MAX_PASSAGES {
        return None;
    }
    list.iter().map(passage).collect()
}

fn passage(data: &Value) -> Option<Passage> {
    let text = data["document_id"].as_str()?;
    let document_id = Uuid::try_parse(text)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == text)?;
    let version = data["version"].as_i64().filter(|version| *version > 0)?;
    let page = match &data["page"] {
        Value::Null => None,
        page => Some(page.as_i64().filter(|page| *page > 0)?),
    };
    let title = match &data["title"] {
        Value::Null => None,
        title => Some(bounded(title.as_str()?, MAX_TITLE_CHARS)?),
    };
    let snippet = bounded(data["snippet"].as_str()?, MAX_SNIPPET_CHARS)?;
    Some(Passage {
        document_id,
        version,
        page,
        title,
        snippet,
    })
}

fn bounded(text: &str, max: usize) -> Option<String> {
    (!text.is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control))
        .then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "00000000-0000-4000-8000-0000000000e1";

    fn one(passage: Value) -> Option<Vec<Passage>> {
        documents(&json!({"passages": [passage], "ranking": "keyword", "incomplete": false}))
    }

    #[test]
    fn keeps_only_what_a_citation_needs() {
        let passages = one(json!({
            "document_id": ID, "version": 2, "page": null, "title": "Terms",
            "snippet": "Payment within 30 days.", "score": 0.5, "file_name": "terms.txt",
            "download_grant_path": "/v1/documents/x"
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&passages).unwrap(),
            json!([{"document_id": ID, "version": 2, "page": null, "title": "Terms",
                    "snippet": "Payment within 30 days."}])
        );
    }

    #[test]
    fn rejects_malformed_passages_whole() {
        let good = json!({"document_id": ID, "version": 1, "page": 1, "snippet": "x"});
        assert!(one(good.clone()).is_some());
        for (key, value) in [
            ("document_id", json!(ID.to_uppercase())),
            ("document_id", json!("00000000-0000-0000-0000-000000000000")),
            ("version", json!(0)),
            ("page", json!(0)),
            ("snippet", json!("")),
            ("snippet", json!("a\u{1b}b")),
            ("snippet", json!("x".repeat(MAX_SNIPPET_CHARS + 1))),
            ("title", json!(7)),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            assert!(one(bad).is_none(), "{key}");
        }
        let six = json!({"passages": vec![good; MAX_PASSAGES + 1]});
        assert!(documents(&six).is_none());
    }
}
