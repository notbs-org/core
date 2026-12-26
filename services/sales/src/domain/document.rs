//! Printable Sales documents (quotation, order confirmation, delivery note, invoice): an A4
//! business letter built from a saved snapshot only, so the same revision or shipment with the
//! same letterhead revision always renders the same bytes. The layout follows DIN 5008 form B:
//! the sender line above the address window, the information block to its right, the logo top
//! right, fold marks on the left edge and the company details in a three-column footer. Text
//! uses the standard Helvetica fonts in WinAnsi encoding; characters outside it print as `?`.
//! A document speaks the customer's document language: German for `de`, English otherwise.
use super::{
    Customer, DeliveryNote, Draft, Letterhead, Line, Offer, Replaced, Status,
    invoice::{Correction, Invoice, Tax},
    small_business,
    tax_case::TaxCase,
};
use nabs_letter::{
    BOLD, Document, LEFT, Letter, REGULAR, RIGHT, Recipient, amount, fit, text_lines, width,
    win_ansi,
};
use nabs_values::{Currency, Decimal, Money, Quantity, UnitPrice};
use pdf_writer::Name;

const ROW: f32 = 26.0;
/// Line spacing of an article name that wraps onto further lines.
const NAME_LEADING: f32 = 11.0;
/// The text of a line: font size, line spacing and the gap above each paragraph or list.
const TEXT_SIZE: f32 = 8.5;
const TEXT_LEADING: f32 = 11.0;
const TEXT_GAP: f32 = 4.0;

/// Column right edges (and the article column's left edge).
const POSITION: f32 = LEFT;
const ARTICLE: f32 = 96.0;
const QUANTITY: f32 = 350.0;
const UNIT_PRICE: f32 = 420.0;
const DISCOUNT: f32 = 460.0;

/// The language a document is printed in: the customer's document language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Language {
    German,
    English,
}

impl Language {
    pub(crate) fn of(customer: &Customer) -> Self {
        if customer.profile.language == "de" {
            Self::German
        } else {
            Self::English
        }
    }

    /// The English or the German wording.
    pub(super) fn say(self, english: &'static str, german: &'static str) -> &'static str {
        match self {
            Self::English => english,
            Self::German => german,
        }
    }

    /// `1,234.50` in English, `1.234,50` in German.
    pub(super) fn amount(self, text: &str) -> String {
        let printed = amount(text);
        match self {
            Self::English => printed,
            Self::German => printed
                .chars()
                .map(|c| match c {
                    ',' => '.',
                    '.' => ',',
                    other => other,
                })
                .collect(),
        }
    }

    /// A quantity as a customer reads it: `16.5 h`, `16,5 Std.`, `1 pauschal`, `3 Stk.`, `2,5 kg`.
    pub(super) fn quantity(self, value: &Quantity) -> String {
        let unit = match value.unit.as_str() {
            "H" => self.say("h", "Std."),
            "LS" => self.say("flat rate", "pauschal"),
            "EA" => self.say("EA", "Stk."),
            other if self == Self::English => other,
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
            other => value.unit.standard().map_or(other, |unit| unit.name("de")),
        };
        format!("{} {unit}", self.number(value.value.to_string()))
    }

    /// A decimal number: `2.5` in English, `2,5` in German.
    pub(super) fn number(self, text: String) -> String {
        match self {
            Self::English => text,
            Self::German => text.replace('.', ","),
        }
    }

    /// A timestamp or `YYYY-MM-DD` day: `2027-01-13` in English, `13.01.2027` in German.
    pub(super) fn date(self, timestamp: &str) -> String {
        match timestamp.get(..10) {
            Some(day) if self == Self::German && super::parse_date(day).is_some() => {
                format!("{}.{}.{}", &day[8..10], &day[5..7], &day[..4])
            }
            Some(day) => day.to_owned(),
            None => timestamp.to_owned(),
        }
    }

    pub(super) fn money(self, value: &Money) -> String {
        format!("{} {}", self.amount(&value.amount()), value.currency())
    }

    fn price(self, value: &UnitPrice) -> String {
        self.amount(&value.amount.to_string())
    }

    /// `per 100 EA` for a price per more than one unit; nothing for a price per one.
    fn basis(self, value: &UnitPrice) -> Option<String> {
        let one = value.per.value.units() == 10i128.pow(u32::from(value.per.value.scale()));
        (!one).then(|| format!("{} {}", self.say("per", "je"), self.quantity(&value.per)))
    }

    pub(super) fn percent(self, value: &Decimal) -> String {
        format!("{} %", self.number(value.to_string()))
    }
}

/// What a document prints around the offer: its title and number, the facts in the header and
/// the closing terms.
pub(crate) struct Heading {
    language: Language,
    title: &'static str,
    number: String,
    facts: Vec<(&'static str, String)>,
    notice: Option<String>,
    terms: Vec<String>,
    /// Print the delivery address instead of the customer's address.
    ship_to: bool,
}

impl Heading {
    /// The issued quotation, with the delivery date the customer asked for when there is one.
    pub(crate) fn quotation(
        number: &str,
        issued_at: &str,
        valid_through: &str,
        offer: &Offer,
        (version, replaces): (u32, Option<&Replaced>),
    ) -> Self {
        let language = Language::of(offer.customer());
        let say = |english, german| language.say(english, german);
        let until = language.date(valid_through);
        let mut facts = vec![
            (say("Number", "Nummer"), number.to_owned()),
            (say("Date", "Datum"), language.date(issued_at)),
            (say("Valid until", "Gültig bis"), until.clone()),
        ];
        // A first version prints as every quotation did; a later one says what it replaces.
        if let Some(replaced) = replaces {
            let day = language.date(&replaced.issued_at);
            let replaced = format!("Version {}, {day}", replaced.version);
            facts.insert(1, ("Version", version.to_string()));
            facts.insert(2, (say("Replaces", "Ersetzt"), replaced));
        }
        let mut terms = vec![match language {
            Language::English => format!("This quotation is valid until {until}."),
            Language::German => format!("Dieses Angebot ist gültig bis {until}."),
        }];
        if let Some(day) = offer.delivery_date() {
            let day = language.date(day);
            facts.push((say("Requested date", "Wunschtermin"), day.clone()));
            terms.push(match language {
                Language::English => format!("Requested delivery date: {day}."),
                Language::German => format!("Gewünschter Liefertermin: {day}."),
            });
        } else {
            // Whoever forwards only the PDF still sees that the date is open.
            facts.push((
                say("Delivery date", "Liefertermin"),
                say("to be clarified", "noch zu klären").to_owned(),
            ));
            terms.push(
                say(
                    "The delivery date is still to be clarified.",
                    "Der Liefertermin ist noch zu klären.",
                )
                .to_owned(),
            );
        }
        Self {
            language,
            title: say("Quotation", "Angebot"),
            number: number.to_owned(),
            facts,
            notice: offer.subject().map(str::to_owned),
            ship_to: false,
            terms,
        }
    }

