//! Progress invoices: a part of an order billed before the delivery. The invoices over the
//! delivery deduct them with their net and VAT (§ 14 (5) UStG), per rate and tax case, so that
//! nothing is billed or taxed twice.
use super::{
    FLAT_RATE,
    document::Language,
    invoice::{InvoiceLine, Tax, sums},
    offer,
    tax_case::TaxCase,
    vat::half_up,
};
use nabs_values::{Currency, Decimal, Money, Quantity, Rounding, UnitPrice, percent_of};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// How much to bill in advance: a percentage of the whole order or an amount, each as the order
/// prices it: net, or with VAT when its prices include it.
#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Progress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<Decimal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<Money>,
}

impl Progress {
    pub fn valid(&self) -> bool {
        match (&self.percent, &self.amount) {
            (Some(percent), None) => offer::valid_percent(Some(percent)) && !percent.is_zero(),
            (None, Some(amount)) => amount.currency() == Currency::EUR && amount.minor_units() > 0,
            _ => false,
        }
    }

    /// The lines of the invoice, one per rate and tax case. `rest` is everything the order has
    /// not billed yet; the amount is spread over what `open` progress invoices leave of it.
    /// `None` when it is more than that.
    pub(super) fn lines(
        &self,
        order: (&str, &Money),
        rest: &[InvoiceLine],
        open: &[OpenProgress],
        gross: bool,
        language: Language,
    ) -> Option<Vec<InvoiceLine>> {
        let amount = match (&self.percent, self.amount) {
            (Some(percent), _) => percent_of(order.1, percent, Rounding::COMMERCIAL).ok()?,
            (None, amount) => amount?,
        }
        .minor_units();
        let mut groups = BTreeMap::<(Decimal, TaxCase), (&InvoiceLine, i128)>::new();
        for line in rest {
            let group = groups.entry((line.vat_percent, line.tax_case));
            group.or_insert((line, 0)).1 += line.priced();
        }
        for tax in open.iter().flat_map(|own| &own.taxes) {
            if let Some(group) = groups.get_mut(&(tax.percent, tax.tax_case)) {
                group.1 -= tax.priced(gross);
            }
        }
        groups.retain(|_, group| group.1 > 0);
        let whole: i128 = groups.values().map(|group| group.1).sum();
        if amount == 0 || amount > whole {
            return None;
        }
        let percent = self.percent.as_ref().map(|own| language.percent(own));
        let name = match (language, percent) {
            (Language::English, Some(own)) => {
                format!("Progress payment of {own} on order {}", order.0)
            }
            (Language::English, None) => format!("Progress payment on order {}", order.0),
            (Language::German, Some(own)) => format!("Abschlag {own} auf Auftrag {}", order.0),
            (Language::German, None) => format!("Abschlag auf Auftrag {}", order.0),
        };
        // Rounding the sum up to each group leaves no cent over.
        let (mut seen, mut given, mut lines) = (0, 0, Vec::new());
        for ((vat_percent, tax_case), (first, room)) in groups {
            seen += room;
            let upto = half_up(amount.checked_mul(seen)?, whole)?;
            let part = Money::from_minor(upto - given, Currency::EUR).ok()?;
            given = upto;
            if part.minor_units() == 0 {
                continue;
            }
            let one = Quantity::parse("1", FLAT_RATE).ok()?;
            let price = Decimal::new(part.minor_units(), 2).ok()?;
            lines.push(InvoiceLine {
                line_id: first.line_id,
                sku: String::new(),
                name: name.clone(),
                quantity: one.clone(),
                unit_price: UnitPrice::new(price, Currency::EUR, one).ok()?,
                discount_percent: None,
                order_discount: Money::zero(Currency::EUR).ok()?,
                net: part,
                gross: None,
                vat_percent,
                tax_case,
                performed_at: None,
                text: None,
            });
        }
        Some(lines)
    }
}

/// A progress invoice of an order with what no other invoice deducted from it yet. Kept at the
/// order, so that whatever changes it contends there.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct OpenProgress {
    #[serde(with = "uuid::serde::hyphenated")]
    pub invoice_id: Uuid,
    pub invoice_number: String,
    pub issued_at: String,
    pub taxes: Vec<Tax>,
}

