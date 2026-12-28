//! Read a forwarded confirmation from the existing inbox. Message content is data,
//! never a goal, a URL, or an instruction to a model.
use super::{
    Answer, Catalog, Kind, Owners, Prepared,
    papers::{self, Paper, get},
    process::{Language, Run, de_date, one_period},
};
use crate::workspace::{Grants, intent, owner::Owner};
use axum::http::{HeaderValue, StatusCode};
use nabs_values::{Quantity, UnitPrice};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::Date;
use uuid::Uuid;

pub(in crate::workspace) struct Review {
    number: String,
    language: Language,
}

fn po(s: &str) -> bool {
    s.strip_prefix("PO-")
        .is_some_and(|n| (8..=19).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

pub(in crate::workspace) fn recognize(question: &str) -> Option<Review> {
    let lower = question.trim_end_matches(['?', '.']).to_lowercase();
    let (number, language) = if let Some(n) = lower.strip_prefix("check supplier confirmation for ")
    {
        (n, Language::English)
    } else {
        (
            lower.strip_prefix("prüfe die auftragsbestätigung für ")?,
            Language::German,
        )
    };
    let number = number.to_ascii_uppercase();
    po(&number).then_some(Review { number, language })
}

#[derive(Deserialize)]
struct Order {
    purchase_order_id: Uuid,
    purchase_order_number: String,
    revision: i32,
    state: String,
    supplier: Supplier,
    expected_date: String,
    confirmation: Option<PreviousConfirmation>,
    lines: Vec<Line>,
}
#[derive(Deserialize)]
struct PreviousConfirmation {
    supplier_reference: Option<String>,
}
#[derive(Deserialize, Serialize)]
struct Supplier {
    code: String,
    name: String,
}
#[derive(Deserialize)]
struct Line {
    received: Quantity,
    line_id: Uuid,
    supplier_article_number: Option<String>,
    #[serde(default)]
    sku: Option<String>,
    /// What a line without an article says.
    #[serde(default)]
    name: Option<String>,
    quantity: Quantity,
    unit_price: UnitPrice,
}
#[derive(Clone, Serialize)]
struct Terms {
    delivery_date: String,
    quantity: Quantity,
    unit_price: UnitPrice,
}
#[derive(Serialize)]
struct Comparison {
    line_id: Uuid,
    supplier_article_number: String,
    ordered: Terms,
    confirmed: Terms,
    /// Only the date was read from the mail's text; quantity and price stay as ordered.
    #[serde(skip)]
    date_only: bool,
}

fn date(s: &str) -> Option<String> {
    let mut parts = s.split('-');
    let day = Date::from_calendar_date(
        parts.next()?.parse().ok()?,
        parts.next()?.parse::<u8>().ok()?.try_into().ok()?,
        parts.next()?.parse().ok()?,
    )
    .ok()?;
    (day.to_string() == s).then(|| s.to_owned())
}

// Supplier item | date | count and unit | amount and currency per count and unit.
fn parse_line(text: &str) -> Option<(&str, Terms)> {
    let fields = text.split(['|', ';']).map(str::trim).collect::<Vec<_>>();
    let [item, due, quantity, price] = fields.as_slice() else {
        return None;
    };
    let quantity = quantity.split_whitespace().collect::<Vec<_>>();
    let [count, unit] = quantity.as_slice() else {
        return None;
    };
    let quantity = Quantity::parse(count, unit).ok()?;
    let price = price.split_whitespace().collect::<Vec<_>>();
    let [amount, currency, "per" | "pro" | "/", basis, per_unit] = price.as_slice() else {
        return None;
    };
    let amount = if let Some((_, fraction)) = amount.split_once('.') {
        if fraction.is_empty()
            || fraction.len() > 6
            || !fraction.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        amount.trim_end_matches('0').trim_end_matches('.')
    } else {
        amount
    };
    let unit_price = UnitPrice::new(
        amount.parse().ok()?,
        currency.parse().ok()?,
        Quantity::parse(basis, per_unit).ok()?,
    )
    .ok()?;
    if item.is_empty()
        || !quantity.value.is_positive()
        || nabs_stock_steps::total(&quantity, "EA").is_none()
        || unit_price.amount.is_negative()
        || unit_price.per.unit != quantity.unit
    {
        return None;
    }
    Some((
        item,
        Terms {
            delivery_date: date(due)?,
            quantity,
            unit_price,
        },
    ))
}

fn numbers(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .filter(|s| po(s))
}

fn compare(order: &Order, text: &str) -> Option<Vec<Comparison>> {
    if !matches!(order.state.as_str(), "issued" | "partly_received")
        || order.purchase_order_id.is_nil()
        || order.revision < 2
        || order.lines.is_empty()
        || order.lines.len() > 50
        // Documents cuts its 16 KiB view at the preceding UTF-8 boundary.
        || text.len() >= 16 * 1024 - 3
        || numbers(text).any(|s| s != order.purchase_order_number)
    {
        return None;
    }
    let mut supplier = None;
    let mut lines = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_start_matches(['>', ' ']).trim();
        if let Some((key, value)) = line.split_once(':') {
            match key.to_lowercase().as_str() {
                "supplier" | "lieferant" => {
                    if supplier.replace(value.trim()).is_some() {
                        return None;
                    }
                    continue;
                }
                "article" | "artikel" | "line" | "position" => {
                    lines.push(parse_line(value)?);
                    continue;
                }
                _ => {}
            }
        }
        if line.contains(['|', ';']) {
            lines.push(parse_line(line)?);
        }
    }
    let supplier = supplier?;
    if supplier.is_empty()
        || (supplier != order.supplier.code && supplier != order.supplier.name)
        || lines.len() != order.lines.len()
    {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    lines
        .into_iter()
        .map(|(item, confirmed)| {
            let mut matches = order
                .lines
                .iter()
                .filter(|l| l.supplier_article_number.as_deref() == Some(item));
            let line = matches.next()?;
            if matches.next().is_some()
                || line.line_id.is_nil()
                || !seen.insert(line.line_id)
                || line.received.unit != line.quantity.unit
                || line.quantity.unit != confirmed.quantity.unit
                || line.unit_price.currency != confirmed.unit_price.currency
                || line.unit_price.per != confirmed.unit_price.per
            {
                return None;
            }
            Some(Comparison {
                line_id: line.line_id,
                supplier_article_number: item.into(),
                ordered: Terms {
                    delivery_date: date(&order.expected_date)?,
                    quantity: line.quantity.clone(),
                    unit_price: line.unit_price.clone(),
                },
                confirmed,
                date_only: false,
            })
        })
        .collect()
}

/// A date as suppliers write it: `18.02.2027`, `8.2.2027` or `2027-02-18`.
fn written_date(word: &str) -> Option<Date> {
    let word = word.trim_matches(|c: char| !c.is_ascii_digit());
    let (year, month, day) = if word.contains('-') {
        let mut parts = word.split('-');
        (parts.next()?, parts.next()?, parts.next()?)
    } else {
        let mut parts = word.split('.');
        let (day, month) = (parts.next()?, parts.next()?);
        (parts.next()?, month, day)
    };
    if year.len() != 4 || !(1..=2).contains(&month.len()) || !(1..=2).contains(&day.len()) {
        return None;
    }
    Date::from_calendar_date(
        year.parse().ok()?,
        month.parse::<u8>().ok()?.try_into().ok()?,
        day.parse().ok()?,
    )
    .ok()
}

/// A confirmation that names no lines but one new delivery date: every line
/// gets that date, quantity and price stay as ordered. Today's or later dates other than the
/// date ordered count; quoted lines do not. More than one such date is no answer.
fn date_only(order: &Order, text: &str, today: Date) -> Option<Vec<Comparison>> {
    if !matches!(order.state.as_str(), "issued" | "partly_received")
        || order.purchase_order_id.is_nil()
        || order.revision < 2
        || order.lines.is_empty()
        || order.lines.len() > 50
        || text.len() >= 16 * 1024 - 3
        || numbers(text).any(|s| s != order.purchase_order_number)
    {
        return None;
    }
    let ordered = date(&order.expected_date)?;
    let mut found: Vec<Date> = text
        .lines()
        .filter(|line| !line.trim_start().starts_with('>'))
        .flat_map(str::split_whitespace)
        .filter_map(written_date)
        .filter(|day| *day >= today && day.to_string() != ordered)
        .collect();
    found.sort();
    found.dedup();
    let [confirmed] = found.as_slice() else {
        return None;
    };
    on_day(order, *confirmed)
}

/// Every line as ordered, but on another day.
fn on_day(order: &Order, day: Date) -> Option<Vec<Comparison>> {
    let ordered = date(&order.expected_date)?;
    let confirmed = day.to_string();
    order
        .lines
        .iter()
        .map(|line| {
            let terms = Terms {
                delivery_date: ordered.clone(),
                quantity: line.quantity.clone(),
                unit_price: line.unit_price.clone(),
            };
            Some(Comparison {
                line_id: line.line_id,
                supplier_article_number: line
                    .supplier_article_number
                    .clone()
                    .or_else(|| line.sku.clone())
                    .or_else(|| line.name.clone())?,
                confirmed: Terms {
                    delivery_date: confirmed.clone(),
                    ..terms.clone()
                },
                ordered: terms,
                date_only: true,
            })
        })
        .collect()
}

fn describe(t: &Terms) -> String {
    format!(
        "{}, {} {}, {} {} / {} {}",
        t.delivery_date,
        t.quantity.value,
        t.quantity.unit,
        t.unit_price.amount,
        t.unit_price.currency,
        t.unit_price.per.value,
        t.unit_price.per.unit
    )
}

/// Where a confirmation came from.
#[derive(Clone, Copy)]
enum From<'a> {
    Mail(&'a str),
    /// The person said it, with the supplier's own number if they have one.
    Person(Option<&'a str>),
}

fn proposal(run: &mut Run<'_>, order: &Order, lines: &[Comparison], from: From<'_>) -> bool {
    let Some(latest) = lines.iter().map(|line| &line.confirmed.delivery_date).max() else {
        return false;
    };
    let mut amendments = Vec::new();
    let mut dates = Vec::new();
    let mut quantity = false;
    let mut price = false;
    for line in lines {
        let terms = &line.confirmed;
        dates.push(json!({"line_id":line.line_id,"delivery_date":terms.delivery_date}));
        let changed = terms.quantity != line.ordered.quantity;
        if nabs_stock_steps::from_quantity(&terms.quantity, "EA").is_none() {
            run.say(
                "The quantity exceeds the warehouse limit. Which quantity should the supplier confirm?".into(),
                "Die Menge überschreitet das Limit für den Wareneingang. Welche Menge soll der Lieferant bestätigen?".into(),
            );
            return false;
        }
        if changed
            && !order.lines.iter().any(|original| {
                original.line_id == line.line_id && original.received.value.is_zero()
            })
        {
            run.say("Goods have already arrived for this item. Please check the received quantity first.".into(),
                "Für diesen Artikel ist bereits Ware eingegangen. Bitte prüfe zuerst die erhaltene Menge.".into());
            return false;
        }
        quantity |= changed;
        price |= terms.unit_price != line.ordered.unit_price;
        if changed || terms.unit_price != line.ordered.unit_price {
            amendments.push(json!({"line_id":line.line_id,"quantity":terms.quantity,"unit_price":terms.unit_price}));
        }
    }
    let required = if amendments.is_empty() {
        Catalog::SupplierConfirmation
    } else {
        Catalog::AmendPurchase
    };
    if !run.granted.contains(&required) {
        run.missing_permissions.extend(
            required
                .permissions()
                .iter()
                .filter(|p| run.denied.contains(p))
                .copied(),
        );
        return false;
    }
    // The mail it came with, so every reader can say the date was confirmed by mail.
    let mut body = json!({"command_id":Uuid::new_v4(),"expected_revision":order.revision,"delivery_date":latest,"lines":dates});
    let mut said = None;
    match from {
        From::Mail(mail) => body["mail_id"] = json!(mail),
        From::Person(reference) => said = reference,
    }
    let before = order.confirmation.as_ref();
    if let Some(reference) = said.or_else(|| before.and_then(|c| c.supplier_reference.as_deref())) {
        body["supplier_reference"] = json!(reference);
    }
    if !amendments.is_empty() {
        body["amendments"] = Value::Array(amendments);
    }
    match from {
        From::Mail(_) => run.say(
            "Record the supplier’s delivery dates.".into(),
            "Die Liefertermine des Lieferanten übernehmen.".into(),
        ),
        From::Person(_) => {
            let (number, supplier) = (&order.purchase_order_number, &order.supplier.name);
            run.say(
                format!("Record that {supplier} delivers all of {number} on {latest}; quantities and prices stay as ordered."),
                format!("Festhalten, dass {supplier} alles aus {number} am {} liefert; Mengen und Preise bleiben wie bestellt.", de_date(latest)),
            );
        }
    }
    if quantity {
        run.say(
            "The quantity differs and will change on the order.".into(),
            "Die abweichende Menge wird in die Bestellung übernommen.".into(),
        );
    }
    if price {
        run.say(
            "The price differs and will change on the order.".into(),
            "Der abweichende Preis wird in die Bestellung übernommen.".into(),
        );
    }
    run.prepared = Some(Prepared {
        kind: Kind::SupplierConfirmation,
        summary: String::new(),
        path: format!(
            "/v1/procurement/order-purchase-orders/{}/supplier-confirmation",
            order.purchase_order_id
        ),
        body,
        details: json!({"purchase_order":{"purchase_order_number":order.purchase_order_number},"supplier":order.supplier,"lines":lines}),
    });
    true
}

async fn lookup(
    run: &mut Run<'_>,
    number: &str,
) -> Result<Option<(Order, Vec<Comparison>, String)>, StatusCode> {
    let inbox = get(
        run,
        Owner::Documents,
        "/v1/documents/mail?direction=inbound&limit=50".into(),
        "read_inbox",
    )
    .await?;
    let mut matches = inbox["items"].as_array().into_iter().flatten().filter(|m| {
        m["direction"] == "inbound"
            && m["state"] == "received"
            && m["subject"]
                .as_str()
                .is_some_and(|s| numbers(s).any(|n| n == number))
    });
    let Some(id) = matches
        .next()
        .and_then(|m| m["id"].as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
        .filter(|id| !id.is_nil())
    else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Ok(None);
    }
    let mail = get(
        run,
        Owner::Documents,
        format!("/v1/documents/mail/{id}"),
        "read_confirmation",
    )
    .await?;
    let Some(subject) = mail["subject"].as_str() else {
        return Ok(None);
    };
    if mail["id"] != id.to_string()
        || mail["direction"] != "inbound"
        || mail["state"] != "received"
        || !numbers(subject).any(|n| n == number)
        || numbers(subject).any(|n| n != number)
    {
        return Ok(None);
    }
    let id = mail_id(&mail).to_owned();
    Ok(order_for(run, number, &mail)
        .await?
        .map(|(order, lines)| (order, lines, id)))
}

/// The purchase order `number` and the lines the mail confirms, when they match exactly.
async fn order_for(
    run: &mut Run<'_>,
    number: &str,
    mail: &Value,
) -> Result<Option<(Order, Vec<Comparison>)>, StatusCode> {
    let list = get(
        run,
        Owner::Procurement,
        format!("/v1/procurement/order-purchase-orders?purchase_order_number={number}&limit=2"),
        "read_purchase_order",
    )
    .await?;
    let Some([item]) = list["items"].as_array().map(Vec::as_slice) else {
        return Ok(None);
    };
    if item["prices_withheld"] == true {
        run.missing_permissions.push(intent::PURCHASE_PRICE_READ);
        run.say(
            format!("A confirmation is compared with the prices of {number}, and you may not see purchase prices."),
            format!("Eine Bestätigung wird mit den Preisen von {number} verglichen, und Einkaufspreise darfst du nicht sehen."),
        );
        return Ok(None);
    }
    let order: Order = serde_json::from_value(item.clone()).map_err(|_| StatusCode::BAD_GATEWAY)?;
    if order.purchase_order_number != number || !list["next_cursor"].is_null() {
        return Ok(None);
    }
    let today = time::OffsetDateTime::now_utc().date();
    Ok(mail["text"]
        .as_str()
        .and_then(|text| {
            // A mail with item lines that do not match is no confirmation of this order.
            compare(&order, text)
                .or_else(|| (!text.contains('|')).then(|| date_only(&order, text, today))?)
        })
        .map(|lines| (order, lines)))
}

/// The ID of a mail read from Documents.
fn mail_id(mail: &Value) -> &str {
    mail["id"].as_str().unwrap_or_default()
}

pub(in crate::workspace) async fn review(
    review: Review,
    owners: &Owners,
    grants: &Grants,
    bearer: &HeaderValue,
) -> Result<Answer, StatusCode> {
    let mut run = Run::new(
        owners,
        &grants.catalog,
        &grants.denied,
        grants.scope,
        bearer,
        review.language,
    );
    let Some((order, lines, mail)) = lookup(&mut run, &review.number).await? else {
        if !run.missing_permissions.is_empty() {
            return Ok(run.finish());
        }
        run.say(format!("I could not match one of the last 50 incoming messages to {}. Which confirmation is correct? Please check the subject, supplier and each item’s date, quantity and unit price.",review.number),
        format!("Ich konnte keine eindeutige der letzten 50 E-Mails zuordnen. Welche Bestätigung gehört zu {}? Bitte prüfe Betreff, Lieferant und je Artikel Termin, Menge und Einzelpreis.",review.number));
        return Ok(run.finish());
    };
    present(&mut run, &order, &lines, &mail);
    Ok(run.finish())
}

/// Proposes recording the confirmation in one received mail for purchase order `number`
/// (#820); the mail was matched to it by its thread, number or a person.
pub(super) async fn from_mail(
    run: &mut Run<'_>,
    number: &str,
    mail: &Value,
) -> Result<(), StatusCode> {
    match order_for(run, number, mail).await? {
        Some((order, lines)) => present(run, &order, &lines, mail_id(mail)),
        None if !run.missing_permissions.is_empty() => {}
        None => run.say(
            format!("The mail does not list every item of {number} as supplier item | date | quantity | price with the supplier, so I cannot prepare the confirmation. Please record it on the purchase order."),
            format!("Die E-Mail nennt nicht jede Position von {number} als Lieferantenartikel | Termin | Menge | Preis mit dem Lieferanten; ich kann die Bestätigung nicht vorbereiten. Bitte an der Bestellung erfassen."),
        ),
    }
    Ok(())
}

fn present(run: &mut Run<'_>, order: &Order, lines: &[Comparison], mail: &str) {
    if let Some(line) = lines.iter().find(|line| line.date_only) {
        let day = &line.confirmed.delivery_date;
        run.say(
            format!("The mail names {day} as the new delivery date of {}; quantities and prices stay as ordered. Compare it with the attachment before you confirm.", order.purchase_order_number),
            format!("Die E-Mail nennt den {} als neuen Liefertermin für {}; Mengen und Preise bleiben wie bestellt. Gleiche ihn vor dem Bestätigen mit dem Anhang ab.", super::process::de_date(day), order.purchase_order_number),
        );
    }
    if proposal(run, order, lines, From::Mail(mail)) {
        return;
    }
    run.sentences.push(one_period(format!(
        "{} · {}.",
        order.purchase_order_number, order.supplier.name
    )));
    for line in lines {
        let item = &line.supplier_article_number;
        let (before, after) = (describe(&line.ordered), describe(&line.confirmed));
        run.say(
            format!("{item}: ordered {before}; confirmed {after}."),
            format!("{item}: bestellt {before}; bestätigt {after}."),
        );
        if line.ordered.quantity != line.confirmed.quantity {
            run.say("Quantity differs.".into(), "Die Menge weicht ab.".into());
        }
        if line.ordered.unit_price != line.confirmed.unit_price {
            run.say("Price differs.".into(), "Der Preis weicht ab.".into());
        }
    }
}

/// Proposes the delivery date a supplier gave by phone, on paper or in a program's own inbox.
pub(super) async fn prepare_date(
    run: &mut Run<'_>,
    paper: &Paper,
    day: Date,
    reference: Option<String>,
) -> Result<(), StatusCode> {
    let Some(found) = papers::purchase_order(run, paper).await? else {
        return Ok(());
    };
    if !matches!(found["state"].as_str(), Some("issued" | "partly_received")) {
        run.say(
            "Only an issued purchase order that still waits for goods gets a delivery date.".into(),
            "Einen Liefertermin bekommt nur eine ausgelöste Bestellung, auf die noch Ware kommt."
                .into(),
        );
        return Ok(());
    }
    if found["prices_withheld"] == true {
        run.missing_permissions.push(intent::PURCHASE_PRICE_READ);
        run.say(
            "A confirmation shows the prices of the order, and you may not see purchase prices."
                .into(),
            "Eine Bestätigung zeigt die Preise der Bestellung, und Einkaufspreise darfst du nicht \
             sehen."
                .into(),
        );
        return Ok(());
    }
    let order: Order = serde_json::from_value(found).map_err(|_| StatusCode::BAD_GATEWAY)?;
    let lines = on_day(&order, day).ok_or(StatusCode::BAD_GATEWAY)?;
    proposal(run, &order, &lines, From::Person(reference.as_deref()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order() -> Order {
        serde_json::from_value(json!({"purchase_order_number":"PO-00000030",
            "purchase_order_id":"00000000-0000-4000-8000-000000000011","revision":3,"state":"issued",
            "expected_date":"2026-12-30","confirmation":null,
            "supplier":{"code":"SUP-1","name":"Synthetic Pneumatics"},
            "lines":[{"line_id":"00000000-0000-4000-8000-000000000022","sku":"PRT-3170",
                "supplier_article_number":null,"received":{"value":"0","unit":"EA"},
                "quantity":{"value":"4","unit":"EA"},
                "unit_price":{"amount":"184.49","currency":"EUR","per":{"value":"1","unit":"EA"}}}]}))
        .unwrap()
    }

    #[test]
    fn a_new_date_in_the_text_is_the_confirmed_date_of_every_line() {
        let today = Date::from_calendar_date(2026, time::Month::December, 20).unwrap();
        let text = "Guten Tag,\nwir bestätigen PO-00000030. Liefertermin neu: 18.02.2027 (statt 30.12.2026).\n\
                    > Ihre Bestellung vom 10.12.2026, gewünscht 2026-12-30";
        let lines = date_only(&order(), text, today).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].supplier_article_number, "PRT-3170");
        assert_eq!(lines[0].confirmed.delivery_date, "2027-02-18");
        assert_eq!(lines[0].ordered.delivery_date, "2026-12-30");
        assert!(lines[0].confirmed.quantity == lines[0].ordered.quantity);
        // Two new dates, or none, are no answer; nor is a mail about another order.
        for text in [
            "Termin 18.02.2027 oder 25.02.2027",
            "Wir bestätigen PO-00000030.",
            "PO-00000030 und PO-00000031: 18.02.2027",
        ] {
            assert!(date_only(&order(), text, today).is_none(), "{text}");
        }
    }
}
