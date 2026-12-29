//! What the program itself can say about the records a model read: the record numbers a question
//! names, notes the model gets beside a result, and the plain facts a person still sees when the
//! model's own answer is not shown.
use super::{
    Step,
    actions::number,
    process::{self, Language, de_date, pieces_said, quantity, text},
};
use serde_json::{Value, json};

/// Records and lines of a record named at most; the steps hold the rest.
const RECORDS: usize = 5;
const LINES: usize = 5;

/// The record numbers a text names, as written and as the record is numbered.
pub(super) fn named(question: &str) -> Vec<(&str, String)> {
    let mut found: Vec<(&str, String)> = Vec::new();
    for word in question.split(|c: char| !c.is_alphanumeric() && c != '-') {
        let number = word
            .contains('-')
            .then(|| {
                ["SO-", "PO-", "SQ-", "AO-", "INV-"]
                    .iter()
                    .find_map(|prefix| number(word, prefix))
            })
            .flatten();
        if let Some(number) = number.filter(|number| found.iter().all(|(_, had)| had != number)) {
            found.push((word, number));
        }
    }
    found
}

/// A number of the question that is no record number as written, only with the zero read as the
/// letter O. The model reads the right record and has to know that the question misspelled it.
pub(super) fn misread(question: &str) -> Option<String> {
    let misread: Vec<String> = named(question)
        .into_iter()
        .filter(|(word, number)| number.get(..2) != word.to_ascii_uppercase().get(..2))
        .map(|(word, number)| format!("{word} is {number} with a zero instead of the letter O"))
        .collect();
    (!misread.is_empty()).then(|| {
        format!(
            "Misread or mistyped in the question: {}. Tell the user.",
            misread.join("; ")
        )
    })
}

/// The purchase or Sales orders of a step with their numbers, as the owners return them.
fn records(step: &Step) -> impl Iterator<Item = (&str, &Value)> {
    step.data["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let number =
                text(&item["purchase_order_number"]).or_else(|| text(&item["order_number"]))?;
            let order = &item["order"];
            Some((number, if order.is_object() { order } else { item }))
        })
}

/// What the state of the one record read means for a request about it.
pub(super) fn settled(step: &Step) -> Option<Value> {
    let mut records = records(step);
    let (_, record) = records.next().filter(|_| records.next().is_none())?;
    let state = text(&record["state"]).or_else(|| text(&record["status"]));
    let note = if record["internal"] == true {
        "An internal order: a project of the company itself, never billed to a customer."
    } else if state == Some("cancelled") {
        "This order is cancelled: nothing will be delivered."
    } else if state == Some("received") {
        "Settled: everything on this purchase order was received, no delivery is left to ask for."
    } else if record["fulfillment"]["status"] == "shipped" {
        "Settled: everything on this order was shipped. Nothing here says that it arrived, who \
         took it, or where the goods came from; order_history has what is on record."
    } else {
        return None;
    };
    Some(json!(note))
}

/// Purchase orders name the day first asked for beside the day that counts. The model gets the
/// one that counts, and where a missed one leaves the person.
pub(super) fn one_date(data: &mut Value) {
    match data {
        Value::Array(items) => items.iter_mut().for_each(one_date),
        Value::Object(record) => {
            if record.contains_key("due_date_source") {
                record.remove("expected_date");
                if record.get("overdue") == Some(&Value::Bool(true)) {
                    record.insert(
                        "due_date_note".into(),
                        "This day has passed and no newer one is known: ask the supplier.".into(),
                    );
                }
            }
            // The day a customer asked for; under its plain name it is told as promised.
            if record.contains_key("order_number")
                && let Some(day) = record.remove("delivery_date")
            {
                record.insert("customer_wants_it_on".into(), day);
            }
            record.values_mut().for_each(one_date);
        }
        _ => {}
    }
}

/// "SO-00000004: Kunde Max Mustermann, noch nicht versandt, …" for each order read, composed
/// from the owners' data alone. Empty when no order was read.
pub(super) fn read(steps: &[Step], language: Language) -> String {
    let mut seen: Vec<&str> = Vec::new();
    let mut said: Vec<String> = Vec::new();
    for (step, (number, record)) in steps
        .iter()
        .flat_map(|step| records(step).map(move |record| (step, record)))
    {
        if seen.contains(&number) || said.len() == RECORDS {
            continue;
        }
        seen.push(number);
        said.push(record_facts(
            number,
            record,
            step.data_truncated,
            language == Language::German,
        ));
    }
    if said.is_empty() {
        return String::new();
    }
    let intro = match language {
        Language::German => "Fest steht",
        Language::English => "What is certain",
    };
    pieces_said(format!("{intro}: {}.", said.join("; ")), language)
}

