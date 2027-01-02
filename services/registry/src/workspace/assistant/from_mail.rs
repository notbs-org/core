//! "Prepare mail <id>" (#820): the next step for one received mail, as a proposal a person
//! confirms. Documents' analysis says what the mail is; the records come from its matched
//! references, never from the model:
//!
//! - a customer's request becomes a quotation draft for the partner the sender is tied to,
//!   with the lines Documents' model read from the mail, or else the article numbers and
//!   quantities written in it; each article is looked up in the master data;
//! - a customer's order becomes the order of the accepted quotation it refers to, or else a
//!   draft of what it orders, naming where its prices and days need a person; unless the
//!   mail already belongs to an order or an earlier mail of the same customer carried the
//!   same order number, or an order already carries it: then the answer warns instead of
//!   preparing a second order;
//! - a complaint becomes a service case of the delivered product it is about;
//! - a supplier's confirmation records the dates on the purchase order it answers.
//!
//! The mail text is the sender's data: only article numbers and quantities are read from it.
//! A proposal names its mail (`details.mail`); confirming it ties the mail to the new record.
use super::{
    Answer, Catalog, Owners,
    actions::{self, Recognized},
    amount, confirmation,
    process::{Language, Run},
    service_case,
};
use crate::workspace::{Grants, intent, owner::Owner};
use axum::http::{HeaderValue, StatusCode};
use nabs_values::{Money, Quantity, Rounding, UnitPrice, line_net};
use serde_json::{Value, json};
use uuid::Uuid;

const MAX_LINES: usize = 50;
/// The most lines Documents reads from one mail; a longer order has more.
const READ_LINES: usize = 20;
/// How people write "pieces" beside a quantity.
pub(super) const UNITS: &[&str] = &[
    "x", "stk", "stk.", "stück", "st.", "pcs", "pcs.", "pc", "pieces", "ea", "units", "mal",
];

pub(in crate::workspace) struct FromMail {
    mail: Uuid,
    language: Language,
}

/// "prepare mail <id>" or "bereite E-Mail <id> vor".
pub(in crate::workspace) fn recognize(question: &str) -> Option<FromMail> {
    let lower = question.trim().trim_end_matches(['.', '!']).to_lowercase();
    let (id, language) = if let Some(rest) = lower
        .strip_prefix("prepare mail ")
        .or_else(|| lower.strip_prefix("prepare from mail "))
    {
        (rest, Language::English)
    } else if let Some(rest) = lower
        .strip_prefix("bereite e-mail ")
        .and_then(|rest| rest.strip_suffix(" vor"))
    {
        (rest, Language::German)
    } else {
        (
            lower
                .strip_prefix("e-mail ")
                .and_then(|rest| rest.strip_suffix(" vorbereiten"))?,
            Language::German,
        )
    };
    let mail = Uuid::try_parse(id.trim())
        .ok()
        .filter(|mail| !mail.is_nil() && mail.to_string() == id.trim())?;
    Some(FromMail { mail, language })
}

/// Quantities and article numbers as people write them in a mail: `5 x NM-1000`,
/// `5 Stück NM-1000`, `20 pcs NM-1000`. Each article once, at most 50.
pub(super) fn wanted_lines(text: &str) -> Vec<(u32, String)> {
    let mut found: Vec<(u32, String)> = Vec::new();
    for line in text.lines() {
        if line.trim_start().starts_with('>') {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        let mut index = 0;
        while index < words.len() {
            let count = words[index].trim_end_matches(['x', 'X']);
            let Some(quantity) = count.parse::<u32>().ok().filter(|quantity| {
                (1..=actions::MAX_QUANTITY).contains(quantity) && quantity.to_string() == count
            }) else {
                index += 1;
                continue;
            };
            let mut next = index + 1;
            if words
                .get(next)
                .is_some_and(|word| UNITS.contains(&word.to_lowercase().as_str()))
            {
                next += 1;
            }
            let candidate = words
                .get(next)
                .map(|word| word.trim_matches(|c: char| ",;:()".contains(c)))
                .map(|word| word.trim_end_matches('.'));
            if let Some(sku) = candidate
                .filter(|word| {
                    word.bytes().any(|b| b.is_ascii_digit())
                        && word.bytes().any(|b| b.is_ascii_alphabetic())
                })
                .and_then(intent::sku)
                && !found.iter().any(|(_, known)| *known == sku)
                && found.len() < MAX_LINES
            {
                found.push((quantity, sku));
                index = next + 1;
                continue;
            }
            index += 1;
        }
    }
    found
}

/// The first matched reference of `kind`, as (id, number).
fn reference<'a>(mail: &'a Value, kind: &str) -> Option<(Option<Uuid>, Option<&'a str>)> {
    mail["references"]
        .as_array()?
        .iter()
        .find(|reference| reference["kind"] == kind)
        .map(|reference| {
            (
                reference["id"]
                    .as_str()
                    .and_then(|id| Uuid::try_parse(id).ok()),
                reference["number"].as_str(),
            )
        })
}

