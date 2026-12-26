//! Direct invoices over services and the recurring invoices that bill them period by period.
//! A period is always counted from the first day, so the 31st comes back after a short month.
use super::{
    Customer, LineInput, MAX_LINES, OfferInput, change::valid_reference, parse_date, valid_title,
};
use nabs_values::{Decimal, Money};
use serde::{Deserialize, Serialize};
use time::{Date, Month};
use uuid::Uuid;

/// The first and last day a service was or is rendered, `YYYY-MM-DD`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Period {
    pub from: String,
    pub to: String,
}

impl Period {
    pub(crate) fn valid(&self) -> bool {
        parse_date(&self.from)
            .zip(parse_date(&self.to))
            .is_some_and(|(from, to)| from <= to)
    }
}

/// The services a direct or recurring invoice bills: what an order would say, without goods.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServiceOffer {
    #[serde(with = "uuid::serde::hyphenated")]
    pub customer_id: Uuid,
    pub lines: Vec<LineInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discount_percent: Option<Decimal>,
    /// The customer's own number for the order, printed on the invoice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_reference: Option<String>,
}

impl ServiceOffer {
    pub(crate) fn valid(&self) -> bool {
        (1..=MAX_LINES).contains(&self.lines.len())
            && self.input().is_valid()
            && self
                .customer_reference
                .as_deref()
                .is_none_or(valid_reference)
    }

    /// The first line of goods: they need an order and a delivery.
    pub(crate) fn goods(&self) -> Option<&LineInput> {
        self.lines.iter().find(|line| {
            line.product_revision.is_some() || line.quantity.unit.as_str() == super::EACH
        })
    }

