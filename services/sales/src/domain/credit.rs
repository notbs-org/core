//! Credit a part of an issued invoice: some of a line's quantity, or an amount on a line. The
//! invoice stays as it is; the credit note keeps the VAT rate and tax case of each line.
use super::{
    FLAT_RATE,
    invoice::{Cancellation, Invoice, InvoiceLine, Tax, sums, taxed},
    progress::OpenProgress,
    valid_line_quantity,
    vat::half_up,
};
use nabs_values::{Currency, Decimal, Money, Quantity, UnitPrice};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

/// The command names the credit note.
#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreditInvoice {
    #[serde(with = "uuid::serde::hyphenated")]
    pub command_id: Uuid,
    /// Printed on the credit note.
    pub reason: String,
    pub lines: Vec<CreditLine>,
}

/// Either a quantity of the line or an amount on it.
#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreditLine {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantity: Option<Quantity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<Money>,
}

impl CreditInvoice {
    pub fn valid(&self) -> bool {
        let mut lines = HashSet::new();
        !self.command_id.is_nil()
            && Cancellation::valid_reason(&self.reason)
            && !self.lines.is_empty()
            && self.lines.iter().all(|line| {
                lines.insert(line.line_id)
                    && match (&line.quantity, &line.amount) {
                        (Some(quantity), None) => valid_line_quantity(quantity),
                        (None, Some(amount)) => {
                            amount.currency() == Currency::EUR && amount.minor_units() > 0
                        }
                        _ => false,
                    }
            })
    }
}

/// What a credit note credits, as positive amounts.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Amounts {
    pub lines: Vec<InvoiceLine>,
    pub taxes: Vec<Tax>,
    pub net: Money,
    pub vat: Money,
    pub total: Money,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Credit {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    pub credit_number: String,
    pub reason: String,
    pub issued_at: String,
    #[serde(with = "uuid::serde::hyphenated")]
    pub issued_by: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_by_name: Option<String>,
    pub letterhead_revision: Option<u32>,
    #[serde(flatten)]
    pub amounts: Amounts,
    /// What was left to pay on the invoice afterwards.
    pub remaining: Money,
}

/// A credit note with the command that made it, kept beside its invoice.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct SavedCredit {
    pub input: CreditInvoice,
    pub entry: Credit,
}

/// A credit note in a list of invoices.
#[derive(Clone, Serialize)]
pub(crate) struct Summary {
    id: Uuid,
    credit_number: String,
    issued_at: String,
    reason: String,
    total: Money,
}

impl From<&Credit> for Summary {
    fn from(own: &Credit) -> Self {
        Self {
            id: own.id,
            credit_number: own.credit_number.clone(),
            issued_at: own.issued_at.clone(),
            reason: own.reason.clone(),
            total: own.amounts.total,
        }
    }
}

/// What is left to credit of a line.
#[derive(Serialize)]
pub(crate) struct Creditable {
    pub line_id: Uuid,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<Quantity>,
    /// Net, or with VAT when the prices of the invoice include it.
    pub amount: Money,
}

impl InvoiceLine {
    /// The amount in the price basis of the order: with VAT when its prices include it.
    pub(super) fn priced(&self) -> i128 {
        self.gross.unwrap_or(self.net).minor_units()
    }
}

fn eur(minor: i128) -> Option<Money> {
    Money::from_minor(minor, Currency::EUR).ok()
}

/// `amount × part / whole`, rounded half-up.
fn share(amount: i128, part: &Decimal, whole: &Decimal) -> Option<i128> {
    let scale = part.scale().max(whole.scale());
    let units = |value: &Decimal| value.units() * 10i128.pow(u32::from(scale - value.scale()));
    half_up(amount.checked_mul(units(part))?, units(whole))
}

/// What the credit notes so far left of a line.
fn left(line: &InvoiceLine, earlier: &[SavedCredit]) -> Option<Creditable> {
    let mut amount = line.priced();
    let mut quantity = line.quantity.value;
    for own in earlier {
        let credited = own.entry.amounts.lines.iter();
        for credited in credited.filter(|credited| credited.line_id == line.line_id) {
            amount -= credited.priced();
        }
        let asked = own.input.lines.iter();
        for asked in asked.filter(|asked| asked.line_id == line.line_id) {
            if let Some(returned) = &asked.quantity {
                quantity = quantity.checked_sub(&returned.value).ok()?;
            }
        }
    }
    Some(Creditable {
        line_id: line.line_id,
        name: line.name.clone(),
        quantity: (quantity.is_positive() && amount > 0)
            .then(|| Quantity::new(quantity, line.quantity.unit.clone())),
        amount: eur(amount)?,
    })
}

