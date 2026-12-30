//! Whether a Sales order is blocked or at risk, its reasons and the next step, in the words of
//! the order board (Sales' `record-stage-v1`). The assistant never derives this itself, so its
//! answer and the order file cannot disagree.
use super::process::{Run, de_date, text};
use crate::workspace::owner::{Owner, Owners};
use axum::http::{HeaderValue, StatusCode};
use nabs_assistant_tools::{Column, ColumnType, Spec, Table};
use nabs_identity::Scope;
use serde_json::{Map, Value, json};

/// A parameter of a reason or step, dates as people in Germany write them for German.
fn param<'a>(title: &'a Value, name: &str) -> &'a str {
    text(&title["params"][name]).unwrap_or("?")
}

fn de(value: &str) -> String {
    de_date(value)
}

/// The reason in German; the owner's English text otherwise.
fn reason(title: &Value) -> Option<(String, String)> {
    let english = text(&title["text"])?.to_owned();
    let p = |name| param(title, name);
    let german = match text(&title["key"])? {
        "sales-order.reason.missing-parts" => match p("parts") {
            // Counted are articles, not pieces; the next step says how many pieces.
            "1" => "1 Artikel ist weder am Lager noch bestellt".to_owned(),
            parts => format!("{parts} verschiedene Artikel sind weder am Lager noch bestellt"),
        },
        "sales-order.reason.supply-after-due" => format!(
            "Bestellung {} wird erst am {} erwartet{}, nach dem gewünschten Liefertermin {}",
            p("purchase_order"),
            de(p("supply_date")),
            if p("date_basis") == "expected" {
                " (vom Lieferanten nicht bestätigt)"
            } else {
                ""
            },
            de(p("due_date"))
        ),
        "sales-order.reason.draft-after-due" => format!(
            "Eine Bestellung ist noch ein Entwurf und nicht verschickt, einen Termin des Lieferanten gibt es nicht; der Entwurf rechnet mit dem {}, nach dem gewünschten Liefertermin {}",
            de(p("supply_date")),
            de(p("due_date"))
        ),
        "sales-order.reason.purchase-overdue" => format!(
            "Bestellung {} ist seit {} überfällig",
            p("purchase_order"),
            de(p("supply_date"))
        ),
        "sales-order.reason.assembly-after-due"
            if text(&title["params"]["own_build"]).is_some() =>
        {
            format!(
                "Montageauftrag {} wird voraussichtlich erst am {} fertig, nach dem gewünschten Liefertermin {}: {} ist Eigenfertigung, Termin offen",
                p("assembly_order"),
                de(p("ready_date")),
                de(p("due_date")),
                p("part")
            )
        }
        "sales-order.reason.assembly-after-due" => format!(
            "Montageauftrag {} ist erst am {} fertig, nach dem gewünschten Liefertermin {}",
            p("assembly_order"),
            de(p("ready_date")),
            de(p("due_date"))
        ),
        "sales-order.reason.work-after-due" => format!(
            "Die Arbeitsschritte enden erst am {}, zu spät für den Liefertermin {}",
            de(p("ready_date")),
            de(p("due_date"))
        ),
        "sales-order.reason.late" => {
            format!("Der Liefertermin {} ist verstrichen", de(p("due_date")))
        }
        "sales-order.reason.invoice-overdue" => format!(
            "Rechnung {} ist seit {} überfällig",
            p("invoice"),
            de(p("due_date"))
        ),
        _ => english.clone(),
    };
    Some((english, german))
}

