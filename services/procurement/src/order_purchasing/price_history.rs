//! What an article cost over time, from the purchase orders sent to suppliers.
//!
//! One fixed rule: every line of an issued order is a purchase at its agreed price (the changed
//! price once the buyer accepted one), brought to one piece, or one unit of a measured article,
//! so a price per 100 compares with a price per piece. The latest purchase is the current price, and it is low, normal or high
//! against the median of the purchases in the period. Different currencies are never compared:
//! the latest purchase's currency counts and the others are named. Computing it writes nothing.
use super::ArticleVersion;
use crate::partners::Supplier;
use jiff::{Span, ToSpan, civil::Date};
use nabs_values::{Currency, Decimal, Quantity, UnitCode, UnitPrice, ValueError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

/// More than this many tenths of a percent off the median, a price is low or high.
const NOTABLE_TENTHS: i128 = 100;
/// A single purchase shows no trend.
const MIN_PURCHASES: usize = 2;
/// Prices are compared in millionths, the smallest step a price can have.
const SCALE: u8 = 6;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum Period {
    #[serde(rename = "1w")]
    Week,
    #[serde(rename = "1m")]
    Month,
    #[serde(rename = "3m")]
    Quarter,
    #[default]
    #[serde(rename = "6m")]
    HalfYear,
    #[serde(rename = "1y")]
    Year,
}

impl Period {
    const ALL: [Self; 5] = [
        Self::Week,
        Self::Month,
        Self::Quarter,
        Self::HalfYear,
        Self::Year,
    ];

    fn span(self) -> Span {
        match self {
            Self::Week => 1.week(),
            Self::Month => 1.month(),
            Self::Quarter => 3.months(),
            Self::HalfYear => 6.months(),
            Self::Year => 1.year(),
        }
    }

    /// The first day of the period that ends today.
    fn from(self, today: Date) -> Result<Date, ValueError> {
        today
            .checked_sub(self.span())
            .map_err(|_| ValueError::Overflow)
    }
}

/// One purchase order line of the article; the price is per one of its unit.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Purchase {
    #[serde(skip)]
    pub issued_on: Date,
    pub issued_at: String,
    pub purchase_order_id: Uuid,
    pub purchase_order_number: String,
    pub supplier: Supplier,
    pub unit_price: UnitPrice,
    pub article_version: Option<ArticleVersion>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Level {
    Low,
    Normal,
    High,
}

/// The current price against the purchases in the period.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Trend {
    pub level: Level,
    /// How far the current price is from the median, in percent with one decimal.
    pub deviation_percent: Decimal,
    pub low: UnitPrice,
    pub median: UnitPrice,
    pub high: UnitPrice,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct PriceHistory {
    pub sku: String,
    pub period: Period,
    pub from: String,
    pub today: String,
    /// The latest purchase, also when it is older than the period.
    pub current: Option<Purchase>,
    pub trend: Option<Trend>,
    /// The purchases in the period, oldest first.
    pub points: Vec<Purchase>,
    /// The periods with enough purchases for a trend.
    pub periods: Vec<Period>,
    /// Every supplier the article was bought from, whichever one is asked for.
    pub suppliers: Vec<Supplier>,
    /// Currencies of further purchases in the period, which are not compared.
    pub other_currencies: BTreeSet<Currency>,
    /// The period has more purchases than one answer reads.
    pub truncated: bool,
}

/// The question a reader asks about one article.
pub(crate) struct Asked {
    pub sku: String,
    pub period: Period,
    pub supplier_id: Option<Uuid>,
}

/// `n / d` rounded half-up, ties away from zero; `d` is positive.
fn rounded(n: i128, d: i128) -> i128 {
    let half = if n < 0 { -d / 2 } else { d / 2 };
    (n + half) / d
}

fn millionths(value: &Decimal) -> i128 {
    value.units() * 10_i128.pow(u32::from(SCALE - value.scale()))
}

fn price(millionths: i128, currency: Currency, unit: &UnitCode) -> Result<UnitPrice, ValueError> {
    UnitPrice::new(
        Decimal::new(millionths, SCALE)?,
        currency,
        Quantity::new(Decimal::new(1, 0)?, unit.clone()),
    )
}

/// The agreed price brought to one piece, or one of the unit it is for, rounded once to the smallest step a price can have.
pub(crate) fn per_piece(agreed: &UnitPrice) -> Result<UnitPrice, ValueError> {
    let Quantity { value: per, unit } = &agreed.per;
    if !per.is_positive() {
        return Err(ValueError::Syntax("price basis"));
    }
    // At most 24 digits each, so the product with the scale of `per` fits.
    let amount = millionths(&agreed.amount) * 10_i128.pow(u32::from(per.scale()));
    price(rounded(amount, per.units()), agreed.currency, unit)
}

/// None with too few purchases, or when the median is zero and nothing compares with it.
fn trend(current: &UnitPrice, points: &[Purchase]) -> Result<Option<Trend>, ValueError> {
    let mut prices: Vec<i128> = points
        .iter()
        .map(|purchase| millionths(&purchase.unit_price.amount))
        .collect();
    prices.sort_unstable();
    let (Some(&low), Some(&high)) = (prices.first(), prices.last()) else {
        return Ok(None);
    };
    let middle = prices.len() / 2;
    let median = if prices.len() % 2 == 1 {
        prices[middle]
    } else {
        rounded(prices[middle - 1] + prices[middle], 2)
    };
    if prices.len() < MIN_PURCHASES || median <= 0 {
        return Ok(None);
    }
    let tenths = rounded((millionths(&current.amount) - median) * 1000, median);
    let level = if tenths < -NOTABLE_TENTHS {
        Level::Low
    } else if tenths > NOTABLE_TENTHS {
        Level::High
    } else {
        Level::Normal
    };
    Ok(Some(Trend {
        level,
        deviation_percent: Decimal::new(tenths, 1)?,
        low: price(low, current.currency, &current.per.unit)?,
        median: price(median, current.currency, &current.per.unit)?,
        high: price(high, current.currency, &current.per.unit)?,
    }))
}

/// `purchases` are the article's latest ones, newest first; `more` says older ones exist.
pub(crate) fn price_history(
    mut purchases: Vec<Purchase>,
    more: bool,
    asked: Asked,
    today: Date,
) -> Result<PriceHistory, ValueError> {
    let from = asked.period.from(today)?;
    let truncated = more
        && purchases
            .last()
            .is_some_and(|oldest| oldest.issued_on >= from);
    let mut suppliers: Vec<Supplier> = Vec::new();
    for Purchase { supplier, .. } in &purchases {
        if suppliers.iter().all(|known| known.id != supplier.id) {
            suppliers.push(supplier.clone());
        }
    }
    suppliers.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    if let Some(supplier_id) = asked.supplier_id {
        purchases.retain(|purchase| purchase.supplier.id == supplier_id);
    }
    let current = purchases.first().cloned();
    // The article may have been counted in another unit once; those prices do not compare.
    if let Some(latest) = &current {
        purchases.retain(|purchase| purchase.unit_price.per.unit == latest.unit_price.per.unit);
    }
    let currency = current.as_ref().map(|latest| latest.unit_price.currency);
    let (mut points, others): (Vec<Purchase>, Vec<Purchase>) = purchases
        .into_iter()
        .partition(|purchase| Some(purchase.unit_price.currency) == currency);
    let mut periods = Vec::new();
    for period in Period::ALL {
        let from = period.from(today)?;
        if points.iter().filter(|p| p.issued_on >= from).count() >= MIN_PURCHASES {
            periods.push(period);
        }
    }
    points.retain(|purchase| purchase.issued_on >= from);
    points.reverse();
    let trend = match &current {
        Some(latest) => trend(&latest.unit_price, &points)?,
        None => None,
    };
    Ok(PriceHistory {
        sku: asked.sku,
        period: asked.period,
        from: from.to_string(),
        today: today.to_string(),
        current,
        trend,
        points,
        periods,
        suppliers,
        other_currencies: others
            .iter()
            .filter(|purchase| purchase.issued_on >= from)
            .map(|purchase| purchase.unit_price.currency)
            .collect(),
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order_purchasing::tests::supplier;
    use jiff::civil::date;

    const TODAY: Date = date(2026, 12, 22);

    fn agreed(amount: &str, currency: &str, per: &str) -> UnitPrice {
        UnitPrice::new(
            amount.parse().unwrap(),
            currency.parse().unwrap(),
            Quantity::parse(per, "EA").unwrap(),
        )
        .unwrap()
    }

    fn bought(issued_on: Date, amount: &str, from: u128) -> Purchase {
        Purchase {
            issued_on,
            issued_at: format!("{issued_on}T08:00:00Z"),
            purchase_order_id: Uuid::from_u128(1),
            purchase_order_number: "PO-00000042".into(),
            supplier: supplier(from, &format!("SUP-{from}")),
            unit_price: agreed(amount, "EUR", "1"),
            article_version: None,
        }
    }

    fn history(purchases: Vec<Purchase>, period: Period) -> PriceHistory {
        let asked = Asked {
            sku: "MB-GUIDE".into(),
            period,
            supplier_id: None,
        };
        price_history(purchases, false, asked, TODAY).unwrap()
    }

    #[test]
    fn a_price_per_hundred_compares_with_a_price_per_piece() {
        assert_eq!(
            per_piece(&agreed("725", "EUR", "100")).unwrap(),
            agreed("7.25", "EUR", "1")
        );
        // 1 / 3 and 2 / 3 round once, half-up, to the smallest step.
        assert_eq!(
            per_piece(&agreed("1", "EUR", "3")).unwrap(),
            agreed("0.333333", "EUR", "1")
        );
        assert_eq!(
            per_piece(&agreed("2", "EUR", "3")).unwrap(),
            agreed("0.666667", "EUR", "1")
        );
        assert_eq!(
            per_piece(&agreed("3", "EUR", "1.5")).unwrap(),
            agreed("2", "EUR", "1")
        );
        let largest = agreed("999999999999999999.999999", "EUR", "1");
        assert_eq!(per_piece(&largest).unwrap(), largest);
        let by_weight = UnitPrice::new(
            "2".parse().unwrap(),
            Currency::EUR,
            Quantity::parse("100", "KG").unwrap(),
        )
        .unwrap();
        let per_kilogram = per_piece(&by_weight).unwrap();
        assert_eq!(per_kilogram.amount.to_string(), "0.02");
        assert_eq!(per_kilogram.per.to_string(), "1 KG");
    }

    #[test]
    fn the_latest_purchase_is_low_normal_or_high_against_the_median() {
        for (latest, level, deviation) in [
            ("8.99", Level::Low, "-10.1"),
            ("9", Level::Normal, "-10"),
            ("10", Level::Normal, "0"),
            ("11", Level::Normal, "10"),
            ("11.01", Level::High, "10.1"),
        ] {
            let trend = history(
                vec![
                    bought(date(2026, 12, 1), latest, 5),
                    bought(date(2026, 11, 1), "10", 5),
                    bought(date(2026, 10, 1), "10", 5),
                ],
                Period::HalfYear,
            )
            .trend
            .unwrap();
            assert_eq!(
                (trend.level, trend.deviation_percent),
                (level, deviation.parse().unwrap()),
                "{latest}"
            );
        }
        // An even number of purchases: the middle of the two in the middle.
        let trend = history(
            vec![
                bought(date(2026, 12, 1), "8", 5),
                bought(date(2026, 11, 1), "12", 5),
            ],
            Period::HalfYear,
        )
        .trend
        .unwrap();
        assert_eq!(trend.median, agreed("10", "EUR", "1"));
        assert_eq!(
            (trend.low, trend.high),
            (agreed("8", "EUR", "1"), agreed("12", "EUR", "1"))
        );
    }

    #[test]
    fn a_period_starts_on_its_first_day_and_the_current_price_may_be_older() {
        let purchases = vec![
            bought(date(2026, 12, 15), "8", 5),
            bought(date(2026, 6, 22), "10", 5),
            bought(date(2026, 6, 21), "12", 5),
        ];
        let half_year = history(purchases.clone(), Period::HalfYear);
        assert_eq!(half_year.from, "2026-06-22");
        let days: Vec<_> = half_year.points.iter().map(|p| p.issued_on).collect();
        assert_eq!(days, [date(2026, 6, 22), date(2026, 12, 15)]);
        assert_eq!(half_year.periods, [Period::HalfYear, Period::Year]);
        assert_eq!(history(purchases.clone(), Period::Week).trend, None);
        let old = history(purchases[1..].to_vec(), Period::Week);
        assert_eq!(old.current.unwrap().issued_on, date(2026, 6, 22));
        assert!(old.points.is_empty() && old.trend.is_none());
        let none = history(Vec::new(), Period::Year);
        assert!(none.current.is_none() && none.trend.is_none() && none.suppliers.is_empty());
    }

    #[test]
    fn a_zero_median_has_no_trend() {
        let free = history(
            vec![
                bought(date(2026, 12, 1), "3", 5),
                bought(date(2026, 11, 1), "0", 5),
                bought(date(2026, 10, 1), "0", 5),
            ],
            Period::HalfYear,
        );
        assert!(free.trend.is_none() && free.points.len() == 3);
    }

    #[test]
    fn currencies_are_never_mixed_and_a_supplier_can_be_picked() {
        let mut dollars = bought(date(2026, 11, 20), "1", 7);
        dollars.unit_price = agreed("1", "USD", "1");
        let purchases = vec![
            bought(date(2026, 12, 1), "10", 5),
            dollars,
            bought(date(2026, 11, 1), "20", 6),
            bought(date(2026, 10, 1), "10", 5),
        ];
        let all = history(purchases.clone(), Period::HalfYear);
        assert_eq!(all.points.len(), 3);
        assert_eq!(all.other_currencies, BTreeSet::from([Currency::USD]));
        let asked = |supplier_id| Asked {
            sku: "MB-GUIDE".into(),
            period: Period::HalfYear,
            supplier_id: Some(supplier_id),
        };
        let one = supplier(5, "SUP-5").id;
        let picked = price_history(purchases.clone(), false, asked(one), TODAY).unwrap();
        assert!(picked.points.iter().all(|p| p.supplier.id == one));
        assert_eq!((picked.points.len(), picked.suppliers.len()), (2, 3));
        assert!(picked.other_currencies.is_empty());
        // The dollar supplier's own history is in dollars.
        let abroad = supplier(7, "SUP-7").id;
        let picked = price_history(purchases, false, asked(abroad), TODAY).unwrap();
        assert_eq!(picked.points[0].unit_price.currency, Currency::USD);
    }

    #[test]
    fn only_a_period_that_reaches_past_what_was_read_is_truncated() {
        let purchases = vec![
            bought(date(2026, 12, 21), "10", 5),
            bought(date(2026, 11, 1), "10", 5),
        ];
        for (period, truncated) in [(Period::Month, false), (Period::Quarter, true)] {
            let asked = Asked {
                sku: "MB-GUIDE".into(),
                period,
                supplier_id: None,
            };
            let history = price_history(purchases.clone(), true, asked, TODAY).unwrap();
            assert_eq!(history.truncated, truncated);
        }
    }
}
