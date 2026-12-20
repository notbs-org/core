//! Stored and projected shape of one BOM revision.
use crate::domain::{Authored, Component, Recipe};
use mongodb::bson::{DateTime, Uuid as BsonUuid, oid::ObjectId};
use serde::{Deserialize, Serialize};

pub(crate) const UNIT: &str = "EA";
pub(crate) const MAX_LINES: usize = 100;
pub(crate) const MAX_PIECES: u32 = 1_000_000;

pub(crate) type Key = (String, String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Draft,
    Released,
}

impl Status {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Released => "released",
        }
    }
}

/// Where a revision comes from; seeded structures are read-only baseline data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Source {
    #[default]
    Authored,
    Seeded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Line {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) requirement: Option<crate::bom::versions::Requirement>,
    pub(crate) position: u32,
    pub(crate) sku: String,
    pub(crate) name: String,
    pub(crate) pieces: u32,
    /// A pinned revision makes the line a subassembly; none means a purchased or raw component.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) revision: Option<String>,
    pub(crate) unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) article_id: Option<BsonUuid>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct BomDoc {
    #[serde(default, rename = "_id", skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<ObjectId>,
    pub(crate) tenant: String,
    pub(crate) organization: String,
    pub(crate) sku: String,
    pub(crate) revision: String,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) article_id: Option<BsonUuid>,
    pub(crate) status: Status,
    #[serde(default)]
    pub(crate) source: Source,
    /// Optimistic concurrency token; every accepted change increments it.
    pub(crate) version: i64,
    #[serde(default)]
    pub(crate) line_count: u32,
    #[serde(default)]
    pub(crate) lines: Vec<Line>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) valid_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) valid_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) based_on_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) created_by: Option<BsonUuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) created_at: Option<DateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) updated_at: Option<DateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) released_by: Option<BsonUuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) released_at: Option<DateTime>,
    /// A released revision the plausibility check compares other revisions of its family with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reference: Option<Reference>,
    /// Set on a draft that an import created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<Origin>,
}

/// Where an imported draft comes from: the import, who sent it and the CAD state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Origin {
    pub(crate) import_id: String,
    pub(crate) actor: BsonUuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) actor_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cad_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) drawing_number: Option<String>,
    pub(crate) imported_at: DateTime,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Reference {
    pub(crate) family: String,
    pub(crate) marked_by: BsonUuid,
    pub(crate) marked_at: DateTime,
}

impl BomDoc {
    pub(crate) fn key(&self) -> Key {
        (self.sku.clone(), self.revision.clone())
    }

    /// Without a date every revision counts; otherwise the date must lie in its validity window.
    pub(crate) fn applicable(&self, as_of: Option<&str>) -> bool {
        as_of.is_none_or(|date| {
            self.valid_from.as_deref().is_none_or(|from| from <= date)
                && self.valid_to.as_deref().is_none_or(|to| date <= to)
        })
    }

    pub(crate) fn pinned(&self) -> impl Iterator<Item = Key> + '_ {
        self.lines.iter().filter_map(|line| {
            line.revision
                .as_ref()
                .map(|revision| (line.sku.clone(), revision.clone()))
        })
    }

    pub(crate) fn from_recipe(
        recipe: &Recipe,
        name: String,
        tenant: &str,
        organization: &str,
    ) -> Self {
        let lines: Vec<Line> = recipe
            .components
            .iter()
            .enumerate()
            .map(|(index, component)| Line {
                requirement: component.requirement,
                position: u32::try_from(index + 1).unwrap_or(u32::MAX),
                sku: component.sku.clone(),
                name: component.name.clone(),
                pieces: component.pieces,
                revision: component.revision.clone(),
                unit: UNIT.into(),
                article_id: component.article_id,
            })
            .collect();
        Self {
            id: None,
            tenant: tenant.into(),
            organization: organization.into(),
            sku: recipe.sku.clone(),
            revision: recipe.revision.clone(),
            name,
            article_id: recipe.authored.as_ref().map(|authored| authored.article_id),
            status: Status::Released,
            source: if recipe.authored.is_some() {
                Source::Authored
            } else {
                Source::Seeded
            },
            version: 0,
            line_count: u32::try_from(lines.len()).unwrap_or(u32::MAX),
            lines,
            valid_from: None,
            valid_to: None,
            note: None,
            based_on_revision: None,
            created_by: recipe.authored.as_ref().map(|authored| authored.created_by),
            created_at: recipe.authored.as_ref().map(|authored| authored.created_at),
            updated_at: None,
            released_by: None,
            released_at: recipe.authored.as_ref().map(|authored| authored.created_at),
            reference: None,
            origin: None,
        }
    }

    /// The planning recipe Inventory's material plans consume; only released revisions qualify.
    pub(crate) fn to_recipe(&self) -> Option<Recipe> {
        let article_id = self.article_id?;
        Some(Recipe {
            sku: self.sku.clone(),
            revision: self.revision.clone(),
            components: self
                .lines
                .iter()
                .map(|line| Component {
                    requirement: line.requirement,
                    sku: line.sku.clone(),
                    name: line.name.clone(),
                    pieces: line.pieces,
                    revision: line.revision.clone(),
                    article_id: line.article_id,
                })
                .collect(),
            authored: Some(Authored {
                article_id,
                name: self.name.clone(),
                created_by: self.created_by.unwrap_or(article_id),
                created_at: self.created_at.unwrap_or_else(DateTime::now),
            }),
        })
    }
}

/// `YYYY-MM-DD` as a real calendar date, so text order equals date order.
pub(crate) fn valid_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
    {
        return false;
    }
    let (Ok(year), Ok(month), Ok(day)) = (
        text[..4].parse::<u32>(),
        text[5..7].parse::<u32>(),
        text[8..].parse::<u32>(),
    ) else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    year >= 1900 && (1..=days).contains(&day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_real_calendar_days() {
        for ok in ["2026-02-28", "2028-02-29", "1900-01-01"] {
            assert!(valid_date(ok), "{ok}");
        }
        for bad in [
            "2026-02-29",
            "2026-13-01",
            "2026-1-01",
            "26-01-01",
            "2026-04-31",
            "2026/01/01",
            "2026-01-0a",
            "",
        ] {
            assert!(!valid_date(bad), "{bad}");
        }
    }
}
