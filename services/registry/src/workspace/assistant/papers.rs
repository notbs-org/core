//! The steps of a quotation and a purchase order after their draft: issuing them, and what the
//! customer decided. A draft has no number yet, so it is named by the ID a result gave.
use super::{
    Kind, Outcome, Prepared, Step, actions, amount,
    process::{Language, Run, de_date, part, quantity, text},
};
use crate::workspace::owner::Owner;
use axum::http::StatusCode;
use nabs_values::Money;
use serde_json::{Value, json};
use time::{Date, Month, OffsetDateTime};
use uuid::Uuid;

/// A quotation or purchase order as a person or an earlier result names it.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Paper {
    Number(String),
    /// A draft, or any other by its ID.
    Id(Uuid),
}

impl Paper {
    pub(super) fn parse(said: &str, prefix: &str) -> Option<Self> {
        let said = said.trim();
        match Uuid::try_parse(said) {
            Ok(id) if !id.is_nil() => Some(Self::Id(id)),
            Ok(_) => None,
            Err(_) => actions::number(said, prefix).map(Self::Number),
        }
    }

    fn name(&self) -> String {
        match self {
            Self::Number(number) => number.clone(),
            Self::Id(id) => id.to_string(),
        }
    }
}

/// A day as `YYYY-MM-DD`.
pub(super) fn day(said: &str) -> Option<Date> {
    let mut parts = said.trim().split('-');
    let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || year.len() != 4 {
        return None;
    }
    let month = Month::try_from(month.parse::<u8>().ok()?).ok()?;
    Date::from_calendar_date(year.parse().ok()?, month, day.parse().ok()?).ok()
}

/// One read of a record from its owner, noted as a step of the answer.
pub(super) async fn get(
    run: &mut Run<'_>,
    owner: Owner,
    path: String,
    tool: &str,
) -> Result<Value, StatusCode> {
    let result = run.owners.get(owner, &path, run.scope, run.bearer).await?;
    run.steps.push(Step {
        step: u8::try_from(run.steps.len() + 1).unwrap_or(u8::MAX),
        tool: tool.into(),
        arguments: json!({}),
        evidence: path,
        outcome: if result.is_some() {
            Outcome::Found
        } else {
            Outcome::NoMatch
        },
        data: Value::Null,
        data_truncated: false,
        sources: vec![],
    });
    Ok(result.unwrap_or_default())
}

/// The record, or null when there is none for this person.
async fn read(
    run: &mut Run<'_>,
    paper: &Paper,
    owner: Owner,
    route: &str,
    number: &str,
) -> Result<Value, StatusCode> {
    match paper {
        Paper::Id(id) => get(run, owner, format!("{route}/{id}"), "read_record").await,
        Paper::Number(said) => {
            let path = format!("{route}?{number}={said}&limit=1");
            let page = get(run, owner, path, "read_record").await?;
            Ok(page["items"][0].clone())
        }
    }
}

pub(super) async fn purchase_order(
    run: &mut Run<'_>,
    paper: &Paper,
) -> Result<Option<Value>, StatusCode> {
    let route = "/v1/procurement/order-purchase-orders";
    let found = read(
        run,
        paper,
        Owner::Procurement,
        route,
        "purchase_order_number",
    )
    .await?;
    if found.is_null() {
        let name = paper.name();
        run.say(
            format!("There is no purchase order {name} that you may see."),
            format!("Es gibt keine Bestellung {name}, die du sehen darfst."),
        );
        return Ok(None);
    }
    Ok(Some(found))
}

async fn quotation(run: &mut Run<'_>, paper: &Paper) -> Result<Option<Value>, StatusCode> {
    let route = "/v1/sales/quotations";
    let found = read(run, paper, Owner::Sales, route, "quotation_number").await?;
    if found.is_null() {
        let name = paper.name();
        run.say(
            format!("There is no quotation {name} that you may see."),
            format!("Es gibt kein Angebot {name}, das du sehen darfst."),
        );
        return Ok(None);
    }
    Ok(Some(found))
}

