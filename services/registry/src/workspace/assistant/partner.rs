//! "Was ist mit Kunde K-10002 los?", "Wie zuverlässig liefert L-20001?": the assistant answers
//! from the same partner file the workspace serves (`GET /v1/workspace/partners/{id}/file`),
//! read with the caller's own token. Parts the caller may not read are said to be left out.
use super::{amount, process::de_date};
use crate::workspace::{
    owner::{Owner, Owners},
    partner_file::{self, Parts},
};
use axum::http::{HeaderValue, StatusCode};
use nabs_assistant_tools::{Column, ColumnType, Param, ParamType, Spec, Table};
use nabs_identity::Scope;
use nabs_record_file::{Entry, Severity};
use serde_json::{Map, Value, json};

pub(super) const TOOL: &str = "partner_file";
/// The latest notes an answer is made from.
const NOTES: usize = 10;

pub(super) fn spec() -> Spec {
    Spec {
        name: TOOL.into(),
        description: "What is going on with one customer or supplier right now and what to do: \
                      revenue, open orders and quotations, what the customer still owes (open_items: \
                      count, amount and overdue), open and overdue purchase \
                      orders, delivery reliability, the exceptions with their next step, and the latest \
                      notes (what was said, when and by whom)."
            .into(),
        permission: partner_file::READ.into(),
        kind: TOOL.into(),
        parameters: vec![
            Param::new(
                "partner",
                ParamType::Text,
                "The customer's or supplier's code, e.g. K-10002, or name",
            )
            .required()
            .maximum(120),
        ],
        columns: vec![
            Column::new("fact", "Fact", ColumnType::Text),
            Column::new("label", "What", ColumnType::Text),
            Column::new("year", "Year", ColumnType::Number),
            Column::new("count", "Count", ColumnType::Number),
            Column::new("of", "Of", ColumnType::Number),
            Column::new("percent", "Percent", ColumnType::Number),
            Column::new("amount", "Amount", ColumnType::Money),
            Column::new("outstanding", "Outstanding", ColumnType::Money),
            Column::new("overdue", "Overdue", ColumnType::Number),
            Column::new("record", "Number", ColumnType::Text),
            Column::new("due", "Due", ColumnType::Date),
            Column::new("at", "Date", ColumnType::Date),
            Column::new("next", "Next step", ColumnType::Text),
            Column::new("key", "Key", ColumnType::Text),
        ],
    }
}

fn row(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(cells) => cells.into_iter().filter(|(_, v)| !v.is_null()).collect(),
        _ => Map::new(),
    }
}

/// The partner file of the partner with exactly this code, or the only one with this name, as rows.
pub(super) async fn run(
    spec: &Spec,
    arguments: Map<String, Value>,
    scope: Scope,
    owners: &Owners,
    bearer: &HeaderValue,
) -> Result<Table, StatusCode> {
    let code = arguments
        .get("partner")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_uppercase();
    let query: String = form_urlencoded::byte_serialize(code.as_bytes()).collect();
    let page = owners
        .get(
            Owner::MasterData,
            &format!("/v1/partners?query={query}&limit=10"),
            scope,
            bearer,
        )
        .await?
        .unwrap_or_default();
    let items = page.get("items").and_then(Value::as_array);
    let found = items
        .into_iter()
        .flatten()
        .find(|item| {
            item.get("code")
                .and_then(Value::as_str)
                .is_some_and(|known| known.eq_ignore_ascii_case(&code))
        })
        .or_else(|| items.filter(|items| items.len() == 1)?.first())
        .and_then(|item| item.get("id")?.as_str()?.parse().ok());
    let Some(partner_id) = found else {
        return Ok(Table::new(spec, arguments, Vec::new(), 0));
    };
    let today = nabs_company_day::today();
    let (partner, parts) = partner_file::collect(owners, scope, bearer, partner_id, today).await?;
    let mut rows = vec![row(json!({
        "fact": "partner",
        "label": format!("{} {}", partner.code, partner.name),
        "key": partner.roles.join(","),
    }))];
    rows.extend(rows_of(&parts));
    let total = rows.len() as u64;
    Ok(Table::new(spec, arguments, rows, total))
}