impl Invoice {
    /// What can still be credited, line by line; of a progress invoice, whose lines are one per
    /// rate and tax case, only what no invoice deducted yet.
    pub(crate) fn creditable(
        &self,
        earlier: &[SavedCredit],
        progress: Option<&OpenProgress>,
    ) -> Option<Vec<Creditable>> {
        let of_line = |line: &InvoiceLine| {
            let mut left = left(line, earlier)?;
            let key = (line.vat_percent, line.tax_case);
            for tax in progress.iter().flat_map(|own| &own.taxes) {
                let open = tax.priced(self.prices_include_vat);
                if (tax.percent, tax.tax_case) == key && open < left.amount.minor_units() {
                    left.amount = eur(open)?;
                    left.quantity = None;
                }
            }
            Some(left)
        };
        self.lines.iter().map(of_line).collect()
    }

    /// What the command credits; `None` when it asks for a line the invoice does not have, for
    /// more than is left of one, or for nothing.
    pub(crate) fn credited(
        &self,
        earlier: &[SavedCredit],
        input: &CreditInvoice,
    ) -> Option<Amounts> {
        let mut lines = Vec::new();
        for line in &self.lines {
            let Some(asked) = input.lines.iter().find(|own| own.line_id == line.line_id) else {
                continue;
            };
            let rest = left(line, earlier)?;
            let rest_amount = rest.amount.minor_units();
            let mut credited = line.clone();
            let amount = match (&asked.quantity, &asked.amount) {
                (Some(quantity), _) => {
                    let whole = rest.quantity?;
                    if quantity.unit != whole.unit || quantity.value > whole.value {
                        return None;
                    }
                    credited.quantity = quantity.clone();
                    let discount = line.order_discount.minor_units();
                    let discount = share(discount, &quantity.value, &line.quantity.value)?;
                    credited.order_discount = eur(discount)?;
                    // The share of what is left, so that the last piece takes the last cent.
                    share(rest_amount, &quantity.value, &whole.value)?
                }
                (None, Some(amount)) => {
                    let one = Quantity::parse("1", FLAT_RATE).ok()?;
                    let price = Decimal::new(amount.minor_units(), 2).ok()?;
                    credited.quantity = one.clone();
                    credited.unit_price = UnitPrice::new(price, Currency::EUR, one).ok()?;
                    credited.discount_percent = None;
                    credited.order_discount = eur(0)?;
                    amount.minor_units()
                }
                (None, None) => return None,
            };
            if amount > rest_amount {
                return None;
            }
            credited.net = eur(amount)?;
            credited.gross = None;
            lines.push(credited);
        }
        if lines.len() != input.lines.len() {
            return None;
        }
        let mut before = BTreeMap::<Decimal, i128>::new();
        for line in earlier.iter().flat_map(|own| &own.entry.amounts.lines) {
            *before.entry(line.vat_percent).or_default() += line.priced();
        }
        let taxes = taxed(&mut lines, self.prices_include_vat, &before)?;
        let (net, vat, total) = sums(&taxes)?;
        (total.minor_units() > 0).then_some(Amounts {
            lines,
            taxes,
            net,
            vat,
            total,
        })
    }

    /// The invoice as its credit note prints it: the same customer and deliveries, but only the
    /// credited lines and amounts.
    pub(crate) fn as_credited(&self, credit: &Credit) -> Invoice {
        let own = credit.amounts.clone();
        Invoice {
            lines: own.lines,
            taxes: own.taxes,
            net: own.net,
            vat: own.vat,
            total: own.total,
            deductions: Vec::new(),
            ..self.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Two lines at 19 % and one delivered within the EU without VAT.
    fn invoice(gross: bool) -> Invoice {
        let example: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../contracts/examples/sales/invoice-v1.json"
        ))
        .unwrap();
        let mut invoice: Invoice = serde_json::from_value(example["invoice"].clone()).unwrap();
        let line = invoice.lines[0].clone();
        let rate = |text: &str| text.parse::<Decimal>().unwrap();
        invoice.prices_include_vat = gross;
        invoice.lines = [("3", 1000, "19"), ("1", 333, "19"), ("7", 1000, "0")]
            .iter()
            .enumerate()
            .map(|(index, (quantity, cents, percent))| InvoiceLine {
                line_id: Uuid::from_u128(index as u128 + 1),
                quantity: Quantity::parse(quantity, "EA").unwrap(),
                net: eur(*cents).unwrap(),
                gross: None,
                order_discount: eur(0).unwrap(),
                vat_percent: rate(percent),
                tax_case: match percent {
                    &"0" => super::super::tax_case::TaxCase::EuDelivery,
                    _ => Default::default(),
                },
                ..line.clone()
            })
            .collect();
        invoice.taxes = taxed(&mut invoice.lines, gross, &BTreeMap::new()).unwrap();
        (invoice.net, invoice.vat, invoice.total) = sums(&invoice.taxes).unwrap();
        invoice
    }

