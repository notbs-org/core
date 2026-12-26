//! Exact arithmetic and calendar math for the model: it says what to calculate, this module
//! calculates. The result is evidence like any other result.
use super::super::working_time::date;
use serde_json::{Value, json};
use time::{Date, Duration, Weekday};

/// Digits after the point of a result that does not end sooner.
const PLACES: u32 = 4;
const MOST_CHARS: usize = 400;

/// A fraction in lowest terms, its denominator positive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Exact(i128, i128);

impl Exact {
    fn new(top: i128, bottom: i128) -> Option<Self> {
        let (mut a, mut b) = (top.checked_abs()?, bottom.checked_abs()?);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let divisor = if bottom < 0 { -a } else { a };
        (bottom != 0).then(|| Self(top / divisor, bottom / divisor))
    }

    fn plus(self, other: Self) -> Option<Self> {
        Self::new(
            self.0
                .checked_mul(other.1)?
                .checked_add(other.0.checked_mul(self.1)?)?,
            self.1.checked_mul(other.1)?,
        )
    }

    fn times(self, other: Self) -> Option<Self> {
        Self::new(self.0.checked_mul(other.0)?, self.1.checked_mul(other.1)?)
    }

    /// Rounded half away from zero to `places`, without needless zeros.
    fn rounded(self, places: u32) -> Option<String> {
        let scale = 10_i128.pow(places);
        let doubled = self.0.checked_abs()?.checked_mul(scale)?.checked_mul(2)?;
        let units = doubled.checked_add(self.1)? / self.1.checked_mul(2)?;
        let sign = if self.0 < 0 && units != 0 { "-" } else { "" };
        let text = format!(
            "{sign}{}.{:0>width$}",
            units / scale,
            units % scale,
            width = places as usize
        );
        Some(text.trim_end_matches('0').trim_end_matches('.').to_owned())
    }
}

/// `expression` in plain notation: numbers with a decimal point, `+ - * /`, brackets and `%`.
pub(super) fn calculate(expression: &str) -> Result<Value, &'static str> {
    const WRONG: &str = "Not a calculation. Write numbers with a decimal point and without \
                         thousands separators, then + - * / ( ) and %, for example \
                         (2 * 1234.50 + 80) * 1.19";
    if expression.len() > MOST_CHARS {
        return Err(WRONG);
    }
    let mut rest = Rest {
        text: expression.as_bytes(),
        depth: 0,
    };
    let result = rest.sum().filter(|_| rest.next().is_none()).ok_or(WRONG)?;
    Ok(json!({
        "expression": expression,
        "result": result.rounded(PLACES).ok_or(WRONG)?,
        "rounded_to_cents": result.rounded(2).ok_or(WRONG)?,
    }))
}

struct Rest<'a> {
    text: &'a [u8],
    depth: u8,
}

impl Rest<'_> {
    fn next(&mut self) -> Option<u8> {
        self.text = self.text.trim_ascii_start();
        self.text.first().copied()
    }

    fn take(&mut self, wanted: u8) -> bool {
        let found = self.next() == Some(wanted);
        if found {
            self.text = &self.text[1..];
        }
        found
    }

    fn sum(&mut self) -> Option<Exact> {
        let mut sum = self.product()?;
        loop {
            if self.take(b'+') {
                sum = sum.plus(self.product()?)?;
            } else if self.take(b'-') {
                sum = sum.plus(self.product()?.times(Exact(-1, 1))?)?;
            } else {
                return Some(sum);
            }
        }
    }

    fn product(&mut self) -> Option<Exact> {
        let mut product = self.factor()?;
        loop {
            if self.take(b'*') {
                product = product.times(self.factor()?)?;
            } else if self.take(b'/') {
                let by = self.factor()?;
                product = product.times(Exact::new(by.1, by.0)?)?;
            } else {
                return Some(product);
            }
        }
    }

    fn factor(&mut self) -> Option<Exact> {
        self.depth += 1;
        if self.depth > 32 {
            return None;
        }
        let value = if self.take(b'-') {
            self.factor()?.times(Exact(-1, 1))?
        } else if self.take(b'(') {
            let value = self.sum()?;
            self.take(b')').then_some(value)?
        } else {
            self.number()?
        };
        self.depth -= 1;
        if self.take(b'%') {
            return value.times(Exact(1, 100));
        }
        Some(value)
    }

    fn number(&mut self) -> Option<Exact> {
        self.next()?;
        let end = self
            .text
            .iter()
            .position(|byte| !byte.is_ascii_digit() && *byte != b'.')
            .unwrap_or(self.text.len());
        let (number, rest) = self.text.split_at(end);
        self.text = rest;
        let number = std::str::from_utf8(number).ok()?;
        let (whole, part) = number.split_once('.').unwrap_or((number, ""));
        if whole.is_empty() || part.len() > 9 {
            return None;
        }
        // A second point is no digit and fails here.
        Exact::new(
            format!("{whole}{part}").parse().ok()?,
            10_i128.pow(u32::try_from(part.len()).ok()?),
        )
    }
}

