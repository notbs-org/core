//! The internal calculation on paper. It carries no letterhead and says on every page's head
//! and in its title that it is not for the customer.
use super::{
    QuotedOffer,
    calculation::{Allocation, Calculation, Cost, Missing},
    document::Language,
};
use nabs_letter::{BOLD, Document, LEFT, Letter, REGULAR, RIGHT, Recipient, fit};
use nabs_values::Money;

const QUANTITY: f32 = 350.0;
const COST: f32 = 440.0;
const LEADING: f32 = 14.0;
const NAME: f32 = LEFT + 12.0;

pub(crate) struct Heading<'a> {
    /// Absent while the first version is a draft.
    pub number: Option<&'a str>,
    pub version: u32,
    pub updated_at: &'a str,
    pub offer: &'a QuotedOffer,
    pub german: bool,
}

fn letter(heading: &Heading, language: Language) -> Letter {
    let say = |english, german| language.say(english, german).to_owned();
    let customer = heading.offer.customer();
    let number = heading
        .number
        .map_or_else(|| say("Draft", "Entwurf"), str::to_owned);
    let mut facts = vec![
        (say("Quotation", "Angebot"), number.clone()),
        ("Version".to_owned(), heading.version.to_string()),
        (say("As of", "Stand"), language.date(heading.updated_at)),
    ];
    if let Some(subject) = heading.offer.subject() {
        facts.push((say("Subject", "Betreff"), subject.to_owned()));
    }
    Letter {
        title: say("Internal calculation", "Interne Kalkulation"),
        number,
        facts,
        notice: Some(say(
            "INTERNAL - not for the customer",
            "INTERN - nicht an den Kunden geben",
        )),
        recipient: Recipient {
            label: say("Customer", "Kunde"),
            name: customer.map_or_else(
                || say("Not chosen yet", "Noch nicht festgelegt"),
                |customer| customer.name().to_owned(),
            ),
            lines: customer
                .map(|customer| customer.code().to_owned())
                .into_iter()
                .collect(),
        },
        language: if heading.german {
            nabs_letter::Language::German
        } else {
            nabs_letter::Language::English
        },
    }
}

/// The start of a page's table: its columns, and once more that this stays inside.
fn head(pages: &mut Document, language: Language) {
    let y = pages.y;
    pages.left(BOLD, 9.0, LEFT, y, language.say("Internal", "Intern"));
    pages.right(BOLD, 9.0, QUANTITY, y, language.say("Quantity", "Menge"));
    pages.right(BOLD, 9.0, COST, y, language.say("Cost", "Kosten"));
    pages.right(BOLD, 9.0, RIGHT, y, language.say("Amount", "Betrag"));
    pages.rule(y - 6.0, 0.8);
    pages.y = y - 20.0;
}

fn room(pages: &mut Document, language: Language, needed: f32) {
    if pages.reserve(needed) {
        head(pages, language);
    }
}

fn known(language: Language, amount: Option<&Money>) -> String {
    amount.map_or_else(
        || language.say("missing", "fehlt").to_owned(),
        |amount| language.amount(&amount.amount()),
    )
}

fn cost_line(pages: &mut Document, language: Language, cost: &Cost) {
    room(pages, language, LEADING);
    let y = pages.y;
    let mut name = cost.name.clone();
    if let Some(sku) = &cost.input.sku {
        name = match &cost.input.bom_revision {
            Some(revision) => format!("{name} ({sku} {revision})"),
            None => format!("{name} ({sku})"),
        };
    }
    if cost.source.as_ref().is_some_and(|source| source.draft) {
        name = format!("{name}, {}", language.say("draft", "Entwurf"));
    }
    let name = fit(&name, REGULAR, 8.5, QUANTITY - NAME - 70.0);
    pages.text(REGULAR, 8.5, NAME, y, &name);
    if let Some(quantity) = &cost.input.quantity {
        pages.right(REGULAR, 8.5, QUANTITY, y, &language.quantity(quantity));
    }
    pages.right(REGULAR, 8.5, COST, y, &known(language, cost.cost.as_ref()));
    pages.right(
        REGULAR,
        8.5,
        RIGHT,
        y,
        &known(language, cost.value.as_ref()),
    );
    pages.y = y - LEADING;
}

