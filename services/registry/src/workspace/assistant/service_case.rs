//! A service case from one sentence, a mail or the model: which delivered product, what is
//! wrong, who looks after it and until when. The product is found from its serial number or
//! from the customer and what the person calls it; several stay a question, never a guess.
use super::{
    actions::{Command, Kind, Party, Prepared, partner},
    process::{Language, Run, de_date, text},
    tools::{InvalidArguments, Outcome, Tool},
};
use crate::workspace::owner::Owner;
use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const MAX_PROBLEM_CHARS: usize = 500;
const MAX_NAME_CHARS: usize = 120;
/// Article names looked up to recognize a product by its name.
const MAX_ARTICLES: usize = 10;
/// Products named when the person has to choose.
const MAX_NAMED: usize = 8;

pub(super) const DESCRIPTION: &str = r#"propose_service_case {"customer": name, "product": serial number or product name, "problem": text, "contact": who reported it, "assignee": who looks after it, "due_on": YYYY-MM-DD}: open a service case when a customer reports a fault or needs service on a delivered product; problem and customer or product are needed, leave out what was not said, no search before it."#;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Reported {
    pub(super) customer: Option<Party>,
    /// A serial number, an article number or what the person calls the product.
    pub(super) product: Option<String>,
    pub(super) problem: String,
    pub(super) contact: Option<String>,
    pub(super) assignee: Option<String>,
    pub(super) due_on: Option<String>,
    pub(super) mail: Option<Uuid>,
}

const FORMS: &[(&str, Language)] = &[
    ("neuer servicefall für ", Language::German),
    ("servicefall für ", Language::German),
    ("servicefall ", Language::German),
    ("new service case for ", Language::English),
    ("service case for ", Language::English),
    ("service case ", Language::English),
];

/// "Servicefall PK-2026-0007: Förderband bleibt stehen"; the part before the colon names the
/// product by serial number, or the customer.
pub(super) fn recognize(original: &str, lower: &str) -> Option<(Command, Language)> {
    let (prefix, language) = FORMS.iter().find(|(prefix, _)| lower.starts_with(prefix))?;
    let (subject, problem) = original.get(prefix.len()..)?.split_once(": ")?;
    let reported = Reported {
        product: Some(said(subject, MAX_NAME_CHARS)?),
        problem: said(problem, MAX_PROBLEM_CHARS)?,
        ..Reported::default()
    };
    Some((Command::ServiceCase(reported), *language))
}

fn said(text: &str, most: usize) -> Option<String> {
    let text = text.trim();
    (!text.is_empty() && text.chars().count() <= most && !text.chars().any(char::is_control))
        .then(|| text.to_owned())
}

fn day(value: &str) -> bool {
    let format = time::macros::format_description!("[year]-[month]-[day]");
    value.len() == 10 && time::Date::parse(value, format).is_ok()
}

/// What the model understood. Names are looked up afterwards and a person confirms the rest.
pub(super) fn validate(arguments: &Map<String, Value>) -> Result<Reported, InvalidArguments> {
    const KEYS: [&str; 6] = [
        "customer", "product", "problem", "contact", "assignee", "due_on",
    ];
    if arguments.keys().any(|key| !KEYS.contains(&key.as_str())) {
        return Err(InvalidArguments);
    }
    let of = |key: &str, most: usize| match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.trim().is_empty() => Ok(None),
        Some(Value::String(value)) => said(value, most).map(Some).ok_or(InvalidArguments),
        Some(_) => Err(InvalidArguments),
    };
    let reported = Reported {
        customer: of("customer", MAX_NAME_CHARS)?.map(Party::Name),
        product: of("product", MAX_NAME_CHARS)?,
        problem: of("problem", MAX_PROBLEM_CHARS)?.ok_or(InvalidArguments)?,
        contact: of("contact", MAX_NAME_CHARS)?,
        assignee: of("assignee", MAX_NAME_CHARS)?,
        due_on: of("due_on", 10)?,
        mail: None,
    };
    if reported.customer.is_none() && reported.product.is_none()
        || reported.due_on.as_deref().is_some_and(|due| !day(due))
    {
        return Err(InvalidArguments);
    }
    Ok(reported)
}

/// The delivered units of one filter; `None` when Inventory did not answer.
async fn units(run: &Run<'_>, filter: &str, value: &str) -> Result<Option<Vec<Value>>, StatusCode> {
    let value: String = form_urlencoded::byte_serialize(value.as_bytes()).collect();
    let path = format!("/v1/inventory/instances?{filter}={value}");
    let page = run
        .owners
        .get(Owner::Inventory, &path, run.scope, run.bearer)
        .await?;
    Ok(page.and_then(|page| page["items"].as_array().cloned()))
}