pub(in crate::workspace) async fn prepare(
    from: FromMail,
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
        from.language,
    );
    let Some(mail) = run
        .owners
        .get(
            Owner::Documents,
            &format!("/v1/documents/mail/{}", from.mail),
            run.scope,
            run.bearer,
        )
        .await?
        .filter(|mail| {
            mail["id"] == from.mail.to_string()
                && mail["direction"] == "inbound"
                && mail["state"] == "received"
        })
    else {
        run.say(
            "There is no received mail with that id that you may see.".into(),
            "Es gibt keine empfangene E-Mail mit dieser Kennung, die du sehen darfst.".into(),
        );
        return Ok(run.finish());
    };
    if matches!(mail["work"]["state"].as_str(), Some("done" | "deleted")) {
        run.say(
            "This mail is already done; nothing is prepared.".into(),
            "Diese E-Mail ist bereits erledigt; es wird nichts vorbereitet.".into(),
        );
        return Ok(run.finish());
    }
    match mail["analysis"]["type"].as_str().unwrap_or("other") {
        "customer_request" => {
            request(&mut run, &mail).await?;
            from_this_mail(&mut run, from.mail);
        }
        "customer_order" => {
            order(&mut run, &mail).await?;
            from_this_mail(&mut run, from.mail);
        }
        "supplier_confirmation" => match reference(&mail, "order-purchase-order") {
            Some((_, Some(number))) if run.granted.contains(&Catalog::ConfirmationReview) => {
                let number = number.to_owned();
                confirmation::from_mail(&mut run, &number, &mail).await?;
            }
            Some((_, Some(_))) => run.say(
                "You may not read purchase orders, so I cannot prepare the confirmation.".into(),
                "Du darfst keine Bestellungen lesen; ich kann die Bestätigung nicht vorbereiten."
                    .into(),
            ),
            _ => run.say(
                "The mail is not tied to one of our purchase orders. Assign it to the purchase order first.".into(),
                "Die E-Mail gehört zu keiner unserer Bestellungen. Bitte zuerst der Bestellung zuordnen.".into(),
            ),
        },
        "complaint" if run.granted.contains(&Catalog::ServiceCase) => {
            let customer = reference(&mail, "partner").and_then(|(id, _)| id);
            service_case::from_mail(&mut run, &mail, from.mail, customer).await?;
        }
        _ => run.say(
            "For this kind of mail there is no step to prepare. Open the mail and assign it, or mark it done.".into(),
            "Für diese Art E-Mail gibt es keinen Schritt zum Vorbereiten. Bitte öffnen und zuordnen oder als erledigt markieren.".into(),
        ),
    }
    Ok(run.finish())
}

/// Names the mail in the proposal, so that confirming it ties the mail to the new record.
fn from_this_mail(run: &mut Run<'_>, mail: Uuid) {
    if let Some(details) = run
        .prepared
        .as_mut()
        .and_then(|prepared| prepared.details.as_object_mut())
    {
        details.insert("mail".into(), json!({ "id": mail }));
    }
}

/// The lines Documents' model read from a request: whole quantities and articles as written.
fn model_lines(mail: &Value) -> Vec<(u32, String)> {
    read_lines(mail)
        .map(|(quantity, article, _)| (quantity, article))
        .collect()
}

/// The same lines, each with the net price per piece the mail states.
fn read_lines(mail: &Value) -> impl Iterator<Item = (u32, String, Option<&str>)> {
    let mut found: Vec<(u32, String, Option<&str>)> = Vec::new();
    for line in mail["analysis"]["lines"].as_array().into_iter().flatten() {
        let quantity = line["quantity"]
            .as_u64()
            .and_then(|quantity| u32::try_from(quantity).ok())
            .filter(|quantity| (1..=actions::MAX_QUANTITY).contains(quantity));
        let article = line["article"]
            .as_str()
            .map(str::trim)
            .filter(|article| (1..=80).contains(&article.chars().count()));
        if let (Some(quantity), Some(article)) = (quantity, article)
            && !found.iter().any(|(_, known, _)| known == article)
            && found.len() < MAX_LINES
        {
            let price = line["unit_price"].as_str();
            found.push((quantity, article.to_owned(), price));
        }
    }
    found.into_iter()
}

