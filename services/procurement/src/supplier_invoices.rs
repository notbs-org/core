//! Invoice verification: a supplier's e-invoice checked against its purchase order and what
//! was received.
//!
//! Procurement owns only the check (#802, #804): the received invoice (original file, checksum,
//! the fields read from it), its match against order and receipt, and a person's decision to
//! approve or dispute it. Whether an approved invoice is paid is a status, nothing more; there is
//! no ledger, posting or open-item accounting here.
//!
//! Every rule and tolerance is explicit below. Amounts may differ by at most one cent
//! ([`AMOUNT_TOLERANCE_CENTS`]) for rounding; prices and quantities must be exact.
pub(crate) mod einvoice;
pub(crate) mod exports;
pub(crate) mod store;

use crate::{
    manual_drafts::optional_id,
    order_purchasing::{
        Amount, Unit,
        store::{PurchaseOrder, State as OrderState},
    },
    partners::Supplier,
    wire::canonical_id,
};
use einvoice::{DocumentKind, Invoice, Line};
use nabs_values::Decimal;
use num_bigint::BigInt;
use num_integer::Integer;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

/// Rounding differences up to one cent are not a deviation.
pub(crate) const AMOUNT_TOLERANCE_CENTS: i128 = 1;

/// Unit codes (UN/ECE Recommendation 20) that mean whole pieces, as purchase orders count.
const PIECE_UNITS: [&str; 4] = ["H87", "C62", "EA", "PCE"];

/// The codes of the same recommendation for what purchase orders measure. Its codes for minutes
/// and litres are the ones used here.
const MEASURES: [(&str, &str); 11] = [
    ("GRM", "G"),
    ("KGM", "KG"),
    ("TNE", "T"),
    ("MMT", "MM"),
    ("CMT", "CM"),
    ("MTR", "M"),
    ("MTK", "M2"),
    ("MTQ", "M3"),
    ("MLT", "ML"),
    ("LTR", "L"),
    ("HUR", "H"),
];

