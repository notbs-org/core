//! "Order it" with a supplier's offer: a draft purchase order for stock from the text of a
//! file or a forwarded mail, as a proposal a person confirms (#652).
//!
//! The offer is the sender's data; by plain rules only its rows are read: a quantity with
//! its unit, the article number beside it and a price. An article is found by the supplier's
//! own number first, then by our SKU, both exactly. A price counts only when it times the
//! quantity gives the row's total. What cannot be read or found is named, never dropped.
use super::{
    actions::{self, Amount, Kind, StockLine},
    from_mail::UNITS,
    process::{Run, text},
    register::{self, Attached, Role},
    tools::{Outcome, Tool},
};
use crate::workspace::{intent, owner::Owner};
use axum::http::StatusCode;
use nabs_values::UnitPrice;
use serde_json::json;

/// Lines of one purchase order, as Procurement accepts them.
const MAX_LINES: usize = 50;
const MAX_QUANTITY: u32 = 1_000_000;
/// Words beside a quantity tried as its article number, the nearest first.
const MAX_NUMBERS: usize = 4;
/// Words before a quantity that still belong to its row; the letterhead does not.
const MAX_DISTANCE: usize = 20;
/// Rows named in the answer when they could not be taken over.
const MAX_NAMED: usize = 10;

/// The person's own words and what they forwarded below them.
pub(super) fn split_forwarded(text: &str) -> (&str, &str) {
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let lower = line.trim_start().to_lowercase();
        if ["---", ">", "von:", "from:"]
            .iter()
            .any(|mark| lower.starts_with(mark))
        {
            break;
        }
        start += line.len();
    }
    text.split_at(start)
}

/// The offer in a mail that forwards it with the request to order.
pub(super) fn forwarded(mail: &str) -> Option<&str> {
    let (own, forwarded) = split_forwarded(mail);
    (!forwarded.is_empty() && asks_to_order(own)).then_some(forwarded)
}

/// Whether the person asks to buy what the file offers. Only their own words count: a
/// forwarded offer that hopes for "Ihre Bestellung" below them asks for nothing.
pub(super) fn asks_to_order(question: &str) -> bool {
    split_forwarded(question)
        .0
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| {
            matches!(
                word.to_lowercase().as_str(),
                "bestelle"
                    | "bestell"
                    | "bestellen"
                    | "bestellung"
                    | "bestellentwurf"
                    | "kaufe"
                    | "order"
                    | "buy"
            )
        })
}

/// One row of an offer.
#[derive(Debug, PartialEq, Eq)]
struct Row {
    /// `None` when it is written ambiguously, such as `1.000`.
    quantity: Option<u32>,
    numbers: Vec<String>,
    /// Euro per piece, when quantity times price is the row's total.
    price: Option<UnitPrice>,
    shown: String,
}

/// A whole quantity: `4`, or `4,00` as some programs print it. `1.000` may be one or a
/// thousand, so it is none unless the total of its row tells.
fn quantity(word: &str) -> Option<u32> {
    let whole = word
        .strip_suffix(",00")
        .or_else(|| word.strip_suffix(".00"))
        .unwrap_or(word);
    whole
        .parse()
        .ok()
        .filter(|count| (1..=MAX_QUANTITY).contains(count) && count.to_string() == whole)
}

/// `1.000` or `1,000` read as a thousand.
fn thousands(word: &str) -> Option<u32> {
    let (_, last) = word.rsplit_once(['.', ','])?;
    let digits = word.replace(['.', ','], "");
    (last.len() == 3).then(|| quantity(&digits)).flatten()
}

/// Cents of an amount with two decimals: `120,00`, `1.234,50€`, `1,234.50`.
fn cents(word: &str) -> Option<u64> {
    let word = word.trim_matches(['€', ',', '.', ';', '(', ')']);
    let (whole, fraction) = word.split_at_checked(word.len().checked_sub(3)?)?;
    let fraction = fraction.strip_prefix([',', '.'])?;
    let digits: String = whole.chars().filter(|c| !matches!(c, '.' | ',')).collect();
    let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    if !number(&digits) || !number(fraction) || !whole.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    digits
        .parse::<u64>()
        .ok()?
        .checked_mul(100)?
        .checked_add(fraction.parse().ok()?)
}

