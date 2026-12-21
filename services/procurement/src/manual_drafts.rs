//! Non-binding manual drafts have no path into planned purchase issuance.
pub(super) mod store;

use crate::{
    money::{Currency, UnitPrice},
    partners::Supplier,
    wire::JsonObject,
    wire::Status,
    wire::{canonical_id, canonical_uuid},
};
use nabs_values::{Decimal, UnitCode};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use url::Url;
use uuid::Uuid;

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Command {
    #[serde(with = "canonical_id")]
    pub command_id: Uuid,
    pub expected_revision: i32,
    #[serde(deserialize_with = "object")]
    line: Line,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Line {
    description: String,
    quantity: Option<String>,
    unit: Option<String>,
    #[serde(default, deserialize_with = "optional_object")]
    price: Option<Price>,
    #[serde(default, with = "optional_id")]
    supplier_id: Option<Uuid>,
    source: Option<Source>,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Price {
    currency: Currency,
    unit_price: UnitPrice,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Source {
    QuoteReference { value: String },
    Url { value: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure {
    Invalid,
    NotFound,
    Conflict,
    Unavailable,
}

#[derive(Debug, Serialize)]
pub(super) struct Draft {
    draft_id: Uuid,
    revision: i32,
    status: Status,
    line: SavedLine,
    missing_details: Vec<MissingDetail>,
    cost_attribution: CostAttribution,
}

#[derive(Debug, Serialize)]
struct SavedLine {
    description: String,
    quantity: Option<String>,
    unit: Option<String>,
    price: Option<Price>,
    supplier: Option<Supplier>,
    source: Option<Source>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum MissingDetail {
    Quantity,
    Unit,
    Supplier,
    Price,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum CostAttribution {
    Unsupported,
}

fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(input: D) -> Result<T, D::Error> {
    JsonObject::deserialize(input).map(|JsonObject(value)| value)
}

fn optional_object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<Option<T>, D::Error> {
    Option::<JsonObject<T>>::deserialize(input).map(|value| value.map(|JsonObject(inner)| inner))
}

pub(crate) mod optional_id {
    use super::*;

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Uuid>, D::Error> {
        Option::<String>::deserialize(input)?
            .map(|value| {
                canonical_uuid(&value).ok_or_else(|| de::Error::custom("expected a canonical UUID"))
            })
            .transpose()
    }

    pub fn serialize<S: Serializer>(value: &Option<Uuid>, output: S) -> Result<S::Ok, S::Error> {
        value.map(|id| id.to_string()).serialize(output)
    }
}

fn valid_text(value: &str) -> bool {
    value.chars().count() <= 240 && !value.trim().is_empty() && !value.chars().any(char::is_control)
}

/// A positive quantity below one million with at most three decimals.
fn valid_quantity(value: &str) -> bool {
    value.parse::<Decimal>().is_ok_and(|quantity| {
        quantity.is_positive()
            && quantity.scale() <= 3
            && Decimal::new(1_000_000, 0).is_ok_and(|limit| quantity < limit)
    })
}

fn valid_unit(value: &str) -> bool {
    value.parse::<UnitCode>().is_ok()
}

impl Source {
    fn is_valid(&self) -> bool {
        match self {
            Self::QuoteReference { value } => valid_text(value),
            Self::Url { value } => {
                let authority = value
                    .strip_prefix("https://")
                    .or_else(|| value.strip_prefix("http://"))
                    .and_then(|rest| rest.split(['/', '?', '#']).next());
                value.len() <= 2048
                    && value.is_ascii()
                    && !value.contains('\\')
                    && !value.chars().any(|c| c.is_whitespace() || c.is_control())
                    && authority.is_some_and(|host| !host.is_empty() && !host.contains('@'))
                    && Url::parse(value).is_ok_and(|url| url.has_host())
            }
        }
    }
}

impl Command {
    pub(super) fn proposed_create(
        command_id: Uuid,
        description: String,
        quantity: String,
    ) -> Result<Self, Failure> {
        let command = Self {
            command_id,
            expected_revision: 0,
            line: Line {
                description,
                quantity: Some(quantity),
                unit: Some(procurement::values::count_unit().into()),
                price: None,
                supplier_id: None,
                source: None,
            },
        };
        command.validate()?;
        Ok(command)
    }

    pub(super) fn validate(&self) -> Result<(), Failure> {
        if self.expected_revision < 0
            || !valid_text(&self.line.description)
            || !self.line.quantity.as_deref().is_none_or(valid_quantity)
            || !self.line.unit.as_deref().is_none_or(valid_unit)
            || !self.line.source.as_ref().is_none_or(Source::is_valid)
        {
            return Err(Failure::Invalid);
        }
        Ok(())
    }

    pub(super) fn supplier_id(&self) -> Option<Uuid> {
        self.line.supplier_id
    }

    fn snapshot(self, draft_id: Uuid, revision: i32, supplier: Option<Supplier>) -> Draft {
        let line = self.line;
        let missing_details = [
            (line.quantity.is_none(), MissingDetail::Quantity),
            (line.unit.is_none(), MissingDetail::Unit),
            (supplier.is_none(), MissingDetail::Supplier),
            (line.price.is_none(), MissingDetail::Price),
        ]
        .into_iter()
        .filter_map(|(missing, detail)| missing.then_some(detail))
        .collect();
        Draft {
            draft_id,
            revision,
            status: Status::Draft,
            line: SavedLine {
                description: line.description,
                quantity: line.quantity,
                unit: line.unit,
                price: line.price,
                supplier,
                source: line.source,
            },
            missing_details,
            cost_attribution: CostAttribution::Unsupported,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quantity_is_positive_and_exact_without_rounding_or_ambiguous_spelling() {
        for value in ["1", "999999.999", "0.001", "0.01", "1.001"] {
            assert!(valid_quantity(value), "{value}");
        }
        for value in [
            "0", "0.0", "0001", "1.0001", "1.10", ".1", "1.", "-1", "1e2", "1000000",
        ] {
            assert!(!valid_quantity(value), "{value}");
        }
    }

    #[test]
    fn command_rejects_non_objects_unknown_fields_and_invalid_sources() {
        let body =
            |line| json!({"command_id": Uuid::new_v4(), "expected_revision": 0, "line": line});
        for line in [
            json!(["Calibration", null, null, null, null, null]),
            json!({"description": "Calibration", "price": ["EUR", "60.07"]}),
            json!({"description": "Calibration", "price": {"currency": "USD", "unit_price": "60.07"}}),
            json!({"description": "Calibration", "price": {"currency": "EUR", "unit_price": 60.07}}),
            json!({"description": "Calibration", "cost_attribution": {"project_id": Uuid::new_v4()}}),
            json!({"description": "Calibration", "supplier_id": Uuid::nil()}),
        ] {
            assert!(serde_json::from_value::<Command>(body(line)).is_err());
        }
        for source in [
            json!({"kind": "url", "value": "https:///offers.example.invalid"}),
            json!({"kind": "url", "value": "https://placeholder@offers.example.invalid"}),
            json!({"kind": "url", "value": "file:///example"}),
            json!({"kind": "url", "value": "https://offers.example.invalid/with spaces"}),
            json!({"kind": "quote_reference", "value": " \u{0001}"}),
        ] {
            let command: Command = serde_json::from_value(body(
                json!({"description": "Calibration", "source": source}),
            ))
            .unwrap();
            assert_eq!(command.validate(), Err(Failure::Invalid));
        }
    }
}