/// The next step in German; the owner's English text otherwise.
fn next(step: &Value) -> Option<(String, String)> {
    let english = text(&step["text"])?.to_owned();
    let p = |name| param(step, name);
    let german = match text(&step["key"])? {
        "sales-order.next.confirm" => "den Auftrag bestätigen".to_owned(),
        "sales-order.next.order-part" => format!(
            "{} Stück {} bestellen: aus dem Bestellvorschlag die Bestellung anlegen",
            p("missing"),
            p("sku")
        ),
        "sales-order.next.assemble-part" => format!(
            "den Montageauftrag für {} Stück {} anlegen",
            p("missing"),
            p("sku")
        ),
        "sales-order.next.build-part" => format!(
            "{} Stück {} bauen; dieses Teil fertigt ihr selbst",
            p("missing"),
            p("sku")
        ),
        "sales-order.next.set-supplier" => format!(
            "bevorzugten Lieferanten und Einkaufspreis von {} festlegen; der Bestellvorschlag kann die {} fehlenden noch nicht bestellen",
            p("sku"),
            p("missing")
        ),
        "sales-order.next.ask-buyer" => {
            "die fehlenden Teile kann jemand aus dem Einkauf bestellen".to_owned()
        }
        "sales-order.next.issue-purchase-order" => {
            format!("den Bestellentwurf an {} senden", p("supplier"))
        }
        "sales-order.next.expedite-purchase-order" => format!(
            "{} bitten, {} bis {} statt am {} zu liefern, oder mit dem Kunden einen späteren Liefertermin vereinbaren",
            p("supplier"),
            p("purchase_order"),
            de(p("due_date")),
            de(p("supply_date"))
        ),
        "sales-order.next.propose-new-date" => {
            format!(
                "dem Kunden den {} als neuen Liefertermin vorschlagen",
                de(p("ready_date"))
            )
        }
        "sales-order.next.propose-date" => format!(
            "dem Kunden den {} als neuen Liefertermin vorschlagen oder {} bitten, {} früher zu liefern",
            de(p("ready_date")),
            p("supplier"),
            p("part")
        ),
        "sales-order.next.chase-purchase-order" => format!(
            "bei {} nachfragen, wann {} kommt; fällig war der {}",
            p("supplier"),
            p("purchase_order"),
            de(p("supply_date"))
        ),
        "sales-order.next.ship-late" => format!(
            "jetzt liefern; der Liefertermin {} ist verstrichen",
            de(p("due_date"))
        ),
        "sales-order.next.agree-date" => format!(
            "mit dem Kunden einen neuen Liefertermin vereinbaren; der {} ist verstrichen",
            de(p("due_date"))
        ),
        "sales-order.next.remind-invoice" => format!(
            "den Kunden an Rechnung {} erinnern, fällig am {}",
            p("invoice"),
            de(p("due_date"))
        ),
        "sales-order.next.await-goods" => format!(
            "auf {} von {} warten, erwartet am {}",
            p("purchase_order"),
            p("supplier"),
            de(p("supply_date"))
        ),
        "sales-order.next.do-service" => format!(
            "die Leistung {} erbringen und als erledigt melden",
            p("service")
        ),
        "sales-order.next.advance-work" => format!(
            "die Arbeit vorziehen oder mit dem Kunden einen späteren Termin als den {} vereinbaren",
            de(p("due_date"))
        ),
        "sales-order.next.finish-work" => "fertigen und die fertigen Stücke melden".to_owned(),
        "sales-order.next.ship" => "liefern; alle Teile sind da".to_owned(),
        "sales-order.next.invoice" => "die gelieferte Ware in Rechnung stellen".to_owned(),
        "sales-order.next.await-payment" => "auf die Zahlung des Kunden warten".to_owned(),
        _ => english.clone(),
    };
    // The step names one article; counted are the others, not their pieces.
    let german = match p("more_parts") {
        "0" | "?" => german,
        "1" => format!("{german}; außerdem fehlt 1 weiterer Artikel"),
        more => format!("{german}; außerdem fehlen {more} weitere Artikel"),
    };
    Some((english, german))
}

pub(super) const UNCHECKED: &str = "unchecked";