/// A word that may be an article number: with a digit, and no amount, date or percentage.
fn article_number(word: &str) -> Option<&str> {
    let word = word.trim_matches(|c: char| ",;:()[]\"".contains(c));
    let digits = word.bytes().filter(u8::is_ascii_digit).count();
    let letters = word.chars().any(char::is_alphabetic);
    (digits > 0
        && word.len() <= 64
        && (letters || digits >= 4)
        && cents(word).is_none()
        && !word.contains(['@', '%', '€'])
        && (letters || word.matches('.').count() < 2))
        .then_some(word)
}

/// Where a quantity stands among the words: its first word and the one after its unit.
struct Found {
    start: usize,
    end: usize,
    quantity: Option<u32>,
}

fn is_unit(word: &str) -> bool {
    let word = word.to_lowercase();
    let word = word.trim_end_matches([',', ';', ':']);
    UNITS.contains(&word) || UNITS.contains(&word.trim_end_matches('.'))
}

fn quantities(words: &[(usize, &str)]) -> Vec<Found> {
    let mut found = Vec::new();
    let mut index = 0;
    while index < words.len() {
        let word = words[index].1;
        let digits = word
            .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | ',')))
            .unwrap_or(word.len());
        let (count, attached) = word.split_at(digits);
        // "4 Stk", "4Stk" or "4x".
        let (unit, end) = match attached {
            "" => (words.get(index + 1).map(|(_, unit)| *unit), index + 2),
            unit => (Some(unit), index + 1),
        };
        // "120,00 € je 100 Stück" is a price basis.
        let basis = index > 0
            && matches!(
                words[index - 1].1.to_lowercase().as_str(),
                "je" | "pro" | "per" | "à" | "/"
            );
        let counted = count.starts_with(|c: char| c.is_ascii_digit());
        let unit = unit.filter(|unit| counted && !basis && is_unit(unit));
        // "20 x 30 mm" is a size: after a sign for "times" the article follows at once.
        let times = unit.is_some_and(|unit| matches!(unit.to_lowercase().as_str(), "x" | "mal"));
        if unit.is_some()
            && (!times
                || words
                    .get(end)
                    .is_some_and(|(_, next)| article_number(next).is_some()))
        {
            found.push(Found {
                start: index,
                end,
                quantity: quantity(count).or_else(|| {
                    thousands(count)
                        .filter(|count| gives_total(*count, words.get(end..).unwrap_or_default()))
                }),
            });
            index = end;
        } else {
            // A column without a unit: only a quantity gives the total with the price beside it.
            let count = quantity(word).filter(|count| gives_total(*count, &words[index + 1..]));
            index += 1;
            if count.is_some() {
                found.push(Found {
                    start: index - 1,
                    end: index,
                    quantity: count,
                });
            }
        }
    }
    found
}

/// Whether this many pieces at the price that follows cost the total that follows it.
fn gives_total(count: u32, after: &[(usize, &str)]) -> bool {
    let mut amounts = after
        .iter()
        .filter(|(_, word)| !is_currency(word))
        .map_while(|(_, word)| cents(word));
    let (Some(price), Some(total)) = (amounts.next(), amounts.next()) else {
        return false;
    };
    total > 0 && price.checked_mul(u64::from(count)) == Some(total)
}

fn is_currency(word: &str) -> bool {
    matches!(word, "€" | "EUR")
}

/// Whether the offer's amounts are in euro, and in nothing else.
pub(super) fn in_euro(offer: &str) -> bool {
    let has = |codes: &[&str]| {
        offer
            .split(|c: char| !c.is_alphabetic())
            .any(|word| codes.contains(&word.to_uppercase().as_str()))
    };
    (offer.contains('€') || has(&["EUR", "EURO"]))
        && !(offer.contains(['$', '£']) || has(&["USD", "CHF", "GBP"]))
}

