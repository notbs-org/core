use super::{Failure, get};
use crate::{Scope, wire::canonical_id};
use axum::http::HeaderValue;
use procurement::purchase_intent::{ArticleLookup, Intent};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

const MATCH_LIMIT: usize = 5;

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Candidate {
    #[serde(with = "canonical_id")]
    pub(crate) id: Uuid,
    sku: String,
    pub(crate) name: String,
    revision: u32,
}

#[derive(Deserialize)]
struct ScopedArticle {
    #[serde(with = "canonical_id")]
    tenant_id: Uuid,
    #[serde(with = "canonical_id")]
    organization_id: Uuid,
    #[serde(flatten)]
    candidate: Candidate,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NameMatches {
    matches: Vec<Candidate>,
    has_more: bool,
}

pub(crate) enum Resolution {
    Exact(Candidate),
    NoMatch,
    Ambiguous {
        candidates: Vec<Candidate>,
        has_more: bool,
    },
}

pub(crate) async fn lookup(
    bearer: &HeaderValue,
    scope: Scope,
    lookup: &ArticleLookup<'_>,
) -> Result<Resolution, Failure> {
    let (key, value) = match lookup {
        ArticleLookup::ExactName(name) => ("name", *name),
        ArticleLookup::ExactSku(sku) => ("sku", *sku),
    };
    let body = get(
        bearer,
        scope,
        format!("/v1/articles:find-by-{key}"),
        Some(json!({(key): value})),
    )
    .await?;
    match (lookup, body) {
        (ArticleLookup::ExactName(name), Some(body)) => decode_name(&body, name),
        (ArticleLookup::ExactSku(sku), Some(body)) => decode_sku(&body, scope, sku),
        (ArticleLookup::ExactSku(_), None) => Ok(Resolution::NoMatch),
        (ArticleLookup::ExactName(_), None) => Err(Failure::Unavailable),
    }
}

fn decode_sku(body: &[u8], scope: Scope, sku: &str) -> Result<Resolution, Failure> {
    let article: ScopedArticle = serde_json::from_slice(body).map_err(|_| Failure::Unavailable)?;
    if (article.tenant_id, article.organization_id) != (scope.tenant_id, scope.organization_id)
        || article.candidate.sku != sku
        || !article.candidate.valid()
    {
        return Err(Failure::Unavailable);
    }
    Ok(Resolution::Exact(article.candidate))
}

fn decode_name(body: &[u8], name: &str) -> Result<Resolution, Failure> {
    let NameMatches {
        mut matches,
        has_more,
    } = serde_json::from_slice(body).map_err(|_| Failure::Unavailable)?;
    if matches.len() > MATCH_LIMIT
        || (has_more && matches.len() != MATCH_LIMIT)
        || matches
            .iter()
            .any(|candidate| candidate.name != name || !candidate.valid())
        || !matches.is_sorted_by(|left, right| left.sku < right.sku)
    {
        return Err(Failure::Unavailable);
    }
    match matches.len() {
        0 => Ok(Resolution::NoMatch),
        1 => matches
            .pop()
            .map(Resolution::Exact)
            .ok_or(Failure::Unavailable),
        _ => Ok(Resolution::Ambiguous {
            candidates: matches,
            has_more,
        }),
    }
}

impl Candidate {
    fn valid(&self) -> bool {
        self.revision > 0
            && Intent::new(ArticleLookup::ExactSku(&self.sku), 1).is_ok()
            && Intent::new(ArticleLookup::ExactName(&self.name), 1).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn invalid_owner_evidence_does_not_become_a_match_or_successful_emptiness() {
        let scope = Scope {
            tenant_id: Uuid::new_v4(),
            organization_id: Uuid::new_v4(),
        };
        let name = "input sockets";
        let candidate = json!({
            "id": Uuid::new_v4(), "sku": "SOCKET", "name": name, "revision": 1,
        });
        for reply in [
            json!({"matches": [], "hasMore": true}),
            json!({"matches": [candidate], "hasMore": true}),
            json!({"matches": [candidate, candidate], "hasMore": false}),
            json!({"matches": [{ "sku": "SOCKET" }], "hasMore": false}),
        ] {
            assert!(matches!(
                decode_name(&serde_json::to_vec(&reply).unwrap(), name),
                Err(Failure::Unavailable)
            ));
        }
        let mut foreign = candidate;
        foreign["tenant_id"] = json!(scope.tenant_id);
        foreign["organization_id"] = json!(Uuid::new_v4());
        assert!(matches!(
            decode_sku(&serde_json::to_vec(&foreign).unwrap(), scope, "SOCKET"),
            Err(Failure::Unavailable)
        ));
    }
}