/// How the order stands; no warning is no all-clear when nobody could look at its parts.
pub(super) fn severity(item: &Value) -> Option<&str> {
    match text(&item["severity"]) {
        Some("ok") if item["due_unchecked"] == true => Some(UNCHECKED),
        severity => severity,
    }
}

/// "Auftrag SO-00000001 ist blockiert: …. Nächster Schritt: …."
/// Says the order's state and reasons; true when it named the next step.
pub(super) fn say(run: &mut Run<'_>, number: &str, item: &Value) -> bool {
    let (english, german) = match severity(item) {
        Some(UNCHECKED) => (
            "without a known problem, but whether its delivery date holds could not be checked",
            "ohne bekanntes Problem, aber ob der Liefertermin hält, war nicht prüfbar",
        ),
        Some("blocked") => ("blocked", "blockiert"),
        Some("at_risk") => ("at risk", "gefährdet"),
        Some("ok") => ("on track", "im Plan"),
        _ => return false,
    };
    let reasons: Vec<(String, String)> = item["reasons"]
        .as_array()
        .into_iter()
        .flatten()
        // Already said with the state.
        .filter(|title| text(&title["key"]) != Some("sales-order.reason.date-unchecked"))
        .filter_map(reason)
        .collect();
    if reasons.is_empty() {
        run.say(
            format!("The order file shows it {english}."),
            format!("Laut Auftragsakte ist er {german}."),
        );
    } else {
        let (en, de): (Vec<_>, Vec<_>) = reasons.into_iter().unzip();
        run.say(
            format!(
                "The order file shows {number} {english}: {}.",
                en.join("; ")
            ),
            format!(
                "Laut Auftragsakte ist {number} {german}: {}.",
                de.join("; ")
            ),
        );
    }
    let Some((english, german)) = next(&item["next_step"]) else {
        return false;
    };
    run.say(
        format!("Next step: {english}."),
        format!("Nächster Schritt: {german}."),
    );
    true
}

pub(super) const AT_RISK: &str = "orders_at_risk";

pub(super) fn at_risk_spec() -> Spec {
    Spec {
        name: AT_RISK.into(),
        description: "Orders at risk or blocked (gefährdete oder blockierte Aufträge) with the \
                      reason and the next step: missing parts, late supply, a missed delivery \
                      date, or delivered with an overdue invoice. Also for where are the problems (wo brennt es, wo klemmt es)."
            .into(),
        permission: "sales.order.read".into(),
        kind: "order".into(),
        parameters: Vec::new(),
        columns: vec![
            Column::new("order_number", "Order", ColumnType::Text),
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("status", "Status", ColumnType::Text),
            Column::new("delivery_date", "Delivery date", ColumnType::Date),
            Column::new("reason", "Reason", ColumnType::Text),
            Column::new("next_step", "Next step", ColumnType::Text),
        ],
    }
}

/// Blocked orders first, then the earliest delivery date, as the order board says it.
pub(super) async fn at_risk(
    spec: &Spec,
    arguments: Map<String, Value>,
    scope: Scope,
    owners: &Owners,
    bearer: &HeaderValue,
) -> Result<Table, StatusCode> {
    let path = "/v1/sales/board/sales-order?open_step=true";
    let board = owners.list(Owner::Sales, path, scope, bearer).await?;
    let cards = board["items"].as_array();
    let mut cards: Vec<&Value> = cards
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .iter()
        .filter(|card| matches!(text(&card["severity"]), Some("blocked" | "at_risk")))
        .collect();
    // The board lists by delivery date.
    cards.sort_by_key(|card| text(&card["severity"]) != Some("blocked"));
    // "None" is only true when every order and every owner was asked.
    let unasked = board["incomplete"]
        .as_array()
        .is_none_or(|owners| owners.iter().any(|owner| owner != "sales-invoice"));
    if cards.is_empty() && (unasked || board["truncated"] != false) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let total = cards.len() as u64;
    let rows = cards
        .into_iter()
        .take(50)
        .map(|card| {
            let mut row = Map::new();
            let mut add = |key: &str, value: &Value| {
                if !value.is_null() {
                    row.insert(key.into(), value.clone());
                }
            };
            add("order_number", &card["record"]["number"]);
            add("customer", &card["title"]);
            add("status", &card["severity"]);
            // Delivered, with only money open: its delivery date holds nothing up any more.
            if matches!(text(&card["stage"]), Some("invoicing" | "payment")) {
                add("delivered", &json!(true));
            } else {
                add("delivery_date", &card["due"]);
            }
            add("reason", &card["reasons"][0]["text"]);
            add("next_step", &card["next_step"]["text"]);
            // The facts behind both sentences, for the answer in German.
            add("reason_facts", &card["reasons"][0]);
            add("next_step_facts", &card["next_step"]);
            row
        })
        .collect();
    Ok(Table::new(spec, arguments, rows, total))
}

