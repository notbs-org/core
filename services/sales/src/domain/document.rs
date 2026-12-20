//! Printable Sales documents (quotation, order confirmation, delivery note): an A4 business
//! letter built from a saved snapshot only, so the same revision or shipment with the same
//! letterhead revision always renders the same bytes. The layout follows DIN 5008 form B: the
//! sender line above the address window, the information block to its right, the logo top
//! right, fold marks on the left edge and the company details in a three-column footer. Text
//! uses the standard Helvetica fonts in WinAnsi encoding; characters outside it print as `?`.
use super::{Customer, DeliveryNote, Draft, Letterhead, Line, Offer, Status, invoice::Invoice};
use nabs_letter::{
    BOLD, Document, LEFT, Letter, REGULAR, RIGHT, Recipient, amount, date, fit, width, win_ansi,
};
use nabs_values::{Decimal, Money, UnitPrice};
use pdf_writer::Name;

const ROW: f32 = 26.0;
/// Line spacing of an article name that wraps onto further lines.
const NAME_LEADING: f32 = 11.0;

/// Column right edges (and the article column's left edge).
const POSITION: f32 = LEFT;
const ARTICLE: f32 = 96.0;
const QUANTITY: f32 = 350.0;
const UNIT_PRICE: f32 = 420.0;
const DISCOUNT: f32 = 460.0;

/// What a document prints around the offer: its title and number, the facts in the header and
/// the closing terms.
pub(crate) struct Heading {
    title: &'static str,
    number: String,
    facts: Vec<(&'static str, String)>,
    notice: Option<String>,
    terms: Vec<String>,
    /// Print the delivery address instead of the customer's address.
    ship_to: bool,
}

impl Heading {
    /// The issued quotation.
    pub(crate) fn quotation(number: &str, issued_at: &str, valid_until: &str) -> Self {
        Self {
            title: "Quotation",
            number: number.to_owned(),
            facts: vec![
                ("Number", number.to_owned()),
                ("Date", date(issued_at, false)),
                ("Valid until", date(valid_until, true)),
            ],
            notice: None,
            ship_to: false,
            terms: vec![format!(
                "This quotation is valid until {}.",
                date(valid_until, true)
            )],
        }
    }

    /// The order confirmation of a confirmed (or later cancelled) order at its current revision.
    /// `number` is the order number, or the order ID for orders confirmed before numbering.
    pub(crate) fn order_confirmation(number: &str, order: &Draft) -> Self {
        let delivery = order
            .delivery_date()
            .map_or_else(|| "to be agreed".to_owned(), str::to_owned);
        let mut facts = vec![
            ("Order", number.to_owned()),
            (
                "Date",
                date(order.confirmed_at().unwrap_or_default(), false),
            ),
            ("Revision", order.revision().to_string()),
            ("Delivery date", delivery.clone()),
        ];
        if let Some(quotation) = order.quotation_number() {
            facts.push(("Your quotation", quotation.to_owned()));
        }
        let notice = (order.status() == Status::Cancelled)
            .then(|| order.cancellation())
            .flatten()
            .map(|cancellation| {
                format!(
                    "CANCELLED on {}: {}",
                    date(&cancellation.cancelled_at, false),
                    cancellation.reason
                )
            });
        let delivery = match order.delivery_date() {
            Some(day) => format!("Requested delivery date: {day}."),
            None => "The delivery date is still to be agreed.".to_owned(),
        };
        Self {
            title: "Order confirmation",
            number: number.to_owned(),
            facts,
            notice,
            ship_to: false,
            terms: vec![
                "We confirm your order with the following lines.".to_owned(),
                delivery,
            ],
        }
    }

