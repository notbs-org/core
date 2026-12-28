//! The printable purchase order: an A4 business letter to the supplier, built only from the
//! issued order and the letterhead and supplier address taken at issue, so every print of the
//! same order renders the same bytes. The letter layout is shared with Sales (`nabs-letter`).
//! The order speaks the supplier's document language taken with the address: German for `de`,
//! English otherwise.
use super::{
    ArticleVersion, Part,
    store::{PostalAddress, PurchaseOrder},
};
use crate::partners::Supplier;
use nabs_letter::{
    BOLD, Document, LEFT, Language, Letter, Letterhead, REGULAR, RIGHT, Recipient, width, win_ansi,
};
use nabs_values::{Money, Quantity, UnitPrice};

const ROW: f32 = 26.0;
const POSITION: f32 = LEFT;
const ARTICLE: f32 = 96.0;
const QUANTITY: f32 = 380.0;
const UNIT_PRICE: f32 = 460.0;
/// The distance between the lines of a wrapped text.
const LEADING: f32 = 11.0;

fn money(language: Language, value: &Money) -> String {
    format!("{} {}", language.amount(&value.amount()), value.currency())
}

/// `100 EA` for a price per more than one unit; nothing for a price per one.
fn basis(value: &UnitPrice) -> Option<String> {
    let one = value.per.value.units() == 10i128.pow(u32::from(value.per.value.scale()));
    (!one).then(|| value.per.to_string())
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
    /// SKU and revision.
    pub references: Vec<String>,
    /// The supplier's own article number.
    pub supplier_number: Option<String>,
    pub quantity: String,
    /// The same quantity in the unit it is bought in: packs and the pieces in each.
    pub packed: Option<(Quantity, String)>,
    /// The unit price as a decimal, e.g. `184.49`.
    pub unit_price: String,
    /// `100 EA` for a price per more than one unit.
    pub basis: Option<String>,
    pub net: Money,
}

impl Printable<'_> {
    fn language(&self) -> Language {
        Language::of(
            self.supplier_address
                .and_then(|address| address.language.as_deref())
                .unwrap_or_default(),
        )
    }
}

