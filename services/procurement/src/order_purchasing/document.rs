//! The printable purchase order: an A4 business letter to the supplier, built only from the
//! issued order and the letterhead and supplier address taken at issue, so every print of the
//! same order renders the same bytes. The letter layout is shared with Sales (`nabs-letter`).
use super::{
    ArticleVersion, Part,
    store::{PostalAddress, PurchaseOrder},
};
use crate::terms::Supplier;
use nabs_letter::{
    BOLD, Document, LEFT, Letter, Letterhead, REGULAR, RIGHT, Recipient, amount, date, fit,
};
use nabs_values::{Money, UnitPrice};

const ROW: f32 = 26.0;
const POSITION: f32 = LEFT;
const ARTICLE: f32 = 96.0;
const QUANTITY: f32 = 380.0;
const UNIT_PRICE: f32 = 460.0;

fn money(value: &Money) -> String {
    format!("{} {}", amount(&value.amount()), value.currency())
}

/// `per 100 EA` for a price per more than one unit; nothing for a price per one.
fn basis(value: &UnitPrice) -> Option<String> {
    let one = value.per.value.units() == 10i128.pow(u32::from(value.per.value.scale()));
    (!one).then(|| format!("per {}", value.per))
}

/// What a purchase order prints, whichever way it was raised.
pub(crate) struct Printable<'a> {
    pub number: &'a str,
    /// RFC 3339.
    pub issued_at: &'a str,
    pub supplier: &'a Supplier,
    pub supplier_address: Option<&'a PostalAddress>,
    /// The supplier's confirmed date, else the date the order asks for; none if it asks for
    /// none.
    pub delivery_date: Option<&'a str>,
    pub supplier_reference: Option<&'a str>,
    pub cancellation: Option<&'a str>,
    pub currency: String,
    pub total: Money,
    pub lines: Vec<PrintLine>,
}

pub(crate) struct PrintLine {
    pub name: String,
    /// SKU and revision, the supplier's article number.
    pub references: Vec<String>,
    pub quantity: String,
    pub unit_price: String,
    /// `per 100 EA` for a price per more than one unit.
    pub basis: Option<String>,
    pub net: Money,
}

fn letter(order: &Printable) -> Letter {
    let mut facts = vec![
        ("Number".to_owned(), order.number.to_owned()),
        ("Date".to_owned(), date(order.issued_at, false)),
    ];
    if let Some(delivery) = order.delivery_date {
        facts.push(("Delivery date".to_owned(), delivery.to_owned()));
    }
    facts.push(("Supplier no.".to_owned(), order.supplier.code.clone()));
    if let Some(reference) = order.supplier_reference {
        facts.push(("Your reference".to_owned(), reference.to_owned()));
    }
    let lines = order
        .supplier_address
        .map(|address| {
            address
                .contact
                .iter()
                .map(|contact| format!("Attn. {contact}"))
                .chain([
                    address.street.clone(),
                    format!("{} {}", address.postal_code, address.city),
                    address.country.clone(),
                ])
                .collect()
        })
        .unwrap_or_default();
    Letter {
        title: "Purchase order".to_owned(),
        number: order.number.to_owned(),
        facts,
        notice: order
            .cancellation
            .map(|reason| format!("Cancelled: {reason}")),
        recipient: Recipient {
            label: "Supplier".to_owned(),
            name: order.supplier.name.clone(),
            lines,
        },
    }
}

/// The supplier's confirmed delivery date, else the date the order asks for.
fn delivery_date(order: &PurchaseOrder) -> &str {
    order
        .confirmation
        .as_ref()
        .map_or(order.expected_date.as_str(), |confirmation| {
            confirmation.delivery_date.as_str()
        })
}

fn table_head(pages: &mut Document) {
    let y = pages.y;
    pages.left(BOLD, 9.0, POSITION, y, "Pos.");
    pages.left(BOLD, 9.0, ARTICLE, y, "Article");
    pages.right(BOLD, 9.0, QUANTITY, y, "Quantity");
    pages.right(BOLD, 9.0, UNIT_PRICE, y, "Unit price");
    pages.right(BOLD, 9.0, RIGHT, y, "Total");
    pages.accent(true);
    pages.rule(y - 6.0, 0.8);
    pages.accent(false);
    pages.y = y - 20.0;
}

fn row(pages: &mut Document, position: usize, line: &PrintLine) {
    let references = &line.references;
    let height = ROW + 10.0 * references.len().saturating_sub(1) as f32;
    if pages.reserve(height) {
        table_head(pages);
    }
    let y = pages.y;
    pages.left(REGULAR, 9.0, POSITION, y, &position.to_string());
    let name = fit(&line.name, REGULAR, 9.0, QUANTITY - ARTICLE - 60.0);
    pages.text(REGULAR, 9.0, ARTICLE, y, &name);
    pages.grey(true);
    for (index, reference) in references.iter().enumerate() {
        pages.left(
            REGULAR,
            7.5,
            ARTICLE,
            y - 10.0 * (index + 1) as f32,
            reference,
        );
    }
    if let Some(basis) = &line.basis {
        pages.right(REGULAR, 7.5, UNIT_PRICE, y - 10.0, basis);
    }
    pages.grey(false);
    pages.right(REGULAR, 9.0, QUANTITY, y, &line.quantity);
    pages.right(REGULAR, 9.0, UNIT_PRICE, y, &line.unit_price);
    pages.right(REGULAR, 9.0, RIGHT, y, &money(&line.net));
    pages.y = y - height;
}