    /// The delivery note of one shipment of an order.
    pub(crate) fn delivery_note(note: &DeliveryNote) -> Self {
        let number = note.shipment.delivery_note_number.clone();
        let mut facts = vec![
            ("Delivery note", number.clone()),
            ("Date", date(&note.shipment.shipped_at, false)),
            ("Order", note.order_number.to_owned()),
        ];
        if let Some(day) = note.order.delivery_date() {
            facts.push(("Delivery date", day.to_owned()));
        }
        let state = if note.complete {
            "This delivery completes your order."
        } else {
            "Partial delivery: the open quantities follow in a later delivery."
        };
        Self {
            title: "Delivery note",
            number,
            facts,
            notice: None,
            ship_to: true,
            terms: vec![
                format!(
                    "We deliver the following goods for order {}.",
                    note.order_number
                ),
                state.to_owned(),
            ],
        }
    }
}

fn money(value: &Money) -> String {
    format!("{} {}", amount(&value.amount()), value.currency())
}

fn price(value: &UnitPrice) -> String {
    amount(&value.amount.to_string())
}

/// `per 100 EA` for a price per more than one unit; nothing for a price per one.
fn basis(value: &UnitPrice) -> Option<String> {
    let one = value.per.value.units() == 10i128.pow(u32::from(value.per.value.scale()));
    (!one).then(|| format!("per {}", value.per))
}

fn percent(value: &Decimal) -> String {
    format!("{value} %")
}

impl Heading {
    /// The letter head of this document to `customer`.
    fn letter(&self, customer: &Customer) -> Letter {
        let (label, address) = if self.ship_to {
            ("Ship to", &customer.profile.delivery_address)
        } else {
            ("Customer", &customer.profile.address)
        };
        let mut facts: Vec<(String, String)> = self
            .facts
            .iter()
            .map(|(label, value)| ((*label).to_owned(), value.clone()))
            .collect();
        facts.push(("Customer no.".to_owned(), customer.code.clone()));
        Letter {
            title: self.title.to_owned(),
            number: self.number.clone(),
            facts,
            notice: self.notice.clone(),
            recipient: Recipient {
                label: label.to_owned(),
                name: customer.name.clone(),
                lines: customer
                    .profile
                    .contact
                    .iter()
                    .map(|contact| format!("Attn. {contact}"))
                    .chain([
                        address.street.clone(),
                        format!("{} {}", address.postal_code, address.city),
                        address.country.clone(),
                    ])
                    .collect(),
            },
        }
    }
}

/// Text wrapped at spaces into lines no wider than `max` points; a word wider than a whole line
/// is broken where it reaches the edge. Business documents print every word, nothing is cut.
fn wrap(text: &str, font: Name, size: f32, max: f32) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let bytes = win_ansi(text);
    for word in bytes
        .split(|&byte| byte == b' ')
        .filter(|word| !word.is_empty())
    {
        let mut joined = current.clone();
        if !joined.is_empty() {
            joined.push(b' ');
        }
        joined.extend_from_slice(word);
        if width(&joined, font, size) <= max {
            current = joined;
            continue;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }
        for &byte in word {
            current.push(byte);
            if current.len() > 1 && width(&current, font, size) > max {
                current.pop();
                lines.push(std::mem::replace(&mut current, vec![byte]));
            }
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

/// Prints an article name over as many lines as it needs and returns how far the row grows.
fn article_name(pages: &mut Document, y: f32, name: &[Vec<u8>]) -> f32 {
    for (index, bytes) in name.iter().enumerate() {
        pages.text(
            REGULAR,
            9.0,
            ARTICLE,
            y - NAME_LEADING * index as f32,
            bytes,
        );
    }
    NAME_LEADING * name.len().saturating_sub(1) as f32
}

fn table_head(pages: &mut Document) {
    let y = pages.y;
    pages.left(BOLD, 9.0, POSITION, y, "Pos.");
    pages.left(BOLD, 9.0, ARTICLE, y, "Article");
    pages.right(BOLD, 9.0, QUANTITY, y, "Quantity");
    pages.right(BOLD, 9.0, UNIT_PRICE, y, "Unit price");
    pages.right(BOLD, 9.0, DISCOUNT, y, "Disc.");
    pages.right(BOLD, 9.0, RIGHT, y, "Net");
    pages.accent(true);
    pages.rule(y - 6.0, 0.8);
    pages.accent(false);
    pages.y = y - 20.0;
}

fn row(pages: &mut Document, position: usize, line: &Line, detail: Option<&str>) {
    let name = wrap(line.name(), REGULAR, 9.0, QUANTITY - ARTICLE - 60.0);
    let height = ROW + if detail.is_some() { NAME_LEADING } else { 0.0 };
    if pages.reserve(height + NAME_LEADING * (name.len() - 1) as f32) {
        table_head(pages);
    }
    let y = pages.y;
    pages.left(REGULAR, 9.0, POSITION, y, &position.to_string());
    let grown = article_name(pages, y, &name);
    pages.grey(true);
    let reference = match line.product_revision() {
        Some(revision) => format!("{} rev. {revision}", line.sku()),
        None => match &line.article_version {
            Some(version) => format!("{} {}", line.sku(), version.label),
            None => line.sku().to_owned(),
        },
    };
    pages.left(REGULAR, 7.5, ARTICLE, y - 10.0 - grown, &reference);
    if let Some(detail) = detail {
        pages.left(REGULAR, 8.0, ARTICLE, y - 21.0 - grown, detail);
    }
    if let Some(basis) = basis(line.unit_price()) {
        pages.right(REGULAR, 7.5, UNIT_PRICE, y - 10.0, &basis);
    }
    pages.grey(false);
    pages.right(REGULAR, 9.0, QUANTITY, y, &line.quantity().to_string());
    pages.right(REGULAR, 9.0, UNIT_PRICE, y, &price(line.unit_price()));
    if let Some(discount) = line.discount_percent() {
        pages.right(REGULAR, 9.0, DISCOUNT, y, &percent(discount));
    }
    pages.right(REGULAR, 9.0, RIGHT, y, &money(line.net()));
    pages.y = y - height - grown;
}

fn totals(pages: &mut Document, heading: &Heading, offer: &Offer) {
    pages.reserve(120.0);
    pages.rule(pages.y + ROW - 14.0, 0.5);
    let mut y = pages.y - 4.0;
    let mut sum = |pages: &mut Document, font: Name, label: &str, value: String| {
        pages.left(font, 10.0, 330.0, y, label);
        pages.right(font, 10.0, RIGHT, y, &value);
        y -= 15.0;
    };
    if let Some((rate, discount)) = offer.discount() {
        sum(pages, REGULAR, "Subtotal", money(offer.subtotal()));
        let label = format!("Discount {}", percent(rate));
        sum(pages, REGULAR, &label, format!("-{}", money(discount)));
    }
    sum(pages, BOLD, "Total (net)", money(offer.total_amount()));
    y -= 20.0;
    let payment = format!(
        "Payment within {} days net. All amounts in {}, excluding taxes.",
        offer.customer().profile.payment_days,
        offer.total_amount().currency()
    );
    for text in heading.terms.iter().chain([&payment]) {
        let bytes = fit(text, REGULAR, 9.0, RIGHT - LEFT);
        pages.text(REGULAR, 9.0, LEFT, y, &bytes);
        y -= 13.0;
    }
}

/// Renders the document as PDF bytes, with the letterhead it was issued with, if any.
pub(crate) fn render(heading: &Heading, offer: &Offer, letterhead: Option<&Letterhead>) -> Vec<u8> {
    let mut pages = Document::new(heading.letter(offer.customer()), letterhead);
    table_head(&mut pages);
    for (index, line) in offer.lines().iter().enumerate() {
        row(&mut pages, index + 1, line, None);
    }
    totals(&mut pages, heading, offer);
    pages.finish()
}

pub(crate) fn render_invoice(invoice: &Invoice, letterhead: Option<&Letterhead>) -> Vec<u8> {
    let heading = Heading {
        title: if invoice.final_invoice {
            "Final invoice"
        } else {
            "Partial invoice"
        },
        number: invoice.invoice_number.clone(),
        facts: vec![
            ("Invoice", invoice.invoice_number.clone()),
            ("Date", date(&invoice.issued_at, false)),
            ("Order", invoice.order_number.clone()),
            ("Due date", invoice.due_date.clone()),
        ],
        notice: None,
        terms: Vec::new(),
        ship_to: false,
    };
    let mut pages = Document::new(heading.letter(&invoice.customer), letterhead);
    for note in &invoice.delivery_notes {
        pages.reserve(15.0);
        pages.left(
            REGULAR,
            9.0,
            LEFT,
            pages.y,
            &format!(
                "Delivery note {} dated {}",
                note.delivery_note_number,
                date(&note.shipped_at, false)
            ),
        );
        pages.y -= 13.0;
    }
    pages.reserve(65.0);
    pages.y -= 10.0;
    table_head(&mut pages);
    for (index, item) in invoice.lines.iter().enumerate() {
        // Print the frozen net, including the discount already allocated to this delivery.
        let line = Line {
            id: item.line_id,
            sku: item.sku.clone(),
            product_revision: None,
            article_version: None,
            name: item.name.clone(),
            quantity: item.quantity.clone(),
            unit_price: item.unit_price.clone(),
            discount_percent: item.discount_percent,
            net: item.net,
            price_break_from: None,
            manual_price: false,
        };
        let mut detail = format!("VAT {}", percent(&item.vat_percent));
        if item.order_discount.minor_units() > 0 {
            detail.push_str(&format!(
                "   Order discount deducted: {}",
                money(&item.order_discount)
            ));
        }
        row(&mut pages, index + 1, &line, Some(&detail));
    }
    pages.reserve(60.0);
    pages.rule(pages.y + 6.0, 0.5);
    pages.y -= 10.0;
    pages.left(REGULAR, 10.0, LEFT, pages.y, "Total net");
    pages.right(REGULAR, 10.0, RIGHT, pages.y, &money(&invoice.net));
    for tax in &invoice.taxes {
        pages.reserve(20.0);
        pages.y -= 16.0;
        let label = format!("VAT {} on {}", percent(&tax.percent), money(&tax.taxable));
        pages.left(REGULAR, 10.0, LEFT, pages.y, &label);
        pages.right(REGULAR, 10.0, RIGHT, pages.y, &money(&tax.amount));
    }
    pages.reserve(55.0);
    pages.y -= 20.0;
    pages.left(BOLD, 11.0, LEFT, pages.y, "Invoice total");
    pages.right(BOLD, 11.0, RIGHT, pages.y, &money(&invoice.total));
    let terms = format!(
        "Payment due by {} ({} days). Please quote {}.",
        invoice.due_date, invoice.payment_days, invoice.invoice_number
    );
    pages.left(REGULAR, 9.0, LEFT, pages.y - 25.0, &terms);
    pages.finish()
}

#[test]
fn invoice_prints_frozen_amounts_delivery_dates_and_terms() {
    let example: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../contracts/examples/sales/invoice-v1.json"
    ))
    .unwrap();
    let invoice = serde_json::from_value(example["invoice"].clone()).unwrap();
    let profile = super::letterhead_fixture();
    let pdf = render_invoice(&invoice, Some(&profile));
    assert_eq!(pdf, render_invoice(&invoice, Some(&profile)));
    let text = String::from_utf8_lossy(&pdf);
    for expected in [
        "INV-00000001",
        "DN-00000001 dated 2026-12-16",
        "2027-01-16",
        "VAT 19 % on 8.14 EUR",
        "1.55 EUR",
        "9.69 EUR",
        &profile.legal_name,
    ] {
        assert!(text.contains(expected), "{expected}");
    }
}

/// Delivery note columns: right edges of the quantities.
const ORDERED: f32 = 360.0;
const DELIVERED: f32 = 420.0;
const DELIVERED_TOTAL: f32 = 480.0;
/// One printed line of serial numbers under a delivered line.
const SERIAL_ROW: f32 = 10.0;

fn delivery_head(pages: &mut Document) {
    let y = pages.y;
    pages.left(BOLD, 9.0, POSITION, y, "Pos.");
    pages.left(BOLD, 9.0, ARTICLE, y, "Article");
    pages.right(BOLD, 9.0, ORDERED, y, "Ordered");
    pages.right(BOLD, 9.0, DELIVERED, y, "Delivered");
    pages.right(BOLD, 9.0, DELIVERED_TOTAL, y, "In total");
    pages.right(BOLD, 9.0, RIGHT, y, "Open");
    pages.accent(true);
    pages.rule(y - 6.0, 0.8);
    pages.accent(false);
    pages.y = y - 20.0;
}

/// Renders the delivery note of one shipment as PDF bytes: what was delivered per line, what
/// was delivered in total and what is still open. No prices.
/// `S/N: a, b, c` wrapped to the article column, one PDF text line each.
fn serial_lines(serials: &[String]) -> Vec<Vec<u8>> {
    if serials.is_empty() {
        return Vec::new();
    }
    wrap(
        &format!("S/N: {}", serials.join(", ")),
        REGULAR,
        7.5,
        RIGHT - ARTICLE,
    )
}

pub(crate) fn render_delivery_note(
    note: &DeliveryNote,
    letterhead: Option<&Letterhead>,
) -> Vec<u8> {
    let heading = Heading::delivery_note(note);
    let mut pages = Document::new(heading.letter(note.order.offer().customer()), letterhead);
    delivery_head(&mut pages);
    for (index, line) in note.lines.iter().enumerate() {
        let serials = serial_lines(&line.serial_numbers);
        let name = wrap(&line.name, REGULAR, 9.0, ORDERED - ARTICLE - 60.0);
        let extra = SERIAL_ROW * serials.len() as f32 + NAME_LEADING * (name.len() - 1) as f32;
        if pages.reserve(ROW + extra) {
            delivery_head(&mut pages);
        }
        let y = pages.y;
        pages.left(REGULAR, 9.0, POSITION, y, &(index + 1).to_string());
        let grown = article_name(&mut pages, y, &name);
        pages.grey(true);
        let reference = match &line.product_revision {
            Some(revision) => format!("{} rev. {revision}", line.sku),
            None => line.sku.clone(),
        };
        pages.left(REGULAR, 7.5, ARTICLE, y - 10.0 - grown, &reference);
        for (row, bytes) in serials.iter().enumerate() {
            let below = y - 10.0 - grown - SERIAL_ROW * (row + 1) as f32;
            pages.text(REGULAR, 7.5, ARTICLE, below, bytes);
        }
        pages.grey(false);
        let or_dash = |quantity: &Option<nabs_values::Quantity>| {
            quantity
                .as_ref()
                .map_or_else(|| "-".to_owned(), ToString::to_string)
        };
        pages.right(REGULAR, 9.0, ORDERED, y, &or_dash(&line.ordered));
        pages.right(BOLD, 9.0, DELIVERED, y, &line.delivered.to_string());
        pages.right(
            REGULAR,
            9.0,
            DELIVERED_TOTAL,
            y,
            &line.delivered_total.to_string(),
        );
        pages.right(REGULAR, 9.0, RIGHT, y, &or_dash(&line.open));
        pages.y = y - ROW - extra;
    }
    pages.reserve(80.0);
    pages.rule(pages.y + ROW - 14.0, 0.5);
    let mut y = pages.y - 10.0;
    for text in &heading.terms {
        let bytes = fit(text, REGULAR, 9.0, RIGHT - LEFT);
        pages.text(REGULAR, 9.0, LEFT, y, &bytes);
        y -= 13.0;
    }
    y -= 30.0;
    pages.left(REGULAR, 9.0, LEFT, y, "Goods received in good order:");
    pages.line((LEFT, y - 30.0), (LEFT + 200.0, y - 30.0), 0.5);
    pages.grey(true);
    pages.left(REGULAR, 7.0, LEFT, y - 40.0, "Date, signature");
    pages.grey(false);
    pages.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::domain::offer::OfferInput;
    use crate::domain::{Customer, Product};
    use serde_json::json;

    fn offer(lines: usize) -> Offer {
        let customer: Customer = serde_json::from_value(json!({
            "id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "revision": 1,
            "code": "CUS-SYNTH",
            "name": "Synthetische Kundin GmbH – Müller",
            "profile": {
                "contact": "Synthetic Buyer",
                "address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "delivery_address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "payment_days": 30,
                "currency": "EUR",
                "language": "de",
            },
        }))
        .unwrap();
        let input: OfferInput = serde_json::from_value(json!({
            "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "lines": vec![json!({"sku": "NM-1000", "product_revision": "A",
                                 "quantity": {"value": "3", "unit": "EA"},
                                 "discount_percent": "5"}); lines],
            "discount_percent": "2",
        }))
        .unwrap();
        let product = Product::revision_of(
            "NM-1000".into(),
            "A".into(),
            "Synthetic linear module with a rather long name (Ø 40 mm)".into(),
            "2490.00",
        )
        .unwrap();
        Offer::new(&input, customer, &[product]).unwrap()
    }

    fn heading() -> Heading {
        Heading::quotation(
            "SQ-00000042",
            "2026-12-14T09:30:00Z",
            "2027-01-13T23:00:00Z",
        )
    }

    #[test]
    fn renders_a_deterministic_pdf_with_every_line_and_the_totals() {
        let offer = offer(3);
        let bytes = render(&heading(), &offer, None);
        assert!(bytes.starts_with(b"%PDF-1.4"));
        assert!(bytes.ends_with(b"%%EOF") || bytes.ends_with(b"%%EOF\n"));
        // Content streams are uncompressed, so the printed text is searchable.
        let text = String::from_utf8_lossy(&bytes);
        for expected in [
            "(SQ-00000042)",
            "(2027-01-13 23:00 UTC)",
            "(CUS-SYNTH)",
            "(7,096.50 EUR)",
            "(5 %)",
            "(21,289.50 EUR)",
            "(-425.79 EUR)",
            "(20,863.71 EUR)",
            "(Payment within 30 days net. All amounts in EUR, excluding taxes.)",
            "/Count 1",
        ] {
            assert!(text.contains(expected), "{expected}");
        }
        // Non-ASCII WinAnsi text is written as a hex string.
        let name: String = win_ansi("Synthetische Kundin GmbH – Müller")
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect();
        assert!(text.contains(&format!("<{name}>")), "customer name");
        assert_eq!(render(&heading(), &offer, None), bytes);
    }

    #[test]
    fn prints_the_price_basis_of_a_price_per_several_units() {
        let one = offer(1);
        let price: UnitPrice = serde_json::from_value(
            json!({"amount": "23.78", "currency": "EUR", "per": {"value": "100", "unit": "EA"}}),
        )
        .unwrap();
        let mut screws =
            Product::article("PRT-3028".into(), "Synthetic screw".into(), price, false).unwrap();
        let version = crate::domain::ArticleVersion {
            article_id: uuid::Uuid::from_u128(10),
            version_id: uuid::Uuid::from_u128(11),
            label: "v1.2".into(),
        };
        screws.article_version = Some(version.clone());
        let input: OfferInput = serde_json::from_value(json!({
            "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "lines": [{"sku": "PRT-3028", "quantity": {"value": "250", "unit": "EA"}}],
        }))
        .unwrap();
        let offer = Offer::new(&input, one.customer().clone(), &[screws]).unwrap();
        let text = String::from_utf8_lossy(&render(&heading(), &offer, None)).into_owned();
        for expected in [
            "(PRT-3028 v1.2)",
            "(250 EA)",
            "(23.78)",
            "(per 100 EA)",
            "(59.45 EUR)",
        ] {
            assert!(text.contains(expected), "{expected}");
        }
        let saved: Offer = serde_json::from_value(serde_json::to_value(&offer).unwrap()).unwrap();
        let order = saved.copy_for_order();
        let changed = order.lines()[0]
            .with_quantity(nabs_values::Quantity::parse("300", "EA").unwrap())
            .unwrap();
        assert_eq!(changed.article_version, Some(version));
        let text = String::from_utf8_lossy(&render(&heading(), &one, None)).into_owned();
        assert!(!text.contains("(per "), "no basis for a price per one EA");
    }

    /// Whether the PDF shows these bytes as one text string, literal or hex.
    fn shows(pdf: &str, bytes: &[u8]) -> bool {
        let hex: String = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
        pdf.contains(&format!("({})", String::from_utf8_lossy(bytes)))
            || pdf.contains(&format!("<{hex}>"))
    }

    #[test]
    fn long_article_names_wrap_onto_further_lines_instead_of_being_cut() {
        let name = "Synthetic linear module with a rather long name (Ø 40 mm)";
        let max = QUANTITY - ARTICLE - 60.0;
        let lines = wrap(name, REGULAR, 9.0, max);
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|line| width(line, REGULAR, 9.0) <= max));
        assert_eq!(lines.join(&b' '), win_ansi(name));
        let pdf = String::from_utf8_lossy(&render(&heading(), &offer(1), None)).into_owned();
        assert!(lines.iter().all(|line| shows(&pdf, line)), "{pdf}");
        assert!(!pdf.contains("..."), "nothing is cut");
        // A single word wider than the column breaks at the edge without losing a character.
        let long = "W".repeat(60);
        let broken = wrap(&long, REGULAR, 9.0, max);
        assert!(broken.len() > 1 && broken.iter().all(|line| width(line, REGULAR, 9.0) <= max));
        assert_eq!(broken.concat(), long.as_bytes());
    }

    #[test]
    fn long_quotations_continue_on_further_pages() {
        let bytes = render(&heading(), &offer(50), None);
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("/Count 4"), "page count");
        assert!(text.contains("Page 4 of 4"));
        assert_eq!(text.matches("(Article)").count(), 4);
    }

    #[test]
    fn an_order_confirmation_names_the_delivery_date_and_a_cancellation() {
        use crate::domain::{Cancellation, QuotationSource};
        use uuid::Uuid;
        let source = QuotationSource {
            id: Uuid::from_u128(1),
            quotation_number: "SQ-00000042".into(),
            accepted_revision: 2,
        };
        let order = Draft::from_quotation(
            Uuid::from_u128(2),
            &offer(2),
            "2026-12-14T09:30:00Z".into(),
            source,
            Some("2027-01-20".into()),
        )
        .confirmed("2026-12-14T10:00:00Z".into(), Uuid::from_u128(3));
        let bytes = render(
            &Heading::order_confirmation("SO-00000007", &order),
            order.offer(),
            None,
        );
        let text = String::from_utf8_lossy(&bytes);
        for expected in [
            "(Order confirmation SO-00000007)",
            "(SO-00000007)",
            "(2027-01-20)",
            "(SQ-00000042)",
            "(Requested delivery date: 2027-01-20.)",
            "(We confirm your order with the following lines.)",
            "(14,193.00 EUR)",
        ] {
            assert!(text.contains(expected), "{expected}");
        }
        assert!(!text.contains("CANCELLED"));
        let cancelled = order
            .cancelled(Cancellation {
                reason: "Customer withdrew".into(),
                cancelled_at: "2026-12-15T08:00:00Z".into(),
                cancelled_by: "actor".into(),
                cancelled_by_name: None,
            })
            .unwrap();
        let bytes = render(
            &Heading::order_confirmation("SO-00000007", &cancelled),
            cancelled.offer(),
            None,
        );
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("(CANCELLED on 2026-12-15: Customer withdrew)"));
    }

    #[test]
    fn a_delivery_note_shows_delivered_total_and_open_quantities_without_prices() {
        use crate::domain::shipment::{
            ShipmentStatus,
            tests::{each, shipment},
        };
        use crate::domain::{QuotationSource, delivery_note, fulfillment};
        use uuid::Uuid;
        let source = QuotationSource {
            id: Uuid::from_u128(1),
            quotation_number: "SQ-00000042".into(),
            accepted_revision: 2,
        };
        let order = Draft::from_quotation(
            Uuid::from_u128(2),
            &offer(2),
            "2026-12-14T09:30:00Z".into(),
            source,
            Some("2027-01-20".into()),
        )
        .confirmed("2026-12-14T10:00:00Z".into(), Uuid::from_u128(3));
        let [first, second] = [0, 1].map(|index| order.offer().lines()[index].id);
        let state = fulfillment(&order, &[], &[]).unwrap();
        assert_eq!(state.status, ShipmentStatus::NotShipped);
        assert_eq!(state.lines[0].open, each("3"));
        let shipments = [
            shipment(10, "DN-00000001", &[(first, "1", "1"), (second, "3", "3")]),
            shipment(11, "DN-00000004", &[(first, "2", "3")]),
        ];
        let partly = fulfillment(&order, &shipments[..1], &[]).unwrap();
        assert_eq!(partly.status, ShipmentStatus::PartlyShipped);
        assert_eq!(
            (&partly.lines[0].shipped, &partly.lines[0].open),
            (&each("1"), &each("2"))
        );
        assert_eq!(partly.lines[1].open.to_string(), "0 EA");
        let done = fulfillment(&order, &shipments, &[]).unwrap();
        assert_eq!(done.status, ShipmentStatus::Shipped);
        assert_eq!(done.shipments.len(), 2);

        let note = delivery_note("SO-00000007", &order, &shipments, 0).unwrap();
        assert!(!note.complete);
        let bytes = render_delivery_note(&note, None);
        let text = String::from_utf8_lossy(&bytes);
        for expected in [
            "(Delivery note DN-00000001)",
            "(DN-00000001)",
            "(SO-00000007)",
            "(2026-12-16)",
            "(Ship to)",
            "(In total)",
            "(Partial delivery: the open quantities follow in a later delivery.)",
            "(2 EA)",
        ] {
            assert!(text.contains(expected), "{expected}");
        }
        assert!(!text.contains("EUR"), "no prices on a delivery note");
        assert!(
            !text.contains("S/N"),
            "no serial numbers without serial-numbered lines"
        );
        assert_eq!(render_delivery_note(&note, None), bytes);
        let last = delivery_note("SO-00000007", &order, &shipments, 1).unwrap();
        assert!(last.complete);
        let text = String::from_utf8_lossy(&render_delivery_note(&last, None)).into_owned();
        assert!(text.contains("(This delivery completes your order.)"));
        assert!(delivery_note("SO-00000007", &order, &shipments, 2).is_none());

        // Serial numbers print under their line, wrapped to the article column.
        let mut numbered = shipments.clone();
        numbered[1].lines[0].serials = (1..=2)
            .map(|n| crate::domain::Serial {
                serial_number: format!("NM-2027-{n:04}"),
            })
            .collect();
        let note = delivery_note("SO-00000007", &order, &numbered, 1).unwrap();
        let text = String::from_utf8_lossy(&render_delivery_note(&note, None)).into_owned();
        assert!(text.contains("(S/N: NM-2027-0001, NM-2027-0002)"), "{text}");
        let many: Vec<String> = (1..=40).map(|n| format!("NM-2027-{n:04}")).collect();
        let wrapped = serial_lines(&many);
        assert!(wrapped.len() > 1);
        assert!(
            wrapped
                .iter()
                .all(|line| width(line, REGULAR, 7.5) <= RIGHT - ARTICLE)
        );
        assert_eq!(
            wrapped.concat().len(),
            "S/N: ".len() + many.join(", ").len() - (wrapped.len() - 1)
        );
    }

    #[test]
    fn prints_the_letterhead_logo_and_footer_on_every_page() {
        use crate::domain::letterhead::tests::{letterhead, logo};
        let offer = offer(3);
        let plain = String::from_utf8_lossy(&render(&heading(), &offer, None)).into_owned();
        assert!(!plain.contains("letterhead") && !plain.contains("/Logo"));
        assert!(!plain.contains("IBAN"), "no footer without a profile");

        let mut head = letterhead();
        head.logo = Some(logo());
        let bytes = render(&heading(), &offer, Some(&head));
        assert_eq!(
            render(&heading(), &offer, Some(&head)),
            bytes,
            "deterministic"
        );
        let text = String::from_utf8_lossy(&bytes);
        for expected in [
            "/Logo Do",
            "/SMask",
            "(IBAN DE22 6005 0101 0001 2345 67)",
            "(VAT ID DE000000001)",
            "(Amtsgericht Stuttgart HRB 000001)",
            "(Managing directors: Erika Beispiel, Max Muster)",
            "(Quotation SQ-00000042)",
        ] {
            assert!(text.contains(expected), "{expected}");
        }
        let sender: String = win_ansi(&head.sender_line())
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect();
        assert!(text.contains(&format!("<{sender}>")), "sender line");

        let long = String::from_utf8_lossy(&render(&heading(), &self::offer(50), Some(&head)))
            .into_owned();
        assert_eq!(long.matches("(IBAN DE22").count(), 4, "footer on each page");
        assert_eq!(
            long.matches("/Logo Do").count(),
            1,
            "logo on the first page"
        );

        head.logo = None;
        let text = String::from_utf8_lossy(&render(&heading(), &offer, Some(&head))).into_owned();
        assert!(!text.contains("/Logo") && text.contains("(IBAN DE22"));
    }

    #[test]
    fn formats_amounts_for_print() {
        assert_eq!(amount("0.5"), "0.50");
        assert_eq!(amount("1234567.125"), "1,234,567.125");
        assert_eq!(amount("100"), "100.00");
        assert_eq!(amount("-1000.00"), "-1,000.00");
        assert_eq!(date("2027-01-13T23:00:00.5Z", true), "2027-01-13 23:00 UTC");
        assert_eq!(win_ansi("€ä\u{1F600}\n"), b"\x80\xe4? ");
        let cut = fit(&"W".repeat(200), REGULAR, 9.0, 100.0);
        assert!(cut.ends_with(b"...") && width(&cut, REGULAR, 9.0) <= 100.0);
    }
}