    /// The order confirmation of a confirmed (or later cancelled) order at its current revision.
    /// `number` is the order number, or the order ID for orders confirmed before numbering.
    pub(crate) fn order_confirmation(number: &str, order: &Draft) -> Self {
        let language = Language::of(order.offer().customer());
        let say = |english, german| language.say(english, german);
        let day = order.delivery_date().map(|day| language.date(day));
        let mut facts = vec![
            (say("Order", "Auftrag"), number.to_owned()),
            (
                say("Date", "Datum"),
                language.date(order.confirmed_at().unwrap_or_default()),
            ),
            (say("Revision", "Revision"), order.revision().to_string()),
            (
                say("Delivery date", "Liefertermin"),
                day.clone()
                    .unwrap_or_else(|| say("to be agreed", "nach Vereinbarung").to_owned()),
            ),
        ];
        if let Some(quotation) = order.quotation_number() {
            facts.push((say("Your quotation", "Ihr Angebot"), quotation.to_owned()));
        }
        facts.extend(ordered_as(language, order.customer_reference()));
        let notice = (order.status() == Status::Cancelled)
            .then(|| order.cancellation())
            .flatten()
            .map(|cancellation| {
                format!(
                    "{} {}: {}",
                    say("CANCELLED on", "STORNIERT am"),
                    language.date(&cancellation.cancelled_at),
                    cancellation.reason
                )
            });
        let delivery = match (language, day) {
            (Language::English, Some(day)) => format!("Requested delivery date: {day}."),
            (Language::German, Some(day)) => format!("Gewünschter Liefertermin: {day}."),
            (_, None) => say(
                "The delivery date is still to be agreed.",
                "Der Liefertermin wird noch vereinbart.",
            )
            .to_owned(),
        };
        Self {
            language,
            title: say("Order confirmation", "Auftragsbestätigung"),
            number: number.to_owned(),
            facts,
            notice,
            ship_to: false,
            terms: vec![
                say(
                    "We confirm your order with the following lines.",
                    "Wir bestätigen Ihren Auftrag mit den folgenden Positionen.",
                )
                .to_owned(),
                delivery,
            ]
            .into_iter()
            .chain(delivered_to(language, order.offer().customer()))
            .collect(),
        }
    }

