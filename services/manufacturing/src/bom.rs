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
