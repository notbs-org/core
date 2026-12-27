pub(crate) mod article;
pub(crate) mod versions;

pub(crate) fn valid_sku(sku: &str) -> bool {
    nabs_article_code::is_valid(sku)
}

pub(crate) fn valid_revision(revision: &str) -> bool {
    (1..=32).contains(&revision.len())
        && !matches!(revision, "." | "..")
        && revision
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// The key of an unreleased bill of materials. Its version is known when it is released.
pub(crate) const DRAFT: &str = "draft";

/// `v1.2` as line and order; `None` for the draft key and for a revision that is no version.
pub(crate) fn numbers(revision: &str) -> Option<(u32, u32)> {
    let (line, order) = revision.strip_prefix('v')?.split_once('.')?;
    let (line, order) = (line.parse::<u32>().ok()?, order.parse::<u32>().ok()?);
    (line > 0 && revision == format!("v{line}.{order}")).then_some((line, order))
}

/// Whether a line that names `pinned` is served by the version `found`: the same version, or a
/// later one of the same major, because that one replaces it everywhere.
pub(crate) fn serves(pinned: &str, found: &str) -> bool {
    pinned == found
        || matches!((numbers(pinned), numbers(found)), (Some(a), Some(b)) if a.0 == b.0 && a.1 <= b.1)
}

/// An article version as Master Data numbers it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct ArticleVersion {
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) version_id: uuid::Uuid,
    pub(crate) label: String,
}