/// Whether an invoice's unit code means the unit an order line is counted in.
fn same_unit(code: &str, ordered: Amount) -> bool {
    let unit = ordered.1;
    code == unit.as_str()
        || ordered.whole() && PIECE_UNITS.contains(&code)
        || MEASURES.contains(&(code, unit.as_str()))
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckState {
    /// Every rule holds.
    Matched,
    /// At least one deviation; see the list.
    Exception,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct Deviation {
    /// A stable code, e.g. `price` or `quantity_not_received`.
    pub code: String,
    /// The difference in plain words.
    pub message: String,
    /// The invoice line it is about, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct OrderRef {
    #[serde(with = "canonical_id")]
    pub purchase_order_id: Uuid,
    pub purchase_order_number: String,
    pub supplier: Supplier,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct LineMatch {
    /// The invoice line number.
    pub line: String,
    #[serde(default, with = "optional_id", skip_serializing_if = "Option::is_none")]
    pub purchase_line_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sku: Option<String>,
    pub quantity: Decimal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordered: Option<Counted>,
    /// Received so far; none for a text line, which is never received into the warehouse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received: Option<Counted>,
    /// On other supplier invoices for the same order line that are not disputed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invoiced_before: Option<Decimal>,
    /// The ordered net price per one unit as text, e.g. `11.90`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordered_price: Option<String>,
}

/// An ordered or received amount: a number for pieces, a quantity with its unit for a measure.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum Counted {
    Pieces(i64),
    Measure(Amount),
}

impl From<Amount> for Counted {
    fn from(amount: Amount) -> Self {
        if amount.whole() {
            Self::Pieces(amount.0)
        } else {
            Self::Measure(amount)
        }
    }
}

impl Counted {
    pub(crate) fn unit(self) -> Unit {
        match self {
            Self::Pieces(_) => Unit::count(),
            Self::Measure(amount) => amount.1,
        }
    }
}

/// The result of checking an invoice.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct Check {
    pub state: CheckState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purchase_order: Option<OrderRef>,
    pub lines: Vec<LineMatch>,
    /// The net amount of the invoiced quantities at the ordered prices, when every line matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_net: Option<String>,
    pub deviations: Vec<Deviation>,
}

/// The company as invoices are addressed to it.
#[derive(Deserialize)]
pub(crate) struct Addressee {
    #[serde(rename = "legal_name")]
    pub name: String,
    #[serde(default)]
    pub vat_id: Option<String>,
}

impl Check {
    /// Adds a deviation when the invoice is made out to somebody else. `ours` are the names the
    /// company has or had; without any, or without a buyer on the invoice, nothing is said.
    pub(crate) fn addressed_to(&mut self, invoice: &Invoice, ours: &[Addressee]) {
        let name = invoice.buyer_name.as_deref().unwrap_or_default();
        let vat_id = invoice.buyer_vat_id.as_deref().unwrap_or_default();
        let theirs = if name.is_empty() { vat_id } else { name };
        let (Some(now), false) = (ours.first(), theirs.is_empty()) else {
            return;
        };
        let plain = |name: &str| {
            let name = name.to_lowercase();
            let name = name
                .replace('ä', "ae")
                .replace('ö', "oe")
                .replace('ü', "ue");
            normalized(&name.replace('ß', "ss"))
        };
        let same = |ours: &Addressee| {
            let known = ours.vat_id.as_deref().map(normalized).unwrap_or_default();
            !known.is_empty() && known == normalized(vat_id)
                || same_supplier(&plain(name), &plain(&ours.name))
        };
        if ours.iter().any(same) {
            return;
        }
        self.state = CheckState::Exception;
        self.deviations.insert(
            0,
            Deviation {
                code: "buyer".into(),
                message: format!("The invoice is made out to {theirs}, not to {}", now.name),
                line: None,
            },
        );
    }

    /// What the lines cost beyond the ordered price, as "NM-SENSOR: 25 × 3.59 = 89.75".
    pub(crate) fn price_differences(&self, invoice: &Invoice) -> Vec<String> {
        let difference = |matched: &LineMatch| {
            let line = invoice.lines.iter().find(|line| line.id == matched.line)?;
            // Kept with two decimals ("11.90"); a decimal has no trailing zeros.
            let (whole, fraction) = matched.ordered_price.as_deref()?.split_once('.')?;
            let price = format!("{whole}.{}", fraction.trim_end_matches('0'));
            let ordered: Decimal = price.trim_end_matches('.').parse().ok()?;
            // With a discount or charge on the line, the price alone does not say what it costs.
            if Some(line.price_basis) != Decimal::new(1, 0).ok()
                || !adjustment_text(line).is_empty()
            {
                return None;
            }
            let each = line.unit_price.checked_sub(&ordered).ok()?;
            if each == Decimal::ZERO {
                return None;
            }
            Some(format!(
                "{}: {} × {} = {}",
                matched.sku.as_deref().unwrap_or(&line.name),
                line.quantity,
                price_text(&each, &line.price_basis),
                money_text(line_cents(&line.quantity, &each, &line.price_basis)?)
            ))
        };
        self.lines.iter().filter_map(difference).collect()
    }
}

// --- exact arithmetic --------------------------------------------------------

fn big(value: &Decimal) -> BigInt {
    BigInt::from(value.units())
}

fn pow10(exponent: u32) -> BigInt {
    BigInt::from(10u8).pow(exponent)
}

/// `numerator / denominator` rounded half away from zero.
fn round(numerator: &BigInt, denominator: &BigInt) -> Option<i128> {
    if *denominator == BigInt::from(0) {
        return None;
    }
    let (quotient, remainder) = numerator.div_rem(denominator);
    let twice: BigInt = remainder.clone() * 2;
    let away = twice.magnitude() >= denominator.magnitude();
    let quotient = if away {
        if (remainder.sign() == num_bigint::Sign::Minus)
            != (denominator.sign() == num_bigint::Sign::Minus)
        {
            quotient - 1
        } else {
            quotient + 1
        }
    } else {
        quotient
    };
    i128::try_from(quotient).ok()
}

/// An amount in cents, rounded half up.
pub(crate) fn cents(value: &Decimal) -> Option<i128> {
    round(&(big(value) * 100), &pow10(u32::from(value.scale())))
}

/// `quantity × price / basis` in cents, rounded once.
fn line_cents(quantity: &Decimal, price: &Decimal, basis: &Decimal) -> Option<i128> {
    let numerator = big(quantity) * big(price) * pow10(u32::from(basis.scale())) * 100;
    let denominator = big(basis) * pow10(u32::from(quantity.scale()) + u32::from(price.scale()));
    round(&numerator, &denominator)
}

/// `basis × percent / 100` in cents.
fn percent_cents(basis: &Decimal, percent: &Decimal) -> Option<i128> {
    round(
        &(big(basis) * big(percent)),
        &pow10(u32::from(basis.scale()) + u32::from(percent.scale())),
    )
}

/// Whether `a / a_per` equals `b / b_per` exactly.
fn same_price(a: &Decimal, a_per: &Decimal, b: &Decimal, b_per: &Decimal) -> bool {
    let scale = |x: &Decimal, y: &Decimal| u32::from(x.scale()) + u32::from(y.scale());
    let left = big(a) * big(b_per) * pow10(scale(b, a_per));
    let right = big(b) * big(a_per) * pow10(scale(a, b_per));
    left == right
}

pub(crate) fn money_text(cents: i128) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let cents = cents.unsigned_abs();
    format!("{sign}{}.{:02}", cents / 100, cents % 100)
}