/// The article name of each unit, read once per article.
async fn named(run: &mut Run<'_>, units: &mut [Value]) -> Result<(), StatusCode> {
    let mut names: Vec<(String, String)> = Vec::new();
    for unit in units {
        let Some(sku) = text(&unit["sku"]).map(str::to_owned) else {
            continue;
        };
        if !names.iter().any(|(known, _)| *known == sku) {
            if names.len() == MAX_ARTICLES {
                continue;
            }
            let (outcome, article) = run.read(Tool::ArticleBySku, json!({"sku": sku})).await?;
            let name = (outcome == Outcome::Found)
                .then(|| text(&article["name"]))
                .flatten()
                .unwrap_or_default();
            names.push((sku.clone(), name.to_owned()));
        }
        if let Some((_, name)) = names.iter().find(|(known, _)| *known == sku) {
            unit["name"] = json!(name);
        }
    }
    Ok(())
}

/// The units whose serial number, article number or name carries what was said: all of it, or
/// else its longest word.
fn matching(units: &[Value], product: &str) -> Vec<Value> {
    let product = product.to_lowercase();
    let holding = |wanted: &str| -> Vec<Value> {
        units
            .iter()
            .filter(|unit| {
                ["serial_number", "sku", "name"].iter().any(|key| {
                    text(&unit[*key]).is_some_and(|value| value.to_lowercase().contains(wanted))
                })
            })
            .cloned()
            .collect()
    };
    let all = holding(&product);
    if !all.is_empty() {
        return all;
    }
    product
        .split_whitespace()
        .filter(|word| word.chars().count() >= 4)
        .max_by_key(|word| word.chars().count())
        .map(holding)
        .unwrap_or_default()
}

fn unit_text(unit: &Value) -> String {
    let serial = text(&unit["serial_number"]).unwrap_or("?");
    match text(&unit["name"]).filter(|name| !name.is_empty()) {
        Some(name) => format!("{name} · {serial}"),
        None => serial.to_owned(),
    }
}

/// The products the report can mean, or `None` after saying why there are none.
async fn found(
    run: &mut Run<'_>,
    reported: &mut Reported,
) -> Result<Option<Vec<Value>>, StatusCode> {
    let product = reported.product.clone();
    if let Some(serial) = &product {
        match units(run, "serial_number", serial).await {
            Ok(Some(exact)) if !exact.is_empty() => return Ok(Some(exact)),
            // Words that are no serial number are what the person calls the product.
            Ok(_) | Err(StatusCode::BAD_REQUEST) => {}
            Err(status) => return Err(status),
        }
    }
    let mut product = product;
    if reported.customer.is_none() {
        // "Servicefall Musterbäckerei: …": the one name given is the customer's.
        reported.customer = product.take().map(Party::Name);
    }
    let Some(party) = reported.customer.take() else {
        return Ok(None);
    };
    let Some(customer) = partner(run, party, "customer").await? else {
        return Ok(None);
    };
    let name = text(&customer["name"]).unwrap_or_default().to_owned();
    let mut delivered = units(
        run,
        "customer_id",
        text(&customer["id"]).unwrap_or_default(),
    )
    .await?
    .unwrap_or_default();
    if delivered.is_empty() {
        run.say(
            format!("No delivered product with a serial number is on record for {name}."),
            format!("Für {name} ist kein geliefertes Produkt mit Seriennummer erfasst."),
        );
        return Ok(None);
    }
    named(run, &mut delivered).await?;
    if let Some(product) = &product {
        let fitting = matching(&delivered, product);
        if !fitting.is_empty() {
            delivered = fitting;
        }
    }
    Ok(Some(delivered))
}

/// The last work on the unit, as (day, what was done).
async fn last_work(run: &Run<'_>, unit: &str) -> Result<Option<(String, String)>, StatusCode> {
    let path = format!("/v1/inventory/instances/{unit}/changes");
    let history = run
        .owners
        .get(Owner::Inventory, &path, run.scope, run.bearer)
        .await?;
    Ok(history.as_ref().and_then(|history| {
        // Beyond the first page this is not the last entry; then nothing is said.
        history["next_after_revision"].is_null().then_some(())?;
        let last = history["items"].as_array()?.last()?;
        let day = text(&last["command"]["performed_on"])
            .or_else(|| text(&last["changed_at"]).and_then(|at| at.get(..10)))?;
        Some((day.to_owned(), text(&last["command"]["reason"])?.to_owned()))
    }))
}