    pub(crate) fn input(&self) -> OfferInput {
        OfferInput {
            customer_id: Some(self.customer_id),
            lines: self.lines.clone(),
            discount_percent: self.discount_percent,
            delivery_date: None,
            subject: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Interval {
    Month,
    Quarter,
    Year,
}

impl Interval {
    fn months(self) -> u32 {
        match self {
            Self::Month => 1,
            Self::Quarter => 3,
            Self::Year => 12,
        }
    }
}

/// The first day of the period after `count` periods; in a month without that day its last one.
fn start(first: Date, interval: Interval, count: u32) -> Option<Date> {
    let months = i64::from(count) * i64::from(interval.months())
        + i64::from(first.year()) * 12
        + i64::from(u8::from(first.month()) - 1);
    // Dates are compared as text, which needs years of four digits.
    let year = i32::try_from(months.div_euclid(12))
        .ok()
        .filter(|year| *year <= 9999)?;
    let month = Month::try_from(u8::try_from(months.rem_euclid(12) + 1).ok()?).ok()?;
    Date::from_calendar_date(year, month, first.day().min(month.length(year))).ok()
}

/// What a person decides about a recurring invoice.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Terms {
    /// What it is called in lists; not printed.
    pub title: String,
    pub offer: ServiceOffer,
    pub interval: Interval,
    /// The first day of the first period.
    pub starts_on: String,
    /// Periods that start after this day are not billed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_on: Option<String>,
}

impl Terms {
    pub(crate) fn valid(&self) -> bool {
        valid_title(&self.title)
            && self.offer.valid()
            && self.period(0).is_some()
            && self
                .ends_on
                .as_deref()
                .is_none_or(|day| parse_date(day).is_some())
    }

    /// The period after `billed` periods, whether it is still to be billed or not.
    fn period(&self, billed: u32) -> Option<Period> {
        let first = parse_date(&self.starts_on)?;
        let next = start(first, self.interval, billed.checked_add(1)?)?;
        Some(Period {
            from: start(first, self.interval, billed)?.to_string(),
            to: next.previous_day()?.to_string(),
        })
    }

    /// The next period to bill after `billed` periods; `None` once it has ended.
    pub(crate) fn next_period(&self, billed: u32) -> Option<Period> {
        let last = self.ends_on.as_deref();
        self.period(billed)
            .filter(|period| last.is_none_or(|last| period.from.as_str() <= last))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    /// The next period starts later.
    Active,
    /// The next period has started and is not billed.
    Due,
    /// Nothing is left to bill.
    Ended,
}

/// The customer as it was when the lines were last saved, for lists.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Billed {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    pub code: String,
    pub name: String,
}

impl From<&Customer> for Billed {
    fn from(customer: &Customer) -> Self {
        Self {
            id: customer.id,
            code: customer.code.clone(),
            name: customer.name.clone(),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct LastInvoice {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    pub invoice_number: String,
    /// The order it bills: billed again after a cancellation, the new invoice takes its place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
}

/// Who did a step, and when.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Step {
    pub at: String,
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_name: Option<String>,
}

/// A subscription, licence or maintenance contract that is billed period by period, each time
/// by a person.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Recurring {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    pub revision: u32,
    pub terms: Terms,
    pub customer: Billed,
    /// Kept from the start, so that the agreed prices never change their meaning.
    pub prices_include_vat: bool,
    /// The lines as priced when they were last saved.
    pub total: Money,
    pub billed_periods: u32,
    /// Written with every change; due is what started by today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_period: Option<Period>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_invoice: Option<LastInvoice>,
    pub created: Step,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<Step>,
}

impl Recurring {
    /// `today` is `YYYY-MM-DD` on the company's clocks.
    pub(crate) fn state(&self, today: &str) -> State {
        match &self.next_period {
            None => State::Ended,
            Some(period) if period.from.as_str() <= today => State::Due,
            Some(_) => State::Active,
        }
    }

    /// How many periods have started by today and are not billed.
    pub(crate) fn due_periods(&self, today: &str) -> u32 {
        let due = (self.billed_periods..)
            .take(999)
            .map_while(|billed| self.terms.next_period(billed))
            .take_while(|period| period.from.as_str() <= today);
        u32::try_from(due.count()).unwrap_or(999)
    }

    /// The last day that is billed; `None` before the first invoice.
    pub(crate) fn billed_until(&self) -> Option<String> {
        let last = self.terms.period(self.billed_periods.checked_sub(1)?)?;
        Some(last.to)
    }

    /// Whether the period that starts on this day comes before the next one to bill.
    pub(crate) fn has_billed(&self, from: &str) -> bool {
        self.terms
            .period(self.billed_periods)
            .is_some_and(|next| from < next.from.as_str())
    }

    /// Whether these terms may replace the present ones: what was billed keeps its periods.
    pub(crate) fn keeps_periods(&self, terms: &Terms) -> bool {
        self.billed_periods == 0
            || (self.terms.interval == terms.interval && self.terms.starts_on == terms.starts_on)
    }

    /// One more period is billed with this invoice.
    pub(crate) fn advance(&mut self, invoice: LastInvoice) {
        self.billed_periods += 1;
        self.revision += 1;
        self.next_period = self.terms.next_period(self.billed_periods);
        self.last_invoice = Some(invoice);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn terms(interval: &str, starts_on: &str, ends_on: Option<&str>) -> Terms {
        serde_json::from_value(json!({
            "title": "Synthetic licence", "interval": interval,
            "starts_on": starts_on, "ends_on": ends_on,
            "offer": {"customer_id": Uuid::from_u128(6), "lines": [{
                "title": "Licence", "quantity": {"value": "1", "unit": "LS"},
                "unit_price": {"amount": "49", "currency": "EUR", "per": {"value": "1", "unit": "LS"}},
            }]},
        }))
        .unwrap()
    }

    fn periods(terms: &Terms, count: u32) -> Vec<(String, String)> {
        (0..count)
            .filter_map(|billed| terms.next_period(billed))
            .map(|period| (period.from, period.to))
            .collect()
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        let own = |(from, to): &(&str, &str)| ((*from).to_owned(), (*to).to_owned());
        expected.iter().map(own).collect()
    }

    #[test]
    fn periods_count_from_the_first_day_and_have_no_gap() {
        assert_eq!(
            periods(&terms("month", "2027-01-31", None), 4),
            pairs(&[
                ("2027-01-31", "2027-02-27"),
                ("2027-02-28", "2027-03-30"),
                ("2027-03-31", "2027-04-29"),
                ("2027-04-30", "2027-05-30"),
            ])
        );
        assert_eq!(
            periods(&terms("quarter", "2027-11-30", None), 2),
            pairs(&[("2027-11-30", "2028-02-28"), ("2028-02-29", "2028-05-29")])
        );
        assert_eq!(
            periods(&terms("year", "2028-02-29", None), 5)[3..],
            pairs(&[("2031-02-28", "2032-02-28"), ("2032-02-29", "2033-02-27")])
        );
        assert_eq!(
            periods(&terms("month", "2026-12-01", None), 2),
            pairs(&[("2026-12-01", "2026-12-31"), ("2027-01-01", "2027-01-31")])
        );
        assert!(!terms("year", "9999-06-01", None).valid());
        assert!(!terms("year", "2027-02-30", None).valid());
    }

    #[test]
    fn a_period_that_starts_by_the_end_is_billed_whole() {
        let ends = |day| periods(&terms("month", "2027-01-01", Some(day)), 9).len();
        assert_eq!(ends("2027-02-01"), 2);
        assert_eq!(ends("2027-02-15"), 2);
        assert_eq!(ends("2027-01-31"), 1);
        assert_eq!(ends("2026-12-31"), 0);
    }

    #[test]
    fn it_is_due_from_the_first_day_and_advances_one_period_per_invoice() {
        let terms = terms("month", "2027-01-01", Some("2027-02-28"));
        let mut own = Recurring {
            id: Uuid::from_u128(1),
            revision: 1,
            customer: Billed {
                id: Uuid::from_u128(6),
                code: "CUS-1".into(),
                name: "Synthetic".into(),
            },
            prices_include_vat: false,
            total: Money::parse("49.00", "EUR").unwrap(),
            billed_periods: 0,
            next_period: terms.next_period(0),
            last_invoice: None,
            created: Step {
                at: "2026-12-26T09:00:00Z".into(),
                by: Uuid::from_u128(3).to_string(),
                by_name: None,
            },
            changed: None,
            terms,
        };
        assert_eq!(own.state("2026-12-31"), State::Active);
        assert_eq!(own.state("2027-01-01"), State::Due);
        assert_eq!(own.due_periods("2026-12-31"), 0);
        assert_eq!(own.due_periods("2027-02-01"), 2);
        assert_eq!(own.due_periods("2027-05-01"), 2, "none after the end");
        assert_eq!(own.billed_until(), None);
        let mut later = own.terms.clone();
        later.starts_on = "2027-01-15".into();
        assert!(own.keeps_periods(&later));
        for number in ["INV-00000001", "INV-00000002"] {
            own.advance(LastInvoice {
                order_id: None,
                id: Uuid::from_u128(9),
                invoice_number: number.into(),
            });
            assert!(!own.keeps_periods(&later));
        }
        assert_eq!((own.billed_periods, own.revision), (2, 3));
        assert_eq!(own.state("2030-01-01"), State::Ended);
        assert_eq!(own.due_periods("2030-01-01"), 0);
        assert_eq!(own.billed_until().unwrap(), "2027-02-28");
        assert!(own.has_billed("2027-02-01") && !own.has_billed("2027-03-01"));
        assert_eq!(own.last_invoice.unwrap().invoice_number, "INV-00000002");
    }

    #[test]
    fn only_services_are_billed_without_an_order() {
        let mut offer = terms("month", "2027-01-01", None).offer;
        assert!(offer.valid() && offer.goods().is_none());
        offer.customer_reference = Some(" 45 ".into());
        assert!(!offer.valid());
        offer.customer_reference = Some("4500012345".into());
        assert!(offer.valid());
        let goods = json!({"sku": "NM-1000", "quantity": {"value": "2", "unit": "EA"}});
        offer.lines.push(serde_json::from_value(goods).unwrap());
        assert_eq!(offer.goods().unwrap().sku, "NM-1000");
        offer.lines.clear();
        assert!(!offer.valid());
    }

    #[test]
    fn a_service_period_ends_after_it_starts() {
        let period = |from: &str, to: &str| Period {
            from: from.into(),
            to: to.into(),
        };
        assert!(period("2027-01-01", "2027-01-01").valid());
        assert!(!period("2027-01-02", "2027-01-01").valid());
        assert!(!period("2027-01-01", "2027-02-30").valid());
    }
}
