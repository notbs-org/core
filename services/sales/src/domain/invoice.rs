//! Bill whole delivery notes and services done. Order terms and delivered quantities come only
//! from Sales. A service has no delivery note: its line is billed whole, once it is done.
use super::{Customer, Line, MAX_LINES, Offer, ServiceDone, Shipment, each, offer};
use nabs_values::{
    Currency, Decimal, FormattedText, Money, Quantity, Rounding, UnitPrice, percent_of,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use time::{Date, Duration};
use uuid::Uuid;

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Issue {
    #[serde(with = "uuid::serde::hyphenated")]
    pub command_id: Uuid,
    pub expected_revision: u32,
    /// The delivery notes to bill. Naming neither delivery notes nor services bills everything
    /// delivered or done and not billed yet.
    #[serde(default)]
    pub shipment_ids: Vec<Uuid>,
    /// The service lines to bill, each marked done.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_line_ids: Vec<Uuid>,
    /// Rates for some or all billed lines; the others take their article's VAT rate.
    #[serde(default)]
    pub vat_rates: Vec<Rate>,
    pub payment_days: Option<u16>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rate {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    pub percent: Decimal,
}

/// The rate when neither the command nor the article names one.
pub(crate) fn standard_vat() -> Option<Decimal> {
    Decimal::new(19, 0).ok()
}

impl Issue {
    pub fn rate(&self, line_id: Uuid) -> Option<Decimal> {
        self.vat_rates
            .iter()
            .find(|rate| rate.line_id == line_id)
            .map(|rate| rate.percent)
    }

    pub fn valid(&self) -> bool {
        let mut lines = HashSet::new();
        let mut notes = HashSet::new();
        let mut services = HashSet::new();
        !self.command_id.is_nil()
            && self.expected_revision > 0
            && self.payment_days.is_none_or(|days| days <= 365)
            && self.shipment_ids.len() <= 50
            && self
                .shipment_ids
                .iter()
                .all(|id| !id.is_nil() && notes.insert(id))
            && self.service_line_ids.len() <= MAX_LINES
            && self
                .service_line_ids
                .iter()
                .all(|id| !id.is_nil() && services.insert(id))
            && self.vat_rates.len() <= MAX_LINES
            && self.vat_rates.iter().all(|rate| {
                !rate.line_id.is_nil()
                    && lines.insert(rate.line_id)
                    && offer::valid_percent(Some(&rate.percent))
            })
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Invoice {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    pub invoice_number: String,
    #[serde(with = "uuid::serde::hyphenated")]
    pub order_id: Uuid,
    pub order_number: String,
    pub issued_at: String,
    #[serde(with = "uuid::serde::hyphenated")]
    pub issued_by: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_by_name: Option<String>,
    pub letterhead_revision: Option<u32>,
    pub customer: Customer,
    pub payment_days: u16,
    pub due_date: String,
    pub final_invoice: bool,
    pub delivery_notes: Vec<Note>,
    pub lines: Vec<InvoiceLine>,
    pub taxes: Vec<Tax>,
    pub net: Money,
    pub vat: Money,
    pub total: Money,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Note {
    #[serde(with = "uuid::serde::hyphenated")]
    pub shipment_id: Uuid,
    pub delivery_note_number: String,
    pub shipped_at: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct InvoiceLine {
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    /// Absent for a free line of the order.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sku: String,
    pub name: String,
    pub quantity: Quantity,
    pub unit_price: UnitPrice,
    pub discount_percent: Option<Decimal>,
    pub order_discount: Money,
    pub net: Money,
    pub vat_percent: Decimal,
    /// When the service was done; goods name their delivery notes instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub performed_at: Option<String>,
    /// The order line's text, printed under the article name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<FormattedText>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Tax {
    pub percent: Decimal,
    pub taxable: Money,
    pub amount: Money,
}

// Price the cumulative quantity, then subtract what was priced before. Rounding each
// shipment independently could charge an extra cent for each split of a price per 100.
fn priced(line: &Line, count: i128) -> Option<i128> {
    if count == 0 {
        return Some(0);
    }
    let quantity = each(&count.to_string()).ok()?;
    if quantity.value > line.quantity.value {
        return None;
    }
    Some(line.with_quantity(quantity).ok()?.net.minor_units())
}

fn eur(minor: i128) -> Option<Money> {
    Money::from_minor(minor, Currency::EUR).ok()
}

pub(crate) struct Billing<'a> {
    pub order_id: Uuid,
    pub order_number: String,
    pub offer: &'a Offer,
    pub shipments: &'a [Shipment],
    pub billed: &'a [String],
    pub services_done: &'a [ServiceDone],
    pub billed_services: &'a [String],
    /// The VAT rate of each Master Data article by SKU, for lines the command does not rate.
    pub article_vat: &'a HashMap<String, Decimal>,
}

impl Billing<'_> {
    pub fn issue(
        &self,
        input: &Issue,
        today: Date,
        actor: Uuid,
        issued_at: String,
        letterhead_revision: Option<u32>,
    ) -> Option<Invoice> {
        let mut counts = BTreeMap::<Uuid, (i128, i128)>::new();
        let mut notes = Vec::new();
        let billed: HashSet<_> = self.billed.iter().map(String::as_str).collect();
        for shipment in self.shipments {
            let old = billed.contains(shipment.shipment_id.to_string().as_str());
            if input.shipment_ids.contains(&shipment.shipment_id) {
                if old {
                    return None;
                }
                notes.push(Note {
                    shipment_id: shipment.shipment_id,
                    delivery_note_number: shipment.delivery_note_number.clone(),
                    shipped_at: shipment.shipped_at.clone(),
                });
            } else if !old {
                continue;
            }
            if !shipment.valid() {
                return None;
            }
            for item in &shipment.lines {
                let line = self
                    .offer
                    .lines()
                    .iter()
                    .find(|line| line.id == item.line_id)?;
                if line.is_service()
                    || item.sku != line.sku
                    || item.product_revision != line.product_revision
                {
                    return None;
                }
                let (before, now) = counts.entry(item.line_id).or_default();
                if old {
                    *before += item.quantity.value.units();
                } else {
                    *now += item.quantity.value.units();
                }
            }
        }
        if notes.len() != input.shipment_ids.len()
            || notes.is_empty() && input.service_line_ids.is_empty()
        {
            return None;
        }
        // Every line's net billed before and with this invoice. A service is billed whole.
        let service = |line: &Line, billed: bool| {
            if billed { line.net.minor_units() } else { 0 }
        };
        let mut subtotal = 0;
        let mut services = 0;
        for line in self.offer.lines() {
            if line.is_service() {
                let old = self.billed_services.contains(&line.id.to_string());
                if input.service_line_ids.contains(&line.id) {
                    if old {
                        return None;
                    }
                    services += 1;
                }
                subtotal += service(line, old);
            } else {
                subtotal += priced(line, counts.entry(line.id).or_default().0)?;
            }
        }
        if services != input.service_line_ids.len() {
            return None;
        }
        let discount = |cents| match self.offer.discount() {
            Some((rate, _)) => Some(
                percent_of(&eur(cents)?, rate, Rounding::COMMERCIAL)
                    .ok()?
                    .minor_units(),
            ),
            None => Some(0),
        };
        let mut final_invoice = true;
        let mut groups = BTreeMap::<Decimal, i128>::new();
        let mut lines = Vec::new();
        let mut rated = 0;
        for line in self.offer.lines() {
            let (increment, quantity, performed_at) = if line.is_service() {
                let now = input.service_line_ids.contains(&line.id);
                final_invoice &= now || self.billed_services.contains(&line.id.to_string());
                if !now {
                    continue;
                }
                let done = self
                    .services_done
                    .iter()
                    .find(|done| done.line_id == line.id)?;
                let quantity = line.quantity.clone();
                (service(line, true), quantity, Some(done.done_at.clone()))
            } else {
                let &(before, now) = counts.get(&line.id)?;
                final_invoice &= before + now == line.quantity.value.units();
                if now == 0 {
                    continue;
                }
                let increment = priced(line, before + now)? - priced(line, before)?;
                (increment, each(&now.to_string()).ok()?, None)
            };
            let rate = match input.rate(line.id) {
                Some(rate) => {
                    rated += 1;
                    rate
                }
                None => line
                    .product_revision
                    .is_none()
                    .then(|| self.article_vat.get(&line.sku).copied())
                    .flatten()
                    .or_else(standard_vat)?,
            };
            let allowance = discount(subtotal + increment)? - discount(subtotal)?;
            subtotal += increment;
            let net = eur(increment - allowance)?;
            *groups.entry(rate).or_default() += net.minor_units();
            lines.push(InvoiceLine {
                line_id: line.id,
                sku: line.sku.clone(),
                name: line.name.clone(),
                quantity,
                unit_price: line.unit_price.clone(),
                discount_percent: line.discount_percent,
                order_discount: eur(allowance)?,
                net,
                vat_percent: rate,
                performed_at,
                text: line.text.clone(),
            });
        }
        // Every rate the command names must belong to a line it bills.
        if rated != input.vat_rates.len() {
            return None;
        }
        let mut taxes = Vec::new();
        for (percent, cents) in groups {
            let taxable = eur(cents)?;
            let amount = percent_of(&taxable, &percent, Rounding::COMMERCIAL).ok()?;
            taxes.push(Tax {
                percent,
                taxable,
                amount,
            });
        }
        let net = Money::sum(Currency::EUR, lines.iter().map(|l| &l.net)).ok()?;
        let vat = Money::sum(Currency::EUR, taxes.iter().map(|t| &t.amount)).ok()?;
        let total = net.checked_add(&vat).ok()?;
        let customer = self.offer.customer().clone();
        let payment_days = input.payment_days.unwrap_or(customer.profile.payment_days);
        Some(Invoice {
            id: input.command_id,
            invoice_number: String::new(),
            order_id: self.order_id,
            order_number: self.order_number.clone(),
            issued_by: actor,
            issued_by_name: None,
            issued_at,
            letterhead_revision,
            customer,
            payment_days,
            due_date: today
                .checked_add(Duration::days(payment_days.into()))?
                .to_string(),
            final_invoice,
            delivery_notes: notes,
            lines,
            taxes,
            net,
            vat,
            total,
        })
    }
}

#[test]
fn split_deliveries_reconcile_discounts_and_cannot_be_billed_twice() {
    use super::shipment::tests::shipment;
    use serde_json::{Value, from_value, to_value};
    let example: Value = serde_json::from_str(include_str!(
        "../../../../contracts/examples/sales/invoice-v1.json"
    ))
    .unwrap();
    let expected = &example["invoice"];
    let mut input: Issue = from_value(example["issue"].clone()).unwrap();
    let id = input.vat_rates[0].line_id;
    let line = Line::new(
        id,
        "NM-1000".into(),
        Some("A".into()),
        "Motor".into(),
        each("2").unwrap(),
        from_value(expected["lines"][0]["unit_price"].clone()).unwrap(),
        Some("10".parse().unwrap()),
    )
    .unwrap();
    let offer = Offer::total(
        from_value(expected["customer"].clone()).unwrap(),
        vec![line],
        Some("10".parse().unwrap()),
    )
    .unwrap();
    let first = input.shipment_ids[0];
    let second = Uuid::from_u128(2);
    let shipments = [
        shipment(first.as_u128(), "DN-00000001", &[(id, "1", "1")]),
        shipment(second.as_u128(), "DN-00000002", &[(id, "1", "2")]),
    ];
    let mut billing = Billing {
        order_id: from_value(expected["order_id"].clone()).unwrap(),
        order_number: "SO-00000001".into(),
        offer: &offer,
        shipments: &shipments,
        billed: &[],
        services_done: &[],
        billed_services: &[],
        article_vat: &HashMap::new(),
    };
    let issue = |b: &Billing<'_>, i: &Issue| {
        b.issue(
            i,
            super::parse_date("2026-12-17").unwrap(),
            from_value(expected["issued_by"].clone()).unwrap(),
            "2026-12-17T09:00:00Z".into(),
            Some(1),
        )
    };
    let mut partial = issue(&billing, &input).unwrap();
    partial.invoice_number = "INV-00000001".into();
    assert_eq!(&to_value(&partial).unwrap(), expected);
    input.shipment_ids.push(second);
    let all = issue(&billing, &input).unwrap();
    assert!(all.final_invoice);
    assert_eq!(&all.net, offer.total_amount());
    let billed = [first.to_string()];
    billing.billed = &billed;
    assert!(issue(&billing, &input).is_none());
    input.shipment_ids = vec![second];
    let last = issue(&billing, &input).unwrap();
    assert!(last.final_invoice);
    assert_eq!(partial.net.checked_add(&last.net).unwrap(), all.net);
    input.shipment_ids.push(second);
    assert!(!input.valid());
    // Unrated lines take the article's rate, or the standard rate without one.
    input.shipment_ids = vec![second];
    input.vat_rates.clear();
    assert!(input.valid());
    let standard = issue(&billing, &input).unwrap();
    assert_eq!(standard.lines[0].vat_percent, "19".parse().unwrap());
    // A Manufacturing product is no Master Data article; only articles take their own rate.
    let reduced = HashMap::from([("NM-1000".to_owned(), "7".parse().unwrap())]);
    billing.article_vat = &reduced;
    assert_eq!(
        standard.lines[0].vat_percent,
        issue(&billing, &input).unwrap().lines[0].vat_percent
    );
    let article = Line::new(
        id,
        "NM-1000".into(),
        None,
        "Motor".into(),
        each("2").unwrap(),
        from_value(expected["lines"][0]["unit_price"].clone()).unwrap(),
        None,
    )
    .unwrap();
    let customer = from_value(expected["customer"].clone()).unwrap();
    let offer = Offer::total(customer, vec![article], None).unwrap();
    let mut shipments = shipments.clone();
    for line in shipments.iter_mut().flat_map(|s| s.lines.iter_mut()) {
        line.product_revision = None;
    }
    billing.offer = &offer;
    billing.shipments = &shipments;
    let article = issue(&billing, &input).unwrap();
    assert_eq!(article.lines[0].vat_percent, "7".parse().unwrap());
    // A rate for a line the invoice does not bill is refused.
    input.vat_rates.push(Rate {
        line_id: Uuid::from_u128(9),
        percent: "7".parse().unwrap(),
    });
    assert!(issue(&billing, &input).is_none());
}

#[test]
fn a_mixed_order_bills_goods_by_delivery_note_and_services_once_done() {
    use super::shipment::tests::shipment;
    use serde_json::{Value, from_value, json};
    let example: Value = serde_json::from_str(include_str!(
        "../../../../contracts/examples/sales/invoice-v1.json"
    ))
    .unwrap();
    let customer: Customer = from_value(example["invoice"]["customer"].clone()).unwrap();
    let line = |id: u128, sku: &str, quantity: &str, unit: &str, amount: &str| {
        let price = json!({"amount": amount, "currency": "EUR",
                           "per": {"value": "1", "unit": unit}});
        let mut line = Line::new(
            Uuid::from_u128(id),
            sku.into(),
            None,
            sku.into(),
            Quantity::parse(quantity, unit).unwrap(),
            from_value(price).unwrap(),
            None,
        )
        .unwrap();
        line.text = Some(format!("Text **{sku}**").parse().unwrap());
        line
    };
    let (goods, hours, flat) = (
        line(1, "MACHINE", "2", "EA", "1000.05"),
        line(2, "TRAINING", "1.5", "H", "110"),
        line(3, "SETUP", "1", "LS", "450"),
    );
    let discount = Some("3".parse().unwrap());
    let offer = Offer::total(customer, vec![hours, goods, flat], discount).unwrap();
    let shipments = [shipment(
        8,
        "DN-00000001",
        &[(Uuid::from_u128(1), "2", "2")],
    )]
    .map(|mut note| {
        note.lines[0].sku = "MACHINE".into();
        note.lines[0].product_revision = None;
        note
    });
    let done = |id: u128, day: &str| ServiceDone {
        line_id: Uuid::from_u128(id),
        done_at: format!("{day}T10:00:00Z"),
        done_by: Uuid::from_u128(9),
        done_by_name: None,
    };
    let services = [done(2, "2026-12-18"), done(3, "2026-12-19")];
    let vat = HashMap::new();
    let bill = |notes: &[u128], lines: &[u128], billed: (&[String], &[String]), done| {
        let input = Issue {
            command_id: Uuid::from_u128(7),
            expected_revision: 2,
            shipment_ids: notes.iter().copied().map(Uuid::from_u128).collect(),
            service_line_ids: lines.iter().copied().map(Uuid::from_u128).collect(),
            vat_rates: Vec::new(),
            payment_days: None,
        };
        Billing {
            order_id: Uuid::from_u128(6),
            order_number: "SO-00000001".into(),
            offer: &offer,
            shipments: &shipments,
            billed: billed.0,
            services_done: done,
            billed_services: billed.1,
            article_vat: &vat,
        }
        .issue(
            &input,
            super::parse_date("2026-12-21").unwrap(),
            Uuid::from_u128(9),
            "2026-12-21T09:00:00Z".into(),
            None,
        )
    };
    let id = |id: u128| Uuid::from_u128(id).to_string();
    let none: (&[String], &[String]) = (&[], &[]);
    // Everything at once is the order total to the cent: (165 + 2000.10 + 450) less 3 %.
    let all = bill(&[8], &[2, 3], none, &services).unwrap();
    assert_eq!(&all.net, offer.total_amount());
    assert_eq!(all.net.amount(), "2536.65");
    assert!(all.final_invoice && all.delivery_notes.len() == 1);
    assert_eq!(all.lines[0].quantity.to_string(), "1.5 H");
    let day = Some("2026-12-18T10:00:00Z");
    assert_eq!(all.lines[0].performed_at.as_deref(), day);
    assert_eq!(all.lines[1].performed_at, None);
    assert_eq!(
        all.lines[2].text.as_ref().unwrap().as_str(),
        "Text **SETUP**"
    );
    // The goods first, then each service, add up to the same.
    let goods = bill(&[8], &[], none, &services).unwrap();
    assert!(!goods.final_invoice);
    let first = bill(&[], &[2], (&[id(8)], &[]), &services).unwrap();
    assert!(!first.final_invoice && first.delivery_notes.is_empty());
    let last = bill(&[], &[3], (&[id(8)], &[id(2)]), &services).unwrap();
    assert!(last.final_invoice);
    let parts = [&goods.net, &first.net, &last.net];
    assert_eq!(Money::sum(Currency::EUR, parts).unwrap(), all.net);
    // Not twice, not before it is done, never the goods as a service, and never nothing.
    assert!(bill(&[], &[2], (&[id(8)], &[id(2)]), &services).is_none());
    assert!(bill(&[], &[3], none, &services[..1]).is_none());
    assert!(bill(&[], &[1], none, &services).is_none());
    assert!(bill(&[], &[], none, &services).is_none());

    let mut invoice = first;
    invoice.invoice_number = "INV-00000002".into();
    let mut seller = super::letterhead_fixture();
    let xml = super::einvoice::render(&invoice, &seller).unwrap();
    assert!(xml.contains(r#"<ram:BilledQuantity unitCode="HUR">1.5<"#));
    assert!(xml.contains("20261218</udt:DateTimeString></ram:OccurrenceDateTime>"));
    seller.logo = None;
    let pdf = super::render_invoice(&invoice, Some(&seller));
    let printed = String::from_utf8_lossy(&pdf);
    for expected in ["(1,5 Std.)", "Erbracht am 18.12.2026", "(TRAINING)"] {
        assert!(printed.contains(expected), "{expected}");
    }
}
