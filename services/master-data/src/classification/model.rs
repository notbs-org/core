use super::localization::{self, Localizations};
use crate::{
    article_pack_rules::valid_positive_decimal, domain::validate_article_name, units::valid_code,
};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{MapAccess, Visitor, value::MapAccessDeserializer},
};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fmt,
    marker::PhantomData,
};
use uuid::Uuid;

const MAX_ATTRIBUTES: usize = 16;
const MAX_ENUM_CHOICES: usize = 16;
const MAX_SELECTIONS: usize = 8;

pub(super) fn valid_choice_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    id.len() <= 32
        && bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        && bytes
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte))
}

fn unique<T: Ord>(values: &[T]) -> bool {
    values.iter().collect::<BTreeSet<_>>().len() == values.len()
}

// Derived structs also accept positional sequences. The contract only admits
// named fields, including inside the attribute and value arrays.
pub(super) struct Object<T>(pub(super) T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = Object<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object with named fields")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(PhantomData))
    }
}

fn object_items<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    Vec::<Object<T>>::deserialize(deserializer)
        .map(|items| items.into_iter().map(|item| item.0).collect())
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Bounds<T> {
    min: T,
    max: T,
}

fn present_bounds<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Bounds<T>>, D::Error> {
    Object::<Bounds<T>>::deserialize(deserializer).map(|Object(bounds)| Some(bounds))
}

fn valid_decimal(value: &str) -> bool {
    value == "0" || valid_positive_decimal(value, 6)
}

// For canonical nonnegative decimals, compare the whole parts by length,
// then digits. Fractional digits compare directly because trailing zeros
// are forbidden and a shorter equal prefix represents a smaller fraction.
fn compare_decimal(left: &str, right: &str) -> Ordering {
    let (left_whole, left_fraction) = left.split_once('.').unwrap_or((left, ""));
    let (right_whole, right_fraction) = right.split_once('.').unwrap_or((right, ""));
    left_whole
        .len()
        .cmp(&right_whole.len())
        .then_with(|| left_whole.cmp(right_whole))
        .then_with(|| left_fraction.cmp(right_fraction))
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Attribute {
    pub(super) name: String,
    constraint: Constraint,
    // The command accepts localization; Record stores it beside the legacy body.
    #[serde(
        default,
        skip_serializing,
        deserialize_with = "localization::deserialize"
    )]
    pub(super) localizations: Localizations,
}

/// Value domain of an attribute, as far as a facet summary needs it.
pub(super) enum FacetKind<'a> {
    Text,
    Integer,
    Boolean,
    Decimal(&'a str),
    Enum(&'a [String]),
    MultiSelect(&'a [String]),
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Constraint {
    Text {},
    Integer {
        #[serde(
            default,
            deserialize_with = "present_bounds",
            skip_serializing_if = "Option::is_none"
        )]
        range: Option<Bounds<i32>>,
    },
    Boolean {},
    Decimal {
        unit: String,
        #[serde(
            default,
            deserialize_with = "present_bounds",
            skip_serializing_if = "Option::is_none"
        )]
        range: Option<Bounds<String>>,
    },
    Enum {
        allowed_values: Vec<String>,
    },
    MultiSelect {
        allowed_ids: Vec<String>,
        max_selections: u8,
    },
}

impl Attribute {
    /// `None` when the constraint is none of the known ones.
    pub(super) fn named(name: String, constraint: serde_json::Value) -> Option<Self> {
        Some(Self {
            name,
            constraint: serde_json::from_value(constraint).ok()?,
            localizations: Localizations::default(),
        })
    }

    pub(super) fn set_unit(&mut self, code: String) {
        if let Constraint::Decimal { unit, .. } = &mut self.constraint {
            *unit = code;
        }
    }