fn rows_of(parts: &Parts) -> Vec<Map<String, Value>> {
    let mut rows = Vec::new();
    for figure in &parts.figures {
        rows.push(row(json!({
            "fact": figure.key,
            "year": figure.year,
            "count": figure.count,
            "of": figure.of,
            "percent": figure.percent,
            "amount": figure.amounts.first(),
            "outstanding": figure.outstanding.first(),
            "overdue": figure.overdue,
        })));
    }
    for exception in &parts.exceptions {
        let record = if exception.record.kind == "mail" {
            exception.title.params.get("subject").cloned()
        } else {
            exception.record.number.clone()
        };
        rows.push(row(json!({
            "fact": if exception.severity == Severity::Problem { "problem" } else { "warning" },
            "label": exception.title.text,
            "record": record,
            "due": exception.due,
            "next": exception.next.as_ref().map(|next| next.text.clone()),
            "key": exception.title.key,
            // The facts of the exception, for the answer in German.
            "params": exception.title.params,
        })));
    }
    let mut notes: Vec<&Entry> = (parts.entries.iter())
        .filter(|entry| entry.record.kind == "partner-note")
        .collect();
    notes.sort_by(|a, b| b.at.cmp(&a.at));
    for note in notes.into_iter().take(NOTES) {
        rows.push(row(json!({
            "fact": "note",
            "label": note.title.params.get("text"),
            "at": note.at.get(..10),
            "due": note.title.params.get("remind_on"),
            "record": note.actor.as_ref().and_then(|actor| actor.name.clone()),
        })));
    }
    for omitted in &parts.omitted {
        rows.push(row(json!({
            "fact": "omitted",
            "label": omitted.text,
            "key": omitted.section,
        })));
    }
    rows
}

// --- Questions ----------------------------------------------------------------------------

/// A partner code as people type it: letters, digits and dashes, with at least one digit.
fn code(word: &str) -> Option<String> {
    (1..=32)
        .contains(&word.len())
        .then_some(word)
        .filter(|word| {
            word.bytes().any(|b| b.is_ascii_digit())
                && word.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .map(str::to_uppercase)
}

const FILE: [(&str, &str, bool); 15] = [
    ("was ist mit kunde ", " los", false),
    ("was ist mit lieferant ", " los", false),
    ("was ist mit ", " los", false),
    ("was ist los mit kunde ", "", false),
    ("was ist los mit lieferant ", "", false),
    ("was ist los mit ", "", false),
    ("wie steht es um kunde ", "", false),
    ("wie steht es um lieferant ", "", false),
    ("kundenakte ", "", false),
    ("lieferantenakte ", "", false),
    ("what's going on with customer ", "", true),
    ("what's going on with supplier ", "", true),
    ("what is going on with customer ", "", true),
    ("what is going on with supplier ", "", true),
    ("what is going on with ", "", true),
];

const RELIABILITY: [(&str, &str, bool); 8] = [
    ("wie zuverlässig liefert lieferant ", "", false),
    ("wie zuverlässig liefert ", "", false),
    ("wie zuverlässig ist lieferant ", "", false),
    ("wie zuverlässig ist ", "", false),
    ("liefertreue von ", "", false),
    ("liefertreue ", "", false),
    ("how reliable is supplier ", "", true),
    ("how reliable is ", "", true),
];

/// `(code, reliability, english)` of a question about one partner, from lower-case text
/// without the final punctuation.
pub(super) fn recognize(text: &str) -> Option<(String, bool, bool)> {
    for (shapes, reliability) in [(&FILE[..], false), (&RELIABILITY[..], true)] {
        for (prefix, suffix, english) in shapes {
            if let Some(middle) = text
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_suffix(suffix))
                && let Some(code) = code(middle.trim())
            {
                return Some((code, reliability, *english));
            }
        }
    }
    None
}

fn cell<'a>(row: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    row.get(key)
}

fn number(row: &Map<String, Value>, key: &str) -> u64 {
    cell(row, key).and_then(Value::as_u64).unwrap_or(0)
}

fn sum(row: &Map<String, Value>, english: bool) -> Option<String> {
    let language = if english {
        super::process::Language::English
    } else {
        super::process::Language::German
    };
    cell(row, "amount").map(|value| amount::of_value(value, language))
}