    /// The delivery note of one shipment of an order.
    pub(crate) fn delivery_note(note: &DeliveryNote) -> Self {
        let language = Language::of(note.order.offer().customer());
        let say = |english, german| language.say(english, german);
        let number = note.shipment.delivery_note_number.clone();
        let mut facts = vec![
            (say("Delivery note", "Lieferschein"), number.clone()),
            (
                say("Date", "Datum"),
                language.date(&note.shipment.shipped_at),
            ),
            (say("Order", "Auftrag"), note.order_number.to_owned()),
        ];
        if let Some(day) = note.order.delivery_date() {
            facts.push((say("Delivery date", "Liefertermin"), language.date(day)));
        }
        facts.extend(ordered_as(language, note.order.customer_reference()));
        let state = if note.complete {
            say(
                "This delivery completes your order.",
                "Mit dieser Lieferung ist Ihr Auftrag vollständig geliefert.",
            )
        } else {
            say(
                "Partial delivery: the open quantities follow in a later delivery.",
                "Teillieferung: Die offenen Mengen folgen mit einer späteren Lieferung.",
            )
        };
        let order = &note.order_number;
        Self {
            language,
            title: say("Delivery note", "Lieferschein"),
            number,
            facts,
            notice: None,
            ship_to: true,
            terms: vec![
                match language {
                    Language::English => {
                        format!("We deliver the following goods for order {order}.")
                    }
                    Language::German => {
                        format!("Wir liefern die folgenden Waren zu Auftrag {order}.")
                    }
                },
                state.to_owned(),
            ],
        }
    }
}

impl Heading {
    /// The letter head of this document to `customer`. The country prints only on a letter abroad.
    fn letter(&self, customer: &Customer, sender: Option<&Letterhead>) -> Letter {
        let say = |english, german| self.language.say(english, german);
        let (label, address) = if self.ship_to {
            (
                say("Ship to", "Lieferanschrift"),
                &customer.profile.delivery_address,
            )
        } else {
            (say("Customer", "Kunde"), &customer.profile.address)
        };
        let mut facts: Vec<(String, String)> = self
            .facts
            .iter()
            .map(|(label, value)| ((*label).to_owned(), value.clone()))
            .collect();
        facts.push((
            say("Customer no.", "Kunden-Nr.").to_owned(),
            customer.code.clone(),
        ));
        let attention = say("Attn.", "z. Hd.");
        let abroad = sender.is_none_or(|sender| sender.address.country != address.country);
        Letter {
            title: self.title.to_owned(),
            number: self.number.clone(),
            facts,
            notice: self.notice.clone(),
            language: match self.language {
                Language::English => nabs_letter::Language::English,
                Language::German => nabs_letter::Language::German,
            },
            recipient: Recipient {
                label: label.to_owned(),
                name: customer.name.clone(),
                lines: receiver(customer, self.ship_to, attention)
                    .chain([
                        address.street.clone(),
                        format!("{} {}", address.postal_code, address.city),
                    ])
                    .chain(abroad.then(|| address.country.clone()))
                    .collect(),
            },
        }
    }
}

/// Who at the customer the letter or parcel is for: the place an order names for its goods, else
/// the contact person.
fn receiver(customer: &Customer, ship_to: bool, attention: &str) -> std::option::IntoIter<String> {
    let place = customer.delivery_name.clone().filter(|_| ship_to);
    let contact = || {
        let contact = customer.profile.contact.as_deref()?;
        Some(format!("{attention} {}", person(contact)))
    };
    place.or_else(contact).into_iter()
}

/// The customer's own number for the order.
fn ordered_as(language: Language, reference: Option<&str>) -> Option<(&'static str, String)> {
    let label = language.say("Your order no.", "Ihre Bestellung");
    Some((label, reference?.to_owned()))
}

/// Where the goods go, when that is not where the letter goes.
fn delivered_to(language: Language, customer: &Customer) -> Option<String> {
    let (bill, ship) = (
        &customer.profile.address,
        &customer.profile.delivery_address,
    );
    let lines = |place: &super::Address| {
        format!(
            "{}, {} {}, {}",
            place.street, place.postal_code, place.city, place.country
        )
    };
    if customer.delivery_name.is_none() && lines(bill) == lines(ship) {
        return None;
    }
    let name = customer
        .delivery_name
        .as_ref()
        .map_or(String::new(), |name| format!("{name}, "));
    let label = language.say("Deliver to", "Lieferanschrift");
    Some(format!("{label}: {name}{}", lines(ship)))
}

/// The contact without the email address it may carry: `Erika Beispiel <erika@example.com>`.
fn person(contact: &str) -> &str {
    contact.split_once(" <").map_or(contact, |(name, _)| name)
}

/// The address label of a parcel to the delivery address. The country prints only when the
/// parcel leaves the sender's country.
pub(crate) fn parcel_label(
    customer: &Customer,
    sender: Option<&Letterhead>,
    delivery_note: &str,
    order: &str,
) -> nabs_label::Parcel {
    let language = Language::of(customer);
    let to = &customer.profile.delivery_address;
    let attention = language.say("Attn.", "z. Hd.");
    let abroad = sender.is_none_or(|sender| sender.address.country != to.country);
    nabs_label::Parcel {
        sender: sender.map(|sender| sender.sender_line()),
        name: customer.name.clone(),
        address: receiver(customer, true, attention)
            .chain([to.street.clone(), format!("{} {}", to.postal_code, to.city)])
            .chain(abroad.then(|| to.country.clone()))
            .collect(),
        number: delivery_note.to_owned(),
        facts: vec![(
            language.say("Order", "Auftrag").to_owned(),
            order.to_owned(),
        )],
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

/// What the amounts of the lines are.
#[derive(Clone, Copy)]
enum Amounts {
    Net,
    /// They include VAT.
    Gross,
    /// There is no VAT to add or to include.
    Exempt,
}

impl Amounts {
    fn of(gross: bool, letterhead: Option<&Letterhead>) -> Self {
        match (small_business(letterhead), gross) {
            (true, _) => Self::Exempt,
            (_, true) => Self::Gross,
            _ => Self::Net,
        }
    }
}

fn table_head(pages: &mut Document, language: Language, amounts: Amounts) {
    let say = |english, german| language.say(english, german);
    let y = pages.y;
    pages.left(BOLD, 9.0, POSITION, y, "Pos.");
    pages.left(BOLD, 9.0, ARTICLE, y, say("Article", "Artikel"));
    pages.right(BOLD, 9.0, QUANTITY, y, say("Quantity", "Menge"));
    pages.right(BOLD, 9.0, UNIT_PRICE, y, say("Unit price", "Einzelpreis"));
    pages.right(BOLD, 9.0, DISCOUNT, y, say("Disc.", "Rabatt"));
    let amount = match amounts {
        Amounts::Gross => say("Amount incl. VAT", "Betrag inkl. USt."),
        Amounts::Net => say("Net", "Netto"),
        Amounts::Exempt => say("Amount", "Betrag"),
    };
    pages.right(BOLD, 9.0, RIGHT, y, amount);
    pages.accent(true);
    pages.rule(y - 6.0, 0.8);
    pages.accent(false);
    pages.y = y - 20.0;
}

fn row(
    pages: &mut Document,
    language: Language,
    position: usize,
    line: &Line,
    amounts: Amounts,
    detail: Option<&str>,
) {
    let name = wrap(line.name(), REGULAR, 9.0, QUANTITY - ARTICLE - 60.0);
    let height = ROW + if detail.is_some() { NAME_LEADING } else { 0.0 };
    let text = line.text().map_or_else(Vec::new, |text| {
        text_lines(text, TEXT_SIZE, RIGHT - ARTICLE - 60.0)
    });
    // The name keeps the first two lines of its text on its page.
    let started = TEXT_LEADING * text.len().min(2) as f32;
    if pages.reserve(height + started + NAME_LEADING * (name.len() - 1) as f32) {
        table_head(pages, language, amounts);
    }
    let y = pages.y;
    pages.left(REGULAR, 9.0, POSITION, y, &position.to_string());
    let grown = article_name(pages, y, &name);
    pages.grey(true);
    let reference = match line.product_revision() {
        Some(revision) => format!("{} {} {revision}", line.sku(), revision_label(language)),
        None => match &line.article_version {
            Some(version) => format!("{} {}", line.sku(), version.label),
            None => line.sku().to_owned(),
        },
    };
    // A free line has no article below its title: what follows moves up.
    let grown = if reference.is_empty() {
        grown - 10.0
    } else {
        pages.left(REGULAR, 7.5, ARTICLE, y - 10.0 - grown, &reference);
        grown
    };
    if let Some(detail) = detail {
        pages.left(REGULAR, 8.0, ARTICLE, y - 21.0 - grown, detail);
    }
    if let Some(basis) = language.basis(line.unit_price()) {
        pages.right(REGULAR, 7.5, UNIT_PRICE, y - 10.0, &basis);
    }
    pages.grey(false);
    let quantity = language.quantity(line.quantity());
    pages.right(REGULAR, 9.0, QUANTITY, y, &quantity);
    pages.right(
        REGULAR,
        9.0,
        UNIT_PRICE,
        y,
        &language.price(line.unit_price()),
    );
    if let Some(discount) = line.discount_percent() {
        pages.right(REGULAR, 9.0, DISCOUNT, y, &language.percent(discount));
    }
    pages.right(REGULAR, 9.0, RIGHT, y, &language.money(line.net()));
    pages.y = y - height - grown;
    if !text.is_empty() {
        // The text starts where the next row would and ends with the usual gap below it.
        let mut below = pages.y + ROW - 12.0 - TEXT_LEADING;
        for part in &text {
            if part.starts_block {
                below -= TEXT_GAP;
            }
            pages.y = below;
            if pages.reserve(0.0) {
                table_head(pages, language, amounts);
                below = pages.y;
            }
            pages.text_line(TEXT_SIZE, ARTICLE, below, part);
            below -= TEXT_LEADING;
        }
        pages.y = below + TEXT_LEADING - ROW + 6.0;
    }
}

/// `rev.` before a Manufacturing product revision.
fn revision_label(language: Language) -> &'static str {
    language.say("rev.", "Rev.")
}

fn totals(pages: &mut Document, heading: &Heading, offer: &Offer, small: bool) {
    let language = heading.language;
    let say = |english, german| language.say(english, german);
    pages.reserve(120.0);
    pages.rule(pages.y + ROW - 14.0, 0.5);
    let mut y = pages.y - 4.0;
    let mut sum = |pages: &mut Document, font: Name, label: &str, value: String| {
        pages.left(font, 10.0, 330.0, y, label);
        pages.right(font, 10.0, RIGHT, y, &value);
        y -= 15.0;
    };
    if let Some((rate, discount)) = offer.discount() {
        let subtotal = say("Subtotal", "Zwischensumme");
        sum(pages, REGULAR, subtotal, language.money(offer.subtotal()));
        let label = format!("{} {}", say("Discount", "Rabatt"), language.percent(rate));
        sum(
            pages,
            REGULAR,
            &label,
            format!("-{}", language.money(discount)),
        );
    }
    let gross = offer.prices_include_vat();
    let total = if small {
        say("Total", "Gesamt")
    } else if gross {
        say("Total incl. VAT", "Gesamt inkl. USt.")
    } else {
        say("Total (net)", "Gesamt (netto)")
    };
    sum(pages, BOLD, total, language.money(offer.total_amount()));
    y -= 20.0;
    let (days, currency) = (
        offer.customer().profile.payment_days,
        offer.total_amount().currency(),
    );
    // "Net" of a payment term would read as the price next to amounts with VAT.
    let (term, taxes) = if small {
        ("", "")
    } else if gross {
        ("", say(", including VAT", " inklusive Umsatzsteuer"))
    } else {
        (
            say(" net", " netto"),
            say(", excluding taxes", " zuzüglich Steuern"),
        )
    };
    let payment = match language {
        Language::English => {
            format!("Payment within {days} days{term}. All amounts in {currency}{taxes}.")
        }
        Language::German => {
            format!("Zahlbar innerhalb von {days} Tagen{term}. Alle Beträge in {currency}{taxes}.")
        }
    };
    let discount = offer.customer().cash_discount(days).map(|own| {
        let (percent, days) = (language.percent(&own.percent), own.days);
        match language {
            Language::English => format!("{percent} cash discount for payment within {days} days."),
            Language::German => format!("Bei Zahlung innerhalb von {days} Tagen {percent} Skonto."),
        }
    });
    let exempt = TaxCase::SmallBusiness.reason().filter(|_| small);
    let exempt = exempt.map(|(english, german)| format!("{}.", say(english, german)));
    let terms = heading.terms.iter().chain([&payment]);
    for text in terms.chain(&exempt).chain(&discount) {
        let bytes = fit(text, REGULAR, 9.0, RIGHT - LEFT);
        pages.text(REGULAR, 9.0, LEFT, y, &bytes);
        y -= 13.0;
    }
}

fn printed(letterhead: Option<&Letterhead>) -> Option<&nabs_letter::Letterhead> {
    letterhead.map(|letterhead| &**letterhead)
}

/// Renders the document as PDF bytes, with the letterhead it was issued with, if any.
pub(crate) fn render(heading: &Heading, offer: &Offer, letterhead: Option<&Letterhead>) -> Vec<u8> {
    let mut pages = Document::new(
        heading.letter(offer.customer(), letterhead),
        printed(letterhead),
    );
    let amounts = Amounts::of(offer.prices_include_vat(), letterhead);
    table_head(&mut pages, heading.language, amounts);
    for (index, line) in offer.lines().iter().enumerate() {
        row(&mut pages, heading.language, index + 1, line, amounts, None);
    }
    totals(&mut pages, heading, offer, small_business(letterhead));
    pages.finish()
}

/// The invoice, or with `correction` the document that takes back the lines it lists.
pub(crate) fn render_invoice(
    invoice: &Invoice,
    correction: Option<Correction<'_>>,
    letterhead: Option<&Letterhead>,
) -> Vec<u8> {
    let language = Language::of(&invoice.customer);
    let say = |english, german| language.say(english, german);
    let due = language.date(&invoice.due_date);
    let (invoiced, order) = (
        (say("Invoice", "Rechnung"), invoice.invoice_number.clone()),
        (say("Order", "Auftrag"), invoice.order_number.clone()),
    );
    let day = |instant: &str| (say("Date", "Datum"), language.date(instant));
    let (title, number, facts) = match correction {
        Some(own) => {
            let (title, number) = if own.whole {
                (
                    say("Invoice cancellation", "Stornorechnung"),
                    say("Cancellation", "Storno"),
                )
            } else {
                // "Gutschrift" is the name of an invoice the customer writes (§ 14 UStG).
                (
                    say("Credit note", "Rechnungskorrektur"),
                    say("Credit note", "Korrektur"),
                )
            };
            let facts = vec![
                (number, own.number.to_owned()),
                day(own.at),
                invoiced,
                order,
            ];
            (title, own.number, facts)
        }
        None => (
            if invoice.progress.is_some() {
                say("Progress invoice", "Abschlagsrechnung")
            } else if invoice.direct {
                say("Invoice", "Rechnung")
            } else if invoice.final_invoice {
                say("Final invoice", "Schlussrechnung")
            } else {
                say("Partial invoice", "Teilrechnung")
            },
            invoice.invoice_number.as_str(),
            vec![
                invoiced,
                day(&invoice.issued_at),
                order,
                (say("Due date", "Fällig am"), due.clone()),
            ],
        ),
    };
    // The customer never saw the order made for a direct invoice.
    let facts = facts
        .into_iter()
        .filter(|(_, value)| !invoice.direct || *value != invoice.order_number)
        .chain(ordered_as(language, invoice.customer_reference.as_deref()))
        .collect();
    let heading = Heading {
        language,
        title,
        number: number.to_owned(),
        facts,
        notice: None,
        terms: Vec::new(),
        ship_to: false,
    };
    let mut pages = Document::new(
        heading.letter(&invoice.customer, letterhead),
        printed(letterhead),
    );
    if let Some(own) = correction {
        let dated = language.date(&invoice.issued_at);
        let number = &invoice.invoice_number;
        let what = match (language, own.whole) {
            (Language::English, true) => {
                format!("Invoice {number} dated {dated} is hereby cancelled in full.")
            }
            (Language::German, true) => {
                format!("Die Rechnung {number} vom {dated} wird hiermit storniert.")
            }
            (Language::English, false) => {
                format!("We credit the following part of invoice {number} dated {dated}.")
            }
            (Language::German, false) => {
                format!("Zur Rechnung {number} vom {dated} schreiben wir den folgenden Teil gut.")
            }
        };
        let reason = format!("{}: {}", say("Reason", "Grund"), own.reason);
        for paragraph in [what, reason] {
            for bytes in wrap(&paragraph, REGULAR, 10.0, RIGHT - LEFT) {
                pages.reserve(16.0);
                let y = pages.y;
                pages.text(REGULAR, 10.0, LEFT, y, &bytes);
                pages.y -= 14.0;
            }
        }
        pages.y -= 6.0;
    } else if invoice.progress.is_some() {
        let text = say(
            "We bill this part before the order is delivered in full. The invoices over the delivery deduct it.",
            "Diesen Teil berechnen wir, bevor der Auftrag vollständig ausgeführt ist. Die Rechnungen über die Lieferung ziehen ihn ab.",
        );
        for bytes in wrap(text, REGULAR, 9.0, RIGHT - LEFT) {
            pages.text(REGULAR, 9.0, LEFT, pages.y, &bytes);
            pages.y -= 13.0;
        }
    }
    for note in &invoice.delivery_notes {
        pages.reserve(15.0);
        pages.left(
            REGULAR,
            9.0,
            LEFT,
            pages.y,
            &format!(
                "{} {} {} {}",
                say("Delivery note", "Lieferschein"),
                note.delivery_note_number,
                say("dated", "vom"),
                language.date(&note.shipped_at)
            ),
        );
        pages.y -= 13.0;
    }
    if let Some(period) = &invoice.service_period {
        pages.reserve(15.0);
        let label = say("Service period", "Leistungszeitraum");
        let (from, to) = (language.date(&period.from), language.date(&period.to));
        let text = format!("{label}: {from} - {to}");
        pages.left(REGULAR, 9.0, LEFT, pages.y, &text);
        pages.y -= 13.0;
    }
    pages.reserve(65.0);
    pages.y -= 10.0;
    let gross = invoice.prices_include_vat;
    let amounts = Amounts::of(gross, letterhead);
    table_head(&mut pages, language, amounts);
    for (index, item) in invoice.lines.iter().enumerate() {
        // Print the frozen amount, including the discount already allocated to this delivery.
        let line = Line {
            id: item.line_id,
            sku: item.sku.clone(),
            product_revision: None,
            article_version: None,
            name: item.name.clone(),
            quantity: item.quantity.clone(),
            unit_price: item.unit_price.clone(),
            discount_percent: item.discount_percent,
            net: item.gross.unwrap_or(item.net),
            price_break_from: None,
            manual_price: false,
            text: item.text.clone(),
            own_title: false,
            vat_percent: None,
        };
        let vat = say("VAT", "USt.");
        let mut detail = match item.tax_case {
            TaxCase::SmallBusiness => String::new(),
            _ => format!("{vat} {}", language.percent(&item.vat_percent)),
        };
        if let Some(day) = item
            .performed_at
            .as_ref()
            .filter(|_| invoice.service_period.is_none())
        {
            detail.push_str(&format!(
                "   {} {}",
                say("Performed on", "Erbracht am"),
                language.date(day)
            ));
        }
        if item.order_discount.minor_units() > 0 {
            detail.push_str(&format!(
                "   {}: {}",
                say("Order discount deducted", "Auftragsrabatt abgezogen"),
                language.money(&item.order_discount)
            ));
        }
        row(
            &mut pages,
            language,
            index + 1,
            &line,
            amounts,
            Some(detail.trim_start()),
        );
    }
    pages.reserve(60.0);
    pages.rule(pages.y + 6.0, 0.5);
    pages.y -= 10.0;
    // A small business shows no VAT, not even one of zero.
    let small = |tax: &Tax| tax.tax_case == TaxCase::SmallBusiness;
    let taxed = !invoice.taxes.iter().all(small);
    let gross = gross && taxed;
    let sum = |pages: &mut Document, label: &str, value: &Money| {
        pages.left(REGULAR, 10.0, LEFT, pages.y, label);
        pages.right(REGULAR, 10.0, RIGHT, pages.y, &language.money(value));
    };
    let total = |pages: &mut Document, label| {
        pages.left(BOLD, 11.0, LEFT, pages.y, label);
        pages.right(BOLD, 11.0, RIGHT, pages.y, &language.money(&invoice.total));
    };
    // The lines add up to the first sum: the total with VAT, or the net the VAT is added to.
    if !invoice.deductions.is_empty() {
        let own = invoice.taxes.iter();
        let own = own.chain(invoice.deductions.iter().flat_map(|own| &own.taxes));
        let cents = own.map(|tax| tax.priced(gross)).sum();
        let money = |cents| Money::from_minor(cents, Currency::EUR).unwrap_or(invoice.total);
        let label = if gross {
            say("Goods and services incl. VAT", "Leistung inkl. USt.")
        } else {
            say("Goods and services net", "Leistung netto")
        };
        let label = if taxed {
            label
        } else {
            say("Goods and services", "Leistung")
        };
        sum(&mut pages, label, &money(cents));
        for own in &invoice.deductions {
            for tax in &own.taxes {
                pages.reserve(20.0);
                pages.y -= 14.0;
                let (number, day) = (&own.invoice_number, language.date(&own.issued_at));
                let mut label = match language {
                    Language::English => format!("Less progress invoice {number} of {day}"),
                    Language::German => format!("Abzgl. Abschlag {number} vom {day}"),
                };
                if tax.amount.minor_units() != 0 {
                    let (percent, vat) = (&tax.percent, language.money(&tax.amount));
                    let joined = if gross {
                        say("incl. VAT", "inkl. USt.")
                    } else {
                        say("plus VAT", "zzgl. USt.")
                    };
                    let percent = language.percent(percent);
                    label.push_str(&format!(", {joined} {percent} {vat}"));
                }
                sum(&mut pages, &label, &money(-tax.priced(gross)));
            }
        }
        pages.reserve(60.0);
        pages.y -= 16.0;
    }
    if gross {
        total(
            &mut pages,
            match correction {
                Some(_) => say(
                    "Credited amount incl. VAT",
                    "Gutgeschriebener Betrag inkl. USt.",
                ),
                None => say("Invoice total incl. VAT", "Rechnungsbetrag inkl. USt."),
            },
        );
        pages.y -= 4.0;
    } else if taxed {
        sum(&mut pages, say("Total net", "Summe netto"), &invoice.net);
    }
    for tax in invoice.taxes.iter().filter(|tax| !small(tax)) {
        pages.reserve(20.0);
        pages.y -= 16.0;
        let (vat, on) = if gross {
            (
                say("VAT included", "Enthaltene USt."),
                say("on net", "auf netto"),
            )
        } else {
            (say("VAT", "USt."), say("on", "auf"))
        };
        let label = format!(
            "{vat} {} {on} {}",
            language.percent(&tax.percent),
            language.money(&tax.taxable)
        );
        sum(&mut pages, &label, &tax.amount);
    }
    // Why a part of the invoice has no VAT.
    let mut free = false;
    for (english, german) in invoice.taxes.iter().filter_map(|tax| tax.tax_case.reason()) {
        pages.reserve(20.0);
        pages.y -= 16.0;
        pages.left(REGULAR, 10.0, LEFT, pages.y, say(english, german));
        free |= taxed;
    }
    if let Some(vat_id) = invoice.customer.vat_id().filter(|_| free) {
        pages.reserve(20.0);
        pages.y -= 14.0;
        let label = say("Customer's VAT ID", "USt-IdNr. des Kunden");
        pages.left(REGULAR, 10.0, LEFT, pages.y, &format!("{label}: {vat_id}"));
    }
    pages.reserve(55.0);
    if gross {
        pages.y -= 16.0;
        sum(&mut pages, say("Total net", "Summe netto"), &invoice.net);
    } else {
        pages.y -= 20.0;
        total(
            &mut pages,
            match correction {
                Some(_) => say("Credited amount", "Gutgeschriebener Betrag"),
                None => say("Invoice total", "Rechnungsbetrag"),
            },
        );
    }
    let (days, number) = (invoice.payment_days, &invoice.invoice_number);
    let terms = match language {
        _ if correction.is_some_and(|own| own.whole) => say(
            "Nothing is left to pay on the cancelled invoice.",
            "Die stornierte Rechnung ist nicht mehr zu bezahlen.",
        )
        .to_owned(),
        _ if correction.is_some() => say(
            "The invoice is reduced by this amount. We refund what was paid beyond it.",
            "Die Rechnung vermindert sich um diesen Betrag. Bereits zu viel Gezahltes erstatten wir.",
        )
        .to_owned(),
        _ if invoice.total.minor_units() == 0 => say(
            "Nothing is left to pay.",
            "Es ist nichts mehr zu bezahlen.",
        )
        .to_owned(),
        Language::English => {
            format!("Payment due by {due} ({days} days). Please quote {number}.")
        }
        Language::German => {
            format!("Zahlbar bis {due} ({days} Tage). Bitte geben Sie {number} an.")
        }
    };
    pages.left(REGULAR, 9.0, LEFT, pages.y - 25.0, &terms);
    let discount = invoice.cash_discount.as_ref();
    if let Some(own) = discount.filter(|_| correction.is_none()) {
        let (until, percent) = (language.date(&own.until), language.percent(&own.percent));
        let amount = language.money(&own.amount);
        let rest = invoice.total.minor_units() - own.amount.minor_units();
        let rest = Money::from_minor(rest, own.amount.currency());
        let rest = language.money(&rest.unwrap_or(invoice.total));
        let text = match language {
            Language::English => format!(
                "We grant {percent} cash discount ({amount}) for payment by {until}, leaving {rest} to pay."
            ),
            Language::German => {
                format!(
                    "Bei Zahlung bis {until} gewähren wir {percent} Skonto ({amount}), zu zahlen sind dann {rest}."
                )
            }
        };
        pages.left(REGULAR, 9.0, LEFT, pages.y - 38.0, &text);
    }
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
    let pdf = render_invoice(&invoice, None, Some(&profile));
    assert_eq!(pdf, render_invoice(&invoice, None, Some(&profile)));
    let text = String::from_utf8_lossy(&pdf);
    for expected in [
        "INV-00000001",
        "Teilrechnung INV-00000001",
        "Lieferschein DN-00000001 vom 16.12.2026",
        "16.01.2027",
        "USt. 19 % auf 8,14 EUR",
        "1,55 EUR",
        "9,69 EUR",
        &profile.legal_name,
    ] {
        assert!(text.contains(expected), "{expected}");
    }
    let cancellation: super::invoice::Cancellation =
        serde_json::from_value(example["cancellation"].clone()).unwrap();
    let pdf = render_invoice(&invoice, Some((&cancellation).into()), Some(&profile));
    let text = String::from_utf8_lossy(&pdf);
    for expected in [
        "Stornorechnung CAN-00000001",
        "18.12.2026",
        "Rechnung INV-00000001 vom 17.12.2026",
        "Grund: Wrong VAT rate",
        "Gutgeschriebener Betrag",
        "USt. 19 % auf 8,14 EUR",
        "9,69 EUR",
    ] {
        assert!(text.contains(expected), "{expected}");
    }
    assert!(!text.contains("Zahlbar"));
}

/// Delivery note columns: right edges of the quantities.
const ORDERED: f32 = 360.0;
const DELIVERED: f32 = 420.0;
const DELIVERED_TOTAL: f32 = 480.0;
/// One printed line of serial numbers under a delivered line.
const SERIAL_ROW: f32 = 10.0;

fn delivery_head(pages: &mut Document, language: Language) {
    let say = |english, german| language.say(english, german);
    let y = pages.y;
    pages.left(BOLD, 9.0, POSITION, y, "Pos.");
    pages.left(BOLD, 9.0, ARTICLE, y, say("Article", "Artikel"));
    pages.right(BOLD, 9.0, ORDERED, y, say("Ordered", "Bestellt"));
    pages.right(BOLD, 9.0, DELIVERED, y, say("Delivered", "Geliefert"));
    pages.right(BOLD, 9.0, DELIVERED_TOTAL, y, say("In total", "Gesamt"));
    pages.right(BOLD, 9.0, RIGHT, y, say("Open", "Offen"));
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
    let language = heading.language;
    let mut pages = Document::new(
        heading.letter(note.order.offer().customer(), letterhead),
        printed(letterhead),
    );
    delivery_head(&mut pages, language);
    for (index, line) in note.lines.iter().enumerate() {
        let serials = serial_lines(&line.serial_numbers);
        let name = wrap(&line.name, REGULAR, 9.0, ORDERED - ARTICLE - 60.0);
        let extra = SERIAL_ROW * serials.len() as f32 + NAME_LEADING * (name.len() - 1) as f32;
        if pages.reserve(ROW + extra) {
            delivery_head(&mut pages, language);
        }
        let y = pages.y;
        pages.left(REGULAR, 9.0, POSITION, y, &(index + 1).to_string());
        let grown = article_name(&mut pages, y, &name);
        pages.grey(true);
        let reference = match &line.product_revision {
            Some(revision) => format!("{} {} {revision}", line.sku, revision_label(language)),
            None => line.sku.clone(),
        };
        pages.left(REGULAR, 7.5, ARTICLE, y - 10.0 - grown, &reference);
        for (row, bytes) in serials.iter().enumerate() {
            let below = y - 10.0 - grown - SERIAL_ROW * (row + 1) as f32;
            pages.text(REGULAR, 7.5, ARTICLE, below, bytes);
        }
        pages.grey(false);
        let quantity = |quantity: &Quantity| language.quantity(quantity);
        let or_dash =
            |value: &Option<Quantity>| value.as_ref().map_or_else(|| "-".to_owned(), quantity);
        pages.right(REGULAR, 9.0, ORDERED, y, &or_dash(&line.ordered));
        pages.right(BOLD, 9.0, DELIVERED, y, &quantity(&line.delivered));
        pages.right(
            REGULAR,
            9.0,
            DELIVERED_TOTAL,
            y,
            &quantity(&line.delivered_total),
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
    let received = language.say(
        "Goods received in good order:",
        "Ware in einwandfreiem Zustand erhalten:",
    );
    pages.left(REGULAR, 9.0, LEFT, y, received);
    pages.line((LEFT, y - 30.0), (LEFT + 200.0, y - 30.0), 0.5);
    pages.grey(true);
    let signature = language.say("Date, signature", "Datum, Unterschrift");
    pages.left(REGULAR, 7.0, LEFT, y - 40.0, signature);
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
        offer_in(lines, "en", None)
    }

    /// An offer to a customer with this document language and requested delivery date.
    fn offer_in(lines: usize, language: &str, delivery_date: Option<&str>) -> Offer {
        let customer: Customer = serde_json::from_value(json!({
            "id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "revision": 1,
            "code": "CUS-SYNTH",
            "name": "Synthetische Kundin GmbH – Müller",
            "profile": {
                "contact": "Synthetic Buyer <buyer@example.com>",
                "address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "delivery_address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "payment_days": 30,
                "currency": "EUR",
                "language": language,
            },
        }))
        .unwrap();
        let input: OfferInput = serde_json::from_value(json!({
            "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10",
            "lines": vec![json!({"sku": "NM-1000", "product_revision": "A",
                                 "quantity": {"value": "3", "unit": "EA"},
                                 "discount_percent": "5"}); lines],
            "discount_percent": "2",
            "delivery_date": delivery_date,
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
        quotation(&offer(1))
    }

    fn quotation(offer: &Offer) -> Heading {
        Heading::quotation(
            "SQ-00000042",
            "2026-12-14T09:30:00Z",
            "2027-01-13",
            offer,
            (1, None),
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
            "Attn. Synthetic Buyer)",
            "(2027-01-13)",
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
        let mut screws = Product::article(
            "PRT-3028".into(),
            "Synthetic screw".into(),
            Some(price),
            false,
        );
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

    #[test]
    fn a_line_text_prints_under_the_article_and_continues_on_the_next_page() {
        let mut offer = offer_in(3, "de", None);
        let words: Vec<String> = (0..40).map(|n| format!("- Leistung-{n:02}")).collect();
        let text = format!(
            "Enthalten sind **folgende** Leistungen:\n{}",
            words.join("\n")
        );
        offer.lines_mut()[1].text = Some(text.parse().unwrap());
        let bytes = render(&quotation(&offer), &offer, None);
        let pdf = String::from_utf8_lossy(&bytes);
        assert!(pdf.contains("/Count 2"));
        let at = |text: &str| {
            let at = pdf
                .find(&format!("({text})"))
                .unwrap_or_else(|| panic!("{text}"));
            // `x y Td` before the shown text.
            let before = pdf[..at].trim_end();
            let y = before.trim_end_matches("Td").split_whitespace().next_back();
            y.unwrap().parse::<f32>().unwrap()
        };
        let mut heights = Vec::new();
        for n in 0..40 {
            heights.push(at(&format!("Leistung-{n:02}")));
        }
        assert!(heights.iter().all(|y| *y >= nabs_letter::BOTTOM));
        // Top to bottom, with one jump to the next page, where the table head repeats.
        assert_eq!(
            heights.windows(2).filter(|pair| pair[0] < pair[1]).count(),
            1
        );
        assert_eq!(pdf.matches("(Pos.)").count(), 2);
        assert!(pdf.contains("(folgende )"));
        assert_eq!(render(&quotation(&offer), &offer, None), bytes);
    }

    /// Whether the PDF shows these bytes as one text string, literal or hex.
    fn shows(pdf: &str, bytes: &[u8]) -> bool {
        let hex: String = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
        pdf.contains(&format!("({})", String::from_utf8_lossy(bytes)))
            || pdf.contains(&format!("<{hex}>"))
    }

    #[test]
    fn a_letter_names_the_country_only_abroad() {
        let offer = offer(1);
        let last_line = |sender: Option<&Letterhead>| {
            let letter = heading().letter(offer.customer(), sender);
            letter.recipient.lines.last().cloned().unwrap()
        };
        let mut sender = crate::domain::letterhead_fixture();
        assert_eq!(last_line(Some(&sender)), "10115 Berlin");
        sender.address.country = "AT".into();
        assert_eq!(last_line(Some(&sender)), "DE");
        assert_eq!(last_line(None), "DE");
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
            "Attn. Synthetic Buyer)",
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

        // The customer's order number and the building site print on what goes out from then on.
        let amend = serde_json::from_value(json!({
            "command_id": Uuid::from_u128(9), "expected_revision": 2,
            "customer_reference": "4500012345",
            "delivery_address": {"name": "Halle 3", "street": "Hafen 7", "postal_code": "20457",
                                 "city": "Hamburg", "country": "DE"}
        }))
        .unwrap();
        let sent = order.amended(&amend, |_| false, "2026-12-15T10:00:00Z".into());
        let sent = sent.ok().unwrap();
        let note = delivery_note("SO-00000007", &sent, &shipments, 0).unwrap();
        let text = String::from_utf8_lossy(&render_delivery_note(&note, None)).into_owned();
        for expected in ["(4500012345)", "(Halle 3)", "(Hafen 7)"] {
            assert!(text.contains(expected), "{expected}");
        }
        let heading = Heading::order_confirmation("SO-00000007", &sent);
        let bytes = render(&heading, sent.offer(), None);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        for expected in [
            "(4500012345)",
            "(Deliver to: Halle 3, Hafen 7, 20457 Hamburg, DE)",
        ] {
            assert!(text.contains(expected), "{expected}");
        }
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
    fn a_german_customer_gets_german_documents_with_the_requested_date() {
        use crate::domain::QuotationSource;
        use uuid::Uuid;
        let offer = offer_in(2, "de", Some("2027-02-15"));
        let text = String::from_utf8_lossy(&render(&quotation(&offer), &offer, None)).into_owned();
        for expected in [
            "Angebot SQ-00000042",
            "Gültig bis",
            "Dieses Angebot ist gültig bis 13.01.2027.",
            "Wunschtermin",
            "15.02.2027",
            "Kunden-Nr.",
            "Einzelpreis",
            "2.490,00",
            "7.096,50 EUR",
            "NM-1000 Rev. A",
            "Gewünschter Liefertermin: 15.02.2027.",
        ] {
            assert!(shows(&text, &win_ansi(expected)), "{expected}");
        }
        assert!(!text.contains("(Quotation") && !text.contains("(Article)"));
        let english = offer_in(1, "en", Some("2027-02-15"));
        let text =
            String::from_utf8_lossy(&render(&quotation(&english), &english, None)).into_owned();
        assert!(text.contains("(Requested delivery date: 2027-02-15.)"));
        assert!(!text.contains("to be clarified"));
        // Without a requested date the PDF says the date is still open, apart from validity.
        let open = offer_in(1, "de", None);
        let text = String::from_utf8_lossy(&render(&quotation(&open), &open, None)).into_owned();
        for expected in ["noch zu klären", "Der Liefertermin ist noch zu klären."] {
            assert!(shows(&text, &win_ansi(expected)), "{expected}");
        }
        assert!(text.contains("Seite 1 von 1)"));

        let order = Draft::from_quotation(
            Uuid::from_u128(2),
            &offer,
            "2026-12-14T09:30:00Z".into(),
            QuotationSource {
                id: Uuid::from_u128(1),
                quotation_number: "SQ-00000042".into(),
                accepted_revision: 2,
            },
            Some("2027-02-15".into()),
        )
        .confirmed("2026-12-14T10:00:00Z".into(), Uuid::from_u128(3));
        assert_eq!(
            order.offer().delivery_date(),
            None,
            "the order keeps its own date"
        );
        let heading = Heading::order_confirmation("SO-00000007", &order);
        let text = String::from_utf8_lossy(&render(&heading, order.offer(), None)).into_owned();
        for expected in [
            "Auftragsbestätigung SO-00000007",
            "Liefertermin",
            "Ihr Angebot",
        ] {
            assert!(shows(&text, &win_ansi(expected)), "{expected}");
        }
        assert!(text.contains("(15.02.2027)"));
    }

    #[test]
    fn formats_amounts_for_print() {
        let german = Language::German;
        assert_eq!(german.amount("1234567.5"), "1.234.567,50");
        assert_eq!(german.date("2027-02-15"), "15.02.2027");
        for (value, unit, german, english) in [
            ("2.5", "H", "2,5 Std.", "2.5 h"),
            ("2.5", "KG", "2,5 kg", "2.5 KG"),
            ("4", "CASE", "4 Karton", "4 CASE"),
            ("1", "SYN-DRUM", "1 SYN-DRUM", "1 SYN-DRUM"),
        ] {
            let quantity = Quantity::parse(value, unit).unwrap();
            assert_eq!(Language::German.quantity(&quantity), german);
            assert_eq!(Language::English.quantity(&quantity), english);
        }
        assert_eq!(amount("0.5"), "0.50");
        assert_eq!(amount("1234567.125"), "1,234,567.125");
        assert_eq!(amount("100"), "100.00");
        assert_eq!(amount("-1000.00"), "-1,000.00");
        assert_eq!(win_ansi("€ä\u{1F600}\n"), b"\x80\xe4? ");
        let cut = fit(&"W".repeat(200), REGULAR, 9.0, 100.0);
        assert!(cut.ends_with(b"...") && width(&cut, REGULAR, 9.0) <= 100.0);
    }
}
