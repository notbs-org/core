use crate::{Issue, StructureTotal, Unit};
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use std::num::{NonZeroU32, NonZeroU64};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequirementKind {
    Compatible,
    AtLeast,
    Exact,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VersionRequirement {
    pub kind: RequirementKind,
    pub version_id: nabs_owner_http::Uuid,
}

#[derive(Clone, Debug, Serialize)]
pub struct CreateDraft {
    pub sku: String,
    pub revision: String,
    #[serde(flatten)]
    pub start: DraftStart,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Start empty, supply explicit lines, or copy a revision of the same SKU.
#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum DraftStart {
    Empty {},
    Lines { lines: Vec<ComponentPin> },
    BasedOn { based_on: String },
}

#[derive(Clone, Debug, Serialize)]
pub struct ComponentPin {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requirement: Option<VersionRequirement>,
    pub sku: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Whole EA; a component counted in another unit has `quantity` instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pieces: Option<NonZeroU32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<Quantity>,
}

/// Body for release; query parameters for line removal and draft discard.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct VersionToken {
    pub expected_version: NonZeroU64,
}

#[derive(Clone, Debug, Serialize)]
pub struct LineChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requirement: Option<VersionRequirement>,
    pub expected_version: NonZeroU64,
    /// Whole EA; a component counted in another unit has `quantity` instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pieces: Option<NonZeroU32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<Quantity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<Unit>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DraftProperties {
    pub expected_version: NonZeroU64,
    /// Dates use the `YYYY-MM-DD` calendar format.
    #[serde(skip_serializing_if = "PropertyChange::is_keep")]
    pub valid_from: PropertyChange,
    #[serde(skip_serializing_if = "PropertyChange::is_keep")]
    pub valid_to: PropertyChange,
    #[serde(skip_serializing_if = "PropertyChange::is_keep")]
    pub note: PropertyChange,
}

/// Omit a property to keep it, send JSON null to clear it, or send a string.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(untagged)]
pub enum PropertyChange {
    #[default]
    Keep,
    Clear,
    Set(String),
}

impl PropertyChange {
    fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct ValidationReport {
    pub valid: bool,
    /// The draft version the owner inspected; validation does not increment it.
    pub version: NonZeroU64,
    pub issues: Vec<Issue>,
    pub gross_requirement_for_1000: Option<GrossRequirement>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GrossRequirement {
    pub materials: Vec<StructureTotal>,
    pub assemblies: Vec<StructureTotal>,
}