    /// Whether every value `asked` is for fits this one too: the same type and unit, and at
    /// least its choices. A definition without bounds asks for none.
    pub(super) fn serves(&self, asked: &Self) -> bool {
        match (&self.constraint, &asked.constraint) {
            (Constraint::Text {}, Constraint::Text {})
            | (Constraint::Boolean {}, Constraint::Boolean {}) => true,
            (Constraint::Integer { range }, Constraint::Integer { range: asked }) => {
                asked.is_none() || range == asked
            }
            (
                Constraint::Decimal { unit, range },
                Constraint::Decimal {
                    unit: other,
                    range: asked,
                },
            ) => unit == other && (asked.is_none() || range == asked),
            (
                Constraint::Enum { allowed_values },
                Constraint::Enum {
                    allowed_values: asked,
                },
            ) => asked.iter().all(|value| allowed_values.contains(value)),
            (
                Constraint::MultiSelect {
                    allowed_ids,
                    max_selections,
                },
                Constraint::MultiSelect {
                    allowed_ids: asked,
                    max_selections: most,
                },
            ) => max_selections >= most && asked.iter().all(|id| allowed_ids.contains(id)),
            _ => false,
        }
    }

    pub(super) fn is_boolean(&self) -> bool {
        matches!(self.constraint, Constraint::Boolean {})
    }