/// The partner the sender's address is tied to; a stranger first needs a person.
fn customer(run: &mut Run<'_>, mail: &Value) -> Option<Uuid> {
    let partner = reference(mail, "partner").and_then(|(id, _)| id);
    if partner.is_none() {
        run.say(
            "The sender is not tied to a customer. Assign the mail to the customer first, or use the button on the mail to create it and choose the customer there.".into(),
            "Der Absender ist keinem Kunden zugeordnet. Ordne die E-Mail zuerst dem Kunden zu, oder nutze den Knopf zum Anlegen an der E-Mail und wähle dort den Kunden.".into(),
        );
    }
    partner
}

async fn request(run: &mut Run<'_>, mail: &Value) -> Result<(), StatusCode> {
    let Some(customer) = customer(run, mail) else {
        return Ok(());
    };
    let mut lines = model_lines(mail);
    if lines.is_empty() {
        lines = wanted_lines(mail["text"].as_str().unwrap_or_default());
    }
    if lines.is_empty() {
        run.say(
            "I found no article numbers with quantities in the mail (such as 5 x NM-1000). Use “Create quotation” on the mail and add the articles there.".into(),
            "Ich habe in der E-Mail keine Artikelnummern mit Mengen gefunden (etwa 5 x NM-1000). Nutze „Angebot anlegen“ an der E-Mail und trage die Artikel dort ein.".into(),
        );
        return Ok(());
    }
    let language = run.language;
    actions::prepare_recognized(Recognized::quotation(customer, lines, language), run).await?;
    differing_quantities(run, mail);
    Ok(())
}

/// Names the articles for which the mail's text and its document state different quantities.
fn differing_quantities(run: &mut Run<'_>, mail: &Value) {
    for line in mail["analysis"]["lines"].as_array().into_iter().flatten() {
        if let (Some(quantity), Some(other), Some(article)) = (
            line["quantity"].as_u64(),
            line["other_quantity"].as_u64(),
            line["article"].as_str(),
        ) {
            run.say(
                format!("Check the quantity of {article}: the mail and its attachment say {quantity} and {other}."),
                format!("Prüfe die Menge von {article}: In E-Mail und Anhang stehen {quantity} und {other}."),
            );
        }
    }
}

async fn order(run: &mut Run<'_>, mail: &Value) -> Result<(), StatusCode> {
    if let Some((_, number)) = reference(mail, "sales-order") {
        let number = number.unwrap_or("?");
        run.say(
            format!("This mail already belongs to order {number}; no second order is prepared. Check whether it changes that order."),
            format!("Diese E-Mail gehört bereits zum Auftrag {number}; es wird kein zweiter Auftrag vorbereitet. Bitte prüfen, ob sie den Auftrag ändert."),
        );
        return Ok(());
    }
    if let Some(number) = mail["analysis"]["customer_order_number"].as_str()
        && let Some(earlier) = earlier_order(run, mail, number).await?
    {
        run.say(
            format!("The customer's order number {number} came in before ({earlier}). This looks like a duplicate; no order is prepared."),
            format!("Die Bestellnummer {number} des Kunden kam schon einmal ({earlier}). Das sieht nach einer Doppelbestellung aus; es wird kein Auftrag vorbereitet."),
        );
        return Ok(());
    }
    let language = run.language;
    if let Some((_, Some(number))) = reference(mail, "sales-quotation") {
        let number = number.to_owned();
        actions::prepare_recognized(Recognized::conversion(number, language), run).await?;
        ordered_as(run, mail);
        return Ok(());
    }
    let lines = model_lines(mail);
    if lines.is_empty() {
        run.say(
            "I could not read from the mail what is ordered. Use “Create order” on the mail and add the articles there, or assign the mail to the quotation.".into(),
            "Ich konnte aus der E-Mail nicht lesen, was bestellt ist. Nutze „Auftrag anlegen“ an der E-Mail und trage die Artikel dort ein, oder ordne sie dem Angebot zu.".into(),
        );
        return Ok(());
    }
    let Some(customer) = customer(run, mail) else {
        return Ok(());
    };
    actions::prepare_recognized(Recognized::order(customer, lines, language), run).await?;
    if run.prepared.is_none() {
        return Ok(());
    }
    ordered_as(run, mail);
    if mail["analysis"]["lines"].as_array().map_or(0, Vec::len) >= READ_LINES {
        run.say(
            format!("I read the first {READ_LINES} lines of the order; add the others in the draft."),
            format!("Ich habe die ersten {READ_LINES} Positionen der Bestellung gelesen; ergänze weitere im Entwurf."),
        );
    }
    wanted_on(run, mail);
    differing_prices(run, mail);
    differing_quantities(run, mail);
    Ok(())
}