fn date(value: Option<&Value>, english: bool) -> String {
    let text = value.and_then(Value::as_str).unwrap_or("?");
    if english {
        text.to_owned()
    } else {
        de_date(text)
    }
}

fn pick(english: bool, en: String, de: String) -> String {
    if english { en } else { de }
}

/// What the person needs to hear, from the partner file rows.
pub(super) fn answer(table: &Table, code: &str, reliability: bool, english: bool) -> String {
    let Some(partner) = table.rows.iter().find(|row| row["fact"] == "partner") else {
        return pick(
            english,
            format!("There is no customer or supplier {code} that you may see."),
            format!("Es gibt keinen Kunden oder Lieferanten {code}, den du sehen darfst."),
        );
    };
    let name = cell(partner, "label")
        .and_then(Value::as_str)
        .unwrap_or(code);
    let mut sentences: Vec<String> = Vec::new();
    let mut say = |en: String, de: String| sentences.push(pick(english, en, de));
    let by = |fact: &'static str| table.rows.iter().filter(move |row| row["fact"] == fact);
    if reliability {
        match by("delivery_reliability").next() {
            Some(row) if number(row, "of") > 0 => {
                let (on_time, of, percent) = (
                    number(row, "count"),
                    number(row, "of"),
                    number(row, "percent"),
                );
                say(
                    format!(
                        "{name} delivered {on_time} of the last {of} purchase orders on time ({percent} %)."
                    ),
                    format!(
                        "{name} hat {on_time} der letzten {of} Bestellungen pünktlich geliefert ({percent} %)."
                    ),
                );
            }
            Some(_) => say(
                format!("{name} has not delivered a purchase order completely yet."),
                format!("{name} hat noch keine Bestellung vollständig geliefert."),
            ),
            None => {}
        }
        if let Some(row) = by("open_purchase_orders").next() {
            let overdue = number(row, "overdue");
            if overdue == 1 {
                say(
                    "1 open purchase order is overdue.".to_owned(),
                    "1 offene Bestellung ist überfällig.".to_owned(),
                );
            } else if overdue > 1 {
                say(
                    format!("{overdue} open purchase orders are overdue."),
                    format!("{overdue} offene Bestellungen sind überfällig."),
                );
            }
        }
    } else {
        say(format!("{name}:"), format!("{name}:"));
        let revenue: Vec<&Map<String, Value>> = by("revenue").collect();
        if let [current, previous] = revenue.as_slice() {
            let year = |row: &Map<String, Value>| number(row, "year");
            let money = |row: &Map<String, Value>| {
                sum(row, english)
                    .unwrap_or_else(|| pick(english, "nothing".into(), "nichts".into()))
            };
            say(
                format!(
                    "Revenue {} {} ({}: {}).",
                    year(current),
                    money(current),
                    year(previous),
                    money(previous)
                ),
                format!(
                    "Umsatz {} {} ({}: {}).",
                    year(current),
                    money(current),
                    year(previous),
                    money(previous)
                ),
            );
        }
        let counted = [
            (
                "open_orders",
                ["open order", "open orders"],
                ["offener Auftrag", "offene Aufträge"],
            ),
            (
                "open_quotations",
                ["open quotation", "open quotations"],
                ["offenes Angebot", "offene Angebote"],
            ),
            (
                "open_items",
                ["open item", "open items"],
                ["offener Posten", "offene Posten"],
            ),
            (
                "open_purchase_orders",
                ["open purchase order", "open purchase orders"],
                ["offene Bestellung", "offene Bestellungen"],
            ),
            (
                "open_supplier_invoices",
                ["open supplier invoice", "open supplier invoices"],
                ["offene Lieferantenrechnung", "offene Lieferantenrechnungen"],
            ),
        ];
        for (fact, en, de) in counted {
            let Some(row) = by(fact).next() else {
                continue;
            };
            let count = number(row, "count");
            let (en, de) = if count == 1 {
                (en[0], de[0])
            } else {
                (en[1], de[1])
            };
            let worth = sum(row, english)
                .map(|value| pick(english, format!(" worth {value}"), format!(" über {value}")))
                .unwrap_or_default();
            // Partly received purchase orders: what is still to come.
            let language = if english {
                super::process::Language::English
            } else {
                super::process::Language::German
            };
            let rest = cell(row, "outstanding")
                .filter(|rest| cell(row, "amount") != Some(*rest))
                .map(|rest| amount::of_value(rest, language))
                .map(|rest| {
                    pick(
                        english,
                        format!(" ({rest} still to come)"),
                        format!(" (davon noch ausstehend {rest})"),
                    )
                })
                .unwrap_or_default();
            let overdue = number(row, "overdue");
            let late = if overdue > 0 {
                pick(
                    english,
                    format!(", {overdue} overdue"),
                    format!(", davon {overdue} überfällig"),
                )
            } else {
                String::new()
            };
            say(
                format!("{count} {en}{worth}{rest}{late}."),
                format!("{count} {de}{worth}{rest}{late}."),
            );
        }
        if let Some(row) = by("delivery_reliability")
            .next()
            .filter(|row| number(row, "of") > 0)
        {
            let (on_time, of, percent) = (
                number(row, "count"),
                number(row, "of"),
                number(row, "percent"),
            );
            say(
                format!("Delivered on time: {on_time} of {of} ({percent} %)."),
                format!("Pünktlich geliefert: {on_time} von {of} ({percent} %)."),
            );
        }
    }
    let exceptions: Vec<&Map<String, Value>> = table
        .rows
        .iter()
        .filter(|row| row["fact"] == "problem" || row["fact"] == "warning")
        .filter(|row| {
            !reliability
                || cell(row, "key").and_then(Value::as_str) == Some("partner-file.purchase-overdue")
        })
        .collect();
    if exceptions.is_empty() {
        if !reliability {
            say(
                "Nothing needs you right now.".into(),
                "Gerade ist nichts zu tun.".into(),
            );
        }
    } else {
        let items: Vec<String> = exceptions
            .iter()
            .map(|row| exception(row, english))
            .collect();
        say(
            format!("To do: {}.", items.join("; ")),
            format!("Zu tun: {}.", items.join("; ")),
        );
    }
    let left_out: Vec<&str> = by("omitted")
        .filter_map(|row| cell(row, "key")?.as_str())
        .collect();
    if !left_out.is_empty() {
        let names: Vec<&str> = left_out
            .iter()
            .map(|section| section_name(section, english))
            .collect();
        say(
            format!(
                "Left out because they cannot be read: {}.",
                names.join(", ")
            ),
            format!(
                "Nicht enthalten, weil du sie nicht lesen kannst oder sie gerade nicht erreichbar sind: {}.",
                names.join(", ")
            ),
        );
    }
    sentences.join(" ")
}