fn closing(pages: &mut Document, order: &Printable, letterhead: Option<&Letterhead>) {
    pages.reserve(140.0);
    pages.rule(pages.y + ROW - 14.0, 0.5);
    let mut y = pages.y - 4.0;
    pages.left(BOLD, 10.0, 330.0, y, "Total (net)");
    pages.right(BOLD, 10.0, RIGHT, y, &money(&order.total));
    y -= 35.0;
    let mut texts = vec![match order.delivery_date {
        Some(delivery) => format!(
            "Please deliver by {delivery}. All amounts in {}, excluding taxes.",
            order.currency
        ),
        None => format!("All amounts in {}, excluding taxes.", order.currency),
    }];
    if let Some(letterhead) = letterhead {
        let address = &letterhead.address;
        texts.push(format!(
            "Delivery address: {}, {}, {} {}, {}",
            letterhead.legal_name,
            address.street,
            address.postal_code,
            address.city,
            address.country
        ));
    }
    texts.push("Please confirm this order with your delivery date.".to_owned());
    for text in &texts {
        let bytes = fit(text, REGULAR, 9.0, RIGHT - LEFT);
        pages.text(REGULAR, 9.0, LEFT, y, &bytes);
        y -= 13.0;
    }
}

/// Renders a purchase order as PDF bytes.
pub(crate) fn print(order: &Printable, letterhead: Option<&Letterhead>) -> Vec<u8> {
    let mut pages = Document::new(letter(order), letterhead);
    table_head(&mut pages);
    for (index, line) in order.lines.iter().enumerate() {
        row(&mut pages, index + 1, line);
    }
    closing(&mut pages, order, letterhead);
    pages.finish()
}

/// `NM-PLATE-12 v1.1`, with the product revision where the line has one.
fn reference(part: &Part, version: Option<&ArticleVersion>) -> String {
    let mut reference = part.sku.clone();
    if let Some(version) = version {
        reference.push(' ');
        reference.push_str(&version.label);
    }
    if let Some(revision) = &part.product_revision {
        reference.push_str(" rev. ");
        reference.push_str(revision);
    }
    reference
}

/// Renders an issued order as PDF bytes; `None` for a draft, which has no number yet.
pub(crate) fn render(order: &PurchaseOrder, letterhead: Option<&Letterhead>) -> Option<Vec<u8>> {
    let printable = Printable {
        number: order.purchase_order_number.as_deref()?,
        issued_at: order.issued_at.as_deref()?,
        supplier: &order.supplier,
        supplier_address: order.supplier_address.as_ref(),
        delivery_date: Some(delivery_date(order)),
        supplier_reference: order
            .confirmation
            .as_ref()
            .and_then(|confirmation| confirmation.supplier_reference.as_deref()),
        cancellation: order
            .cancellation
            .as_ref()
            .map(|cancellation| cancellation.reason.as_str()),
        currency: order.currency.to_string(),
        total: order.total,
        lines: order
            .lines
            .iter()
            .map(|line| {
                let line = &line.line;
                let mut references = Vec::new();
                if let Some(part) = &line.part {
                    references.push(reference(part, line.article_version.as_ref()));
                }
                if let Some(number) = &line.supplier_article_number {
                    references.push(format!("Your art. no. {number}"));
                }
                PrintLine {
                    name: line.name.clone(),
                    references,
                    quantity: format!("{} EA", line.quantity.0),
                    unit_price: amount(&line.unit_price.amount.to_string()),
                    basis: basis(&line.unit_price),
                    net: line.net,
                }
            })
            .collect(),
    };
    Some(print(&printable, letterhead))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn a_line_prints_the_ordered_version_next_to_the_sku() {
        let part = |revision: Option<&str>| Part {
            offered_version: None,
            sku: "NM-PLATE-12".into(),
            product_revision: revision.map(Into::into),
        };
        let version = ArticleVersion {
            article_id: Uuid::from_u128(1),
            version_id: Uuid::from_u128(2),
            label: "v1.1".into(),
        };
        assert_eq!(reference(&part(None), Some(&version)), "NM-PLATE-12 v1.1");
        assert_eq!(reference(&part(None), None), "NM-PLATE-12");
        assert_eq!(
            reference(&part(Some("A")), Some(&version)),
            "NM-PLATE-12 v1.1 rev. A"
        );
        assert_eq!(reference(&part(Some("A")), None), "NM-PLATE-12 rev. A");
    }
}