/// The rows of an offer. A PDF may put every cell on a line of its own, so a row is what
/// stands around a quantity: from the last amount of the row before to its own amounts.
fn rows(offer: &str) -> Vec<Row> {
    let words: Vec<(usize, &str)> = offer
        .lines()
        .enumerate()
        .flat_map(|(line, text)| text.split_whitespace().map(move |word| (line, word)))
        .collect();
    let in_euro = in_euro(offer);
    let found = quantities(&words);
    let mut from = 0;
    let mut rows = Vec::with_capacity(found.len());
    for (index, at) in found.iter().enumerate() {
        let next = found.get(index + 1).map_or(words.len(), |next| next.start);
        let after = &words[at.end..next];
        let line = words[at.end - 1].0;
        let is_amount = |(_, word): &(usize, &str)| cents(word).is_some();
        let first = after.iter().position(is_amount);
        let last = after.iter().rposition(is_amount);
        // Without amounts the row ends with its line.
        let line_end = after.iter().take_while(|(at, _)| *at == line).count();
        let own = &after[..first.unwrap_or(line_end)];
        let before = &words[from.max(at.start.saturating_sub(MAX_DISTANCE))..at.start];
        // The nearest number first, on either side.
        let mut near: Vec<(usize, &str)> = own
            .iter()
            .enumerate()
            .chain(before.iter().rev().enumerate())
            .filter_map(|(distance, (_, word))| Some((distance, article_number(word)?)))
            .collect();
        near.sort_by_key(|(distance, _)| *distance);
        let mut numbers: Vec<String> = Vec::new();
        for (_, number) in near {
            if !numbers.iter().any(|known| known == number) && numbers.len() < MAX_NUMBERS {
                numbers.push(number.to_owned());
            }
        }
        let amounts: Vec<u64> = after.iter().filter_map(|(_, word)| cents(word)).collect();
        let cents = at.quantity.filter(|_| in_euro).and_then(|quantity| {
            amounts.iter().enumerate().find_map(|(index, price)| {
                let total = price.checked_mul(u64::from(quantity))?;
                (*price > 0 && amounts[index + 1..].contains(&total)).then_some(*price)
            })
        });
        let shown: Vec<&str> = before[before.len().saturating_sub(6)..]
            .iter()
            .chain(&words[at.start..at.end])
            .chain(own.iter().take(6))
            .map(|(_, word)| *word)
            .filter(|word| !is_currency(word))
            .collect();
        rows.push(Row {
            quantity: at.quantity,
            numbers,
            price: cents.and_then(per_piece),
            shown: shown.join(" ").chars().take(100).collect(),
        });
        from = at.end + last.map_or(line_end, |last| last + 1);
    }
    rows
}

/// Euro cents per piece as Procurement takes them: 12000 as `120`, 1250 as `12.5`.
fn per_piece(cents: u64) -> Option<UnitPrice> {
    let amount = format!("{}.{:02}", cents / 100, cents % 100);
    let amount = amount.trim_end_matches('0').trim_end_matches('.');
    serde_json::from_value(json!({
        "amount": amount, "currency": "EUR", "per": {"value": "1", "unit": "EA"},
    }))
    .ok()
}

/// The one article with one of these numbers, as (SKU, name).
async fn find_article(
    run: &mut Run<'_>,
    supplier: &str,
    numbers: &[String],
) -> Result<Option<(String, String)>, StatusCode> {
    let known = |row: &serde_json::Value| {
        Some((
            text(&row["sku"]).and_then(intent::sku)?,
            text(&row["name"]).unwrap_or_default().to_owned(),
        ))
    };
    for number in numbers {
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("preferred_supplier", supplier)
            .append_pair("supplier_article_number", number)
            .append_pair("limit", "2")
            .finish();
        let page = run
            .owners
            .get(
                Owner::MasterData,
                &format!("/v1/articles?{query}"),
                run.scope,
                run.bearer,
            )
            .await?;
        if let Some([only]) = page
            .as_ref()
            .and_then(|page| page["items"].as_array())
            .map(Vec::as_slice)
        {
            return Ok(known(only));
        }
    }
    for sku in numbers.iter().filter_map(|number| intent::sku(number)) {
        let (outcome, row) = run.read(Tool::ArticleBySku, json!({"sku": sku})).await?;
        if outcome == Outcome::Found {
            return Ok(known(&row));
        }
    }
    Ok(None)
}

