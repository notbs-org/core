//! One stocked article: its SKU and, for an own product, its revision.
use serde::{Deserialize, Serialize};

const MAX_PIECES: i32 = 1_000_000;

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(super) struct Item {
    pub sku: String,
    pub revision: Option<String>,
}

impl Item {
    pub(super) fn valid(&self) -> bool {
        nabs_article_code::is_valid(&self.sku)
            && self.revision.as_ref().is_none_or(|value| {
                (1..=32).contains(&value.len())
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
    }
}

/// Canonical whole pieces from `1` to a million.
pub(super) fn positive(text: &str) -> Option<i32> {
    crate::values::whole_count(text, MAX_PIECES)
}
