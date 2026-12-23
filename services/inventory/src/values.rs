//! Exact values (ADR 0009) as Inventory uses them.
//!
//! Quantities are `nabs-values` types. The unit whole-piece stock is counted in is
//! configuration ([`COUNT_UNIT_VAR`], default `EA`), not a literal. Whole-piece stock and the
//! v1 Sales and receipt wire still carry counts as integers or `pieces` text; [`whole_count`]
//! is the one reader of that text and [`StockQuantity`] the one bridge between exact
//! quantities and stored micro-unit pools.

use nabs_values::{Decimal, Quantity, UnitCode, ValueError};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::sync::OnceLock;

/// Names the unit whole-piece stock is counted in.
pub(crate) const COUNT_UNIT_VAR: &str = "INVENTORY_COUNT_UNIT";
const DEFAULT_COUNT_UNIT: &str = "EA";

static COUNT_UNIT: OnceLock<Box<str>> = OnceLock::new();

/// Reads [`COUNT_UNIT_VAR`] once at startup and fails on an invalid unit code.
pub(crate) fn configure() -> Result<(), String> {
    let configured = std::env::var(COUNT_UNIT_VAR).ok();
    let unit = count_unit_setting(configured.as_deref())
        .map_err(|_| format!("Invalid {COUNT_UNIT_VAR}"))?;
    if COUNT_UNIT.get_or_init(|| unit.clone()) != &unit {
        return Err(format!("{COUNT_UNIT_VAR} changed after start"));
    }
    Ok(())
}

fn count_unit_setting(value: Option<&str>) -> Result<Box<str>, ValueError> {
    let unit: UnitCode = value
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_COUNT_UNIT)
        .parse()?;
    Ok(unit.as_str().into())
}

/// The configured unit of whole-piece stock.
pub(crate) fn count_unit() -> &'static str {
    COUNT_UNIT.get().map_or(DEFAULT_COUNT_UNIT, |unit| unit)
}

/// The configured count unit on the wire: `"unit": "EA"` with the default setting.
/// Any other unit is rejected when reading.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CountUnit;

impl Serialize for CountUnit {
    fn serialize<S: Serializer>(&self, output: S) -> Result<S::Ok, S::Error> {
        output.serialize_str(count_unit())
    }
}

impl<'de> Deserialize<'de> for CountUnit {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let unit = String::deserialize(input)?;
        (unit == count_unit())
            .then_some(Self)
            .ok_or_else(|| de::Error::custom("unsupported unit"))
    }
}

/// Reads canonical whole-count text (`"1"` .. `max`).
pub(crate) fn whole_count(text: &str, max: i32) -> Option<i32> {
    let value: Decimal = text.parse().ok()?;
    let count = i32::try_from(value.units()).ok()?;
    (value.scale() == 0 && (1..=max).contains(&count)).then_some(count)
}

/// Like [`whole_count`], and also accepts `"0"`.
pub(crate) fn count_or_zero(text: &str, max: i32) -> Option<i32> {
    if text == "0" {
        return Some(0);
    }
    whole_count(text, max)
}

/// The count of a quantity in the configured unit, if it is whole and in `1..=max`.
pub(crate) fn counted(quantity: &Quantity, max: i32) -> Option<i32> {
    (quantity.unit.as_str() == count_unit())
        .then(|| whole_count(&quantity.value.to_string(), max))
        .flatten()
}

/// Pools stay below 10^18 units, the integer range of `nabs-values`.
pub(crate) const STOCK_LIMIT: u128 = 10_u128.pow(24);

/// Exact stock arithmetic over [`Quantity`] in micro-units. Negative values have none.
pub(crate) trait StockQuantity: Sized {
    fn from_micros(micros: u128, unit: &str) -> Option<Self>;
    fn microunits(&self) -> Option<u128>;

    fn positive_microunits(&self) -> Option<u128> {
        self.microunits().filter(|value| *value != 0)
    }

    /// The value in micro-units if it is a whole multiple of `increment` in the same unit.
    fn on_increment(&self, increment: &Self) -> Option<u128>;
}

impl StockQuantity for Quantity {
    fn from_micros(micros: u128, unit: &str) -> Option<Self> {
        if micros >= STOCK_LIMIT {
            return None;
        }
        let units = i128::try_from(micros).ok()?;
        Some(Self::new(Decimal::new(units, 6).ok()?, unit.parse().ok()?))
    }