pub(super) async fn prepare(run: &mut Run<'_>, attached: Attached) -> Result<(), StatusCode> {
    let mut supplier = None;
    for name in register::companies(&attached.text) {
        supplier = register::known_supplier(run, &name).await?;
        if supplier.is_some() {
            break;
        }
    }
    let Some((id, code, name)) = supplier else {
        run.say(
            "I could not match a company named in the offer to one of our suppliers. The purchase order needs its supplier first; then ask for it again.".to_owned(),
            "Ich konnte keine im Angebot genannte Firma einem unserer Lieferanten zuordnen. Die Bestellung braucht zuerst ihren Lieferanten; frag danach noch einmal.".to_owned(),
        );
        if run.granted.contains(&Kind::PartnerRegistration.catalog()) {
            register::prepare_partner(run, Role::Supplier, None, None, None, Some(attached))
                .await?;
        }
        return Ok(());
    };
    register::say_source(run, &attached);
    let mut lines = Vec::new();
    let mut left_out = Vec::new();
    for (index, row) in rows(&attached.text).into_iter().enumerate() {
        let article = match row.quantity {
            Some(quantity) if index < MAX_LINES => find_article(run, &id, &row.numbers)
                .await?
                .map(|(sku, name)| (quantity, sku, name)),
            _ => None,
        };
        match article {
            Some((quantity, sku, name)) => lines.push(StockLine {
                quantity: Amount::Pieces(quantity),
                sku,
                name,
                unit_price: row.price,
            }),
            None => left_out.push(row.shown),
        }
    }
    if lines.is_empty() {
        run.say(
            "I could not match any row of the offer to one of our articles. An article is found by the supplier's article number or our SKU, next to a quantity such as \"4 pcs\".".to_owned(),
            "Ich konnte keine Zeile des Angebots einem unserer Artikel zuordnen. Ein Artikel wird über die Artikelnummer des Lieferanten oder unsere SKU gefunden, neben einer Menge wie „4 Stk“.".to_owned(),
        );
    } else {
        let supplier = json!({"id": id, "code": code, "name": name});
        actions::propose_stock_purchase(run, supplier, lines, Some(attached.source));
    }
    if !left_out.is_empty() {
        let more = left_out.len().saturating_sub(MAX_NAMED);
        left_out.truncate(MAX_NAMED);
        let list = left_out.join("; ");
        let (english, german) = if more == 0 {
            (String::new(), String::new())
        } else {
            (format!(" and {more} more"), format!(" und {more} weitere"))
        };
        run.say(
            format!("Not taken over, please check: {list}{english}."),
            format!("Nicht übernommen, bitte prüfen: {list}{german}."),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(offer: &str) -> Vec<(Option<u32>, Vec<String>, Option<String>)> {
        rows(offer)
            .into_iter()
            .map(|row| {
                let price = row.price.map(|price| price.amount.to_string());
                (row.quantity, row.numbers, price)
            })
            .collect()
    }

    #[test]
    fn rows_are_read_from_a_table_and_from_a_pdf_with_a_cell_per_line() {
        let table = "Angebot 4711 vom 01.12.2026\nPos Artikel Menge Einzelpreis Gesamt (EUR)\n\
            1 HK-20 Hubkolben 4 Stk 120,00 480,00\n\
            2 77120 Dichtsatz 10 Stück 1.234,50 12.345,00\nNettosumme 12.825,00\n";
        let expected = [
            (Some(4), vec!["HK-20".to_owned()], Some("120".to_owned())),
            (
                Some(10),
                vec!["77120".to_owned()],
                Some("1234.5".to_owned()),
            ),
        ];
        let first = read(table);
        // The offer's own number may stand near its first row, but after the row's number.
        assert_eq!(first[0].1[0], "HK-20");
        assert_eq!((first[0].0, &first[0].2), (Some(4), &expected[0].2));
        assert_eq!(first[1], expected[1]);
        let cells: String = table.split(' ').collect::<Vec<_>>().join("\n");
        assert_eq!(read(&cells), first);
    }

    #[test]
    fn a_quantity_without_a_unit_is_the_one_that_gives_the_total() {
        let offer = "1 HK-20 Kolben 20 mm 4 120,00 € 480,00 €\n2 77120 Satz 10 12,50 € 125,00 €";
        assert_eq!(
            read(offer),
            [
                (Some(4), vec!["HK-20".to_owned()], Some("120".to_owned())),
                (Some(10), vec!["77120".to_owned()], Some("12.5".to_owned())),
            ]
        );
        assert!(read("1 HK-20 Kolben 4 120,00 € 500,00 €").is_empty());
    }

    #[test]
    fn the_nearest_number_is_tried_first() {
        let offer = "Kundennummer: 10042 Menge Beschreibung Preis Gesamt 1\n\
            4 Stück\nHubkolben 20 mm\nArtikel-Nr.: HK/20-7\n120,00\n480,00";
        assert_eq!(read(offer)[0].1, ["HK/20-7", "10042"]);
    }

    #[test]
    fn a_price_counts_only_when_it_gives_the_total_of_the_row() {
        let price = |offer: &str| read(offer)[0].2.clone();
        assert_eq!(
            price("4 pcs HK-20 at EUR 12.50, total EUR 50.00"),
            Some("12.5".to_owned())
        );
        // Per hundred, with a discount, or in another currency.
        assert_eq!(price("HK-20 200 Stk 12,00 € je 100 Stück 24,00 €"), None);
        assert_eq!(price("HK-20 4 Stk 120,00 € 10 % 432,00 €"), None);
        assert_eq!(price("HK-20 4 pcs USD 120.00 USD 480.00"), None);
        assert_eq!(price("HK-20 4 Stk 120,00 480,00\nEuropastrasse 1"), None);
        assert_eq!(price("HK-20 4 Stk CHF 120,00 480,00 (EUR 500,00)"), None);
    }

    #[test]
    fn an_ambiguous_quantity_is_not_guessed() {
        assert_eq!(read("HK-20 1.000 Stk")[0].0, None);
        assert_eq!(read("HK-20 4,00 Stk")[0].0, Some(4));
        assert_eq!(read("5x HK-20")[0].0, Some(5));
        // The total tells that it is a thousand, not one.
        assert_eq!(read("HK-20 1.000 Stk 1,25 € 1.250,00 €")[0].0, Some(1000));
        assert_eq!(read("HK-20 1.000 Stk 1,25 € 1,25 €")[0].0, None);
        // Sizes are no quantities.
        assert!(read("Platte 20 x 30 mm").is_empty());
    }

    #[test]
    fn only_the_persons_own_words_ask_to_order() {
        assert!(asks_to_order("Bitte bestellen"));
        assert!(asks_to_order("Create a purchase order from this offer"));
        assert!(!asks_to_order("Lege den Artikel an"));
        let mail = "Zur Info\n\nVon: Vertrieb\nWir freuen uns auf Ihre Bestellung\n";
        assert!(!asks_to_order(mail));
        assert_eq!(forwarded(mail), None);
        assert_eq!(forwarded("Bitte Bestellung 4711 prüfen"), None);
        assert_eq!(
            forwarded("Bitte bestellen\n---- Forwarded ----\n4 Stk HK-20"),
            Some("---- Forwarded ----\n4 Stk HK-20")
        );
    }
}