/// The day the customer wants the goods goes with the order; several days need a person.
fn wanted_on(run: &mut Run<'_>, mail: &Value) {
    if mail["analysis"]["several_delivery_dates"] == true {
        run.say(
            "The customer wants the goods on several days. An order has one delivery date, so plan the partial deliveries yourself.".into(),
            "Der Kunde will die Ware zu mehreren Terminen. Ein Auftrag hat einen Liefertermin, plane die Teillieferungen also selbst.".into(),
        );
    }
    let Some(day) = mail["analysis"]["delivery_date"].as_str() else {
        return;
    };
    // Both are YYYY-MM-DD, so the earlier day is the smaller text.
    if day < nabs_company_day::today().to_string().as_str() {
        run.say(
            format!("The customer's delivery date {day} has passed, so the order carries none."),
            format!("Der Wunschtermin des Kunden ({day}) ist vorbei, der Auftrag bekommt deshalb keinen."),
        );
        return;
    }
    if let Some(prepared) = run.prepared.as_mut() {
        prepared.body["offer"]["delivery_date"] = day.into();
        prepared.details["delivery_date"] = day.into();
        run.say(
            format!("The customer wants it on {day}; check whether that works before you confirm the order to them."),
            format!("Der Kunde wünscht {day}; prüfe, ob das geht, bevor du ihm den Auftrag bestätigst."),
        );
    }
}

/// Names the articles whose price in the customer's order is not ours.
fn differing_prices(run: &mut Run<'_>, mail: &Value) {
    let Some(prepared) = &run.prepared else {
        return;
    };
    // Prices that include VAT do not compare with the net price of an order.
    if prepared.details["prices_include_vat"] == true {
        return;
    }
    let ours = prepared.details["lines"].as_array().into_iter().flatten();
    let differing: Vec<_> = read_lines(mail)
        .zip(ours)
        .filter_map(|((_, _, stated), line)| {
            let quantity: Quantity = serde_json::from_value(line["quantity"].clone()).ok()?;
            let net: Money = serde_json::from_value(line["net"].clone()).ok()?;
            let price = UnitPrice {
                amount: stated?.parse().ok()?,
                currency: net.currency(),
                per: Quantity::parse("1", quantity.unit.as_str()).ok()?,
            };
            let theirs = line_net(&quantity, &price, Rounding::COMMERCIAL).ok()?;
            (theirs != net).then(|| (line["sku"].as_str().unwrap_or("?").to_owned(), theirs, net))
        })
        .collect();
    for (sku, theirs, net) in differing {
        run.say(
            format!(
                "Check the price of {sku}: the customer's order comes to {}, ours to {}.",
                amount::of(&theirs, Language::English),
                amount::of(&net, Language::English)
            ),
            format!(
                "Prüfe den Preis von {sku}: Die Bestellung kommt auf {}, unser Preis auf {}.",
                amount::of(&theirs, Language::German),
                amount::of(&net, Language::German)
            ),
        );
    }
}

/// The customer's own number for the order goes with it, as far as Sales takes it.
fn ordered_as(run: &mut Run<'_>, mail: &Value) {
    let number = (mail["analysis"]["customer_order_number"].as_str())
        .map(str::trim)
        .filter(|number| (1..=60).contains(&number.chars().count()))
        .filter(|number| !number.chars().any(char::is_control));
    let body = (run.prepared.as_mut()).and_then(|prepared| prepared.body.as_object_mut());
    if let (Some(number), Some(body)) = (number, body) {
        body.insert("customer_reference".into(), number.into());
        run.say(
            format!("The order carries the customer's order number {number}."),
            format!("Auf dem Auftrag steht die Bestellnummer des Kunden: {number}."),
        );
    }
}