    fn microunits(&self) -> Option<u128> {
        let units = u128::try_from(self.value.units()).ok()?;
        let scale = 6u32.checked_sub(u32::from(self.value.scale()))?;
        units.checked_mul(10u128.pow(scale))
    }

    fn on_increment(&self, increment: &Self) -> Option<u128> {
        if self.unit != increment.unit {
            return None;
        }
        let value = self.microunits()?;
        value
            .is_multiple_of(increment.positive_microunits()?)
            .then_some(value)
    }
}

/// The day something happened that is booked later: a canonical date, today (UTC) at the latest.
pub(crate) fn past_day(value: &str) -> Result<time::Date, axum::http::StatusCode> {
    time::Date::parse(value, &time::format_description::well_known::Iso8601::DATE)
        .ok()
        .filter(|day| day.to_string() == value && *day <= time::OffsetDateTime::now_utc().date())
        .ok_or(axum::http::StatusCode::BAD_REQUEST)
}

/// The time a movement is kept with: now, or noon (UTC) of the earlier day it happened.
pub(crate) fn happened_at(day: Option<time::Date>) -> mongodb::bson::DateTime {
    match day {
        Some(day) if day < time::OffsetDateTime::now_utc().date() => {
            let noon = day.midnight().assume_utc() + time::Duration::hours(12);
            mongodb::bson::DateTime::from_millis(noon.unix_timestamp() * 1000)
        }
        _ => mongodb::bson::DateTime::now(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_movement_booked_later_keeps_its_day() {
        let day = past_day("2026-02-28").unwrap();
        assert_eq!(
            happened_at(Some(day)).try_to_rfc3339_string().unwrap(),
            "2026-02-28T12:00:00Z"
        );
        for invalid in ["2026-02-30", "28.02.2026", "9000-01-01"] {
            assert!(past_day(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn count_unit_is_configured_and_validated() {
        assert_eq!(count_unit(), "EA");
        assert_eq!(count_unit_setting(None).unwrap().as_ref(), "EA");
        assert_eq!(count_unit_setting(Some("PCE")).unwrap().as_ref(), "PCE");
        for invalid in ["ea", "E A", "1EA"] {
            assert!(count_unit_setting(Some(invalid)).is_err(), "{invalid}");
        }
        assert_eq!(serde_json::to_value(CountUnit).unwrap(), "EA");
        assert!(serde_json::from_value::<CountUnit>("KG".into()).is_err());
    }

    #[test]
    fn whole_counts_are_canonical_and_bounded() {
        assert_eq!(whole_count("1000", 1000), Some(1000));
        for invalid in ["0", "1001", "01", "1.0", "1.5", "-1", "+1", " 1", ""] {
            assert_eq!(whole_count(invalid, 1000), None, "{invalid}");
        }
        assert_eq!(count_or_zero("0", 10), Some(0));
        let each = |value| Quantity::parse(value, "EA").unwrap();
        assert_eq!(counted(&each("10"), 1000), Some(10));
        assert_eq!(counted(&each("1.5"), 1000), None);
        assert_eq!(counted(&Quantity::parse("10", "KG").unwrap(), 1000), None);
    }

    #[test]
    fn stock_pools_round_trip_micro_units() {
        let kg = |value| Quantity::parse(value, "KG").unwrap();
        assert_eq!(kg("1.25").microunits(), Some(1_250_000));
        assert_eq!(Quantity::from_micros(1_250_000, "KG"), Some(kg("1.25")));
        assert_eq!(Quantity::from_micros(0, "KG"), Some(kg("0")));
        assert_eq!(Quantity::from_micros(STOCK_LIMIT, "KG"), None);
        assert_eq!(
            Quantity::from_micros(STOCK_LIMIT - 1, "KG")
                .unwrap()
                .value
                .to_string(),
            "999999999999999999.999999"
        );
        assert_eq!(kg("-1").microunits(), None);
        assert_eq!(kg("0.125").on_increment(&kg("0.005")), Some(125_000));
        assert_eq!(kg("0.127").on_increment(&kg("0.005")), None);
        assert_eq!(
            kg("1").on_increment(&Quantity::parse("1", "EA").unwrap()),
            None
        );
    }
}
