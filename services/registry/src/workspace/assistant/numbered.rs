//! "INV-00000004" or a serial number and nothing more: how the invoice stands, and which
//! delivered product it is. The answer links the record.
use super::{
    Answer, Grounding, Step, Usage, amount,
    process::{INVOICES, Language, Run, de_date},
    tools::{Citation, Outcome, Tool, delivered_product},
};
use crate::workspace::owner::{Owner, Owners};
use axum::http::{HeaderValue, StatusCode};
use nabs_identity::Scope;
use serde_json::{Value, json};
use uuid::Uuid;

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

pub(super) async fn invoice(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    let (outcome, invoice) = run
        .read(Tool::InvoiceByNumber, json!({"invoice_number": number}))
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(INVOICES);
            return Ok(());
        }
        _ => {
            run.say(
                format!("There is no invoice {number} that you may see."),
                format!("Es gibt keine Rechnung {number}, die du sehen darfst."),
            );
            return Ok(());
        }
    }
    let id = text(&invoice["id"]).unwrap_or_default();
    let path = format!("/v1/sales/invoices/{id}/payments");
    let ledger = run
        .owners
        .get(Owner::Sales, &path, run.scope, run.bearer)
        .await?
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let (english, german) =
        standing(number, &ledger["item"]).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    run.say(english, german);
    Ok(())
}

/// How an invoice stands, from its balance in Sales.
fn standing(number: &str, item: &Value) -> Option<(String, String)> {
    let customer = text(&item["customer"])?;
    let issued = text(&item["issued_at"])?.get(..10)?;
    let due = text(&item["due_date"])?;
    let money = |value: &Value, language| {
        let (amount, currency) = (text(&value["amount"])?, text(&value["currency"])?);
        Some(amount::money(amount, currency, language))
    };
    let (total, summe) = (
        money(&item["total"], Language::English)?,
        money(&item["total"], Language::German)?,
    );
    let (left, offen) = (
        money(&item["remaining"], Language::English)?,
        money(&item["remaining"], Language::German)?,
    );
    let (now, stand) = match text(&item["status"])? {
        "cancelled" => ("it is cancelled".to_owned(), "sie ist storniert".to_owned()),
        "paid" => (
            "nothing is open".to_owned(),
            "es ist nichts mehr offen".to_owned(),
        ),
        "overdue" => (
            format!("{left} is open and overdue since {due}"),
            format!("{offen} sind offen und seit {} überfällig", de_date(due)),
        ),
        _ => (
            format!("{left} is open, due on {due}"),
            format!("{offen} sind offen, fällig am {}", de_date(due)),
        ),
    };
    Some((
        format!("Invoice {number} to {customer} of {issued} over {total}: {now}."),
        format!(
            "Rechnung {number} an {customer} vom {} über {summe}: {stand}.",
            de_date(issued)
        ),
    ))
}

/// The delivered product with exactly this serial number. `Err` when no product could be looked
/// for: the text is no serial number, or the person may not see products.
pub(in crate::workspace) async fn product(
    serial: &str,
    owners: &Owners,
    scope: Scope,
    bearer: &HeaderValue,
    language: Language,
) -> Result<Option<Answer>, ()> {
    let one_word = !serial.contains(char::is_whitespace);
    if !one_word || !serial.bytes().any(|b| b.is_ascii_digit()) {
        return Err(());
    }
    let value: String = form_urlencoded::byte_serialize(serial.as_bytes()).collect();
    let path = format!("/v1/inventory/instances?serial_number={value}");
    let page = owners.get(Owner::Inventory, &path, scope, bearer).await;
    let page = page.map_err(|_| ())?.ok_or(())?;
    let units = page["items"].as_array().ok_or(())?;
    let sources: Vec<Citation> = units
        .iter()
        .filter_map(|unit| {
            let id = Uuid::try_parse(text(&unit["instance_id"])?).ok()?;
            Some(delivered_product(id, text(&unit["serial_number"])?))
        })
        .collect();
    let said: Vec<String> = units
        .iter()
        .filter_map(|unit| told(unit, language))
        .collect();
    if said.is_empty() || sources.is_empty() {
        return Ok(None);
    }
    Ok(Some(Answer {
        answer: Some(said.join(" ")),
        grounding: Grounding::Verified,
        steps: vec![Step {
            step: 1,
            tool: "delivered_instances".into(),
            arguments: json!({"serial_number": serial}),
            evidence: path,
            outcome: Outcome::Found,
            data: page.clone(),
            data_truncated: false,
            sources: sources.clone(),
        }],
        sources,
        missing_permissions: Vec::new(),
        candidates: Vec::new(),
        proposal: None,
        prepared: None,
        next: None,
        read: Default::default(),
        result: None,
        customer_text: None,
        usage: Usage::default(),
    }))
}

fn told(unit: &Value, language: Language) -> Option<String> {
    let serial = text(&unit["serial_number"])?;
    let sku = text(&unit["sku"])?;
    let shipped = text(&unit["shipped_at"])?.get(..10)?;
    Some(match language {
        Language::English => {
            format!("Serial number {serial} is a delivered {sku}, shipped on {shipped}.")
        }
        Language::German => format!(
            "Die Seriennummer {serial} gehört zu einem ausgelieferten {sku}, versandt am {}.",
            de_date(shipped)
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invoice_says_what_is_open_and_since_when() {
        let eur = |amount| json!({"amount": amount, "currency": "EUR"});
        let item = |status, left| {
            json!({"customer": "Synthetic Works", "issued_at": "2026-12-06T09:00:00Z",
                "due_date": "2026-12-20", "total": eur("595.00"), "remaining": eur(left),
                "status": status})
        };
        let german = |item: Value| standing("INV-00000004", &item).unwrap().1;
        assert_eq!(
            german(item("overdue", "95.00")),
            "Rechnung INV-00000004 an Synthetic Works vom 06.12.2026 über 595,00 €: 95,00 € \
             sind offen und seit 20.12.2026 überfällig."
        );
        assert!(german(item("paid", "0.00")).ends_with("es ist nichts mehr offen."));
        assert!(german(item("cancelled", "0.00")).ends_with("sie ist storniert."));
        assert!(german(item("open", "595.00")).ends_with("fällig am 20.12.2026."));
        assert!(standing("INV-00000004", &json!({})).is_none());
    }

    #[test]
    fn a_delivered_product_is_told_by_its_serial_number() {
        let unit = json!({"serial_number": "PS-2026-0002", "sku": "MCH-1005",
            "shipped_at": "2026-12-20T09:00:00Z"});
        assert_eq!(
            told(&unit, Language::German).unwrap(),
            "Die Seriennummer PS-2026-0002 gehört zu einem ausgelieferten MCH-1005, versandt am \
             20.12.2026."
        );
    }
}
