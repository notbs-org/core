//! A component requirement refers to a release of one specific article.
use super::{
    ArticleVersion,
    article::{owner_scope, peer},
};
use axum::http::{HeaderValue, StatusCode};
use nabs_identity::Scope;
use nabs_owner_http::{
    Method, Request,
    hyper_transport::{JsonResponseError, check_no_store_json_response},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    #[default]
    Compatible,
    AtLeast,
    Exact,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Requirement {
    #[serde(default)]
    kind: Kind,
    #[serde(with = "uuid::serde::hyphenated")]
    version_id: Uuid,
}

#[derive(Deserialize)]
struct Response {
    article_id: Uuid,
    current_version_id: Option<Uuid>,
    items: Vec<Version>,
}

#[derive(Deserialize)]
struct Version {
    id: Uuid,
    article_id: Uuid,
    line: Option<u32>,
    order: Option<u32>,
    state: String,
}

/// The article release a run built.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Built {
    article_id: Uuid,
    version_id: Uuid,
    label: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotBuilt {
    /// The article never had this release.
    Unknown,
    /// The article has several releases and none was named.
    Ambiguous,
}

pub(crate) struct Versions {
    current: Option<Uuid>,
    numbered: BTreeMap<Uuid, (u32, u32)>,
    released: BTreeSet<Uuid>,
}

impl Requirement {
    /// This version or a later one that replaces it.
    pub(crate) fn from(version_id: Uuid) -> Self {
        Self {
            kind: Kind::AtLeast,
            version_id,
        }
    }

    pub(crate) fn is_exact(self) -> bool {
        self.kind == Kind::Exact
    }
}

impl Versions {
    pub(crate) fn select(&self, choice: Option<Requirement>) -> Option<Requirement> {
        let requirement = choice.or_else(|| self.current.map(Requirement::from))?;
        self.released
            .contains(&requirement.version_id)
            .then_some(requirement)
    }

    /// The article's highest released version.
    pub(crate) fn current(&self) -> Option<ArticleVersion> {
        self.labelled(self.current?)
    }

    pub(crate) fn labelled(&self, version_id: Uuid) -> Option<ArticleVersion> {
        let (line, order) = self.numbered.get(&version_id)?;
        Some(ArticleVersion {
            version_id,
            label: format!("v{line}.{order}"),
        })
    }

    /// The requirement a line has that names a version of a subassembly.
    pub(crate) fn pinned(&self, label: &str) -> Option<Requirement> {
        let wanted = super::numbers(label)?;
        self.numbered
            .iter()
            .find(|(_, number)| **number == wanted)
            .map(|(&version_id, _)| Requirement::from(version_id))
    }

    /// The lowest version a requirement takes; every later one of its major does as well.
    pub(crate) fn lowest(&self, requirement: Requirement) -> Option<ArticleVersion> {
        let named = *self.numbered.get(&requirement.version_id)?;
        let id = match requirement.kind {
            Kind::Compatible => {
                *self
                    .numbered
                    .iter()
                    .filter(|(_, number)| number.0 == named.0)
                    .min_by_key(|(_, number)| **number)?
                    .0
            }
            Kind::AtLeast | Kind::Exact => requirement.version_id,
        };
        self.labelled(id)
    }

    /// The release a run built: the one named, else the only one there is.
    pub(crate) fn built(&self, article_id: Uuid, named: Option<Uuid>) -> Result<Built, NotBuilt> {
        let version_id = match named {
            Some(id) => id,
            None if self.numbered.len() == 1 => {
                *self.numbered.keys().next().ok_or(NotBuilt::Unknown)?
            }
            None if self.numbered.is_empty() => return Err(NotBuilt::Unknown),
            None => return Err(NotBuilt::Ambiguous),
        };
        let (line, order) = self.numbered.get(&version_id).ok_or(NotBuilt::Unknown)?;
        Ok(Built {
            article_id,
            version_id,
            label: format!("v{line}.{order}"),
        })
    }

    /// Old lines predate versioning. Copying one must not upgrade it to a new major.
    pub(crate) fn existing(&self, requirement: Option<Requirement>) -> Option<Requirement> {
        requirement.or_else(|| {
            self.numbered
                .iter()
                .find(|(_, number)| **number == (1, 0))
                .map(|(&version_id, _)| Requirement {
                    kind: Kind::Compatible,
                    version_id,
                })
        })
    }

    pub(crate) fn matching(&self, requirement: Option<Requirement>) -> Vec<Uuid> {
        let Some(requirement) = self.existing(requirement) else {
            return vec![];
        };
        let Some(&(major, minor)) = self.numbered.get(&requirement.version_id) else {
            return vec![];
        };
        let mut matches: Vec<_> = self
            .numbered
            .iter()
            .filter_map(|(&id, &(line, order))| {
                (line == major
                    && self.released.contains(&id)
                    && match requirement.kind {
                        Kind::Compatible => true,
                        Kind::AtLeast => order >= minor,
                        Kind::Exact => id == requirement.version_id,
                    })
                .then_some((order, id))
            })
            .collect();
        matches.sort_unstable();
        matches.into_iter().map(|(_, id)| id).collect()
    }
}

pub(crate) async fn batch(
    bearer: &HeaderValue,
    scope: Scope,
    ids: impl Iterator<Item = Uuid>,
) -> Result<BTreeMap<Uuid, Versions>, StatusCode> {
    let mut result = BTreeMap::new();
    let ids = ids.collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>();
    for chunk in ids.chunks(8) {
        let mut tasks = tokio::task::JoinSet::new();
        for &id in chunk {
            let bearer = bearer.clone();
            tasks.spawn(async move { (id, read(&bearer, scope, id).await) });
        }
        while let Some(joined) = tasks.join_next().await {
            let (id, versions) = joined.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            result.insert(id, versions?);
        }
    }
    Ok(result)
}

pub(crate) async fn read(
    bearer: &HeaderValue,
    scope: Scope,
    article: Uuid,
) -> Result<Versions, StatusCode> {
    const LIMIT: usize = 1024 * 1024;
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let reply = peer()
        .ok_or(unavailable)?
        .send(
            bearer,
            owner_scope(scope),
            Request {
                method: Method::Get,
                path: format!("/v1/articles/{article}/versions"),
                query: None,
                body: None,
            },
            LIMIT,
            &[200],
        )
        .await;
    let response: Response =
        check_no_store_json_response(reply, LIMIT, &[200]).map_err(|error| match error {
            JsonResponseError::Status(401) => StatusCode::UNAUTHORIZED,
            JsonResponseError::Status(403) => StatusCode::FORBIDDEN,
            JsonResponseError::Status(404) => StatusCode::UNPROCESSABLE_ENTITY,
            _ => unavailable,
        })?;
    if response.article_id != article {
        return Err(unavailable);
    }
    let mut released = BTreeSet::new();
    let mut numbered = BTreeMap::new();
    for version in response.items {
        if version.article_id != article || version.id.is_nil() {
            return Err(unavailable);
        }
        if version.state == "draft" {
            continue;
        }
        if version.state == "released" {
            released.insert(version.id);
        }
        let number = (
            version.line.filter(|n| *n > 0).ok_or(unavailable)?,
            version.order.ok_or(unavailable)?,
        );
        if numbered.values().any(|other| other == &number)
            || numbered.insert(version.id, number).is_some()
        {
            return Err(unavailable);
        }
    }
    Ok(Versions {
        numbered,
        current: response.current_version_id,
        released,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_names_its_release_once_there_are_several() {
        let [article, a, b] = [9, 1, 2].map(Uuid::from_u128);
        let mut versions = Versions {
            current: Some(a),
            numbered: BTreeMap::from([(a, (1, 0))]),
            released: BTreeSet::from([a]),
        };
        let label = |built: Result<Built, NotBuilt>| built.map(|built| built.label);
        assert_eq!(label(versions.built(article, None)), Ok("v1.0".into()));
        assert_eq!(
            label(versions.built(article, Some(b))),
            Err(NotBuilt::Unknown)
        );
        versions.numbered.insert(b, (2, 0));
        assert_eq!(
            label(versions.built(article, None)),
            Err(NotBuilt::Ambiguous)
        );
        // A discontinued release may still have been built.
        assert_eq!(label(versions.built(article, Some(b))), Ok("v2.0".into()));
    }

    #[test]
    fn older_requirements_never_cross_a_major_and_retired_releases_cannot_be_chosen() {
        let [a, b, c, d] = [4, 3, 2, 1].map(Uuid::from_u128);
        let mut versions = Versions {
            current: Some(d),
            numbered: BTreeMap::from([(a, (1, 0)), (b, (1, 2)), (c, (1, 10)), (d, (2, 0))]),
            released: BTreeSet::from([a, b, c, d]),
        };
        let choice = |kind| {
            Some(Requirement {
                kind,
                version_id: b,
            })
        };
        assert_eq!(versions.matching(versions.select(None)), [d]);
        assert_eq!(versions.matching(None), [a, b, c]);
        assert_eq!(versions.matching(choice(Kind::Compatible)), [a, b, c]);
        assert_eq!(versions.matching(choice(Kind::AtLeast)), [b, c]);
        assert_eq!(versions.matching(choice(Kind::Exact)), [b]);
        versions.released.remove(&b);
        assert!(versions.select(choice(Kind::Compatible)).is_none());
        assert_eq!(versions.matching(choice(Kind::AtLeast)), [c]);
        assert!(versions.matching(choice(Kind::Exact)).is_empty());
    }
}
