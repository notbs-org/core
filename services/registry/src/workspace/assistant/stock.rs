//! Buying for stock (#681): "What do I need to reorder?" lists the articles below their minimum
//! stock and the purchase orders Procurement proposes for them. "Order what needs reordering"
//! prepares saving that proposal as draft purchase orders, which a person confirms. Asking
//! orders nothing; a draft is sent to no supplier until it is issued.
use super::{
    actions::{Kind, Prepared},
    amount,
    process::{Language, Run, de_date, text},
    tools::{Outcome, Tool},
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

const QUESTION: &[(&str, Language)] = &[
    ("what do i need to reorder", Language::English),
    ("what do we need to reorder", Language::English),
    ("what needs to be reordered", Language::English),
    ("what needs reordering", Language::English),
    ("what should i reorder", Language::English),
    ("what should we reorder", Language::English),
    ("what is below minimum stock", Language::English),
    ("which articles are below minimum stock", Language::English),
    ("was muss ich nachbestellen", Language::German),
    ("was müssen wir nachbestellen", Language::German),
    ("was muss nachbestellt werden", Language::German),
    ("was ist unter mindestbestand", Language::German),
    ("welche artikel sind unter mindestbestand", Language::German),
];

const COMMAND: &[(&str, Language)] = &[
    ("order what needs reordering", Language::English),
    ("order what needs to be reordered", Language::English),
    ("reorder what is below minimum stock", Language::English),
    ("create the reorder purchase orders", Language::English),
    ("draft the reorder purchase orders", Language::English),
    (
        "bestelle nach, was nachbestellt werden muss",
        Language::German,
    ),
    (
        "bestelle nach was nachbestellt werden muss",
        Language::German,
    ),
    ("bestelle, was nachbestellt werden muss", Language::German),
    ("bestelle was nachbestellt werden muss", Language::German),
    ("lege die nachbestellungen an", Language::German),
];

/// "Bestelle alles nach, was unter dem Mindestbestand liegt.": only these words, so nothing
/// that names an article or a quantity is taken for the whole proposal.
fn reorder_all(lower: &str) -> Option<Language> {
    const GERMAN: &[&str] = &[
        "bitte",
        "bestell",
        "bestelle",
        "alles",
        "alle",
        "artikel",
        "teile",
        "nach",
        "was",
        "die",
        "unter",
        "unterm",
        "dem",
        "mindestbestand",
        "liegt",
        "liegen",
        "ist",
        "sind",
    ];
    const ENGLISH: &[&str] = &[
        "please",
        "order",
        "reorder",
        "everything",
        "all",
        "articles",
        "parts",
        "that",
        "what",
        "is",
        "are",
        "below",
        "under",
        "the",
        "its",
        "their",
        "minimum",
        "stock",
    ];
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let only = |list: &[&str]| words.iter().all(|word| list.contains(word));
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    if only(GERMAN) && has(&["bestell", "bestelle"]) && has(&["mindestbestand"]) {
        Some(Language::German)
    } else if only(ENGLISH) && has(&["order", "reorder"]) && has(&["minimum"]) {
        Some(Language::English)
    } else {
        None
    }
}

fn exactly(lower: &str, shapes: &[(&str, Language)]) -> Option<Language> {
    shapes
        .iter()
        .find(|(shape, _)| *shape == lower)
        .map(|(_, language)| *language)
}

const ON_HAND: &[(&str, Language)] = &[
    ("was haben wir auf lager", Language::German),
    ("was haben wir im lager", Language::German),
    ("was haben wir am lager", Language::German),
    ("was ist auf lager", Language::German),
    ("was ist im lager", Language::German),
    ("was liegt im lager", Language::German),
    ("was liegt auf lager", Language::German),
    ("welche artikel haben wir auf lager", Language::German),
    ("welche artikel sind auf lager", Language::German),
    ("welche artikel haben bestand", Language::German),
    ("zeig mir den lagerbestand", Language::German),
    ("zeige den lagerbestand", Language::German),
    ("lagerbestand", Language::German),
    ("bestand", Language::German),
    ("what do we have in stock", Language::English),
    ("what is in stock", Language::English),
    ("what's in stock", Language::English),
    ("which articles are in stock", Language::English),
    ("show the stock", Language::English),
    ("show me the stock", Language::English),
];

const ON_HAND_OF: &[(&str, &str, Language)] = &[
    ("haben wir ", " auf lager", Language::German),
    ("haben wir ", " im lager", Language::German),
    ("haben wir ", " am lager", Language::German),
    ("welche ", " haben wir auf lager", Language::German),
    ("welche ", " sind auf lager", Language::German),
    ("wie viele ", " haben wir auf lager", Language::German),
    ("wie viele ", " haben wir im lager", Language::German),
    ("wie viele ", " sind auf lager", Language::German),
    ("wie viele ", " liegen im lager", Language::German),
    ("wie viel ", " haben wir auf lager", Language::German),
    ("ist ", " auf lager", Language::German),
    ("sind ", " auf lager", Language::German),
    ("gibt es ", " auf lager", Language::German),
    ("bestand von ", "", Language::German),
    ("lagerbestand von ", "", Language::German),
    ("wie hoch ist der bestand von ", "", Language::German),
    ("wo liegt ", "", Language::German),
    ("wo liegen ", "", Language::German),
    ("do we have ", " in stock", Language::English),
    ("how many ", " do we have in stock", Language::English),
    ("how many ", " are in stock", Language::English),
    ("which ", " are in stock", Language::English),
    ("is ", " in stock", Language::English),
    ("are ", " in stock", Language::English),
    ("stock of ", "", Language::English),
];

/// "Was haben wir auf Lager?" with no words, "Haben wir Motoren auf Lager?" with "motoren".
pub(super) fn on_hand_question(lower: &str) -> Option<(Option<&str>, Language)> {
    if let Some(language) = exactly(lower, ON_HAND) {
        return Some((None, language));
    }
    ON_HAND_OF.iter().find_map(|(prefix, suffix, language)| {
        let what = lower.strip_prefix(prefix)?.strip_suffix(suffix)?;
        let what = ["noch ", "genug ", "genügend ", "unsere ", "enough ", "any "]
            .iter()
            .find_map(|word| what.strip_prefix(word))
            .unwrap_or(what);
        // "Welche davon" asks about the last result; a comparison needs more than words, and
        // "Bestand von X auf 3 setzen" is a command.
        let clear = !what.split(' ').any(|word| {
            matches!(
                word,
                "davon"
                    | "of"
                    | "them"
                    | "und"
                    | "oder"
                    | "and"
                    | "or"
                    | "weniger"
                    | "mehr"
                    | "als"
                    | "less"
                    | "more"
                    | "fewer"
                    | "than"
                    | "unter"
                    | "über"
                    | "auftrag"
                    | "order"
                    | "noch"
                    | "setzen"
            )
        });
        clear.then_some((Some(what), *language))
    })
}

/// The reorder question, answered without a proposal.
pub(super) fn reorder_question(lower: &str) -> Option<Language> {
    exactly(lower, QUESTION)
}

/// The reorder command, which prepares saving the proposal as drafts.
pub(super) fn reorder_command(lower: &str) -> Option<Language> {
    exactly(lower, COMMAND).or_else(|| reorder_all(lower))
}

/// The number of pieces, or a measure with its unit: "2.35 M".
fn pieces(value: &Value) -> String {
    let count = text(&value["value"]).unwrap_or("?");
    match text(&value["unit"]) {
        None | Some("EA") => count.to_owned(),
        Some(unit) => format!("{count} {unit}"),
    }
}

pub(super) fn reason(reason: &str) -> (&'static str, &'static str) {
    match reason {
        "unknown_article" => ("no such article", "kein solcher Artikel"),
        "no_preferred_supplier" => (
            "no supplier is set, the person has to name one",
            "kein Lieferant festgelegt, den muss ein Mensch nennen",
        ),
        "supplier_unavailable" => (
            "the preferred supplier is no longer a supplier",
            "der bevorzugte Lieferant ist kein Lieferant mehr",
        ),
        "no_purchase_price" => ("no purchase price", "kein Einkaufspreis"),
        "purchase_price_withheld" => (
            "you may not see its purchase price",
            "den Einkaufspreis darfst du nicht sehen",
        ),
        "assembled" => ("the company builds it itself", "wird selbst gefertigt"),
        "discontinued" => ("discontinued", "abgekündigt"),
        _ => ("a price not per piece", "ein Preis nicht pro Stück"),
    }
}

/// Says what is below its minimum stock and what Procurement proposes; true if there is a
/// purchase order to propose. A command needs only the purchase orders, not each calculation.
fn say_proposal(run: &mut Run<'_>, proposal: &Value, calculated: bool) -> bool {
    let rows = proposal["articles"].as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        run.say(
            "No article is below its minimum stock, counting free stock and open purchase orders less what waiting orders need.".to_owned(),
            "Kein Artikel ist unter seinem Mindestbestand, gerechnet mit freiem Bestand und offenen Bestellungen abzüglich dessen, was wartende Aufträge brauchen.".to_owned(),
        );
    } else if calculated {
        let (mut english, mut german) = (Vec::new(), Vec::new());
        for row in &rows {
            let sku = text(&row["sku"]).unwrap_or_default();
            let name = text(&row["name"]).unwrap_or_default();
            let (minimum, free, ordered, drafted, waiting, reorder) = (
                pieces(&row["minimum_stock"]),
                pieces(&row["available"]),
                pieces(&row["on_order"]),
                pieces(&row["drafted"]),
                pieces(&row["waiting"]),
                pieces(&row["reorder"]),
            );
            english.push(format!(
                "{sku} ({name}): minimum {minimum}, {free} free, {ordered} on order, {drafted} in drafts, {waiting} needed by waiting orders, reorder {reorder}"
            ));
            german.push(format!(
                "{sku} ({name}): Mindestbestand {minimum}, {free} frei, {ordered} bestellt, {drafted} im Entwurf, {waiting} für wartende Aufträge, nachbestellen {reorder}"
            ));
        }
        run.say(
            format!("Below minimum stock: {}.", english.join("; ")),
            format!("Unter Mindestbestand: {}.", german.join("; ")),
        );
    }
    let orders = proposal["purchase_orders"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for order in &orders {
        let supplier = &order["supplier"];
        let who = format!(
            "{} ({})",
            text(&supplier["name"]).unwrap_or_default(),
            text(&supplier["code"]).unwrap_or_default()
        );
        let lines = |unit: &str| {
            order["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|line| {
                    let sku = text(&line["sku"]).unwrap_or_default();
                    let name = rows
                        .iter()
                        .find(|row| text(&row["sku"]) == Some(sku))
                        .and_then(|row| text(&row["name"]))
                        .unwrap_or_default();
                    let mut quantity = pieces(&line["quantity"]);
                    if line["quantity"]["unit"] == "EA" {
                        quantity = format!("{quantity} {unit}");
                    }
                    format!("{quantity} {sku} {name}").trim_end().to_owned()
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let date = text(&order["expected_date"]).unwrap_or_default();
        let (total, summe) = (
            amount::of_value(&order["total"], Language::English),
            amount::of_value(&order["total"], Language::German),
        );
        run.say(
            format!(
                "Proposed purchase order from {who}: {}, total {total}, expected {date}.",
                lines("pcs")
            ),
            format!(
                "Vorgeschlagene Bestellung bei {who}: {}, Summe {summe}, erwartet am {}.",
                lines("Stück"),
                de_date(date)
            ),
        );
    }
    let unresolved = proposal["unresolved"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !unresolved.is_empty() {
        let (mut english, mut german) = (Vec::new(), Vec::new());
        for row in &unresolved {
            let sku = text(&row["sku"]).unwrap_or_default();
            let (why, warum) = reason(text(&row["reason"]).unwrap_or_default());
            english.push(format!("{sku} ({why})"));
            german.push(format!("{sku} ({warum})"));
        }
        run.say(
            format!(
                "Not proposed, buy by hand or complete the article: {}.",
                english.join(", ")
            ),
            format!(
                "Nicht vorgeschlagen, bitte von Hand bestellen oder den Artikel ergänzen: {}.",
                german.join(", ")
            ),
        );
    }
    if proposal["complete"] == json!(false) {
        run.say(
            "There are more articles with a minimum stock that were not checked yet.".to_owned(),
            "Es gibt weitere Artikel mit Mindestbestand, die noch nicht geprüft wurden.".to_owned(),
        );
    }
    !orders.is_empty()
}

/// Answers "What do I need to reorder?" without a proposal.
pub(super) async fn answer_reorder(run: &mut Run<'_>) -> Result<(), StatusCode> {
    let (outcome, proposal) = run.primary(Tool::ReorderProposal, json!({})).await?;
    if outcome != Outcome::Found {
        run.say(
            "The reorder proposal cannot be read right now.".to_owned(),
            "Der Bestellvorschlag lässt sich gerade nicht lesen.".to_owned(),
        );
        return Ok(());
    }
    if say_proposal(run, &proposal, true) {
        run.say(
            "Say \"Order what needs reordering\" to draft these purchase orders. Asking ordered nothing.".to_owned(),
            "Sag \"Bestelle nach, was nachbestellt werden muss\", um diese Bestellungen als Entwurf anzulegen. Die Frage hat nichts bestellt.".to_owned(),
        );
    }
    Ok(())
}

/// Prepares saving the current reorder proposal as draft purchase orders for stock.
pub(super) async fn prepare_reorder(run: &mut Run<'_>) -> Result<(), StatusCode> {
    let (outcome, proposal) = run.read(Tool::ReorderProposal, json!({})).await?;
    if outcome != Outcome::Found {
        run.say(
            "The reorder proposal cannot be read right now.".to_owned(),
            "Der Bestellvorschlag lässt sich gerade nicht lesen.".to_owned(),
        );
        return Ok(());
    }
    if !say_proposal(run, &proposal, false) {
        return Ok(());
    }
    run.say(
        "Confirming saves these purchase orders as drafts; nothing goes to a supplier until each is issued. If what is on order changes first, nothing is saved.".to_owned(),
        "Bestätigen legt diese Bestellungen als Entwürfe an; an Lieferanten geht nichts, bevor sie freigegeben sind. Ändert sich vorher, was bestellt ist, wird nichts angelegt.".to_owned(),
    );
    run.prepared = Some(Prepared {
        kind: Kind::ReorderPurchaseOrders,
        path: "/v1/procurement/reorder-purchase-orders".to_owned(),
        body: json!({"command_id": Uuid::new_v4()}),
        summary: String::new(),
        details: json!({
            "articles": proposal["articles"],
            "purchase_orders": proposal["purchase_orders"],
            "unresolved": proposal["unresolved"],
        }),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reorder_sentences_are_recognized_exactly() {
        assert_eq!(
            reorder_question("what do i need to reorder"),
            Some(Language::English)
        );
        assert_eq!(
            reorder_question("was muss ich nachbestellen"),
            Some(Language::German)
        );
        assert_eq!(reorder_question("what do i need to reorder today"), None);
        assert_eq!(
            reorder_command("order what needs reordering"),
            Some(Language::English)
        );
        assert_eq!(
            reorder_command("bestelle nach, was nachbestellt werden muss"),
            Some(Language::German)
        );
        for german in [
            "bestelle alles nach, was unter dem mindestbestand liegt",
            "bestell bitte alle artikel nach, die unter mindestbestand sind",
        ] {
            assert_eq!(reorder_command(german), Some(Language::German), "{german}");
        }
        assert_eq!(
            reorder_command("reorder everything below its minimum stock"),
            Some(Language::English)
        );
        for other in [
            "bestelle 5 motoren nach, die unter mindestbestand sind",
            "what is below its minimum stock",
            "bestelle alles",
        ] {
            assert_eq!(reorder_command(other), None, "{other}");
        }
        assert_eq!(reorder_command("what do i need to reorder"), None);
    }
}