/// A price per one unit as text with at least two decimals, e.g. `12.40` or `0.125`.
fn price_text(price: &Decimal, basis: &Decimal) -> String {
    let one = Decimal::new(1, 0).ok();
    let text = if Some(*basis) == one {
        price.to_string()
    } else {
        return format!(
            "{} per {}",
            price_text(price, &one.unwrap_or(*basis)),
            basis
        );
    };
    match text.split_once('.') {
        None => format!("{text}.00"),
        Some((_, fraction)) if fraction.len() == 1 => format!("{text}0"),
        Some(_) => text,
    }
}

fn close(a: Option<i128>, b: Option<i128>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if (a - b).abs() <= AMOUNT_TOLERANCE_CENTS)
}

fn normalized(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

/// The seller's name names the ordered supplier: equal, or one contains the other, ignoring
/// case, spaces and punctuation ("Example Sensors GmbH" and "EXAMPLE SENSORS").
fn same_supplier(seller: &str, supplier: &str) -> bool {
    let (seller, supplier) = (normalized(seller), normalized(supplier));
    !seller.is_empty()
        && !supplier.is_empty()
        && (seller.contains(&supplier) || supplier.contains(&seller))
}

/// The one purchase order number in a reference as suppliers write it: `PO-00000042`,
/// `Your order PO 00000042 of Dec 1`. Two different numbers name no order.
pub(crate) fn order_number(reference: &str) -> Option<String> {
    let text = reference.to_ascii_uppercase();
    let mut found = None;
    for (at, code) in text.match_indices("PO") {
        if text[..at].ends_with(char::is_alphanumeric) {
            continue;
        }
        let digits: String = text[at + code.len()..]
            .trim_start_matches([' ', '-'])
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if (8..=19).contains(&digits.len()) {
            let number = format!("PO-{digits}");
            if found.as_ref().is_some_and(|known| *known != number) {
                return None;
            }
            found = Some(number);
        }
    }
    found
}

/// The key that makes two invoices the same: the seller's VAT ID, else their name, and the
/// invoice number, both without case, spaces or punctuation.
pub(crate) fn duplicate_key(invoice: &Invoice) -> String {
    let seller = invoice
        .seller
        .vat_id
        .as_deref()
        .map(normalized)
        .filter(|id| !id.is_empty())
        .map_or_else(
            || format!("name:{}", normalized(&invoice.seller.name)),
            |id| format!("vat:{id}"),
        );
    format!("{seller}|{}", normalized(&invoice.number))
}

// --- the check ---------------------------------------------------------------

struct Deviations(Vec<Deviation>);

impl Deviations {
    fn add(&mut self, code: &str, line: Option<&str>, message: String) {
        self.0.push(Deviation {
            code: code.into(),
            message,
            line: line.map(str::to_owned),
        });
    }
}

/// The line's own discount or charge as text after its price; empty without one.
fn adjustment_text(line: &Line) -> String {
    match line.adjustment.as_ref().and_then(cents) {
        None | Some(0) => String::new(),
        Some(cents) if cents < 0 => format!(" less {}", money_text(-cents)),
        Some(cents) => format!(" plus {}", money_text(cents)),
    }
}

/// The invoice's own arithmetic: lines, totals and VAT.
fn check_arithmetic(invoice: &Invoice, out: &mut Deviations) {
    let totals = &invoice.totals;
    let mut line_sum = Some(0i128);
    for line in &invoice.lines {
        let computed = line_cents(&line.quantity, &line.unit_price, &line.price_basis)
            .zip(cents(&line.adjustment.unwrap_or(Decimal::ZERO)))
            .map(|(amount, adjustment)| amount + adjustment);
        let stated = cents(&line.net);
        line_sum = line_sum.zip(stated).map(|(sum, net)| sum + net);
        if !close(computed, stated) {
            out.add(
                "line_amount",
                Some(&line.id),
                format!(
                    "Line {}: {} × {}{} is {}, but the line says {}",
                    line.id,
                    line.quantity,
                    price_text(&line.unit_price, &line.price_basis),
                    adjustment_text(line),
                    computed.map_or_else(|| "?".into(), money_text),
                    money_text(stated.unwrap_or_default()),
                ),
            );
        }
    }
    let stated_lines = cents(&totals.lines);
    if !close(line_sum, stated_lines) {
        out.add(
            "line_total",
            None,
            format!(
                "The lines add up to {}, but the invoice says {}",
                money_text(line_sum.unwrap_or_default()),
                money_text(stated_lines.unwrap_or_default())
            ),
        );
    }
    let net = stated_lines
        .zip(cents(&totals.allowances.unwrap_or(Decimal::ZERO)))
        .zip(cents(&totals.charges.unwrap_or(Decimal::ZERO)))
        .map(|((lines, allowances), charges)| lines - allowances + charges);
    if !close(net, cents(&totals.net)) {
        out.add(
            "net_total",
            None,
            format!(
                "Lines, allowances and charges give a net amount of {}, but the invoice says {}",
                money_text(net.unwrap_or_default()),
                money_text(cents(&totals.net).unwrap_or_default())
            ),
        );
    }
    let mut vat_sum = Some(0i128);
    for breakdown in &invoice.vat {
        vat_sum = vat_sum
            .zip(cents(&breakdown.amount))
            .map(|(sum, amount)| sum + amount);
        let percent = breakdown.percent.unwrap_or(Decimal::ZERO);
        let expected = percent_cents(&breakdown.basis, &percent);
        if !close(expected, cents(&breakdown.amount)) {
            out.add(
                "vat_amount",
                None,
                format!(
                    "VAT {}% of {} is {}, but the invoice says {}",
                    percent,
                    money_text(cents(&breakdown.basis).unwrap_or_default()),
                    money_text(expected.unwrap_or_default()),
                    money_text(cents(&breakdown.amount).unwrap_or_default())
                ),
            );
        }
        let rates = ["19", "7"];
        if breakdown.category == "S" && !rates.contains(&percent.to_string().as_str()) {
            out.add(
                "vat_rate",
                None,
                format!("VAT rate {percent}% is neither the standard 19% nor the reduced 7%"),
            );
        }
        if totals.allowances.is_none() && totals.charges.is_none() {
            let basis = invoice
                .lines
                .iter()
                .filter(|line| {
                    line.vat_category.as_deref() == Some(breakdown.category.as_str())
                        && line.vat_percent.unwrap_or(Decimal::ZERO) == percent
                })
                .try_fold(0i128, |sum, line| cents(&line.net).map(|net| sum + net));
            if !close(basis, cents(&breakdown.basis)) {
                out.add(
                    "vat_basis",
                    None,
                    format!(
                        "The lines with VAT {}% add up to {}, but the VAT basis says {}",
                        percent,
                        money_text(basis.unwrap_or_default()),
                        money_text(cents(&breakdown.basis).unwrap_or_default())
                    ),
                );
            }
        }
    }
    if invoice.vat.is_empty() && !totals.vat.is_zero() {
        out.add(
            "vat_total",
            None,
            "The invoice states VAT without a VAT breakdown".into(),
        );
    } else if !close(vat_sum, cents(&totals.vat)) {
        out.add(
            "vat_total",
            None,
            format!(
                "The VAT breakdown adds up to {}, but the invoice says {}",
                money_text(vat_sum.unwrap_or_default()),
                money_text(cents(&totals.vat).unwrap_or_default())
            ),
        );
    }
    let gross = cents(&totals.net)
        .zip(cents(&totals.vat))
        .map(|(n, v)| n + v);
    if !close(gross, cents(&totals.gross)) {
        out.add(
            "gross_total",
            None,
            format!(
                "Net plus VAT is {}, but the invoice says {}",
                money_text(gross.unwrap_or_default()),
                money_text(cents(&totals.gross).unwrap_or_default())
            ),
        );
    }
    let due = cents(&totals.gross)
        .zip(cents(&totals.prepaid.unwrap_or(Decimal::ZERO)))
        .map(|(g, p)| g - p);
    if !close(due, cents(&totals.due)) {
        out.add(
            "amount_due",
            None,
            format!(
                "Gross less prepaid is {}, but the amount due says {}",
                money_text(due.unwrap_or_default()),
                money_text(cents(&totals.due).unwrap_or_default())
            ),
        );
    }
}

/// The order line an invoice line is for: the buyer's article number (our SKU), the seller's
/// article number, the order line position, or else the same name.
fn order_line<'o>(
    line: &einvoice::Line,
    order: &'o PurchaseOrder,
) -> Option<(usize, &'o crate::order_purchasing::store::Line)> {
    let same = |a: &str, b: &str| a.trim().eq_ignore_ascii_case(b.trim());
    let lines = || order.lines.iter().enumerate();
    fn sku(ordered: &crate::order_purchasing::store::Line) -> Option<&str> {
        ordered.line.part.as_ref().map(|part| part.sku.as_str())
    }
    line.buyer_item_id
        .as_deref()
        .and_then(|id| lines().find(|(_, o)| sku(o).is_some_and(|sku| same(sku, id))))
        .or_else(|| {
            line.seller_item_id.as_deref().and_then(|id| {
                lines().find(|(_, o)| {
                    o.line
                        .supplier_article_number
                        .as_deref()
                        .is_some_and(|number| same(number, id))
                        || sku(o).is_some_and(|sku| same(sku, id))
                })
            })
        })
        .or_else(|| {
            let position: usize = line.order_line.as_deref()?.trim().parse().ok()?;
            lines().nth(position.checked_sub(1)?)
        })
        .or_else(|| lines().find(|(_, o)| same(&o.line.name, &line.name)))
}