    fn command(lines: serde_json::Value) -> CreditInvoice {
        serde_json::from_value(json!({
            "command_id": Uuid::new_v4(), "reason": "Damaged in transit", "lines": lines,
        }))
        .unwrap()
    }

    fn line(id: u128, key: &str, value: serde_json::Value) -> serde_json::Value {
        json!({"line_id": Uuid::from_u128(id), key: value})
    }

    fn pieces(id: u128, count: &str) -> serde_json::Value {
        line(id, "quantity", json!({"value": count, "unit": "EA"}))
    }

    fn save(input: CreditInvoice, amounts: Amounts) -> SavedCredit {
        SavedCredit {
            entry: Credit {
                id: input.command_id,
                credit_number: "CAN-00000001".into(),
                reason: input.reason.clone(),
                issued_at: "2026-07-20T10:00:00Z".into(),
                issued_by: Uuid::new_v4(),
                issued_by_name: None,
                letterhead_revision: None,
                remaining: amounts.total,
                amounts,
            },
            input,
        }
    }

    #[test]
    fn credit_notes_add_up_to_the_invoice_and_never_beyond_it() {
        for gross in [false, true] {
            let invoice = invoice(gross);
            let mut earlier: Vec<SavedCredit> = Vec::new();
            let part = json!({"amount": "1.11", "currency": "EUR"});
            for lines in [
                json!([pieces(1, "1"), pieces(3, "2")]),
                json!([pieces(1, "1"), line(2, "amount", part)]),
                json!([pieces(1, "1"), pieces(3, "5")]),
                json!([pieces(2, "1")]),
            ] {
                let input = command(lines);
                assert!(input.valid());
                let amounts = invoice.credited(&earlier, &input).unwrap();
                let taxed: i128 = (amounts.taxes.iter())
                    .map(|tax| tax.taxable.minor_units())
                    .sum();
                assert_eq!(taxed, amounts.net.minor_units());
                assert!(amounts.lines.iter().all(|line| {
                    line.tax_case.is_domestic() == (line.line_id != Uuid::from_u128(3))
                }));
                earlier.push(save(input, amounts));
            }
            let sum = |of: fn(&Amounts) -> Money| -> i128 {
                let own = earlier.iter().map(|own| of(&own.entry.amounts));
                own.map(|money| money.minor_units()).sum()
            };
            assert_eq!(sum(|own| own.net), invoice.net.minor_units());
            assert_eq!(sum(|own| own.vat), invoice.vat.minor_units());
            assert_eq!(sum(|own| own.total), invoice.total.minor_units());
            let left = invoice.creditable(&earlier, None).unwrap();
            assert!(left.iter().all(|line| line.amount.minor_units() == 0));
            for id in 1..=3 {
                let more = command(json!([pieces(id, "1")]));
                assert!(invoice.credited(&earlier, &more).is_none());
            }
        }
    }

    #[test]
    fn a_credit_note_names_lines_of_the_invoice_and_at_most_what_is_left() {
        let invoice = invoice(false);
        let refused = |lines| {
            let input = command(lines);
            !input.valid() || invoice.credited(&[], &input).is_none()
        };
        let amount = |text: &str| json!({"amount": text, "currency": "EUR"});
        assert!(refused(json!([])));
        assert!(refused(json!([pieces(9, "1")])));
        assert!(refused(json!([pieces(1, "4")])));
        assert!(refused(json!([pieces(1, "1"), pieces(1, "1")])));
        assert!(refused(json!([line(1, "amount", amount("10.01"))])));
        assert!(refused(json!([line(1, "amount", amount("0.00"))])));
        assert!(refused(json!([line(
            1,
            "quantity",
            json!({"value": "1", "unit": "H"})
        )])));
        assert!(!refused(json!([line(1, "amount", amount("10.00"))])));
    }
}