fn id_of(value: &Value) -> Result<Uuid, StatusCode> {
    value
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

fn revision(record: &Value) -> Result<u64, StatusCode> {
    record["revision"]
        .as_u64()
        .filter(|revision| *revision > 0)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

/// Nothing where the owner withholds prices from this person.
fn shown(value: &Value, language: Language) -> Option<String> {
    text(&value["amount"])
        .zip(text(&value["currency"]))
        .and_then(|(amount, currency)| Money::parse(amount, currency).ok())
        .map(|money| amount::of(&money, language))
}

fn party(party: &Value) -> String {
    format!(
        "{} ({})",
        text(&party["name"]).unwrap_or("?"),
        text(&party["code"]).unwrap_or("?")
    )
}

/// What stands on it in one sentence: "4 pcs NM-2000 Spare = EUR 40.00; … Total EUR 40.00".
pub(super) fn listed(record: &Value, language: Language) -> String {
    let lines: Vec<String> = record["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|line| {
            let name = text(&line["name"]).unwrap_or_default();
            // A line of text has no article number.
            let what = match text(&line["sku"]).filter(|sku| !sku.is_empty()) {
                Some(_) => format!("{} {name}", part(line)),
                None => name.to_owned(),
            };
            let what = what.trim();
            let count = quantity(&line["quantity"])?;
            Some(match shown(&line["net"], language) {
                Some(net) => format!("{count} {what} = {net}"),
                None => format!("{count} {what}"),
            })
        })
        .collect();
    let Some(total) = shown(&record["total"], language) else {
        return lines.join("; ");
    };
    let note = amount::vat_note(record["prices_include_vat"] == true, language);
    let word = match language {
        Language::English => "Total",
        Language::German => "Summe",
    };
    format!("{}. {word} {total}{note}", lines.join("; "))
}

/// The facts of a quotation as the proposal shows them.
fn details(offer: &Value, id: Uuid, number: Option<&str>, revision: u64) -> Value {
    let mut quotation = json!({"id": id, "revision": revision});
    if let Some(number) = number {
        quotation["quotation_number"] = json!(number);
    }
    json!({
        "prices_include_vat": offer["prices_include_vat"] == true,
        "quotation": quotation,
        "customer": offer["customer"].get("id").map(|_| json!({
            "id": offer["customer"]["id"], "code": offer["customer"]["code"],
            "name": offer["customer"]["name"]
        })),
        "lines": offer["lines"],
        "total": offer["total"],
    })
}

/// Issue a draft: it gets its number and stays as it is from then on.
pub(super) async fn issue_quotation(
    run: &mut Run<'_>,
    paper: &Paper,
    valid_until: Date,
) -> Result<(), StatusCode> {
    if valid_until < OffsetDateTime::now_utc().date() {
        run.say(
            format!("{valid_until} is over; the quotation must be valid today at least."),
            format!(
                "Der {} ist vorbei; das Angebot muss mindestens heute noch gelten.",
                de_date(&valid_until.to_string())
            ),
        );
        return Ok(());
    }
    let Some(found) = quotation(run, paper).await? else {
        return Ok(());
    };
    let (id, revision) = (id_of(&found["id"])?, revision(&found)?);
    let number = text(&found["quotation_number"]);
    if found["calculation_only"] == true {
        run.say(
            "This is a calculation, not a quotation yet; a person takes it over into the offer first."
                .into(),
            "Das ist eine Kalkulation und noch kein Angebot; übernimm sie zuerst ins Angebot."
                .into(),
        );
        return Ok(());
    }
    // The next version of an issued quotation, or the first draft.
    let offer = if found["draft"].is_object() {
        &found["draft"]["offer"]
    } else if found["status"] == "draft" {
        &found["offer"]
    } else {
        let name = number.unwrap_or("?");
        run.say(
            format!("Quotation {name} is already issued and has no new version waiting."),
            format!("Angebot {name} ist schon ausgegeben, eine neue Fassung wartet nicht."),
        );
        return Ok(());
    };
    if !offer["customer"].is_object() || offer["lines"].as_array().is_none_or(Vec::is_empty) {
        run.say(
            "The quotation still needs a customer and at least one line before it can be issued."
                .into(),
            "Dem Angebot fehlen noch Kunde oder Positionen, bevor es ausgegeben werden kann."
                .into(),
        );
        return Ok(());
    }
    let who = party(&offer["customer"]);
    let (named, benannt) = match number {
        Some(number) => (
            format!("the new version of quotation {number}"),
            format!("Die neue Fassung von Angebot {number}"),
        ),
        None => ("the quotation".to_owned(), "Das Angebot".to_owned()),
    };
    run.say(
        format!(
            "Issue {named} for {who}: {}. Valid until {valid_until}.",
            listed(offer, Language::English)
        ),
        format!(
            "{benannt} für {who} ausgeben: {}. Gültig bis {}.",
            listed(offer, Language::German),
            de_date(&valid_until.to_string())
        ),
    );
    run.say(
        "It gets its number and can no longer be changed; nothing is sent to the customer.".into(),
        "Es bekommt seine Nummer und bleibt dann so stehen; an den Kunden geht noch nichts.".into(),
    );
    run.prepared = Some(Prepared {
        kind: Kind::QuotationIssue,
        path: format!("/v1/sales/quotations/{id}/issue"),
        body: json!({"expected_revision": revision, "valid_until": valid_until.to_string()}),
        summary: String::new(),
        details: details(offer, id, number, revision),
    });
    Ok(())
}

/// Record that the customer accepted or declined an issued quotation.
pub(super) async fn decide(
    run: &mut Run<'_>,
    paper: &Paper,
    accepted: bool,
) -> Result<(), StatusCode> {
    let Some(found) = quotation(run, paper).await? else {
        return Ok(());
    };
    let (id, revision) = (id_of(&found["id"])?, revision(&found)?);
    let number = text(&found["quotation_number"]);
    let name = number.unwrap_or("?");
    let why = match text(&found["status"]) {
        Some("issued") => None,
        Some("accepted") => Some(("is already accepted", "ist schon angenommen")),
        Some("declined") => Some(("is already declined", "ist schon abgelehnt")),
        Some("expired") => Some((
            "has expired; issue a new version first",
            "ist abgelaufen; gib zuerst eine neue Fassung aus",
        )),
        _ => {
            run.say(
                "This quotation is still a draft; issue it first.".into(),
                "Dieses Angebot ist noch ein Entwurf; gib es zuerst aus.".into(),
            );
            return Ok(());
        }
    };
    if let Some((english, german)) = why {
        run.say(
            format!("Quotation {name} {english}."),
            format!("Angebot {name} {german}."),
        );
        return Ok(());
    }
    let offer = &found["offer"];
    let who = party(&offer["customer"]);
    let (english, german, route) = if accepted {
        ("accepted", "angenommen", "accept")
    } else {
        ("declined", "abgelehnt", "decline")
    };
    run.say(
        format!(
            "Record that {who} {english} quotation {name}: {}.",
            listed(offer, Language::English)
        ),
        format!(
            "Festhalten, dass {who} das Angebot {name} {german} hat: {}.",
            listed(offer, Language::German)
        ),
    );
    if accepted {
        run.say(
            "The order is the next step; it is not created yet.".into(),
            "Der Auftrag ist der nächste Schritt; er wird damit noch nicht angelegt.".into(),
        );
    }
    run.prepared = Some(Prepared {
        kind: Kind::QuotationDecision,
        path: format!("/v1/sales/quotations/{id}/{route}"),
        body: json!({"expected_revision": revision}),
        summary: String::new(),
        details: details(offer, id, number, revision),
    });
    Ok(())
}

/// Issue a draft purchase order: it gets its number and the warehouse expects the goods.
pub(super) async fn issue_purchase_order(
    run: &mut Run<'_>,
    paper: &Paper,
) -> Result<(), StatusCode> {
    let Some(found) = purchase_order(run, paper).await? else {
        return Ok(());
    };
    let (id, revision) = (id_of(&found["purchase_order_id"])?, revision(&found)?);
    if found["state"] != "draft" {
        let name = text(&found["purchase_order_number"]).unwrap_or("?");
        run.say(
            format!("Purchase order {name} is already issued or cancelled."),
            format!("Bestellung {name} ist schon ausgelöst oder storniert."),
        );
        return Ok(());
    }
    let supplier = party(&found["supplier"]);
    run.say(
        format!(
            "Issue the purchase order to {supplier}: {}.",
            listed(&found, Language::English)
        ),
        format!(
            "Die Bestellung bei {supplier} auslösen: {}.",
            listed(&found, Language::German)
        ),
    );
    run.say(
        "It gets its number and the warehouse expects the goods; nothing is sent to the supplier."
            .into(),
        "Sie bekommt ihre Nummer und das Lager erwartet die Ware; an den Lieferanten geht noch \
         nichts."
            .into(),
    );
    run.prepared = Some(Prepared {
        kind: Kind::PurchaseOrderIssue,
        path: format!("/v1/procurement/order-purchase-orders/{id}/issue"),
        body: json!({"command_id": Uuid::new_v4(), "expected_revision": revision}),
        summary: String::new(),
        details: json!({
            "purchase_order": {"id": id},
            "supplier": found["supplier"],
            "lines": found["lines"],
            "total": found["total"],
        }),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draft_is_named_by_its_id_and_an_issued_paper_by_its_number() {
        let id = Uuid::from_u128(7);
        assert_eq!(Paper::parse(&id.to_string(), "SQ-"), Some(Paper::Id(id)));
        assert_eq!(
            Paper::parse("sq-12", "SQ-"),
            Some(Paper::Number("SQ-00000012".into()))
        );
        for wrong in ["", "the last one", "PO-7", &Uuid::nil().to_string()] {
            assert_eq!(Paper::parse(wrong, "SQ-"), None, "{wrong}");
        }
        assert!(day("2027-02-28").is_some());
        for wrong in ["2027-02-29", "28.02.2027", "2027-02-28-1", "soon"] {
            assert_eq!(day(wrong), None, "{wrong}");
        }
    }
}
