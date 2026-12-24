use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

pub(crate) use nabs_identity::Scope;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegisterArticle {
    pub(crate) sku: String,
    pub(crate) name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RenameArticle {
    pub(crate) name: String,
    pub(crate) expected_revision: u32,
}

pub(crate) fn validate_sku(sku: &str) -> Result<(), &'static str> {
    if !nabs_article_code::is_valid(sku) {
        return Err(nabs_article_code::RULE);
    }
    Ok(())
}

pub(crate) fn validate_article_name(name: &str) -> Result<(), &'static str> {
    if !(1..=120).contains(&name.chars().count())
        || name.chars().any(|c| c.is_ascii_control())
        || name.trim().is_empty()
    {
        return Err("Name must have 1–120 characters, no ASCII controls, and cannot be blank");
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Article {
    #[serde(rename = "_id")]
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) created_by: Uuid,
    pub(crate) schema_version: u32,
    pub(crate) revision: u32,
    #[serde(with = "time::serde::rfc3339")]
    pub(crate) created_at: OffsetDateTime,
    pub(crate) sku: String,
    pub(crate) name: String,
    /// Absent for Articles that were never managed; readers treat that as an
    /// active, regular Article.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) management: Option<crate::article_management::Management>,
    /// Absent until someone sets the Article kind, prices or preferred supplier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) commercial: Option<crate::article_commercial::Commercial>,
    /// The template for the text of quotation lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sales_text: Option<crate::article_sales_text::SalesText>,
    /// The highest released version; every registered Article starts with v1.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) current_version: Option<CurrentVersion>,
}

/// The highest released version of an Article, kept on the Article for its readers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CurrentVersion {
    #[serde(default)]
    pub(crate) state: crate::article_versions::VersionState,
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) id: Uuid,
    pub(crate) line: u32,
    pub(crate) order: u32,
    pub(crate) label: String,
}

impl CurrentVersion {
    /// v1.0, which every Article starts with.
    pub(crate) fn first() -> Self {
        Self {
            state: crate::article_versions::VersionState::Released,
            id: Uuid::new_v4(),
            line: 1,
            order: 0,
            label: crate::article_versions::label(1, 0),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ArticleSummary {
    #[serde(rename(deserialize = "_id"), with = "uuid::serde::hyphenated")]
    pub(crate) id: Uuid,
    pub(crate) sku: String,
    pub(crate) name: String,
    pub(crate) revision: u32,
    /// What it is; nothing while its commercial facts are not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<crate::article_commercial::Kind>,
}

impl From<Article> for ArticleSummary {
    fn from(article: Article) -> Self {
        Self {
            id: article.id,
            sku: article.sku,
            name: article.name,
            revision: article.revision,
            kind: article.commercial.map(|commercial| commercial.facts.kind),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ArticleNameMatches {
    pub(crate) matches: Vec<ArticleSummary>,
    pub(crate) has_more: bool,
}

#[derive(Serialize)]
pub(crate) struct ArticlePage {
    pub(crate) items: Vec<ArticleSummary>,
    pub(crate) next_after: Option<String>,
}

impl Article {
    pub(crate) fn register(scope: Scope, command: RegisterArticle) -> Result<Self, &'static str> {
        let sku = command.sku;
        validate_sku(&sku)?;
        let name = command.name;
        validate_article_name(&name)?;
        Ok(Self {
            id: Uuid::new_v4(),
            tenant_id: scope.tenant,
            organization_id: scope.organization,
            created_by: scope.actor,
            schema_version: 1,
            revision: 1,
            created_at: OffsetDateTime::now_utc(),
            sku,
            name,
            management: None,
            commercial: None,
            sales_text: None,
            current_version: Some(CurrentVersion::first()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn register(sku: &str, name: &str) -> Result<Article, &'static str> {
        Article::register(
            Scope {
                tenant: Uuid::new_v4(),
                organization: Uuid::new_v4(),
                actor: Uuid::new_v4(),
            },
            RegisterArticle {
                sku: sku.into(),
                name: name.into(),
            },
        )
    }

    #[test]
    fn rejects_invalid_skus_and_names() {
        for sku in ["", "mixed-Case", "ABC/DEF", &"A".repeat(33)] {
            assert!(register(sku, "Steel bracket").is_err());
        }
        for name in ["", " \t ", "Steel\nbracket", &"ä".repeat(121)] {
            assert!(register("BRACKET-1", name).is_err());
        }
    }

    #[test]
    fn accepts_unicode_names_at_the_character_limit() {
        assert!(register("BRACKET-1", &"ä".repeat(120)).is_ok());
    }
}