/// What an invoice takes off for one progress invoice, as positive amounts.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Deduction {
    #[serde(with = "uuid::serde::hyphenated")]
    pub invoice_id: Uuid,
    pub invoice_number: String,
    pub issued_at: String,
    pub taxes: Vec<Tax>,
    pub net: Money,
    pub vat: Money,
    pub total: Money,
}

fn plus(tax: &mut Tax, other: &Tax, sign: i128) -> Option<()> {
    let sum = |own: &Money, more: &Money| {
        let cents = own.minor_units() + sign * more.minor_units();
        Money::from_minor(cents, Currency::EUR).ok()
    };
    tax.taxable = sum(&tax.taxable, &other.taxable)?;
    tax.amount = sum(&tax.amount, &other.amount)?;
    Some(())
}

fn same_group<'a>(taxes: &'a mut [Tax], tax: &Tax) -> Option<&'a mut Tax> {
    let key = (tax.percent, tax.tax_case);
    taxes
        .iter_mut()
        .find(|own| (own.percent, own.tax_case) == key)
}

impl OpenProgress {
    /// Takes a deduction or a credit note off, or with `sign` 1 gives a deduction back. `None`
    /// when it is more than there is.
    pub(crate) fn change(&mut self, taxes: &[Tax], sign: i128) -> Option<()> {
        for tax in taxes {
            let own = same_group(&mut self.taxes, tax)?;
            plus(own, tax, sign)?;
            if own.taxable.minor_units() < 0 {
                return None;
            }
        }
        Some(())
    }

    /// What is left of it before VAT, but for a cent of rounding.
    pub(crate) fn left(&self) -> Option<Money> {
        let net = self.taxes.iter().map(|tax| tax.taxable.minor_units());
        let net: i128 = net.sum();
        (net > 1).then(|| Money::from_minor(net, Currency::EUR).ok())?
    }
}

/// Deducts the progress invoices, the oldest first, as far as the taxes of the new invoice
/// cover them; what is left stays for the next one.
pub(super) fn deduct(open: &[OpenProgress], taxes: &mut [Tax]) -> Option<Vec<Deduction>> {
    let mut deductions = Vec::new();
    for own in open {
        let mut taken = Vec::new();
        for left in &own.taxes {
            let Some(billed) = same_group(taxes, left) else {
                continue;
            };
            let less = |one: Money, other: Money| {
                if one.minor_units() < other.minor_units() {
                    one
                } else {
                    other
                }
            };
            let part = Tax {
                taxable: less(left.taxable, billed.taxable),
                amount: less(left.amount, billed.amount),
                ..left.clone()
            };
            if part.taxable.minor_units() > 0 {
                plus(billed, &part, -1)?;
                taken.push(part);
            }
        }
        if !taken.is_empty() {
            let (net, vat, total) = sums(&taken)?;
            deductions.push(Deduction {
                invoice_id: own.invoice_id,
                invoice_number: own.invoice_number.clone(),
                issued_at: own.issued_at.clone(),
                taxes: taken,
                net,
                vat,
                total,
            });
        }
    }
    Some(deductions)
}

/// What the progress invoices of the order come to once an invoice deducts these.
pub(crate) fn deducted(
    open: &[OpenProgress],
    deductions: &[Deduction],
    sign: i128,
) -> Option<Vec<OpenProgress>> {
    let mut open = open.to_vec();
    for own in deductions {
        if let Some(progress) = open.iter_mut().find(|p| p.invoice_id == own.invoice_id) {
            progress.change(&own.taxes, sign)?;
        }
    }
    Some(open)
}

#[cfg(test)]
mod tests {
    use super::super::{
        Customer, Line, Offer, ServiceDone,
        invoice::{Billing, Invoice, Issue},
        parse_date,
    };
    use super::*;
    use serde_json::{Value, from_value, json};

    /// Services at 19 %, 7 % and without VAT, one of them at an odd price, less 3 %.
    fn offer(gross: bool) -> Offer {
        let example: Value = serde_json::from_str(include_str!(
            "../../../../contracts/examples/sales/invoice-v1.json"
        ))
        .unwrap();
        let customer: Customer = from_value(example["invoice"]["customer"].clone()).unwrap();
        let lines = ["1000.05", "333.33", "77.77", "500"].iter().enumerate();
        let lines = lines.map(|(index, amount)| {
            let one = Quantity::parse("1", FLAT_RATE).unwrap();
            let price = UnitPrice::new(amount.parse().unwrap(), Currency::EUR, one.clone());
            let (id, name) = (Uuid::from_u128(index as u128 + 1), format!("S-{index}"));
            Line::new(id, name.clone(), None, name, one, price.unwrap(), None).unwrap()
        });
        let discount = Some("3".parse().unwrap());
        Offer::total(customer, lines.collect(), discount, gross).unwrap()
    }