pub(super) async fn prepare(run: &mut Run<'_>, mut reported: Reported) -> Result<(), StatusCode> {
    let Some(mut found) = found(run, &mut reported).await? else {
        return Ok(());
    };
    if found.len() > 1 {
        let mut listed: Vec<String> = found.iter().take(MAX_NAMED).map(unit_text).collect();
        if found.len() > MAX_NAMED {
            listed.push("…".to_owned());
        }
        let list = listed.join(", ");
        run.say(
            format!("Several products come into question: {list}. Which serial number is it?"),
            format!("Mehrere Produkte kommen infrage: {list}. Welche Seriennummer ist es?"),
        );
        return Ok(());
    }
    if found.first().is_some_and(|unit| unit["name"].is_null()) {
        named(run, &mut found).await?;
    }
    let unit = found.pop().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let id = text(&unit["instance_id"])
        .and_then(|id| Uuid::try_parse(id).ok())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let customer = match text(&unit["customer_id"]).and_then(|id| Uuid::try_parse(id).ok()) {
        Some(id) => partner(run, Party::Id(id), "customer").await?,
        None => None,
    };
    let product = unit_text(&unit);
    let owner = customer
        .as_ref()
        .and_then(|customer| text(&customer["name"]))
        .map(|name| format!(" ({name})"))
        .unwrap_or_default();
    let problem = &reported.problem;
    run.say(
        format!("Open a service case for {product}{owner}: {problem}."),
        format!("Servicefall für {product}{owner} anlegen: {problem}."),
    );
    if let Some(who) = &reported.assignee {
        run.say(
            format!("{who} looks after it."),
            format!("{who} kümmert sich darum."),
        );
    }
    if let Some(due) = &reported.due_on {
        run.say(format!("Until {due}."), format!("Bis {}.", de_date(due)));
    }
    let open = unit["open_cases"].as_u64().unwrap_or(0);
    if open > 0 {
        run.say(
            format!("This product already has {open} open service case(s)."),
            format!("Zu diesem Produkt gibt es schon {open} offene(n) Servicefall/-fälle."),
        );
    }
    let last = last_work(run, &id.to_string()).await?;
    if let Some((day, what)) = &last {
        run.say(
            format!("Last work on {day}: {what}."),
            format!("Letzte Arbeit am {}: {what}.", de_date(day)),
        );
    }
    let mut body = json!({"id": Uuid::new_v4(), "instance_id": id, "problem": problem});
    for (key, value) in [
        ("contact", &reported.contact),
        ("assignee", &reported.assignee),
        ("due_on", &reported.due_on),
        ("mail_id", &reported.mail.map(|mail| mail.to_string())),
    ] {
        if let Some(value) = value {
            body[key] = json!(value);
        }
    }
    let mut details = json!({
        "unit": {"id": id, "serial_number": unit["serial_number"], "sku": unit["sku"],
                 "name": unit["name"], "article_id": unit["article_id"]},
        "customer": customer,
        "problem": problem,
        "contact": reported.contact,
        "assignee": reported.assignee,
        "due_on": reported.due_on,
        "open_cases": open,
        "last_work": last.map(|(day, what)| json!({"performed_on": day, "reason": what})),
    });
    if let Some(mail) = reported.mail {
        details["mail"] = json!({"id": mail});
    }
    run.prepared = Some(Prepared {
        kind: Kind::ServiceCase,
        path: "/v1/inventory/service-cases".to_owned(),
        body,
        summary: String::new(),
        details,
    });
    Ok(())
}

/// Words that look like a serial number.
fn serial_in(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric());
        if (4..=64).contains(&word.chars().count())
            && word.bytes().filter(u8::is_ascii_digit).count() >= 2
            && word.bytes().any(|b| b.is_ascii_alphabetic())
            && !found.iter().any(|known| known == word)
            && found.len() < 5
        {
            found.push(word.to_owned());
        }
    }
    found
}

/// The subject without what mail programs put before it.
fn subject(mail: &Value) -> String {
    let mut subject = text(&mail["subject"]).unwrap_or_default().trim();
    while let Some((prefix, rest)) = subject.split_once(':')
        && matches!(
            prefix.trim().to_lowercase().as_str(),
            "re" | "aw" | "wg" | "fw" | "fwd"
        )
    {
        subject = rest.trim();
    }
    let plain = subject.split_whitespace().collect::<Vec<_>>().join(" ");
    plain.chars().take(MAX_PROBLEM_CHARS).collect()
}