fn record_facts(number: &str, record: &Value, cut: bool, german: bool) -> String {
    let pick = |en: &'static str, de: &'static str| if german { de } else { en };
    let mut facts: Vec<String> = Vec::new();
    let (role, partner) = if record["supplier"].is_object() {
        (pick("supplier", "Lieferant"), &record["supplier"]["name"])
    } else {
        (pick("customer", "Kunde"), &record["customer"]["name"])
    };
    if let Some(name) = text(partner) {
        facts.push(format!("{role} {name}"));
    }
    let state = text(&record["state"])
        .or_else(|| text(&record["status"]))
        .filter(|state| *state != "confirmed")
        .or_else(|| text(&record["fulfillment"]["status"]));
    facts.extend(
        match state {
            Some("draft") => Some(pick("draft", "Entwurf")),
            Some("cancelled") => Some(pick("cancelled", "storniert")),
            Some("issued") => Some(pick(
                "ordered, nothing received",
                "bestellt, nichts eingegangen",
            )),
            Some("partly_received") => Some(pick("partly received", "teilweise eingegangen")),
            Some("received") => Some(pick("completely received", "vollständig eingegangen")),
            Some("not_shipped") => Some(pick("not shipped yet", "noch nicht versandt")),
            Some("partly_shipped") => Some(pick("partly shipped", "teilweise versandt")),
            Some("shipped") => Some(pick("shipped", "versandt")),
            _ => None,
        }
        .map(str::to_owned),
    );
    let due = process::due(record).or_else(|| text(&record["delivery_date"]));
    if let Some(due) = due {
        facts.push(if german {
            format!("Liefertermin {}", de_date(due))
        } else {
            format!("delivery date {due}")
        });
    }
    let lines = record["lines"].as_array().map_or(&[][..], Vec::as_slice);
    facts.extend(lines.iter().take(LINES).filter_map(|line| {
        let article = [text(&line["sku"]), text(&line["name"])];
        let article: Vec<&str> = article.into_iter().flatten().collect();
        let count = quantity(&line["quantity"])?;
        Some(format!("{count} {}", article.join(" ")))
    }));
    if cut || lines.len() > LINES {
        facts.push(pick("and more", "und weitere").to_owned());
    }
    format!("{number}: {}", facts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::assistant::Outcome;

    fn step(item: Value) -> Step {
        Step {
            step: 1,
            tool: "any".into(),
            arguments: json!({}),
            evidence: String::new(),
            outcome: Outcome::Found,
            data: json!({"items": [item]}),
            data_truncated: false,
            sources: Vec::new(),
        }
    }

    #[test]
    fn the_day_a_customer_asked_for_is_not_told_as_promised() {
        let mut data = json!({"items": [{"order": {"order_number": "SO-00000016",
            "delivery_date": "2026-12-30"}}, {"purchase_order_number": "PO-00000021",
            "confirmation": {"delivery_date": "2027-01-24"}}]});
        one_date(&mut data);
        let order = &data["items"][0]["order"];
        assert_eq!(order["customer_wants_it_on"], "2026-12-30");
        assert!(order.get("delivery_date").is_none());
        // What the supplier confirmed keeps its name.
        assert_eq!(
            data["items"][1]["confirmation"]["delivery_date"],
            "2027-01-24"
        );
    }

    #[test]
    fn a_question_names_its_records_and_a_zero_for_the_letter_is_told() {
        assert_eq!(
            named("Zettel: „Zarwenko, SO-00000051, 2 Prüfzellen“, 24-7, PRT-3170 und so-51"),
            [("SO-00000051", "SO-00000051".to_owned())]
        );
        let note = misread("Steht da P0-00000030?").unwrap();
        assert!(note.contains("P0-00000030 is PO-00000030"), "{note}");
        assert_eq!(misread("Wann kommt PO-30, und wo ist so-15?"), None);
    }

    #[test]
    fn the_state_of_a_record_says_whether_anything_is_left() {
        let received = settled(&step(
            json!({"purchase_order_number": "PO-00000030", "state": "received"}),
        ))
        .unwrap();
        assert!(received.as_str().unwrap().contains("was received"));
        let shipped = json!({"order_number": "SO-00000004", "order": {"status": "confirmed", "fulfillment": {"status": "shipped"}}});
        assert!(settled(&step(shipped)).is_some());
        for open in ["issued", "partly_received", "draft"] {
            assert_eq!(
                settled(&step(
                    json!({"purchase_order_number": "PO-00000030", "state": open})
                )),
                None
            );
        }
    }

    #[test]
    fn a_late_purchase_order_names_only_the_day_that_counts() {
        let order = |overdue: bool| {
            json!({"items": [{"due_date": "2026-12-21", "due_date_source": "confirmed",
                "expected_date": "2027-01-24", "overdue": overdue}]})
        };
        let mut late = order(true);
        one_date(&mut late);
        assert_eq!(late["items"][0]["due_date"], "2026-12-21");
        assert_eq!(late["items"][0]["expected_date"], Value::Null);
        assert!(
            late["items"][0]["due_date_note"]
                .as_str()
                .unwrap()
                .contains("ask the supplier")
        );
        let mut waiting = order(false);
        one_date(&mut waiting);
        assert_eq!(waiting["items"][0]["due_date_note"], Value::Null);
    }

    #[test]
    fn orders_are_said_from_their_own_data() {
        let each = |value: &str, unit: &str| json!({"value": value, "unit": unit});
        let sales = step(json!({"order_number": "SO-00000004", "order": {
            "status": "confirmed", "delivery_date": "2026-12-30",
            "customer": {"name": "Max Mustermann"}, "fulfillment": {"status": "not_shipped"},
            "lines": [{"sku": "BUCH-1005", "name": "Der Mond", "quantity": each("1", "EA")}]}}));
        let purchase = step(
            json!({"purchase_order_number": "PO-00000030", "state": "received",
            "supplier": {"name": "Synthetic Works"}, "due_date": "2026-04-24",
            "lines": [{"sku": "MCH-1005", "quantity": each("2", "EA")}]}),
        );
        let steps = [sales, purchase];
        assert_eq!(
            read(&steps, Language::German),
            "Fest steht: SO-00000004: Kunde Max Mustermann, noch nicht versandt, Liefertermin \
             30.12.2026, 1 Stück BUCH-1005 Der Mond; PO-00000030: Lieferant Synthetic Works, \
             vollständig eingegangen, Liefertermin 24.04.2026, 2 Stück MCH-1005."
        );
        assert!(
            read(&steps, Language::English).starts_with("What is certain: SO-00000004: customer")
        );
        assert_eq!(read(&[step(json!({"id": "x"}))], Language::German), "");
    }
}