/// Checks an invoice against its order. `order` is the issued order its reference names, if it
/// was found; `invoiced_elsewhere` is what other, not disputed invoices claim per order line.
pub(crate) fn check(
    invoice: &Invoice,
    order: Option<&PurchaseOrder>,
    invoiced_elsewhere: &HashMap<Uuid, Decimal>,
) -> Check {
    let mut out = Deviations(Vec::new());
    check_arithmetic(invoice, &mut out);
    let credit = invoice.kind == DocumentKind::CreditNote;
    if credit {
        out.add(
            "credit_note",
            None,
            "This is a credit note; compare it with the invoice it corrects".into(),
        );
    }
    let mut lines = Vec::with_capacity(invoice.lines.len());
    let Some(order) = order else {
        match &invoice.order_reference {
            None => out.add(
                "no_order_reference",
                None,
                "The invoice names no purchase order".into(),
            ),
            Some(reference) => out.add(
                "order_not_found",
                None,
                format!("Purchase order {reference} was not found"),
            ),
        }
        for line in &invoice.lines {
            lines.push(LineMatch {
                line: line.id.clone(),
                purchase_line_id: None,
                sku: None,
                quantity: line.quantity,
                ordered: None,
                received: None,
                invoiced_before: None,
                ordered_price: None,
            });
        }
        return finish(out, None, lines, None);
    };
    let number = order.purchase_order_number.clone().unwrap_or_default();
    match order.state {
        OrderState::Draft => out.add(
            "order_not_issued",
            None,
            format!("Purchase order {number} was never sent"),
        ),
        OrderState::Cancelled => out.add(
            "order_cancelled",
            None,
            format!("Purchase order {number} is cancelled"),
        ),
        _ => {}
    }
    if !same_supplier(&invoice.seller.name, &order.supplier.name) {
        out.add(
            "supplier",
            None,
            format!(
                "The invoice is from {}, but purchase order {number} is with {}",
                invoice.seller.name, order.supplier.name
            ),
        );
    }
    if invoice.currency != order.currency.as_str() {
        out.add(
            "currency",
            None,
            format!(
                "The invoice is in {}, the order in {}",
                invoice.currency,
                order.currency.as_str()
            ),
        );
    }
    let mut this_invoice: HashMap<Uuid, Decimal> = HashMap::new();
    let mut expected = Some(0i128);
    for line in &invoice.lines {
        let Some((_, ordered)) = order_line(line, order) else {
            expected = None;
            out.add(
                "line_not_ordered",
                Some(&line.id),
                format!(
                    "Line {} ({}) is not on purchase order {number}",
                    line.id, line.name
                ),
            );
            lines.push(LineMatch {
                line: line.id.clone(),
                purchase_line_id: None,
                sku: None,
                quantity: line.quantity,
                ordered: None,
                received: None,
                invoiced_before: None,
                ordered_price: None,
            });
            continue;
        };
        let sku = ordered.line.part.as_ref().map(|part| part.sku.clone());
        let label = sku.clone().unwrap_or_else(|| ordered.line.name.clone());
        let price = &ordered.line.unit_price;
        let ordered_in = ordered.line.quantity;
        if !same_unit(&line.unit, ordered_in) {
            let unit = if ordered_in.whole() {
                "pieces"
            } else {
                ordered_in.1.as_str()
            };
            out.add(
                "unit",
                Some(&line.id),
                format!("{label}: invoiced in unit {}, ordered in {unit}", line.unit),
            );
        }
        let as_ordered = line_cents(&line.quantity, &price.amount, &price.per.value);
        // A discount on the line is part of the price agreed with the supplier.
        let same = if adjustment_text(line).is_empty() {
            same_price(
                &line.unit_price,
                &line.price_basis,
                &price.amount,
                &price.per.value,
            )
        } else {
            close(cents(&line.net), as_ordered)
        };
        if !same {
            out.add(
                "price",
                Some(&line.id),
                format!(
                    "Price for {label} {}{} instead of {} as ordered",
                    price_text(&line.unit_price, &line.price_basis),
                    adjustment_text(line),
                    price_text(&price.amount, &price.per.value)
                ),
            );
        }
        expected = expected.zip(as_ordered).map(|(sum, net)| sum + net);
        let total = this_invoice.entry(ordered.line_id).or_insert(Decimal::ZERO);
        *total = total.checked_add(&line.quantity).unwrap_or(*total);
        lines.push(LineMatch {
            line: line.id.clone(),
            purchase_line_id: Some(ordered.line_id),
            sku,
            quantity: line.quantity,
            ordered: Some(ordered.line.quantity.into()),
            received: ordered.line.part.as_ref().map(|_| ordered.received.into()),
            invoiced_before: invoiced_elsewhere.get(&ordered.line_id).copied(),
            ordered_price: Some(price_text(&price.amount, &price.per.value)),
        });
    }
    // Quantities per order line, over all invoice lines for it. A credit note gives back.
    if !credit {
        for ordered in &order.lines {
            let Some(quantity) = this_invoice.get(&ordered.line_id) else {
                continue;
            };
            let label = ordered
                .line
                .part
                .as_ref()
                .map_or_else(|| ordered.line.name.clone(), |part| part.sku.clone());
            let line = lines
                .iter()
                .find(|matched| matched.purchase_line_id == Some(ordered.line_id))
                .map(|matched| matched.line.clone());
            let before = invoiced_elsewhere
                .get(&ordered.line_id)
                .copied()
                .unwrap_or(Decimal::ZERO);
            let all = quantity.checked_add(&before).unwrap_or(*quantity);
            let earlier = if before.is_zero() {
                String::new()
            } else {
                format!(" and {before} on earlier invoices")
            };
            let value = |amount: Amount| amount.quantity().map_or(Decimal::ZERO, |q| q.value);
            // Pieces are written as a bare number, a measure with its unit.
            let text = |amount: Amount| {
                if amount.whole() {
                    amount.0.to_string()
                } else {
                    amount.to_string()
                }
            };
            if all > value(ordered.line.quantity) {
                out.add(
                    "quantity_over_order",
                    line.as_deref(),
                    format!(
                        "{label}: {quantity} invoiced here{earlier}, but {} ordered",
                        text(ordered.line.quantity)
                    ),
                );
            } else if ordered.line.part.is_some() && all > value(ordered.received) {
                // Article lines are matched three ways; text lines (services) two ways.
                out.add(
                    "quantity_not_received",
                    line.as_deref(),
                    format!(
                        "{label}: {quantity} invoiced here{earlier}, but only {} received",
                        text(ordered.received)
                    ),
                );
            }
        }
    }
    let reference = OrderRef {
        purchase_order_id: order.purchase_order_id,
        purchase_order_number: number,
        supplier: order.supplier.clone(),
    };
    finish(out, Some(reference), lines, expected.map(money_text))
}

