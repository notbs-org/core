//! Exact values (ADR 0009) as Procurement uses them.
//!
//! Quantities, prices and amounts are `nabs-values` types. The unit that whole-piece lines
//! are counted in is configuration ([`COUNT_UNIT_VAR`], default `EA`), not a literal. The v1
//! wire still carries counts as `unit` plus `pieces` text; [`whole_count`] is the one reader
//! of that text.

use nabs_values::{
    Currency, Decimal, Money, Quantity, Rounding, UnitCode, UnitPrice, ValueContext, ValueError,
    line_net,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::sync::OnceLock;

/// Names the unit whole-piece lines are counted in.
pub const COUNT_UNIT_VAR: &str = "PROCUREMENT_COUNT_UNIT";
const DEFAULT_COUNT_UNIT: &str = "EA";

static COUNT_UNIT: OnceLock<Box<str>> = OnceLock::new();

/// Reads [`COUNT_UNIT_VAR`] once at startup and fails on an invalid unit code.
pub fn configure() -> Result<(), String> {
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

/// The configured unit of whole-piece lines.
pub fn count_unit() -> &'static str {
    COUNT_UNIT.get().map_or(DEFAULT_COUNT_UNIT, |unit| unit)
}

/// The configured count unit on the v1 wire: `"unit": "EA"` with the default setting.
/// Any other unit is rejected when reading.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CountUnit;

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

/// The currencies Procurement prices supplier quotes in.
const QUOTE_CURRENCIES: [Currency; 5] = [
    Currency::EUR,
    Currency::USD,
    Currency::CHF,
    Currency::GBP,
    Currency::CNY,
];

pub fn quote_currencies() -> Result<ValueContext, ValueError> {
    QUOTE_CURRENCIES
        .into_iter()
        .try_fold(ValueContext::new(), ValueContext::with_currency)
}

/// Reads canonical whole-count text (`"1"` .. `max`) of the v1 wire.
pub fn whole_count(text: &str, max: u64) -> Option<u64> {
    let value: Decimal = text.parse().ok()?;
    let count = u64::try_from(value.units()).ok()?;
    (value.scale() == 0 && (1..=max).contains(&count)).then_some(count)
}

/// A whole count in the configured unit.
pub fn count(pieces: u64) -> Result<Quantity, ValueError> {
    let units = i128::from(pieces);
    Ok(Quantity::new(
        Decimal::new(units, 0)?,
        count_unit().parse()?,
    ))
}

/// Canonical nonnegative EUR text with exactly two decimals, as the v1 terms wire uses.
pub fn eur(text: &str) -> Option<Money> {
    Money::parse(text, "EUR")
        .ok()
        .filter(|money| money.currency() == Currency::EUR && money.minor_units() >= 0)
}

/// `pieces × price` for a price per one counted unit, exact and rounded once.
pub fn eur_line(price: &Money, pieces: u64) -> Result<Money, ValueError> {
    let amount = Decimal::new(price.minor_units(), 2)?;
    let price = UnitPrice::new(amount, price.currency(), count(1)?)?;
    line_net(&count(pieces)?, &price, Rounding::COMMERCIAL)
}

/// Both values in units of their common scale. Values of at most 24 digits fit.
fn aligned(a: &Decimal, b: &Decimal) -> Option<(i128, i128)> {
    let scale = a.scale().max(b.scale());
    let at = |value: &Decimal| {
        10i128
            .checked_pow(u32::from(scale - value.scale()))?
            .checked_mul(value.units())
    };
    Some((at(a)?, at(b)?))
}

/// Whether `value` is a whole multiple of the positive `step`.
pub fn is_multiple_of(value: &Decimal, step: &Decimal) -> bool {
    step.is_positive() && aligned(value, step).is_some_and(|(value, step)| value % step == 0)
}

/// The exact product, or `None` if it does not fit six fractional and 18 integer digits.
pub fn times(value: &Decimal, factor: &Decimal) -> Option<Decimal> {
    let units = value.units().checked_mul(factor.units())?;
    Decimal::new(units, value.scale() + factor.scale()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_unit_is_configured_and_validated() {
        assert_eq!(count_unit(), "EA");
        assert_eq!(count_unit_setting(None).unwrap().as_ref(), "EA");
        assert_eq!(count_unit_setting(Some("")).unwrap().as_ref(), "EA");
        assert_eq!(count_unit_setting(Some("PCE")).unwrap().as_ref(), "PCE");
        for invalid in ["ea", "E A", "1EA", "ABCDEFGHIJKLMNOPQ"] {
            assert!(count_unit_setting(Some(invalid)).is_err(), "{invalid}");
        }
    }

    #[test]
    fn whole_counts_are_canonical_and_bounded() {
        assert_eq!(whole_count("1", 10), Some(1));
        assert_eq!(whole_count("10", 10), Some(10));
        for invalid in ["0", "11", "01", "1.0", "1.5", "-1", "+1", " 1", "1e1", ""] {
            assert_eq!(whole_count(invalid, 10), None, "{invalid}");
        }
    }

    #[test]
    fn quantity_arithmetic_is_exact() {
        let d = |text: &str| text.parse::<Decimal>().unwrap();
        assert!(is_multiple_of(&d("0.125"), &d("0.005")));
        assert!(!is_multiple_of(&d("0.127"), &d("0.005")));
        assert!(!is_multiple_of(&d("1"), &d("0")));
        assert_eq!(times(&d("0.5"), &d("12")), Some(d("6")));
        assert_eq!(times(&d("0.0001"), &d("0.001")), None);
        assert_eq!(times(&d("999999999999999999.999999"), &d("2")), None);
    }

    #[test]
    fn eur_lines_are_exact() {
        let price = eur("9999999.99").unwrap();
        assert_eq!(
            eur_line(&price, 1_000_000).unwrap().amount(),
            "9999999990000.00"
        );
        for invalid in ["1", "1.1", "1.234", "-1.23", "001.23", "1.23 "] {
            assert!(eur(invalid).is_none(), "{invalid}");
        }
    }
}