    /// An order as Sales keeps it: what is billed and the open progress invoices.
    struct Order {
        offer: Offer,
        billed: Vec<String>,
        open: Vec<OpenProgress>,
    }

    impl Order {
        fn issue(&mut self, what: Value, free: bool) -> Option<Invoice> {
            let mut command = json!({
                "command_id": Uuid::new_v4(), "expected_revision": 2,
                "vat_rates": [
                    {"line_id": Uuid::from_u128(3), "percent": "7"},
                    {"line_id": Uuid::from_u128(4), "percent": if free { "0" } else { "19" },
                     "tax_case": if free { "export" } else { "domestic" }},
                ],
            });
            for (key, value) in what.as_object().unwrap() {
                command[key] = value.clone();
            }
            let mut input: Issue = from_value(command).unwrap();
            if input.progress.is_none() {
                let billed = &input.service_line_ids;
                input.vat_rates.retain(|own| billed.contains(&own.line_id));
            }
            assert!(input.valid());
            let done: Vec<_> = (1..=4)
                .map(|id| ServiceDone {
                    line_id: Uuid::from_u128(id),
                    done_at: "2026-12-18T10:00:00Z".into(),
                    done_by: Uuid::from_u128(9),
                    done_by_name: None,
                })
                .collect();
            let mut invoice = Billing {
                order_id: Uuid::from_u128(6),
                order_number: "SO-00000001".into(),
                offer: &self.offer,
                shipments: &[],
                billed: &[],
                services_done: &done,
                billed_services: &self.billed,
                progress: &self.open,
                article_vat: &Default::default(),
                customer_now: None,
                customer_reference: None,
                small_business: false,
            }
            .issue(
                &input,
                parse_date("2026-12-21").unwrap(),
                Uuid::from_u128(9),
                "2026-12-21T09:00:00Z".into(),
                None,
            )?;
            invoice.invoice_number = format!("INV-{:08}", self.open.len() + 1);
            let services = input.service_line_ids.iter().map(Uuid::to_string);
            self.billed.extend(services);
            self.open = deducted(&self.open, &invoice.deductions, -1).unwrap();
            if invoice.progress.is_some() {
                self.open.push(OpenProgress {
                    invoice_id: invoice.id,
                    invoice_number: invoice.invoice_number.clone(),
                    issued_at: invoice.issued_at.clone(),
                    taxes: invoice.taxes.clone(),
                });
            }
            Some(invoice)
        }

        fn new(gross: bool) -> Self {
            Self {
                offer: offer(gross),
                billed: Vec::new(),
                open: Vec::new(),
            }
        }

        fn left(&self) -> usize {
            self.open.iter().filter_map(OpenProgress::left).count()
        }
    }

    fn services(ids: &[u128]) -> Value {
        let ids: Vec<_> = ids.iter().copied().map(Uuid::from_u128).collect();
        json!({"service_line_ids": ids})
    }

    fn percent(text: &str) -> Value {
        json!({"progress": {"percent": text}})
    }

    #[test]
    fn progress_and_final_invoice_come_to_the_order_per_rate_and_tax_case() {
        for gross in [false, true] {
            let whole = Order::new(gross)
                .issue(services(&[1, 2, 3, 4]), true)
                .unwrap();
            for parts in [&["30", "33.33"][..], &["10", "10", "10"], &["100"]] {
                let mut order = Order::new(gross);
                let mut invoices: Vec<Invoice> = (parts.iter())
                    .map(|part| order.issue(percent(part), true).unwrap())
                    .collect();
                assert_eq!(invoices[0].lines.len(), 3, "one line per rate and tax case");
                assert!(order.issue(percent("70.01"), true).is_none());
                let last = order.issue(services(&[1, 2, 3, 4]), true).unwrap();
                assert!(last.final_invoice && order.left() == 0);
                assert_eq!(last.deductions.len(), parts.len());
                assert_eq!((parts == ["100"]), last.total.minor_units() == 0);
                invoices.push(last);
                for tax in &whole.taxes {
                    let taxes = invoices.iter().flat_map(|own| &own.taxes);
                    let same = taxes
                        .filter(|own| (own.percent, own.tax_case) == (tax.percent, tax.tax_case));
                    let sum = same.fold((0, 0), |sum, own| {
                        let (net, vat) = (own.taxable.minor_units(), own.amount.minor_units());
                        (sum.0 + net, sum.1 + vat)
                    });
                    let of_order = (tax.taxable.minor_units(), tax.amount.minor_units());
                    assert_eq!(sum, of_order, "{gross} {parts:?} {tax:?}");
                }
            }
        }
    }