/// The days from one date to another, or the date some days later.
pub(super) fn days(
    from: &str,
    to: Option<&str>,
    count: Option<i64>,
) -> Result<Value, &'static str> {
    const WRONG: &str = "Give from as YYYY-MM-DD and either to as YYYY-MM-DD or days as a whole \
                         number";
    let start = date(from).ok_or(WRONG)?;
    let (end, days) = match (to, count) {
        (Some(to), None) => {
            let end = date(to).ok_or(WRONG)?;
            (end, (end - start).whole_days())
        }
        (None, Some(days)) if days.abs() <= 36_500 => {
            (start.checked_add(Duration::days(days)).ok_or(WRONG)?, days)
        }
        _ => return Err(WRONG),
    };
    Ok(json!({
        "from": start.to_string(), "from_weekday": start.weekday().to_string(),
        "to": end.to_string(), "to_weekday": end.weekday().to_string(),
        "days": days, "working_days": working_days(start, end),
    }))
}

/// Mondays to Fridays after the earlier day up to and including the later one; public holidays
/// are not known here.
fn working_days(start: Date, end: Date) -> i64 {
    let (from, to) = if start <= end {
        (start, end)
    } else {
        (end, start)
    };
    let total = (to - from).whole_days();
    let mut count = total / 7 * 5;
    let mut day = to;
    for _ in 0..total % 7 {
        if !matches!(day.weekday(), Weekday::Saturday | Weekday::Sunday) {
            count += 1;
        }
        day = day.previous_day().unwrap_or(day);
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calculations_are_exact_and_nonsense_is_refused() {
        let result = |text: &str| calculate(text).map(|value| value["result"].clone());
        assert_eq!(result("(2 * 1234.50 + 80) * 1.19").unwrap(), "3033.31");
        assert_eq!(result("0.1 + 0.2").unwrap(), "0.3");
        assert_eq!(result("10 / 3").unwrap(), "3.3333");
        assert_eq!(result("200 * 12.5%").unwrap(), "25");
        assert_eq!(result("-(3 - 5) * 2").unwrap(), "4");
        assert_eq!(result("2 - 2.005").unwrap(), "-0.005");
        assert_eq!(calculate("2 - 2.005").unwrap()["rounded_to_cents"], "-0.01");
        for wrong in ["", "1,5 + 2", "1 / 0", "2 +", "1.2.3", "(1", "abc", "1 2"] {
            assert!(calculate(wrong).is_err(), "{wrong}");
        }
        assert!(calculate(&"(".repeat(300)).is_err());
    }

    #[test]
    fn days_between_dates_and_after_a_date() {
        let between = days("2026-12-24", Some("2027-01-04"), None).unwrap();
        assert_eq!(between["days"], 11);
        assert_eq!(between["working_days"], 7);
        assert_eq!(between["to_weekday"], "Monday");
        assert_eq!(
            days("2026-12-24", None, Some(-24)).unwrap()["to"],
            "2026-11-30"
        );
        assert!(days("24.12.2026", None, Some(1)).is_err());
        assert!(days("2026-12-24", None, None).is_err());
    }
}