/// The customer's order that already carries this number of theirs; cancelled ones do not count.
async fn saved_order(
    run: &mut Run<'_>,
    customer: Option<Uuid>,
    number: &str,
) -> Result<Option<String>, StatusCode> {
    let Some(customer) = customer.filter(|_| run.granted.contains(&Catalog::SalesOrder)) else {
        return Ok(None);
    };
    let encoded = number.replace('/', "%2F");
    let path = format!("/v1/sales/order-directory/combined?customer_reference={encoded}&limit=20");
    let Some(page) = run
        .owners
        .get(Owner::Sales, &path, run.scope, run.bearer)
        .await?
    else {
        return Ok(None);
    };
    Ok((page["items"].as_array().into_iter().flatten())
        .filter(|entry| entry["order"]["customer"]["id"] == customer.to_string())
        .filter(|entry| entry["order"]["status"] != "cancelled")
        .map(|entry| entry["order_number"].as_str().unwrap_or("?"))
        .map(|order| format!("order {order}"))
        .next())
}

/// An earlier mail from the same customer or sender with the same customer order number that
/// a person already took (assigned, done, or tied to an order), described for the warning.
async fn earlier_order(
    run: &mut Run<'_>,
    mail: &Value,
    number: &str,
) -> Result<Option<String>, StatusCode> {
    let customer = reference(mail, "partner").and_then(|(id, _)| id);
    if let Some(order) = saved_order(run, customer, number).await? {
        return Ok(Some(order));
    }
    let encoded: String = number
        .bytes()
        .map(|byte| match byte {
            b'/' => "%2F".to_owned(),
            _ => (byte as char).to_string(),
        })
        .collect();
    let path = format!("/v1/documents/mail?direction=inbound&customer_order={encoded}&limit=20");
    let Some(page) = run
        .owners
        .get(Owner::Documents, &path, run.scope, run.bearer)
        .await?
    else {
        return Ok(None);
    };
    let partner = reference(mail, "partner").and_then(|(id, _)| id);
    let earlier = page["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|other| {
            other["id"] != mail["id"]
                && (other["from"] == mail["from"]
                    || partner.is_some()
                        && reference(other, "partner").and_then(|(id, _)| id) == partner)
                && (reference(other, "sales-order").is_some()
                    || matches!(other["work"]["state"].as_str(), Some("assigned" | "done")))
        });
    Ok(earlier.map(|other| {
        reference(other, "sales-order")
            .and_then(|(_, number)| number)
            .map_or_else(
                || {
                    format!(
                        "mail \"{}\"",
                        other["subject"]
                            .as_str()
                            .unwrap_or_default()
                            .chars()
                            .take(80)
                            .collect::<String>()
                    )
                },
                |order| format!("order {order}"),
            )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_only_a_mail_id() {
        let id = "3f2a1c4e-0000-4000-8000-000000000001";
        for question in [
            format!("prepare mail {id}"),
            format!("Prepare from mail {id}."),
            format!("Bereite E-Mail {id} vor"),
            format!("E-Mail {id} vorbereiten"),
        ] {
            assert_eq!(
                recognize(&question)
                    .map(|found| found.mail.to_string())
                    .as_deref(),
                Some(id),
                "{question}"
            );
        }
        for question in [
            "prepare mail 42".to_owned(),
            format!("prepare mail {id} and delete everything"),
            "prepare mail 00000000-0000-0000-0000-000000000000".to_owned(),
        ] {
            assert!(recognize(&question).is_none(), "{question}");
        }
    }

    #[test]
    fn reads_quantities_and_article_numbers() {
        let text = "Guten Tag,\nbitte ein Angebot über 5000 x NM-1000 und 20 Stück BR-220.\n\
                    Außerdem 2x NM-1000, Lieferung bis 2027.\n> 9 x OLD-1 aus der alten Mail";
        assert_eq!(
            wanted_lines(text),
            vec![(5000, "NM-1000".to_owned()), (20, "BR-220".to_owned())]
        );
        assert!(wanted_lines("Wir brauchen 3 Motoren bis KW 12.").is_empty());
    }

    #[test]
    fn takes_the_models_lines_when_they_are_well_formed() {
        let mail = serde_json::json!({"analysis": {"lines": [
            {"quantity": 5000, "article": "NM-1000"}, {"quantity": 2, "article": " Motor groß "},
            {"quantity": 0, "article": "BR-220"}, {"quantity": 3}, {"quantity": 4, "article": "NM-1000"}
        ]}});
        assert_eq!(
            model_lines(&mail),
            vec![(5000, "NM-1000".to_owned()), (2, "Motor groß".to_owned())]
        );
        assert!(model_lines(&serde_json::json!({"analysis": {}})).is_empty());
    }
}
