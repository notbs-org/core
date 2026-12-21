//! EUR amounts and unit prices on the wire: text with two decimals.
use nabs_values::Money;
use procurement::values;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::fmt;

const MAX_UNIT_CENTS: u64 = 999_999_999; // Same EUR unit price cap as Sales.

/// A nonnegative EUR amount. The v1 terms wire carries it as text with two decimals.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Eur(Money);

impl Eur {
    fn parse(value: &str) -> Option<Self> {
        values::eur(value).and_then(Self::bounded)
    }

    /// Amounts are kept below `u64::MAX` cents; larger amounts are rejected.
    fn bounded(money: Money) -> Option<Self> {
        u64::try_from(money.minor_units()).ok().map(|_| Self(money))
    }

    fn as_u64(self) -> u64 {
        // `bounded` admits only amounts whose minor units fit.
        u64::try_from(self.0.minor_units()).unwrap_or(u64::MAX)
    }
}

impl fmt::Display for Eur {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0.amount())
    }
}

impl Serialize for Eur {
    fn serialize<S: Serializer>(&self, output: S) -> Result<S::Ok, S::Error> {
        output.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Eur {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(input)?)
            .ok_or_else(|| de::Error::custom("expected canonical EUR cents"))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub(super) struct UnitPrice(pub(super) Eur);

impl<'de> Deserialize<'de> for UnitPrice {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let cents = Eur::deserialize(input)?;
        (cents.as_u64() <= MAX_UNIT_CENTS)
            .then_some(Self(cents))
            .ok_or_else(|| de::Error::custom("EUR unit price exceeds limit"))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) enum Currency {
    #[serde(rename = "EUR")]
    Eur,
}
