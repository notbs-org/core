//! Stock is counted in whole steps, so that no rounding can lose any of it. An article counted
//! in pieces has steps of one piece; one that is measured, in metres or kilograms, has steps of
//! a thousandth of its unit. A step count means nothing without its unit: both are kept
//! together and only this crate turns one into the other.
use nabs_values::{Decimal, Quantity};

/// The most of one article that one line may name, in its unit.
pub const MAX_QUANTITY: i32 = 1_000_000;
const DECIMALS: u8 = 3;

/// Steps in one unit. `whole` is the unit pieces are counted in.
#[must_use]
pub fn per_unit(unit: &str, whole: &str) -> i32 {
    if unit == whole { 1 } else { 1_000 }
}

/// The most steps one line may name.
#[must_use]
pub fn limit(unit: &str, whole: &str) -> i32 {
    MAX_QUANTITY * per_unit(unit, whole)
}

/// The steps of a quantity that is not negative, or `None` when it falls between two steps or
/// is more than one line may name.
#[must_use]
pub fn from_quantity(quantity: &Quantity, whole: &str) -> Option<i32> {
    i32::try_from(total(quantity, whole)?)
        .ok()
        .filter(|steps| *steps <= limit(quantity.unit.as_str(), whole))
}

/// The steps of a sum over many lines, which may be more than one line may name. `None` when it
/// is negative or falls between two steps.
#[must_use]
pub fn total(quantity: &Quantity, whole: &str) -> Option<i64> {
    let decimals = if per_unit(quantity.unit.as_str(), whole) == 1 {
        0
    } else {
        DECIMALS
    };
    let missing = decimals.checked_sub(quantity.value.scale())?;
    let steps = quantity
        .value
        .units()
        .checked_mul(10_i128.pow(u32::from(missing)))?;
    i64::try_from(steps).ok().filter(|steps| *steps >= 0)
}

/// The canonical value of a number of steps: 2350 steps of metres are `2.35`.
#[must_use]
pub fn value(steps: i64, unit: &str, whole: &str) -> Option<Decimal> {
    let mut units = i128::from(steps);
    let mut scale = if per_unit(unit, whole) == 1 {
        0
    } else {
        DECIMALS
    };
    while scale > 0 && units % 10 == 0 {
        units /= 10;
        scale -= 1;
    }
    Decimal::new(units, scale).ok()
}

#[must_use]
pub fn to_quantity(steps: i64, unit: &str, whole: &str) -> Option<Quantity> {
    Some(Quantity::new(
        value(steps, unit, whole)?,
        unit.parse().ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(value: &str, unit: &str) -> Option<i32> {
        from_quantity(&Quantity::parse(value, unit).unwrap(), "EA")
    }

    #[test]
    fn pieces_are_whole_and_measures_have_thousandths() {
        assert_eq!(steps("4", "EA"), Some(4));
        assert_eq!(steps("1.5", "EA"), None);
        assert_eq!(steps("2.35", "M"), Some(2_350));
        assert_eq!(steps("0.001", "KG"), Some(1));
        assert_eq!(steps("0.0001", "KG"), None);
        assert_eq!(steps("0", "M"), Some(0));
        assert_eq!(steps("1000000", "M"), Some(1_000_000_000));
        assert_eq!(steps("1000001", "M"), None);
        assert_eq!(steps("1000001", "EA"), None);
        let sum = |value, unit| total(&Quantity::parse(value, unit).unwrap(), "EA");
        assert_eq!(sum("4000000.5", "M"), Some(4_000_000_500));
        assert_eq!((sum("1.5", "EA"), sum("-1", "EA")), (None, None));
    }

    #[test]
    fn steps_come_back_as_the_same_quantity() {
        for (value, unit) in [
            ("4", "EA"),
            ("100", "EA"),
            ("2.35", "M"),
            ("100", "M"),
            ("0.001", "KG"),
        ] {
            let quantity = Quantity::parse(value, unit).unwrap();
            let steps = from_quantity(&quantity, "EA").unwrap();
            assert_eq!(to_quantity(steps.into(), unit, "EA"), Some(quantity));
        }
        assert_eq!(value(-2_350, "M", "EA").unwrap().to_string(), "-2.35");
        assert_eq!(value(0, "M", "EA").unwrap().to_string(), "0");
    }
}
