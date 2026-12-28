//! Stored and projected shape of one BOM revision.
use mongodb::bson::{DateTime, Uuid as BsonUuid, oid::ObjectId};
use nabs_values::{Decimal, Quantity};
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
    /// How much of it one piece takes, in the component's stock unit.
    #[serde(flatten, with = "amount")]
    pub(crate) quantity: Quantity,
    /// A pinned revision makes the line a subassembly; none means a purchased or raw component.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) article_id: Option<BsonUuid>,
    /// The lowest version of the component the line takes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) accepts: Option<crate::bom::ArticleVersion>,
}

/// Whole pieces are stored as `pieces`, measures as an exact `quantity`; both name their unit.
mod amount {
    use super::{Decimal, Quantity, pieces, whole};
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

    #[derive(Serialize, Deserialize)]
    struct Stored {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pieces: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quantity: Option<Decimal>,
        unit: String,
    }

    pub(super) fn serialize<S: Serializer>(value: &Quantity, to: S) -> Result<S::Ok, S::Error> {
        let pieces = pieces(value);
        Stored {
            pieces,
            quantity: pieces.is_none().then_some(value.value),
            unit: value.unit.to_string(),
        }
        .serialize(to)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Quantity, D::Error> {
        let stored = Stored::deserialize(from)?;
        let value = match (stored.pieces, stored.quantity) {
            (Some(pieces), None) => whole(pieces.into()).map(|pieces| pieces.value),
            (None, value) => value,
            (Some(_), Some(_)) => None,
        };
        let unit = stored.unit.parse().map_err(D::Error::custom)?;
        value
            .map(|value| Quantity::new(value, unit))
            .ok_or_else(|| D::Error::custom("a line has either pieces or a quantity"))
    }
}

/// `count` whole pieces.
pub(crate) fn whole(count: u64) -> Option<Quantity> {
    Some(Quantity::new(
        Decimal::new(count.into(), 0).ok()?,
        UNIT.parse().ok()?,
    ))
}

/// The number of pieces, unless it is a measure.
pub(crate) fn pieces(quantity: &Quantity) -> Option<u32> {
    if quantity.unit.as_str() != UNIT || quantity.value.scale() != 0 {
        return None;
    }
    u32::try_from(quantity.value.units()).ok()
}

/// The exact product, unless it is out of range.
pub(crate) fn times(value: &Decimal, by: &Decimal) -> Option<Decimal> {
    let units = value.units().checked_mul(by.units())?;
    Decimal::new(units, value.scale().checked_add(by.scale())?).ok()
}

/// An amount one line may name: more than none, whole pieces or at most three decimals.
pub(crate) fn valid_amount(quantity: &Quantity) -> bool {
    nabs_stock_steps::from_quantity(quantity, UNIT).is_some_and(|steps| steps > 0)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct BomDoc {
    #[serde(default, rename = "_id", skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<ObjectId>,
    pub(crate) tenant: String,
    pub(crate) organization: String,
    pub(crate) sku: String,
    /// The article version it belongs to, such as `v1.1`; `draft` until it is released.
    pub(crate) revision: String,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) article_id: Option<BsonUuid>,
    /// The article version it belongs to. A draft has it once its release began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) version_id: Option<BsonUuid>,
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
    /// An imported draft nobody has worked on since.
    pub(crate) fn untouched(&self) -> bool {
        self.status == Status::Draft
            && self
                .origin
                .as_ref()
                .is_some_and(|origin| self.updated_at == Some(origin.imported_at))
    }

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
    use mongodb::bson::{doc, from_document, to_document};

    #[test]
    fn a_line_keeps_pieces_as_before_and_measures_exactly() {
        let old = doc! {"position": 1, "sku": "PRT-1", "name": "Screw", "pieces": 4, "unit": "EA"};
        let line: Line = from_document(old).unwrap();
        assert_eq!(line.quantity, Quantity::parse("4", "EA").unwrap());
        let stored = to_document(&line).unwrap();
        assert!(stored.contains_key("pieces") && !stored.contains_key("quantity"));

        let cable = Line {
            quantity: Quantity::parse("2.35", "M").unwrap(),
            ..line
        };
        let stored = to_document(&cable).unwrap();
        assert_eq!(stored.get_str("quantity"), Ok("2.35"));
        assert_eq!(stored.get_str("unit"), Ok("M"));
        assert!(!stored.contains_key("pieces"));
        assert_eq!(from_document::<Line>(stored).unwrap(), cable);
        assert!(
            from_document::<Line>(doc! {"position": 1, "sku": "X", "name": "X", "unit": "M"})
                .is_err()
        );
    }

    #[test]
    fn an_amount_has_at_most_three_decimals_and_pieces_have_none() {
        let valid = |value, unit| valid_amount(&Quantity::parse(value, unit).unwrap());
        for (value, unit) in [
            ("1", "EA"),
            ("2.35", "M"),
            ("0.001", "KG"),
            ("1000000", "M"),
        ] {
            assert!(valid(value, unit), "{value} {unit}");
        }
        for (value, unit) in [
            ("0", "M"),
            ("1.5", "EA"),
            ("0.0001", "M"),
            ("1000001", "EA"),
        ] {
            assert!(!valid(value, unit), "{value} {unit}");
        }
    }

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