/// The rows as a person reads them in this language.
pub(super) fn present(rows: &mut [Map<String, Value>], german: bool) {
    for row in rows {
        let reason = row.remove("reason_facts").and_then(|title| reason(&title));
        let next = row.remove("next_step_facts").and_then(|step| next(&step));
        for (key, said) in [("reason", reason), ("next_step", next)] {
            if let Some((_, said)) = said.filter(|_| german) {
                row.insert(key.into(), said.into());
            }
        }
        if row.remove("delivered").is_some()
            && let Some(reason) = row.get("reason").and_then(Value::as_str)
        {
            let all = if german {
                "Alles ist geliefert"
            } else {
                "Everything is delivered"
            };
            row.insert("reason".into(), format!("{all}. {reason}").into());
        }
        let status = match (row.get("status").and_then(Value::as_str), german) {
            (Some("blocked"), true) => "blockiert",
            (Some("at_risk"), true) => "gefährdet",
            (Some("at_risk"), false) => "at risk",
            _ => continue,
        };
        row.insert("status".into(), json!(status));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reasons_and_steps_read_in_german_with_their_numbers() {
        let missing = json!({"key": "sales-order.reason.missing-parts", "params": {"parts": "1"}, "text": "1 article is neither in stock nor ordered"});
        assert_eq!(
            reason(&missing).unwrap().1,
            "1 Artikel ist weder am Lager noch bestellt"
        );
        let step = json!({"key": "sales-order.next.order-part", "params": {"sku": "MCH-1007", "missing": "1", "more_parts": "0"}, "text": "Order 1 x MCH-1007"});
        assert_eq!(
            next(&step).unwrap().1,
            "1 Stück MCH-1007 bestellen: aus dem Bestellvorschlag die Bestellung anlegen"
        );
        let supplier = json!({"key": "sales-order.next.set-supplier", "params": {"sku": "BG-4002", "missing": "4", "more_parts": "3"}, "text": "Set the supplier"});
        assert_eq!(
            next(&supplier).unwrap().1,
            "bevorzugten Lieferanten und Einkaufspreis von BG-4002 festlegen; der Bestellvorschlag kann die 4 fehlenden noch nicht bestellen; außerdem fehlen 3 weitere Artikel"
        );
        let late = json!({"key": "sales-order.reason.supply-after-due", "params": {"purchase_order": "PO-00000022", "supply_date": "2027-01-07", "due_date": "2027-01-01"}, "text": "x"});
        assert_eq!(
            reason(&late).unwrap().1,
            "Bestellung PO-00000022 wird erst am 07.01.2027 erwartet, nach dem gewünschten Liefertermin 01.01.2027"
        );
        assert!(next(&Value::Null).is_none());
        let unchecked = json!({"severity": "ok", "due_unchecked": true});
        assert_eq!(severity(&unchecked), Some(UNCHECKED));
        assert_eq!(severity(&json!({"severity": "ok"})), Some("ok"));
    }
}
