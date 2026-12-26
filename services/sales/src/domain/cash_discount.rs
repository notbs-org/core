//! The discount for paying early (Skonto): percent off the invoice when paid within some days.
//! A person confirms that a payment is short by it. It lowers the consideration, so its VAT is
//! split like that of the invoice (§ 17 (1) UStG).
use super::{
    invoice::{Invoice, Tax},
    parse_date,
    vat::{half_up, included},
};
use nabs_values::{Currency, Decimal, Money, Rounding, percent_of};
use serde::{Deserialize, Serialize};
use time::{Date, Duration};

/// What is agreed with the customer.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Terms {
    pub percent: Decimal,
    pub days: u16,
}

impl Terms {
    /// The terms Master Data keeps at the customer.
    pub(super) fn agreed(own: &nabs_partner_catalog::CashDiscount) -> Option<Self> {
        Some(Self {
            percent: own.percent.parse().ok()?,
            days: own.days,
        })
    }

    /// The discount ends at the latest when the invoice is due.
    pub fn valid(&self, payment_days: u16) -> bool {
        self.percent.is_positive()
            && self.percent.scale() <= 2
            && Decimal::new(100, 0).is_ok_and(|all| self.percent < all)
            && (1..=payment_days).contains(&self.days)
    }

    /// What an invoice of this day grants; nothing when it comes to less than a cent.
    pub(super) fn on(self, total: &Money, today: Date) -> Option<CashDiscount> {
        let amount = percent_of(total, &self.percent, Rounding::COMMERCIAL).ok()?;
        let until = today.checked_add(Duration::days(self.days.into()))?;
        (amount.minor_units() > 0).then(|| CashDiscount {
            percent: self.percent,
            days: self.days,
            until: until.to_string(),
            amount,
        })
    }
}

/// What the customer may deduct from an invoice.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct CashDiscount {
    pub percent: Decimal,
    pub days: u16,
    /// The last day of payment for it.
    pub until: String,
    /// The whole discount, with VAT.
    pub amount: Money,
}

impl CashDiscount {
    /// The same terms on what credit notes left of the invoice.
    pub(crate) fn of(&self, total: &Money) -> Option<Self> {
        let amount = percent_of(total, &self.percent, Rounding::COMMERCIAL).ok()?;
        (amount.minor_units() > 0).then(|| Self {
            amount,
            ..self.clone()
        })
    }

    /// Whether money of this day (`YYYY-MM-DD`) came early enough.
    pub(crate) fn in_time(&self, paid: &str) -> bool {
        parse_date(paid)
            .zip(parse_date(&self.until))
            .is_some_and(|(paid, until)| paid <= until)
    }
}

/// The discount one payment was granted.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct Granted {
    /// With VAT.
    pub amount: Money,
    pub taxes: Vec<Tax>,
}

impl Granted {
    /// Splits the discount over the rates and tax cases of what is left of the invoice after
    /// the credit notes with these taxes.
    pub(crate) fn split<'a>(
        invoice: &Invoice,
        credited: impl Iterator<Item = &'a Tax>,
        amount: Money,
    ) -> Option<Self> {
        let gross = |tax: &Tax| tax.taxable.minor_units() + tax.amount.minor_units();
        let mut groups: Vec<_> = (invoice.taxes.iter())
            .map(|tax| (tax.percent, tax.tax_case, gross(tax)))
            .collect();
        for tax in credited {
            let key = (tax.percent, tax.tax_case);
            let group = groups.iter_mut().find(|own| (own.0, own.1) == key)?;
            group.2 -= gross(tax);
        }
        groups.retain(|group| group.2 > 0);
        let whole: i128 = groups.iter().map(|group| group.2).sum();
        // Rounding the sum up to each group leaves no cent over.
        let (mut seen, mut given, mut taxes) = (0, 0, Vec::new());
        let eur = |cents| Money::from_minor(cents, Currency::EUR).ok();
        for (percent, tax_case, gross) in groups {
            seen += gross;
            let upto = half_up(amount.minor_units().checked_mul(seen)?, whole)?;
            let part = upto - given;
            given = upto;
            if part > 0 {
                let vat = included(part, &percent)?;
                taxes.push(Tax {
                    percent,
                    tax_case,
                    taxable: eur(part - vat)?,
                    amount: eur(vat)?,
                });
            }
        }
        (given == amount.minor_units()).then_some(Self { amount, taxes })
    }
}

#[test]
fn a_discount_is_split_per_rate_and_tax_case_with_its_vat() {
    use serde_json::json;
    let example: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../contracts/examples/sales/invoice-v1.json"
    ))
    .unwrap();
    let money = |amount: &str| json!({"amount": amount, "currency": "EUR"});
    let mut value = example["invoice"].clone();
    value["taxes"] = json!([
        {"percent": "7", "taxable": money("100.00"), "amount": money("7.00")},
        {"percent": "19", "taxable": money("1000.00"), "amount": money("190.00")},
        {"percent": "0", "tax_case": "export", "taxable": money("500.00"), "amount": money("0.00")},
    ]);
    let invoice: Invoice = serde_json::from_value(value).unwrap();
    let credited: Tax = serde_json::from_value(
        json!({"percent": "7", "taxable": money("100.00"), "amount": money("7.00")}),
    )
    .unwrap();
    let terms: Terms = serde_json::from_value(json!({"percent": "2", "days": 14})).unwrap();
    assert!(terms.valid(14) && !terms.valid(13));
    let today = parse_date("2026-12-17").unwrap();
    let own = terms
        .on(&Money::parse("1797.00", "EUR").unwrap(), today)
        .unwrap();
    assert_eq!(
        (own.until.as_str(), own.amount.amount()),
        ("2026-12-31", "35.94".into())
    );
    assert!(own.in_time("2026-12-31") && !own.in_time("2027-01-01"));
    let left = own.of(&Money::parse("1690.00", "EUR").unwrap()).unwrap();
    let granted = Granted::split(&invoice, [credited].iter(), left.amount).unwrap();
    assert_eq!(
        serde_json::to_value(&granted).unwrap(),
        json!({"amount": money("33.80"), "taxes": [
            {"percent": "19", "taxable": money("20.00"), "amount": money("3.80")},
            {"percent": "0", "tax_case": "export", "taxable": money("10.00"), "amount": money("0.00")},
        ]})
    );
}