/// The country prints only on a letter abroad.
fn letter(order: &Printable, sender: Option<&Letterhead>) -> Letter {
    let language = order.language();
    let say = |english: &str, german: &str| language.say(english, german).to_owned();
    let mut facts = vec![
        (say("Number", "Nummer"), order.number.to_owned()),
        (say("Date", "Datum"), language.date(order.issued_at, false)),
    ];
    if let Some(delivery) = order.delivery_date {
        facts.push((
            say("Delivery date", "Liefertermin"),
            language.date(delivery, false),
        ));
    }
    facts.push((
        say("Supplier no.", "Lieferanten-Nr."),
        order.supplier.code.clone(),
    ));
    if let Some(reference) = order.supplier_reference {
        facts.push((say("Your reference", "Ihre Referenz"), reference.to_owned()));
    }
    let attention = say("Attn.", "z. Hd.");
    let lines = order
        .supplier_address
        .map(|address| {
            let abroad = sender.is_none_or(|sender| sender.address.country != address.country);
            address
                .contact
                .iter()
                .map(|contact| {
                    // An address names the person, not their email address.
                    let person = contact
                        .split_once(" <")
                        .map_or(contact.as_str(), |(name, _)| name);
                    format!("{attention} {person}")
                })
                .chain([
                    address.street.clone(),
                    format!("{} {}", address.postal_code, address.city),
                ])
                .chain(abroad.then(|| address.country.clone()))
                .collect()
        })
        .unwrap_or_default();
    Letter {
        title: say("Purchase order", "Bestellung"),
        number: order.number.to_owned(),
        facts,
        notice: order
            .cancellation
            .map(|reason| format!("{}: {reason}", say("Cancelled", "Storniert"))),
        language,
        recipient: Recipient {
            label: say("Supplier", "Lieferant"),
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

/// Text in the table font, wrapped at spaces into lines no wider than `max` points; a word wider
/// than a whole line is broken where it reaches the edge, so nothing is cut.
fn wrap(text: &str, max: f32) -> Vec<Vec<u8>> {
    let wide = |line: &[u8]| width(line, REGULAR, 9.0) > max;
    let (mut lines, mut line) = (Vec::new(), Vec::new());
    for word in win_ansi(text).split(|&byte| byte == b' ') {
        if !line.is_empty() {
            if wide(&[&line, word].join(&b' ')) {
                lines.push(std::mem::take(&mut line));
            } else {
                line.push(b' ');
            }
        }
        for &byte in word {
            line.push(byte);
            if line.len() > 1 && wide(&line) {
                line.pop();
                lines.push(std::mem::replace(&mut line, vec![byte]));
            }
        }
    }
    lines.push(line);
    lines
}

fn table_head(pages: &mut Document, language: Language) {
    let say = |english, german| language.say(english, german);
    let y = pages.y;
    pages.left(BOLD, 9.0, POSITION, y, "Pos.");
    pages.left(BOLD, 9.0, ARTICLE, y, say("Article", "Artikel"));
    pages.right(BOLD, 9.0, QUANTITY, y, say("Quantity", "Menge"));
    pages.right(BOLD, 9.0, UNIT_PRICE, y, say("Unit price", "Einzelpreis"));
    pages.right(BOLD, 9.0, RIGHT, y, say("Total", "Gesamt"));
    pages.accent(true);
    pages.rule(y - 6.0, 0.8);
    pages.accent(false);
    pages.y = y - 20.0;
}

/// `2.5 KG` as the supplier reads it: unchanged in English, `2,5 kg` in German, with the short
/// or the standard name of the unit.
fn quantity(language: Language, text: &str) -> String {
    let Some((value, unit)) = text
        .rsplit_once(' ')
        .filter(|_| language == Language::German)
    else {
        return text.to_owned();
    };
    let name = match unit {
        "EA" => "Stk.",
        "H" => "Std.",
        "G" => "g",
        "KG" => "kg",
        "T" => "t",
        "MM" => "mm",
        "CM" => "cm",
        "M" => "m",
        "M2" => "m²",
        "M3" => "m³",
        "ML" => "ml",
        "L" => "l",
        other => nabs_values::StandardUnit::find(other).map_or(other, |unit| unit.name("de")),
    };
    format!("{} {name}", value.replace('.', ","))
}

/// `2 Kartons à 12 Stk.`, `2 CASE of 12 EA`.
fn pack(language: Language, packs: &Quantity, pieces: &str) -> String {
    let one = packs.value.to_string() == "1";
    let several = match packs.unit.as_str() {
        "SET" => "Sätze",
        "PACK" => "Packungen",
        "BOX" => "Schachteln",
        "CASE" => "Kartons",
        "ROLL" => "Rollen",
        "PAL" => "Paletten",
        _ => "",
    };
    let packs = match language {
        Language::German if !one && !several.is_empty() => format!("{} {several}", packs.value),
        _ => quantity(language, &packs.to_string()),
    };
    let of = language.say("of", "à");
    format!("{packs} {of} {}", quantity(language, pieces))
}

fn row(pages: &mut Document, language: Language, position: usize, line: &PrintLine) {
    let mut references = line.references.clone();
    if let Some(number) = &line.supplier_number {
        references.push(format!(
            "{} {number}",
            language.say("Your art. no.", "Ihre Art.-Nr.")
        ));
    }
    let references = &references;
    let name = wrap(&line.name, QUANTITY - ARTICLE - 60.0);
    let grown = LEADING * (name.len() - 1) as f32;
    let height = ROW + grown + 10.0 * references.len().saturating_sub(1) as f32;
    if pages.reserve(height) {
        table_head(pages, language);
    }
    let y = pages.y;
    pages.left(REGULAR, 9.0, POSITION, y, &position.to_string());
    for (index, bytes) in name.iter().enumerate() {
        pages.text(REGULAR, 9.0, ARTICLE, y - LEADING * index as f32, bytes);
    }
    pages.grey(true);
    for (index, reference) in references.iter().enumerate() {
        pages.left(
            REGULAR,
            7.5,
            ARTICLE,
            y - grown - 10.0 * (index + 1) as f32,
            reference,
        );
    }
    if let Some(basis) = &line.basis {
        let basis = format!(
            "{} {}",
            language.say("per", "je"),
            quantity(language, basis)
        );
        pages.right(REGULAR, 7.5, UNIT_PRICE, y - 10.0, &basis);
    }
    if let Some((packs, pieces)) = &line.packed {
        let pack = pack(language, packs, pieces);
        pages.right(REGULAR, 7.5, QUANTITY, y - 10.0, &pack);
    }
    pages.grey(false);
    pages.right(
        REGULAR,
        9.0,
        QUANTITY,
        y,
        &quantity(language, &line.quantity),
    );
    pages.right(
        REGULAR,
        9.0,
        UNIT_PRICE,
        y,
        &language.amount(&line.unit_price),
    );
    pages.right(REGULAR, 9.0, RIGHT, y, &money(language, &line.net));
    pages.y = y - height;
}

fn closing(pages: &mut Document, order: &Printable, letterhead: Option<&Letterhead>) {
    let language = order.language();
    let say = |english, german| language.say(english, german);
    pages.reserve(140.0);
    pages.rule(pages.y + ROW - 14.0, 0.5);
    let mut y = pages.y - 4.0;
    pages.left(BOLD, 10.0, 330.0, y, say("Total (net)", "Summe (netto)"));
    pages.right(BOLD, 10.0, RIGHT, y, &money(language, &order.total));
    y -= 35.0;
    let currency = &order.currency;
    let mut texts = vec![match (language, order.delivery_date) {
        (Language::English, Some(delivery)) => {
            format!("Please deliver by {delivery}. All amounts in {currency}, excluding taxes.")
        }
        (Language::German, Some(delivery)) => format!(
            "Bitte liefern Sie bis {}. Alle Beträge in {currency}, zuzüglich Steuern.",
            language.date(delivery, false)
        ),
        (Language::English, None) => format!("All amounts in {currency}, excluding taxes."),
        (Language::German, None) => format!("Alle Beträge in {currency}, zuzüglich Steuern."),
    }];
    if let Some(letterhead) = letterhead {
        let address = &letterhead.address;
        texts.push(format!(
            "{}: {}, {}, {} {}, {}",
            say("Delivery address", "Lieferanschrift"),
            letterhead.legal_name,
            address.street,
            address.postal_code,
            address.city,
            address.country
        ));
    }
    texts.push(
        say(
            "Please confirm this order with your delivery date.",
            "Bitte bestätigen Sie diese Bestellung mit Ihrem Liefertermin.",
        )
        .to_owned(),
    );
    for bytes in texts.iter().flat_map(|text| wrap(text, RIGHT - LEFT)) {
        pages.text(REGULAR, 9.0, LEFT, y, &bytes);
        y -= 13.0;
    }
}

/// Renders a purchase order as PDF bytes.
pub(crate) fn print(order: &Printable, letterhead: Option<&Letterhead>) -> Vec<u8> {
    let language = order.language();
    let mut pages = Document::new(letter(order, letterhead), letterhead);
    table_head(&mut pages, language);
    for (index, line) in order.lines.iter().enumerate() {
        row(&mut pages, language, index + 1, line);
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
                PrintLine {
                    name: line.name.clone(),
                    references: line
                        .part
                        .iter()
                        .map(|part| reference(part, line.article_version.as_ref()))
                        .collect(),
                    supplier_number: line.supplier_article_number.clone(),
                    quantity: line.quantity.to_string(),
                    packed: line.packed.as_ref().map(|packed| {
                        let pieces = packed.pieces_per_unit.to_string();
                        (packed.quantity.clone(), pieces)
                    }),
                    unit_price: line.unit_price.amount.to_string(),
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
    fn german_orders_name_units_in_german() {
        for (text, german) in [
            ("3 EA", "3 Stk."),
            ("2.5 KG", "2,5 kg"),
            ("2.35 M", "2,35 m"),
            ("4 CASE", "4 Karton"),
            ("1 SYN-DRUM", "1 SYN-DRUM"),
        ] {
            assert_eq!(quantity(Language::German, text), german);
            assert_eq!(quantity(Language::English, text), text);
        }
    }

    #[test]
    fn a_long_text_continues_on_the_next_line() {
        let text = "Three-phase servo motor with holding brake and absolute encoder, flange 100 mm";
        let lines = wrap(text, 200.0);
        assert!(lines.len() > 1);
        assert_eq!(lines.join(&b' '), text.as_bytes());
        assert!(lines.iter().all(|line| width(line, REGULAR, 9.0) <= 200.0));
        let word = "W".repeat(60);
        assert_eq!(wrap(&word, 200.0).concat(), word.as_bytes());
        assert_eq!(wrap("Plate", 200.0), [b"Plate"]);
    }

    #[test]
    fn a_line_names_the_packs_it_is_bought_in() {
        let packs = |text: &str, unit: &str| Quantity::parse(text, unit).unwrap();
        let german = |packs| pack(Language::German, &packs, "12 EA");
        assert_eq!(german(packs("2", "CASE")), "2 Kartons à 12 Stk.");
        assert_eq!(german(packs("1", "CASE")), "1 Karton à 12 Stk.");
        assert_eq!(german(packs("3", "BAG")), "3 Beutel à 12 Stk.");
        let rings = pack(Language::German, &packs("2", "ROLL"), "100 M");
        assert_eq!(rings, "2 Rollen à 100 m");
        assert_eq!(
            pack(Language::English, &packs("2", "CASE"), "12 EA"),
            "2 CASE of 12 EA"
        );
    }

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
