//! One stocked article: its SKU, for an own product its revision, and the unit it is kept in.
use crate::values::{is_pieces, pieces_unit, read_steps, valid_unit};
use serde::{Deserialize, Serialize, Serializer};

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(super) struct Item {
    pub sku: String,
    pub revision: Option<String>,
    /// Data about pieces was stored without it and keeps that shape.
    #[serde(default = "pieces_unit", skip_serializing_if = "is_pieces")]
    pub unit: String,
}

/// An item as an answer shows it: always with its unit.
pub(super) fn with_unit<S: Serializer>(item: &Item, output: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Shown<'a> {
        sku: &'a str,
        revision: Option<&'a str>,
        unit: &'a str,
    }
    Shown {
        sku: &item.sku,
        revision: item.revision.as_deref(),
        unit: &item.unit,
    }
    .serialize(output)
}

impl Item {
    pub(super) fn valid(&self) -> bool {
        nabs_article_code::is_valid(&self.sku)
            && valid_unit(&self.unit)
            && self.revision.as_ref().is_none_or(|value| {
                (1..=32).contains(&value.len())
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
    }
}

/// The steps of a canonical quantity above zero, up to a million units.
pub(super) fn positive(text: &str, unit: &str) -> Option<i32> {
    read_steps(text, unit).filter(|steps| *steps > 0)
}
