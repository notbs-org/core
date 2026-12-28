use crate::{Issue, Unit, WholeEa};
use nabs_values::{Decimal, Quantity, UnitCode};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum BomStatus {
    Draft,
    Released,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum BomSource {
    Authored,
    Seeded,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum BomUsage {
    Subassembly,
    TopLevel,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusFilter {
    Released,
    Draft,
    All,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectorySort {
    Sku,
    Name,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    Asc,
    Desc,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DirectoryQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sku: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusFilter>,
    /// Inclusive effectivity filter, as a `YYYY-MM-DD` calendar date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort: Option<DirectorySort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<SortOrder>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Copy the complete cursor from the previous page and keep the same scope,
/// filters and ordering.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DirectoryCursor {
    pub key: String,
    pub sku: String,
    pub revision: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DirectoryPage {
    pub items: Vec<DirectoryItem>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub next_after: Option<DirectoryCursor>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DirectoryItem {
    #[serde(flatten)]
    pub summary: BomSummary,
    pub usage: BomUsage,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BomSummary {
    pub sku: String,
    pub revision: String,
    pub identifier: String,
    pub name: String,
    pub status: BomStatus,
    pub source: BomSource,
    /// `0` is used for revisions read from the legacy planning catalog.
    pub version: u64,
    pub line_count: u32,
    pub valid_from: Option<String>,
    pub valid_to: Option<String>,
    pub effective: Option<bool>,
    pub released_at: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DetailInclude {
    ArticleStatus,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BomDetail {
    #[serde(flatten)]
    pub summary: BomSummary,
    pub usage: Option<BomUsage>,
    pub note: Option<String>,
    pub based_on_revision: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub lines: Vec<BomLine>,
    /// Omitted by authoring responses; present on a detail read.
    pub revisions: Option<Vec<BomSummary>>,
    pub article_status: Option<ArticleStatus>,
    #[serde(default)]
    pub warnings: Vec<Issue>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BomLine {
    pub requirement: Option<crate::VersionRequirement>,
    pub position: u32,
    pub sku: String,
    pub name: String,
    pub revision: Option<String>,
    /// Only where the component is counted in pieces.
    pub pieces: Option<NonZeroU32>,
    pub quantity: Quantity,
    pub unit: UnitCode,
    pub kind: LineKind,
    pub article: Option<ArticleFacts>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum LineKind {
    Assembly,
    Component,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ArticleStatus {
    Included,
    Unavailable,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ArticleFacts {
    pub matching_version_ids: Option<Vec<nabs_owner_http::Uuid>>,
    pub lifecycle: ArticleLifecycle,
    pub new_document_use: NewDocumentUse,
    pub replacement_count: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ArticleLifecycle {
    Draft,
    Active,
    PhaseOut,
    Obsolete,
    Blocked,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum NewDocumentUse {
    Allowed,
    Discouraged,
    Denied,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExplosionQuery {
    pub sku: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// The owner accepts 1–1,000,000 root pieces and defaults to one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<WholeEa>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<ExplosionView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExplosionView {
    Full,
    Tree,
    Summary,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Explosion {
    pub basis: ExplosionBasis,
    pub root: ExplosionRoot,
    pub quantity: WholeEa,
    pub unit: Unit,
    pub as_of: Option<String>,
    pub edges: u32,
    pub depth: u32,
    /// Absent in summary view.
    #[serde(default, deserialize_with = "present_array")]
    pub tree: Option<Vec<StructureNode>>,
    /// Absent in tree view.
    #[serde(default, deserialize_with = "present_array")]
    pub materials: Option<Vec<StructureTotal>>,
    /// Absent in tree view.
    #[serde(default, deserialize_with = "present_array")]
    pub assemblies: Option<Vec<StructureTotal>>,
}

// A projected-out field is omitted; a returned field must be an array, even
// if empty. An explicit JSON null is not a projection.
fn present_array<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Vec::deserialize(deserializer).map(Some)
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ExplosionBasis {
    Gross,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ExplosionRoot {
    #[serde(flatten)]
    pub assembly: UsageAssembly,
    pub source: BomSource,
}

#[derive(Clone, Debug, Deserialize)]
pub struct StructureNode {
    pub requirement: Option<crate::VersionRequirement>,
    pub sku: String,
    pub name: String,
    pub revision: Option<String>,
    pub kind: LineKind,
    pub level: u32,
    pub path: String,
    pub pieces_per_parent: Option<NonZeroU32>,
    pub quantity_per_parent: Quantity,
    pub quantity: Decimal,
    pub unit: UnitCode,
    pub effective: Option<bool>,
    pub children: Vec<StructureNode>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct StructureTotal {
    pub requirement: Option<crate::VersionRequirement>,
    pub sku: String,
    pub name: String,
    pub revision: Option<String>,
    pub quantity: Decimal,
    pub unit: UnitCode,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct WhereUsedQuery {
    /// Restrict results to lines pinning this exact component revision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<WhereUsedMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Send `next_after` unchanged with the same scope and query.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WhereUsedMode {
    #[default]
    Paths,
    Direct,
    TopLevel,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WhereUsedPage {
    /// SKU or `SKU/REVISION` when restricted to a pin.
    pub component: String,
    pub mode: WhereUsedMode,
    pub as_of: Option<String>,
    pub items: Vec<WhereUsedItem>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub next_after: Option<String>,
    /// Traversal coverage, independent of whether there is another page.
    pub complete: bool,
    /// The owner reason code, for example `depth_limit` or `document_limit`.
    pub incomplete_reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum WhereUsedItem {
    Direct {
        cursor: String,
        relation: UsageRelation,
        parent: UsageAssembly,
        pieces: Option<NonZeroU32>,
        quantity: Quantity,
    },
    Path {
        cursor: String,
        relation: UsageRelation,
        top_level: UsageAssembly,
        steps: Vec<UsageStep>,
        quantity_per_top_level_piece: Decimal,
        unit: UnitCode,
    },
    TopLevel {
        cursor: String,
        top_level: UsageAssembly,
        path_count: u32,
        quantity_per_top_level_piece: Decimal,
        unit: UnitCode,
    },
}

impl WhereUsedItem {
    pub fn cursor(&self) -> &str {
        match self {
            Self::Direct { cursor, .. }
            | Self::Path { cursor, .. }
            | Self::TopLevel { cursor, .. } => cursor,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum UsageRelation {
    Direct,
    Indirect,
}

#[derive(Clone, Debug, Deserialize)]
pub struct UsageAssembly {
    pub sku: String,
    pub revision: String,
    pub identifier: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct UsageStep {
    #[serde(flatten)]
    pub assembly: UsageAssembly,
    /// How much of the next element one piece of this assembly takes.
    pub quantity: Quantity,
    pub pieces: Option<NonZeroU32>,
}