/// `Erika Beispiel <e@example.com>` by name, else the address.
fn sender(from: &str) -> Option<String> {
    let name = from.split('<').next().unwrap_or_default();
    said(name.trim().trim_matches('"'), MAX_NAME_CHARS).or_else(|| said(from, MAX_NAME_CHARS))
}

/// A complaint or service mail: the product from a serial number in its text or the sender's
/// only product, the problem from its subject.
pub(super) async fn from_mail(
    run: &mut Run<'_>,
    mail: &Value,
    id: Uuid,
    customer: Option<Uuid>,
) -> Result<(), StatusCode> {
    let problem = subject(mail);
    let written = format!("{problem}\n{}", text(&mail["text"]).unwrap_or_default());
    let mut product = None;
    for serial in serial_in(&written) {
        if let Ok(Some(units)) = units(run, "serial_number", &serial).await
            && !units.is_empty()
        {
            product = Some(serial);
            break;
        }
    }
    if product.is_none() && customer.is_none() {
        run.say(
            "The mail names no serial number of ours and its sender is not tied to a customer. Assign the mail to the customer first, or open the product and create the service case there.".into(),
            "Die E-Mail nennt keine unserer Seriennummern und der Absender ist keinem Kunden zugeordnet. Ordne die E-Mail zuerst dem Kunden zu, oder öffne das Produkt und lege den Servicefall dort an.".into(),
        );
        return Ok(());
    }
    let reported = Reported {
        customer: customer.map(Party::Id),
        product,
        problem: if problem.is_empty() {
            match run.language {
                Language::English => "Message without a subject",
                Language::German => "Nachricht ohne Betreff",
            }
            .to_owned()
        } else {
            problem
        },
        contact: text(&mail["from"]).and_then(sender),
        mail: Some(id),
        ..Reported::default()
    };
    prepare(run, reported).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_the_product_and_what_is_wrong() {
        let of = |text: &str| recognize(text, &text.to_lowercase()).map(|(command, _)| command);
        for text in [
            "Servicefall PK-2026-0007: Förderband bleibt stehen",
            "Neuer Servicefall für PK-2026-0007: Förderband bleibt stehen",
        ] {
            assert_eq!(
                of(text),
                Some(Command::ServiceCase(Reported {
                    product: Some("PK-2026-0007".into()),
                    problem: "Förderband bleibt stehen".into(),
                    ..Reported::default()
                })),
                "{text}"
            );
        }
        assert_eq!(of("Servicefall PK-2026-0007"), None);
        assert_eq!(of("Servicefälle von heute: welche?"), None);
    }

    #[test]
    fn the_model_names_a_problem_and_whose_or_which_product() {
        let of = |value: Value| validate(value.as_object().unwrap());
        let all = of(
            json!({"customer": "Musterbäckerei", "product": "Packstation",
            "problem": "Band bleibt stehen", "contact": "Frau Beispiel", "due_on": "2026-12-23"}),
        );
        assert_eq!(all.unwrap().contact.as_deref(), Some("Frau Beispiel"));
        assert!(of(json!({"product": "PK-1", "problem": "Steht", "assignee": ""})).is_ok());
        for bad in [
            json!({"problem": "Steht"}),
            json!({"customer": "Muster"}),
            json!({"customer": "Muster", "problem": "Steht", "due_on": "morgen"}),
            json!({"customer": "Muster", "problem": "Steht", "price": "1"}),
        ] {
            assert!(of(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_product_is_found_by_its_name_or_the_longest_word() {
        let units = [
            json!({"serial_number": "PK-2026-0007", "sku": "PK-200", "name": "Packstation PK-200"}),
            json!({"serial_number": "PR-1", "sku": "PR-9", "name": "Presse"}),
        ];
        for said in ["Packstation", "pk-200", "die Packstation hinten", "0007"] {
            assert_eq!(matching(&units, said), [units[0].clone()], "{said}");
        }
        assert!(matching(&units, "Fräse").is_empty());
    }

    #[test]
    fn a_mail_gives_its_subject_and_serial_numbers() {
        assert_eq!(
            subject(&json!({"subject": "AW: Re: Band  steht"})),
            "Band steht"
        );
        assert_eq!(
            serial_in("Unsere Anlage PK-2026-0007, geliefert 2026, steht (Nr. 12)."),
            ["PK-2026-0007"]
        );
        assert_eq!(
            sender("\"Erika Beispiel\" <e@example.com>").as_deref(),
            Some("Erika Beispiel")
        );
    }
}