    pub(super) fn facet_kind(&self) -> FacetKind<'_> {
        match &self.constraint {
            Constraint::Text {} => FacetKind::Text,
            Constraint::Integer { .. } => FacetKind::Integer,
            Constraint::Boolean {} => FacetKind::Boolean,
            Constraint::Decimal { unit, .. } => FacetKind::Decimal(unit),
            Constraint::Enum { allowed_values } => FacetKind::Enum(allowed_values),
            Constraint::MultiSelect { allowed_ids, .. } => FacetKind::MultiSelect(allowed_ids),
        }
    }

    pub(super) fn is_multi_select(&self) -> bool {
        matches!(self.constraint, Constraint::MultiSelect { .. })
    }

    pub(super) fn has_range(&self) -> bool {
        matches!(
            self.constraint,
            Constraint::Integer { range: Some(_) } | Constraint::Decimal { range: Some(_), .. }
        )
    }

    pub(super) fn validate(&self) -> Result<(), &'static str> {
        validate_article_name(&self.name)?;
        self.localizations.validate()?;
        match &self.constraint {
            Constraint::Decimal { unit, .. } if !valid_code(unit) => Err("Invalid unit code"),
            Constraint::Integer {
                range: Some(bounds),
            } if bounds.min > bounds.max => Err("Range minimum must not exceed maximum"),
            Constraint::Decimal {
                range: Some(bounds),
                ..
            } if !valid_decimal(&bounds.min) || !valid_decimal(&bounds.max) => {
                Err("Range bounds must be canonical decimals")
            }
            Constraint::Decimal {
                range: Some(bounds),
                ..
            } if compare_decimal(&bounds.min, &bounds.max).is_gt() => {
                Err("Range minimum must not exceed maximum")
            }
            Constraint::Enum { allowed_values }
                if !(1..=MAX_ENUM_CHOICES).contains(&allowed_values.len())
                    || allowed_values
                        .iter()
                        .any(|value| validate_article_name(value).is_err())
                    || !unique(allowed_values) =>
            {
                Err("Enum requires 1–16 distinct nonblank choices")
            }
            Constraint::MultiSelect {
                allowed_ids,
                max_selections,
            } if !(1..=MAX_ENUM_CHOICES).contains(&allowed_ids.len())
                || !allowed_ids.iter().all(|id| valid_choice_id(id))
                || !unique(allowed_ids)
                || !(1..=MAX_SELECTIONS.min(allowed_ids.len()))
                    .contains(&usize::from(*max_selections)) =>
            {
                Err("Invalid multi-select choices or selection limit")
            }
            _ => Ok(()),
        }
    }

    pub(super) fn normalize(&mut self) {
        if let Constraint::MultiSelect { allowed_ids, .. } = &mut self.constraint {
            allowed_ids.sort_unstable();
        }
    }

    pub(super) fn allows_choice(&self, id: &str) -> bool {
        matches!(&self.constraint, Constraint::MultiSelect { allowed_ids, .. }
            if allowed_ids.iter().any(|allowed| allowed == id))
    }

    pub(super) fn unit(&self) -> Option<&str> {
        match &self.constraint {
            Constraint::Decimal { unit, .. } => Some(unit),
            _ => None,
        }
    }

    // Exact catalog criteria use the nominal type and unit without applying
    // the definition bounds for writes.
    pub(super) fn compatible_nominal(&self, nominal: &Nominal) -> bool {
        match (&self.constraint, nominal) {
            (Constraint::Text {}, Nominal::Text { value }) => validate_article_name(value).is_ok(),
            (Constraint::Integer { .. }, Nominal::Integer { .. })
            | (Constraint::Boolean {}, Nominal::Boolean { .. }) => true,
            (
                Constraint::Decimal { unit, .. },
                Nominal::Decimal {
                    value,
                    unit: actual,
                },
            ) => unit == actual && valid_decimal(value),
            (Constraint::Enum { allowed_values }, Nominal::Enum { value }) => {
                allowed_values.contains(value)
            }
            (Constraint::MultiSelect { max_selections, .. }, Nominal::MultiSelect { values }) => {
                values.len() <= usize::from(*max_selections)
                    && unique(values)
                    && values.iter().all(|id| self.allows_choice(id))
            }
            _ => false,
        }
    }

    pub(super) fn compatible_interval(&self, interval: &Interval) -> bool {
        match (&self.constraint, interval) {
            (Constraint::Integer { .. }, Interval::Integer { min, max }) => match (min, max) {
                (Some(min), Some(max)) => min <= max,
                (None, None) => false,
                _ => true,
            },
            (
                Constraint::Decimal { unit, .. },
                Interval::Decimal {
                    min,
                    max,
                    unit: actual,
                },
            ) => {
                unit == actual
                    && (min.is_some() || max.is_some())
                    && min.as_deref().is_none_or(valid_decimal)
                    && max.as_deref().is_none_or(valid_decimal)
                    && match (min, max) {
                        (Some(min), Some(max)) => !compare_decimal(min, max).is_gt(),
                        _ => true,
                    }
            }
            _ => false,
        }
    }

    fn validate_nominal(&self, nominal: &Nominal) -> Result<(), SlotReason> {
        if !self.compatible_nominal(nominal) {
            return Err(SlotReason::IncompatibleValue);
        }
        let in_range = match (&self.constraint, nominal) {
            (
                Constraint::Integer {
                    range: Some(bounds),
                },
                Nominal::Integer { value },
            ) => (bounds.min..=bounds.max).contains(value),
            (
                Constraint::Decimal {
                    range: Some(bounds),
                    ..
                },
                Nominal::Decimal { value, .. },
            ) => {
                !compare_decimal(value, &bounds.min).is_lt()
                    && !compare_decimal(value, &bounds.max).is_gt()
            }
            _ => true,
        };
        if !in_range {
            return Err(SlotReason::OutsideBounds);
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Class {
    pub(super) name: String,
    #[serde(deserialize_with = "object_items")]
    attributes: Vec<Slot>,
    #[serde(
        default,
        skip_serializing,
        deserialize_with = "localization::deserialize"
    )]
    pub(super) localizations: Localizations,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Slot {
    #[serde(with = "uuid::serde::hyphenated")]
    attribute_id: Uuid,
    required: bool,
}

impl Class {
    pub(super) fn of(name: String, slots: Vec<(Uuid, bool)>) -> Self {
        Self {
            name,
            attributes: slots
                .into_iter()
                .map(|(attribute_id, required)| Slot {
                    attribute_id,
                    required,
                })
                .collect(),
            localizations: Localizations::default(),
        }
    }

    pub(super) fn attribute_ids(&self) -> impl Iterator<Item = Uuid> {
        self.attributes.iter().map(|slot| slot.attribute_id)
    }

    pub(super) fn slots(&self) -> impl Iterator<Item = (Uuid, bool)> {
        self.attributes
            .iter()
            .map(|slot| (slot.attribute_id, slot.required))
    }

    pub(super) fn validate(&self) -> Result<(), &'static str> {
        validate_article_name(&self.name)?;
        self.localizations.validate()?;
        if !(1..=MAX_ATTRIBUTES).contains(&self.attributes.len()) {
            return Err("Class requires 1–16 attributes");
        }
        let ids: BTreeSet<_> = self.attribute_ids().collect();
        if ids.len() != self.attributes.len() || ids.contains(&Uuid::nil()) {
            return Err("Invalid or duplicate attribute ID in class");
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Assignment {
    #[serde(with = "uuid::serde::hyphenated")]
    pub(super) class_id: Uuid,
    pub(super) class_revision: i32,
    #[serde(deserialize_with = "object_items")]
    pub(super) values: Vec<Value>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Value {
    #[serde(with = "uuid::serde::hyphenated")]
    pub(super) attribute_id: Uuid,
    pub(super) nominal: Nominal,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Nominal {
    Text { value: String },
    Integer { value: i32 },
    Boolean { value: bool },
    Decimal { value: String, unit: String },
    Enum { value: String },
    MultiSelect { values: Vec<String> },
}

/// As a person writes it: `400 V`.
impl std::fmt::Display for Nominal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text { value } | Self::Enum { value } => f.write_str(value),
            Self::Integer { value } => write!(f, "{value}"),
            Self::Boolean { value } => write!(f, "{value}"),
            Self::Decimal { value, unit } => write!(f, "{value} {unit}"),
            Self::MultiSelect { values } => f.write_str(&values.join(", ")),
        }
    }
}

/// One bound is enough; a missing bound leaves that side open.
#[derive(Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub(super) enum Interval {
    #[serde(rename = "integer_interval")]
    Integer { min: Option<i32>, max: Option<i32> },
    #[serde(rename = "decimal_interval")]
    Decimal {
        min: Option<String>,
        max: Option<String>,
        unit: String,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Predicate {
    Exact(Nominal),
    Interval(Interval),
}

pub(super) enum CatalogFilter {
    Criteria(Vec<(Uuid, Predicate)>),
    Contains { attribute: Uuid, choice: String },
}

#[derive(Serialize)]
pub(super) struct SlotError {
    pub(super) reason: SlotReason,
    pub(super) attribute_id: Uuid,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SlotReason {
    DuplicateAttribute,
    IncompatibleValue,
    OutsideBounds,
    RequiredMissing,
    AttributeNotInClass,
}

impl SlotReason {
    pub(super) fn detail(&self) -> &'static str {
        match self {
            Self::DuplicateAttribute => "Duplicate nominal attribute value",
            Self::IncompatibleValue => "Incompatible nominal value, type or unit",
            Self::OutsideBounds => "Nominal value is outside the definition bounds",
            Self::RequiredMissing => "Required nominal attribute is missing",
            Self::AttributeNotInClass => "Attribute does not belong to this class revision",
        }
    }

    fn at(self, attribute_id: Uuid) -> SlotError {
        SlotError {
            reason: self,
            attribute_id,
        }
    }
}

impl Assignment {
    pub(super) fn has_boolean(&self) -> bool {
        self.values
            .iter()
            .any(|value| matches!(value.nominal, Nominal::Boolean { .. }))
    }

    /// The text values, searched like a second name of the Article.
    pub(super) fn texts(&self) -> Vec<String> {
        self.values
            .iter()
            .filter_map(|value| match &value.nominal {
                Nominal::Text { value } => Some(value.clone()),
                _ => None,
            })
            .collect()
    }

    /// Every value with the attribute it belongs to, as a person writes it: `400 V`.
    pub(super) fn written(&self) -> impl Iterator<Item = (Uuid, String)> {
        self.values
            .iter()
            .map(|slot| (slot.attribute_id, slot.nominal.to_string()))
    }

    pub(super) fn has_multi_select(&self) -> bool {
        self.values
            .iter()
            .any(|value| matches!(value.nominal, Nominal::MultiSelect { .. }))
    }

    pub(super) fn normalize(&mut self) {
        for value in &mut self.values {
            if let Nominal::MultiSelect { values } = &mut value.nominal {
                values.sort_unstable();
            }
        }
    }

    pub(super) fn selections(&self) -> impl Iterator<Item = (Uuid, &str)> {
        self.values.iter().flat_map(|slot| {
            let selections: &[String] = match &slot.nominal {
                Nominal::MultiSelect { values } => values,
                _ => &[],
            };
            selections
                .iter()
                .map(move |id| (slot.attribute_id, id.as_str()))
        })
    }

    pub(super) fn validate_reference(&self) -> Result<(), &'static str> {
        if self.class_id.is_nil() || self.class_revision < 1 || self.values.len() > MAX_ATTRIBUTES {
            return Err("Invalid class reference or too many values");
        }
        Ok(())
    }

    pub(super) fn follows(&self, previous: &Self) -> bool {
        self.class_id == previous.class_id && self.class_revision >= previous.class_revision
    }

    pub(super) fn validate_values<'a>(
        &self,
        class: &Class,
        definition: impl Fn(&Uuid) -> Option<&'a Attribute>,
    ) -> Result<(), SlotError> {
        let mut values = BTreeMap::new();
        for value in &self.values {
            if values.insert(value.attribute_id, &value.nominal).is_some() {
                return Err(SlotReason::DuplicateAttribute.at(value.attribute_id));
            }
        }
        for slot in &class.attributes {
            let id = slot.attribute_id;
            match values.remove(&id) {
                Some(nominal) => definition(&id)
                    .ok_or(SlotReason::IncompatibleValue.at(id))?
                    .validate_nominal(nominal)
                    .map_err(|reason| reason.at(id))?,
                None if slot.required => return Err(SlotReason::RequiredMissing.at(id)),
                None => {}
            }
        }
        if let Some((&id, _)) = values.first_key_value() {
            return Err(SlotReason::AttributeNotInClass.at(id));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::{doc, from_document, to_document};

    #[test]
    fn multi_select_accepts_only_distinct_allowed_ids_within_the_limit() {
        let mut definition = Attribute {
            name: "Surface treatments".into(),
            constraint: Constraint::MultiSelect {
                allowed_ids: vec!["sealed".into(), "sanded".into(), "oiled".into()],
                max_selections: 2,
            },
            localizations: Localizations::default(),
        };
        assert!(definition.validate().is_ok());
        definition.normalize();
        let bson = to_document(&definition).unwrap();
        assert_eq!(
            bson.get_document("constraint").unwrap(),
            &doc! {
                "type": "multi_select",
                "allowed_ids": ["oiled", "sanded", "sealed"],
                "max_selections": 2,
            }
        );
        for (ids, accepted) in [
            (&[][..], true),
            (&["sanded", "oiled"][..], true),
            (&["oiled", "oiled"][..], false),
            (&["sealed", "sanded", "oiled"][..], false),
            (&["waxed"][..], false),
        ] {
            let nominal = Nominal::MultiSelect {
                values: ids.iter().map(|id| (*id).into()).collect(),
            };
            assert_eq!(definition.validate_nominal(&nominal).is_ok(), accepted);
        }
        assert!(!definition.compatible_nominal(&Nominal::Enum {
            value: "oiled".into(),
        }));
    }

    #[test]
    fn booleans_are_exact_nominal_values_in_json_and_bson() {
        let definition = Attribute {
            name: "Galvanized".into(),
            constraint: Constraint::Boolean {},
            localizations: Localizations::default(),
        };
        for value in [false, true] {
            let json = format!(r#"{{"type":"boolean","value":{value}}}"#);
            let nominal = serde_json::from_str::<Nominal>(&json).unwrap();
            assert!(definition.compatible_nominal(&nominal));
            assert_eq!(
                to_document(&nominal).unwrap(),
                doc! { "type": "boolean", "value": value }
            );
        }
        assert!(!definition.compatible_nominal(&Nominal::Integer { value: 0 }));
        for invalid in [r#""false""#, r#""unknown""#, "0", "1", "null"] {
            let json = format!(r#"{{"type":"boolean","value":{invalid}}}"#);
            assert!(serde_json::from_str::<Nominal>(&json).is_err(), "{json}");
        }
    }

    #[test]
    fn decimal_values_are_exact_canonical_strings_in_the_defined_unit() {
        let attribute = Attribute {
            name: "Mass".into(),
            constraint: Constraint::Decimal {
                unit: "G".into(),
                range: None,
            },
            localizations: Localizations::default(),
        };
        let accepts = |value: &str, unit: &str| {
            attribute.compatible_nominal(&Nominal::Decimal {
                value: value.into(),
                unit: unit.into(),
            })
        };
        for value in ["0", "0.000001", "999999999999999999.999999"] {
            assert!(accepts(value, "G"), "{value}");
            assert!(!accepts(value, "KG"), "{value}");
        }
        for value in ["-0", "00", "1.0", "1e2", "0.0000001", "1000000000000000000"] {
            assert!(!accepts(value, "G"), "{value}");
        }
    }

    #[test]
    fn decimal_bounds_round_trip_and_compare_at_full_precision() {
        let payload = serde_json::json!({
            "name": "Bounded decimal",
            "constraint": {
                "type": "decimal", "unit": "G",
                "range": { "min": "999999999999999999.999997", "max": "999999999999999999.999998" }
            }
        });
        let Object(attribute) =
            serde_json::from_value::<Object<Attribute>>(payload.clone()).unwrap();
        assert!(attribute.validate().is_ok());
        let stored: Attribute = from_document(to_document(&attribute).unwrap()).unwrap();
        for (value, accepted) in [
            ("999999999999999999.999996", false),
            ("999999999999999999.999997", true),
            ("999999999999999999.999998", true),
            ("999999999999999999.999999", false),
        ] {
            let nominal = Nominal::Decimal {
                value: value.into(),
                unit: "G".into(),
            };
            assert_eq!(
                stored.validate_nominal(&nominal).is_ok(),
                accepted,
                "{value}"
            );
            assert!(stored.compatible_nominal(&nominal));
        }
        assert_eq!(serde_json::to_value(stored).unwrap(), payload);
    }

    #[test]
    fn numeric_bounds_allow_equal_endpoints_and_order_by_numeric_magnitude() {
        let equal = Attribute {
            name: "Single integer".into(),
            constraint: Constraint::Integer {
                range: Some(Bounds {
                    min: i32::MIN,
                    max: i32::MIN,
                }),
            },
            localizations: Localizations::default(),
        };
        assert!(equal.validate().is_ok());
        assert!(
            equal
                .validate_nominal(&Nominal::Integer { value: i32::MIN })
                .is_ok()
        );
        assert!(
            equal
                .validate_nominal(&Nominal::Integer {
                    value: i32::MIN + 1
                })
                .is_err()
        );
        assert!(compare_decimal("9.9", "10").is_lt());
        assert!(compare_decimal("1.1", "1.100001").is_lt());
        assert!(compare_decimal("1.01", "1.1").is_lt());
        assert!(compare_decimal("0", "0").is_eq());
    }

    #[test]
    fn definitions_reject_positional_unknown_and_duplicate_fields() {
        for payload in [
            r#"["Thread",{"type":"text"}]"#,
            r#"{"name":"Thread","constraint":{"type":"text","unit":"G"}}"#,
            r#"{"name":"Thread","name":"Other","constraint":{"type":"text"}}"#,
        ] {
            assert!(
                serde_json::from_str::<Object<Attribute>>(payload).is_err(),
                "{payload}"
            );
        }
    }
}