    #[test]
    fn a_part_delivery_deducts_what_it_covers_and_the_final_invoice_the_rest() {
        let mut order = Order::new(false);
        let amount = json!({"progress": {"amount": {"amount": "900.00", "currency": "EUR"}}});
        let first = order.issue(amount, true).unwrap();
        assert_eq!(first.net.minor_units(), 90_000);
        let part = order.issue(services(&[2, 3]), true).unwrap();
        // The line at 7 % is smaller than what was billed in advance at 19 %, not at 7 %.
        assert_eq!(part.taxes[1].taxable.minor_units(), 0);
        assert!(part.taxes[0].taxable.minor_units() > 0 && order.left() == 1);
        let before = order.open.clone();
        let last = order.issue(services(&[1, 4]), true).unwrap();
        assert!(last.final_invoice && order.left() == 0);
        let sum = [&first, &part, &last].map(|own| own.net.minor_units());
        assert_eq!(
            sum.iter().sum::<i128>(),
            order.offer.total_amount().minor_units()
        );
        // Cancelling the last invoice gives back what it deducted.
        let back = deducted(&order.open, &last.deductions, 1).unwrap();
        assert!(back[0].taxes == before[0].taxes);
        // Billed with VAT after all, the tax-free part of the advance has nothing to come off.
        order.billed.truncate(2);
        order.open = before;
        order.issue(services(&[1, 4]), false).unwrap();
        assert_eq!(order.left(), 1);
    }

    #[test]
    fn goods_are_billed_in_advance_up_to_what_no_invoice_bills_yet() {
        use super::super::{each, shipment::tests::shipment};
        let customer = offer(false).customer().clone();
        let id = Uuid::from_u128(1);
        let price = UnitPrice::new("25".parse().unwrap(), Currency::EUR, each("1").unwrap());
        let four = each("4").unwrap();
        let line = Line::new(
            id,
            "PUMP".into(),
            None,
            "Pump".into(),
            four,
            price.unwrap(),
            None,
        );
        let offer = Offer::total(customer, vec![line.unwrap()], None, false).unwrap();
        // Two deliveries of one piece each: the first is billed, the second is not.
        let shipments = [("1", 1), ("2", 2)].map(|(total, note)| {
            let mut own = shipment(note, &format!("DN-0000000{note}"), &[(id, "1", total)]);
            own.lines[0].sku = "PUMP".into();
            own.lines[0].product_revision = None;
            own
        });
        let billed = [shipments[0].shipment_id.to_string()];
        let issue = |amount: &str| {
            let input = json!({
                "command_id": Uuid::from_u128(7), "expected_revision": 2,
                "progress": {"amount": {"amount": amount, "currency": "EUR"}},
            });
            Billing {
                order_id: Uuid::from_u128(6),
                order_number: "SO-00000001".into(),
                offer: &offer,
                shipments: &shipments,
                billed: &billed,
                services_done: &[],
                billed_services: &[],
                progress: &[],
                article_vat: &Default::default(),
                customer_now: None,
                customer_reference: None,
                small_business: false,
            }
            .issue(
                &from_value(input).unwrap(),
                parse_date("2026-12-21").unwrap(),
                Uuid::from_u128(9),
                "2026-12-21T09:00:00Z".into(),
                None,
            )
        };
        assert!(issue("75.01").is_none());
        let invoice = issue("75.00").unwrap();
        assert!(!invoice.final_invoice && invoice.delivery_notes.is_empty());
        assert_eq!(invoice.total.amount(), "89.25");
    }
}