fn finish(
    out: Deviations,
    purchase_order: Option<OrderRef>,
    lines: Vec<LineMatch>,
    expected_net: Option<String>,
) -> Check {
    Check {
        state: if out.0.is_empty() {
            CheckState::Matched
        } else {
            CheckState::Exception
        },
        purchase_order,
        lines,
        expected_net,
        deviations: out.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order_purchasing::{
        Part, ProposedLine, pieces, store::Line as OrderLine, tests::metres,
    };
    use nabs_values::{Currency, Money, Quantity, UnitPrice};

    fn order(lines: &[(&str, i64, i64, &str)]) -> PurchaseOrder {
        let eur: Currency = "EUR".parse().unwrap();
        let lines: Vec<OrderLine> = lines
            .iter()
            .enumerate()
            .map(|(index, (sku, ordered, received, price))| OrderLine {
                line_id: Uuid::from_u128(index as u128 + 1),
                line: ProposedLine {
                    part: Some(Part {
                        sku: (*sku).into(),
                        product_revision: None,
                        offered_version: None,
                    }),
                    name: format!("Part {sku}"),
                    quantity: pieces(*ordered),
                    unit_price: UnitPrice::new(
                        price.parse().unwrap(),
                        eur,
                        Quantity::parse("1", "EA").unwrap(),
                    )
                    .unwrap(),
                    net: Money::zero(eur).unwrap(),
                    lead_time_days: 5,
                    supplier_article_number: None,
                    article_version: None,
                    price_break_from: None,
                    cheaper_break: None,
                    packed: None,
                },
                received: pieces(*received),
                received_on: None,
                due_date: None,
            })
            .collect();
        PurchaseOrder {
            purchase_order_id: Uuid::from_u128(42),
            tags: None,
            purchase_order_number: Some("PO-00000042".into()),
            sales_order_id: None,
            for_sales_order_id: None,
            revision: 3,
            state: OrderState::PartlyReceived,
            supplier: Supplier {
                id: Uuid::from_u128(7),
                code: "SENS".into(),
                name: "Synthetic Sensors".into(),
            },
            currency: eur,
            total: Money::zero(eur).unwrap(),
            expected_date: "2026-12-01".into(),
            due_date: "2026-12-01".into(),
            due_date_source: crate::order_purchasing::store::DueDateSource::Expected,
            overdue: false,
            lines,
            created_at: "2026-11-01T00:00:00Z".into(),
            issued_at: None,
            issued_by: None,
            issued_by_name: None,
            confirmation: None,
            cancellation: None,
            letterhead_revision: None,
            supplier_address: None,
        }
    }

    fn invoice(lines: &[(&str, &str, &str)]) -> Invoice {
        einvoice::parse(einvoice::tests::cii_invoice("R-1", lines).as_bytes()).unwrap()
    }

    fn codes(check: &Check) -> Vec<&str> {
        check.deviations.iter().map(|d| d.code.as_str()).collect()
    }

    #[test]
    fn a_matching_invoice_has_no_deviations() {
        let order = order(&[("NM-SENSOR", 10, 10, "11.9"), ("NM-CABLE", 5, 5, "2")]);
        let check = check(
            &invoice(&[("NM-SENSOR", "10", "11.90"), ("NM-CABLE", "5", "2.00")]),
            Some(&order),
            &HashMap::new(),
        );
        assert_eq!(check.deviations, vec![]);
        assert_eq!(check.state, CheckState::Matched);
        assert_eq!(check.expected_net.as_deref(), Some("129.00"));
        assert_eq!(check.lines[1].purchase_line_id, Some(Uuid::from_u128(2)));
    }

    #[test]
    fn an_invoice_made_out_to_somebody_else_is_an_exception() {
        let mut invoice = invoice(&[("NM-SENSOR", "10", "11.90")]);
        let order = order(&[("NM-SENSOR", 10, 10, "11.9")]);
        let found = |invoice: &Invoice, ours: &[(&str, Option<&str>)]| {
            let ours: Vec<Addressee> = ours
                .iter()
                .map(|(name, vat_id)| Addressee {
                    name: (*name).into(),
                    vat_id: vat_id.map(str::to_owned),
                })
                .collect();
            let mut check = check(invoice, Some(&order), &HashMap::new());
            check.addressed_to(invoice, &ours);
            let first = check.deviations.first().map(|d| d.message.clone());
            assert_eq!(first.is_some(), check.state == CheckState::Exception);
            first
        };
        assert_eq!(found(&invoice, &[]), None);
        assert_eq!(found(&invoice, &[("SYNTHETIC MACHINES GmbH", None)]), None);
        assert_eq!(
            found(&invoice, &[("Muster KG", Some("DE111111111"))]).as_deref(),
            Some("The invoice is made out to Synthetic Machines, not to Muster KG")
        );
        // A former name, or the VAT ID with whatever name.
        let both = [("Muster KG", None), ("Synthetic Machines GmbH", None)];
        assert_eq!(found(&invoice, &both), None);
        invoice.buyer_vat_id = Some("DE 111 111 111".into());
        assert_eq!(found(&invoice, &[("Muster KG", Some("DE111111111"))]), None);
        invoice.buyer_name = Some("Mueller Maschinen".into());
        assert_eq!(found(&invoice, &[("Müller Maschinen GmbH", None)]), None);
        (invoice.buyer_name, invoice.buyer_vat_id) = (None, None);
        assert_eq!(found(&invoice, &[("Muster KG", None)]), None);
    }

    #[test]
    fn deviations_are_listed_in_plain_words() {
        let order = order(&[("NM-SENSOR", 10, 6, "11.9")]);
        let check = check(
            &invoice(&[("NM-SENSOR", "8", "12.40"), ("NM-OTHER", "1", "1")]),
            Some(&order),
            &HashMap::new(),
        );
        assert_eq!(
            codes(&check),
            ["price", "line_not_ordered", "quantity_not_received"]
        );
        assert_eq!(
            check.deviations[0].message,
            "Price for NM-SENSOR 12.40 instead of 11.90 as ordered"
        );
        assert_eq!(
            check.price_differences(&invoice(&[
                ("NM-SENSOR", "8", "12.40"),
                ("NM-OTHER", "1", "1")
            ])),
            ["NM-SENSOR: 8 × 0.50 = 4.00"]
        );
        assert_eq!(
            check.deviations[2].message,
            "NM-SENSOR: 8 invoiced here, but only 6 received"
        );
    }

    #[test]
    fn a_discount_on_the_line_is_part_of_its_price() {
        let mut invoice = invoice(&[("NM-SENSOR", "10", "8.50")]);
        invoice.lines[0].unit_price = "10".parse().unwrap();
        invoice.lines[0].adjustment = Some("-15".parse().unwrap());
        let check = |price| {
            check(
                &invoice,
                Some(&order(&[("NM-SENSOR", 10, 10, price)])),
                &HashMap::new(),
            )
        };
        assert_eq!(check("8.5").deviations, vec![]);
        assert!(check("8.5").price_differences(&invoice).is_empty());
        let dearer = check("8");
        assert_eq!(codes(&dearer), ["price"]);
        assert_eq!(
            dearer.deviations[0].message,
            "Price for NM-SENSOR 10.00 less 15.00 instead of 8.00 as ordered"
        );
    }

    #[test]
    fn metres_are_matched_with_the_units_of_an_invoice() {
        let mut order = order(&[("NM-CABLE", 1, 1, "1.2")]);
        order.lines[0].line.quantity = metres("100");
        order.lines[0].line.unit_price.per = Quantity::parse("1", "M").unwrap();
        order.lines[0].received = metres("2.35");
        let mut invoice = invoice(&[("NM-CABLE", "2.35", "1.20")]);
        invoice.lines[0].unit = "MTR".into();
        let found = check(&invoice, Some(&order), &HashMap::new());
        assert_eq!(found.deviations, vec![]);
        let line = serde_json::to_value(&found.lines[0]).unwrap();
        assert_eq!(
            line["ordered"],
            serde_json::json!({"value": "100", "unit": "M"})
        );
        assert_eq!(
            line["received"],
            serde_json::json!({"value": "2.35", "unit": "M"})
        );
        assert_eq!(
            serde_json::from_value::<LineMatch>(line).unwrap(),
            found.lines[0]
        );
        order.lines[0].received = metres("2");
        let found = check(&invoice, Some(&order), &HashMap::new());
        assert_eq!(
            found.deviations[0].message,
            "NM-CABLE: 2.35 invoiced here, but only 2 M received"
        );
        invoice.lines[0].unit = "KGM".into();
        let found = check(&invoice, Some(&order), &HashMap::new());
        assert_eq!(
            found.deviations[0].message,
            "NM-CABLE: invoiced in unit KGM, ordered in M"
        );
    }

    #[test]
    fn two_invoices_cannot_claim_the_same_receipt() {
        let order = order(&[("NM-SENSOR", 10, 10, "11.9")]);
        let before = HashMap::from([(Uuid::from_u128(1), "6".parse().unwrap())]);
        let check = check(
            &invoice(&[("NM-SENSOR", "6", "11.90")]),
            Some(&order),
            &before,
        );
        assert_eq!(codes(&check), ["quantity_over_order"]);
        assert_eq!(
            check.deviations[0].message,
            "NM-SENSOR: 6 invoiced here and 6 on earlier invoices, but 10 ordered"
        );
    }

    #[test]
    fn arithmetic_and_reference_are_checked() {
        let mut bad = invoice(&[("NM-SENSOR", "10", "11.90")]);
        bad.totals.vat = "20".parse().unwrap();
        bad.order_reference = None;
        let check = check(&bad, None, &HashMap::new());
        assert_eq!(
            codes(&check),
            ["vat_total", "gross_total", "no_order_reference"]
        );
    }

    #[test]
    fn the_order_number_is_read_from_the_suppliers_reference() {
        for reference in [
            "PO-00000042",
            " po-00000042",
            "PO 00000042",
            "Ihre Bestellung PO-00000042 vom 01.12.2026",
            "PO-00000042 / PO-00000042",
        ] {
            assert_eq!(
                order_number(reference).as_deref(),
                Some("PO-00000042"),
                "{reference}"
            );
        }
        for reference in [
            "",
            "4500012345",
            "PO-42",
            "DEPO-00000042",
            "PO-00000042, PO-00000043",
        ] {
            assert_eq!(order_number(reference), None, "{reference}");
        }
    }

    #[test]
    fn the_duplicate_key_ignores_case_and_spacing() {
        let mut a = invoice(&[("NM-SENSOR", "1", "1")]);
        let mut b = a.clone();
        a.number = "r-1".into();
        b.seller.vat_id = Some("de 000000001".into());
        assert_eq!(duplicate_key(&a), duplicate_key(&b));
        b.seller.vat_id = None;
        assert_ne!(duplicate_key(&a), duplicate_key(&b));
    }
}