fn section_name(section: &str, english: bool) -> &'static str {
    match (section, english) {
        ("orders", true) => "orders and deliveries",
        ("orders", false) => "Aufträge und Lieferungen",
        ("quotations", true) => "quotations",
        ("quotations", false) => "Angebote",
        ("invoices", true) => "invoices",
        ("invoices", false) => "Rechnungen",
        ("purchase_orders", true) => "purchase orders",
        ("purchase_orders", false) => "Bestellungen",
        ("goods_receipts", true) => "goods receipts",
        ("goods_receipts", false) => "Wareneingänge",
        ("supplier_invoices", true) => "supplier invoices",
        ("supplier_invoices", false) => "Lieferantenrechnungen",
        ("notes", true) => "notes",
        ("notes", false) => "Notizen",
        ("service_cases", true) => "service cases",
        ("service_cases", false) => "Servicefälle",
        (_, true) => "mail",
        (_, false) => "Mails",
    }
}

/// One exception with its next step, in the answer's language.
fn exception(row: &Map<String, Value>, english: bool) -> String {
    let label = cell(row, "label")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let record = cell(row, "record").and_then(Value::as_str).unwrap_or("?");
    let key = cell(row, "key").and_then(Value::as_str).unwrap_or_default();
    if english {
        // Sales words the reason for its own order, without the number.
        let order = if key.starts_with("sales-order.") {
            format!("Order {record}: ")
        } else {
            String::new()
        };
        return match cell(row, "next").and_then(Value::as_str) {
            Some(next) => format!("{order}{label} – {}", next.trim_end_matches('.')),
            None => format!("{order}{label}"),
        };
    }
    let due = date(cell(row, "due"), false);
    let param = |name: &str| {
        row.get("params")
            .and_then(|params| params.get(name))
            .and_then(Value::as_str)
            .unwrap_or("?")
    };
    match key {
        "partner-file.invoice-overdue" => {
            format!("Rechnung {record} ist seit {due} fällig – Kunden erinnern")
        }
        "partner-file.purchase-overdue" => {
            format!("Bestellung {record} war am {due} fällig – beim Lieferanten nachfragen")
        }
        "partner-file.supplier-invoice-overdue" => {
            format!("Rechnung {record} war am {due} zu zahlen – bezahlen")
        }
        "partner-file.supplier-invoice-deviation" => {
            format!("Rechnung {record} passt nicht zur Bestellung – prüfen")
        }
        "partner-file.service-case" => format!(
            "Servicefall {record} an {}: {}",
            param("serial_number"),
            param("problem")
        ),
        "partner-file.reminder" => format!("Wiedervorlage {due}: {}", param("text")),
        "partner-file.mail-unanswered" => format!("Mail „{record}“ ist noch nicht beantwortet"),
        "partner-file.purchase-delays-order" => format!(
            "Bestellung {record} kommt erst am {} statt am {}, nach dem gewünschten Liefertermin {} von Auftrag {} – früher liefern lassen oder neuen Termin mit dem Kunden abstimmen",
            de_date(param("confirmed_date")),
            de_date(param("expected_date")),
            de_date(param("due_date")),
            param("order"),
        ),
        "partner-file.purchase-delayed" => format!(
            "Bestellung {record} kommt erst am {} statt am {} – früher liefern lassen oder den Kundenauftrag prüfen",
            de_date(param("confirmed_date")),
            de_date(param("expected_date")),
        ),
        "sales-order.reason.supply-after-due" => format!(
            "Auftrag {record} ist gefährdet: Bestellung {} wird erst am {} erwartet, nach dem gewünschten Liefertermin {}",
            param("purchase_order"),
            de_date(param("supply_date")),
            de_date(param("due_date")),
        ),
        "sales-order.reason.draft-after-due" => format!(
            "Auftrag {record} ist gefährdet: Eine Bestellung ist noch ein Entwurf und nicht verschickt; der Entwurf rechnet mit dem {}, nach dem gewünschten Liefertermin {}",
            de_date(param("supply_date")),
            de_date(param("due_date")),
        ),
        _ if row["fact"] == "problem" => format!("Auftrag {record} ist blockiert"),
        _ if row.contains_key("due") => {
            format!("Auftrag {record} ist gefährdet (Liefertermin {due})")
        }
        _ => format!("Auftrag {record} ist gefährdet"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nabs_record_file::{RecordRef, Title};
    use uuid::Uuid;

    #[test]
    fn the_catalog_is_valid() {
        assert!(spec().valid());
    }

    #[test]
    fn partner_questions_are_recognized() {
        assert_eq!(
            recognize("was ist mit kunde k-10002 los"),
            Some(("K-10002".into(), false, false))
        );
        assert_eq!(
            recognize("wie zuverlässig liefert l-20001"),
            Some(("L-20001".into(), true, false))
        );
        assert_eq!(
            recognize("how reliable is supplier l-20001"),
            Some(("L-20001".into(), true, true))
        );
        assert_eq!(recognize("was ist mit dem auftrag los"), None);
    }

    fn table(parts: &Parts) -> Table {
        let spec = spec();
        let mut rows = vec![row(
            json!({"fact": "partner", "label": "K-10002 Musterhandel"}),
        )];
        rows.extend(rows_of(parts));
        Table::new(&spec, Map::new(), rows, 0)
    }

    #[test]
    fn the_answer_names_figures_exceptions_and_what_is_left_out() {
        let mut parts = Parts::default();
        let today = time::Date::from_calendar_date(2026, time::Month::December, 20).unwrap();
        partner_file::invoices(
            &[
                json!({"invoice_id": Uuid::from_u128(1).to_string(), "invoice_number": "RE-00000001",
                     "issued_at": "2026-11-01T10:00:00Z", "due_date": "2026-12-01",
                     "net": {"amount": "1000.00", "currency": "EUR"},
                     "total": {"amount": "1190.00", "currency": "EUR"},
                     "remaining": {"amount": "1190.00", "currency": "EUR"}, "status": "overdue"}),
            ],
            today,
            &mut parts,
        );
        parts.exceptions.push(partner_file::Exception {
            severity: Severity::Warning,
            record: RecordRef::new("sales-order", Uuid::from_u128(2), Some("SO-00000002")),
            title: Title {
                key: "sales-order.reason.late".into(),
                params: Default::default(),
                text: "Delivery date has passed".into(),
            },
            next: None,
            due: Some("2026-12-10".into()),
        });
        let mut denied = Parts::default();
        denied.omitted.push(partner_file::Omitted {
            section: "quotations",
            reason: partner_file::Reason::Denied,
            text: String::new(),
        });
        parts.omitted = denied.omitted;
        let text = answer(&table(&parts), "K-10002", false, false);
        assert_eq!(
            text,
            "K-10002 Musterhandel: Umsatz 2026 1.000,00 € (2025: nichts). \
             1 offener Posten über 1.190,00 €, davon 1 überfällig. \
             Zu tun: Rechnung RE-00000001 ist seit 01.12.2026 fällig – Kunden erinnern; \
             Auftrag SO-00000002 ist gefährdet (Liefertermin 10.12.2026). \
             Nicht enthalten, weil du sie nicht lesen kannst oder sie gerade nicht erreichbar sind: Angebote."
        );
        let text = answer(&table(&parts), "K-10002", false, true);
        assert!(
            text.contains("; Order SO-00000002: Delivery date has passed."),
            "{text}"
        );
    }

    #[test]
    fn the_answer_names_the_date_risk_of_an_order_and_a_delayed_purchase() {
        let mut parts = Parts::default();
        let reason = |key: &str, params: &[(&str, &str)]| Title {
            key: key.into(),
            params: params
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            text: "x".into(),
        };
        parts.exceptions.push(partner_file::Exception {
            severity: Severity::Warning,
            record: RecordRef::new("sales-order", Uuid::from_u128(2), Some("SO-00000015")),
            title: reason(
                "sales-order.reason.supply-after-due",
                &[
                    ("purchase_order", "PO-00000030"),
                    ("supply_date", "2027-02-18"),
                    ("due_date", "2027-02-15"),
                ],
            ),
            next: None,
            due: Some("2027-02-15".into()),
        });
        parts.exceptions.push(partner_file::Exception {
            severity: Severity::Problem,
            record: RecordRef::new("service-case", Uuid::from_u128(3), Some("SF-00000002")),
            title: reason(
                "partner-file.service-case",
                &[
                    ("serial_number", "PK-2026-0007"),
                    ("problem", "Förderband bleibt stehen"),
                ],
            ),
            next: None,
            due: None,
        });
        let text = answer(&table(&parts), "K-10001", false, false);
        assert!(
            text.contains("Servicefall SF-00000002 an PK-2026-0007: Förderband bleibt stehen"),
            "{text}"
        );
        assert!(
            text.contains(
                "Auftrag SO-00000015 ist gefährdet: Bestellung PO-00000030 wird erst am 18.02.2027 erwartet, nach dem gewünschten Liefertermin 15.02.2027"
            ),
            "{text}"
        );
    }

    #[test]
    fn reliability_answers_with_the_share_on_time() {
        let mut parts = Parts::default();
        let today = time::Date::from_calendar_date(2026, time::Month::December, 20).unwrap();
        partner_file::reliability(&[], today, &mut parts);
        let text = answer(&table(&parts), "L-20001", true, false);
        assert_eq!(
            text,
            "K-10002 Musterhandel hat noch keine Bestellung vollständig geliefert."
        );
        assert_eq!(
            answer(
                &Table::new(&spec(), Map::new(), Vec::new(), 0),
                "L-1",
                true,
                true
            ),
            "There is no customer or supplier L-1 that you may see."
        );
    }
}