fn sum(pages: &mut Document, language: Language, label: &str, amount: &str, strong: bool) {
    room(pages, language, LEADING);
    let y = pages.y;
    let font = if strong { BOLD } else { REGULAR };
    pages.left(font, 8.5, NAME, y, label);
    pages.right(font, 8.5, RIGHT, y, amount);
    pages.y = y - LEADING;
}

fn title(pages: &mut Document, language: Language, text: &str, price: &str) {
    room(pages, language, 3.0 * LEADING);
    let y = pages.y;
    let name = fit(text, BOLD, 9.5, COST - LEFT);
    pages.text(BOLD, 9.5, LEFT, y, &name);
    pages.right(BOLD, 9.5, RIGHT, y, price);
    pages.y = y - LEADING;
}

pub(crate) fn print(heading: &Heading, calculation: &Calculation) -> Vec<u8> {
    let language = if heading.german {
        Language::German
    } else {
        Language::English
    };
    let say = |english, german| language.say(english, german);
    let amount = |money: &Money| language.amount(&money.amount());
    let mut pages = Document::new(letter(heading, language), None);
    head(&mut pages, language);
    for package in &calculation.packages {
        let figures = &package.figures;
        let name = match package.pieces {
            1 => package.title.clone(),
            pieces => format!("{pieces} × {}", package.title),
        };
        title(&mut pages, language, &name, &amount(&figures.price));
        for cost in &package.costs {
            cost_line(&mut pages, language, cost);
        }
        for (label, value) in [
            (say("Material markup", "Materialaufschlag"), &figures.markup),
            (
                say("Share of the project", "Anteil Projekt"),
                &figures.shared,
            ),
            (say("Reserve", "Reserve"), &figures.reserve),
        ] {
            if !value.is_zero() {
                sum(&mut pages, language, label, &amount(value), false);
            }
        }
        pages.y -= 6.0;
    }
    let figures = &calculation.figures;
    if !calculation.shared.is_empty() {
        title(
            &mut pages,
            language,
            say("Costs of the whole project", "Projektweite Kosten"),
            &amount(&figures.shared),
        );
        for cost in &calculation.shared {
            cost_line(&mut pages, language, cost);
        }
        let split = match calculation.allocated_by {
            Allocation::Hours => say("Split by hours", "Verteilt nach Stunden"),
            Allocation::Value => say("Split by value", "Verteilt nach Wert"),
            Allocation::Equal => say("Split equally", "Gleich verteilt"),
        };
        sum(&mut pages, language, split, "", false);
        pages.y -= 6.0;
    }
    pages.reserve(210.0);
    pages.rule(pages.y + 4.0, 0.8);
    pages.y -= 10.0;
    let settings = &calculation.settings;
    let rounding = Money::from_minor(
        figures.price.minor_units() - figures.before_rounding.minor_units(),
        figures.price.currency(),
    );
    let rows = [
        (
            say("Material", "Material").to_owned(),
            Some(figures.material),
        ),
        (
            format!(
                "{} {}",
                say("Material markup", "Materialaufschlag"),
                language.percent(&settings.material_markup_percent)
            ),
            Some(figures.markup),
        ),
        (
            format!(
                "{} {} {}",
                say("Labour", "Arbeit"),
                language.number(figures.hours.to_string()),
                say("h", "Std.")
            ),
            Some(figures.labour),
        ),
        (
            say("Travel and other", "Reise und Sonstiges").to_owned(),
            Some(figures.other),
        ),
        (
            format!(
                "{} {}",
                say("Reserve", "Reserve"),
                language.percent(&settings.reserve_percent)
            ),
            Some(figures.reserve),
        ),
        (say("Rounding", "Rundung").to_owned(), rounding.ok()),
    ];
    for (label, value) in rows {
        if let Some(value) = value {
            sum(&mut pages, language, &label, &amount(&value), false);
        }
    }
    sum(
        &mut pages,
        language,
        say("Offer, net", "Angebot netto"),
        &language.money(&figures.price),
        true,
    );
    let margin = match (&figures.cost, &figures.margin, &figures.margin_percent) {
        (Some(cost), Some(margin), percent) => {
            sum(
                &mut pages,
                language,
                say("Cost", "Kosten"),
                &amount(cost),
                false,
            );
            let percent = percent
                .as_ref()
                .map(|percent| format!(" ({})", language.percent(percent)))
                .unwrap_or_default();
            format!("{}{percent}", amount(margin))
        }
        _ => say(
            "not known, costs are missing",
            "nicht bekannt, Kosten fehlen",
        )
        .to_owned(),
    };
    sum(&mut pages, language, say("Margin", "Marge"), &margin, true);
    for gap in &calculation.gaps {
        let missing = match gap.missing {
            Missing::Cost => say(
                "no cost rate or purchase price",
                "kein Kostensatz oder Einkaufspreis",
            ),
            Missing::Price => say("no price", "kein Preis"),
            Missing::Quantity => say("no quantity", "keine Menge"),
        };
        sum(
            &mut pages,
            language,
            &format!("{}: {missing}", gap.name),
            "",
            false,
        );
    }
    pages.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::calculation::tests::reference;
    use std::collections::HashMap;

    #[test]
    fn says_that_it_is_internal_and_shows_what_the_customer_must_not_see() {
        let calculation = Calculation::new(&reference(), &HashMap::new()).unwrap();
        let customer = serde_json::from_value(serde_json::json!({
            "id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10", "revision": 1, "code": "CUS-SYNTH",
            "name": "Synthetic Customer", "profile": {
                "address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "delivery_address": {"street": "Example 1", "postal_code": "10115", "city": "Berlin", "country": "DE"},
                "payment_days": 30, "currency": "EUR", "language": "en"},
        }))
        .unwrap();
        let input = serde_json::from_value(serde_json::json!({
            "customer_id": "1a6f4c0e-2b1f-4f55-9c64-6a8f6d3c2b10", "lines": [],
            "subject": "Synthetic loading cell"}))
        .unwrap();
        let offer = QuotedOffer::new(&input, Some(customer), &[]).unwrap();
        let print = |german| {
            let heading = Heading {
                number: Some("SQ-00000001"),
                version: 2,
                updated_at: "2026-12-21T10:00:00Z",
                offer: &offer,
                german,
            };
            String::from_utf8_lossy(&print(&heading, &calculation)).into_owned()
        };
        let german = print(true);
        for text in [
            "(INTERN - nicht an den Kunden geben)",
            "(Interne Kalkulation",
            "(102.255,00)",
            "35.545,00 (25,8 %)",
            "(137.800,00 EUR)",
        ] {
            assert!(german.contains(text), "{text}");
        }
        assert!(print(false).contains("(INTERNAL - not for the customer)"));
        // Without a cost the paper says so instead of printing a margin.
        let mut input = reference();
        input.packages[0].costs[1].cost_rate = None;
        let calculation = Calculation::new(&input, &HashMap::new()).unwrap();
        let heading = Heading {
            number: None,
            version: 1,
            updated_at: "2026-12-21T10:00:00Z",
            offer: &offer,
            german: true,
        };
        let print = super::print(&heading, &calculation);
        let print = String::from_utf8_lossy(&print);
        assert!(print.contains("(nicht bekannt, Kosten fehlen)") && print.contains("(fehlt)"));
        assert!(print.contains("(Entwurf)") && !print.contains("25,8 %"));
    }
}
