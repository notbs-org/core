//! "Send quotation SQ-12 to the customer" (#712): the assistant prepares the mail and a person
//! confirms before Documents sends it. The recipient is the mail address in the customer's
//! contact, the subject and text come from a short template in the customer's language, and
//! the issued quotation's PDF is attached by reference; Documents reads it from Sales with the
//! confirming person's own credentials and stores the sent mail with the quotation.
//!
//! "Send purchase order PO-7 to the supplier" (#695) works the same way for an issued purchase
//! order: the supplier's contact, the supplier's language and the printed order from
//! Procurement.
use super::{
    actions::{Kind, Prepared, Shape},
    process::{Language, Run, text},
    tools::{Outcome, Tool},
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

pub(super) const SHAPES: &[Shape] = &[
    ("send quotation ", " to the customer", Language::English),
    ("mail quotation ", " to the customer", Language::English),
    ("email quotation ", " to the customer", Language::English),
    ("e-mail quotation ", " to the customer", Language::English),
    ("sende angebot ", " an den kunden", Language::German),
    ("schicke angebot ", " an den kunden", Language::German),
    ("angebot ", " an den kunden senden", Language::German),
    ("angebot ", " an den kunden schicken", Language::German),
];

pub(super) const INVOICE_SHAPES: &[Shape] = &[
    ("send invoice ", " to the customer", Language::English),
    ("email invoice ", " to the customer", Language::English),
    ("sende rechnung ", " an den kunden", Language::German),
    ("schicke rechnung ", " an den kunden", Language::German),
    ("rechnung ", " an den kunden senden", Language::German),
    ("rechnung ", " an den kunden schicken", Language::German),
];

pub(super) const PURCHASE_SHAPES: &[Shape] = &[
    (
        "send purchase order ",
        " to the supplier",
        Language::English,
    ),
    (
        "mail purchase order ",
        " to the supplier",
        Language::English,
    ),
    (
        "email purchase order ",
        " to the supplier",
        Language::English,
    ),
    (
        "e-mail purchase order ",
        " to the supplier",
        Language::English,
    ),
    ("sende bestellung ", " an den lieferanten", Language::German),
    (
        "schicke bestellung ",
        " an den lieferanten",
        Language::German,
    ),
    (
        "bestellung ",
        " an den lieferanten senden",
        Language::German,
    ),
    (
        "bestellung ",
        " an den lieferanten schicken",
        Language::German,
    ),
];

/// The first plain mail address in a free-text contact such as "Erika Muster, einkauf@kunde.de".
fn mail_address(contact: &str) -> Option<String> {
    contact
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '<' | '>' | '(' | ')'))
        .map(|word| word.trim_matches(|c: char| matches!(c, '.' | ':' | '"' | '\'')))
        .find(|word| {
            let Some((local, domain)) = word.split_once('@') else {
                return false;
            };
            !local.is_empty()
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && word.len() <= 254
                && word
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"@.-_+".contains(&b))
        })
        .map(str::to_owned)
}

fn template(language: &str, number: &str, name: &str) -> (String, String) {
    if language == "de" {
        (
            format!("Angebot {number}"),
            format!(
                "Guten Tag,\n\nanbei erhalten Sie unser Angebot {number} für {name}.\n\nBei Fragen melden Sie sich gerne.\n\nMit freundlichen Grüßen\n"
            ),
        )
    } else {
        (
            format!("Quotation {number}"),
            format!(
                "Hello,\n\nplease find attached our quotation {number} for {name}.\n\nDo not hesitate to contact us with any questions.\n\nKind regards\n"
            ),
        )
    }
}

fn purchase_template(language: &str, number: &str, name: &str) -> (String, String) {
    if language == "de" {
        (
            format!("Bestellung {number}"),
            format!(
                "Guten Tag,\n\nanbei erhalten Sie unsere Bestellung {number} an {name}. Bitte bestätigen Sie die Bestellung mit Ihrem Liefertermin.\n\nMit freundlichen Grüßen\n"
            ),
        )
    } else {
        (
            format!("Purchase order {number}"),
            format!(
                "Hello,\n\nplease find attached our purchase order {number} to {name}. Please confirm it with your delivery date.\n\nKind regards\n"
            ),
        )
    }
}

/// The mail about an order that should have arrived: when does it?
fn chase_template(language: &str, number: &str, due: Option<&str>) -> (String, String) {
    if language == "de" {
        let due = due.map_or_else(String::new, |due| {
            format!(
                " war für den {} vorgesehen und",
                super::process::de_date(due)
            )
        });
        (
            format!("Liefertermin zu unserer Bestellung {number}"),
            format!(
                "Guten Tag,\n\nunsere Bestellung {number}{due} ist noch nicht vollständig bei uns eingegangen. Bitte teilen Sie uns mit, wann wir mit der Lieferung rechnen können.\n\nMit freundlichen Grüßen\n"
            ),
        )
    } else {
        let due = due.map_or_else(String::new, |due| format!(" was due on {due} and"));
        (
            format!("Delivery date for our purchase order {number}"),
            format!(
                "Hello,\n\nour purchase order {number}{due} has not fully arrived yet. Please let us know when we can expect the delivery.\n\nKind regards\n"
            ),
        )
    }
}

/// The partner's name, code, contact mail address and language; `None` once the reason was said.
async fn recipient(
    run: &mut Run<'_>,
    partner_id: Uuid,
    fallback: &serde_json::Value,
) -> Result<Option<(String, String, String, String)>, StatusCode> {
    let (outcome, partner) = run
        .read(Tool::PartnerGet, json!({"partner_id": partner_id}))
        .await?;
    if outcome == Outcome::Forbidden {
        run.refused(super::process::PARTNERS);
        return Ok(None);
    }
    let name = text(&partner["name"])
        .or_else(|| text(&fallback["name"]))
        .unwrap_or("?")
        .to_owned();
    let code = text(&partner["code"])
        .or_else(|| text(&fallback["code"]))
        .unwrap_or("?")
        .to_owned();
    let Some(to) = text(&partner["profile"]["contact"]).and_then(mail_address) else {
        run.say(
            format!(
                "{name} ({code}) has no mail address in its contact. Add one to the partner, then ask again."
            ),
            format!(
                "{name} ({code}) hat keine E-Mail-Adresse im Kontakt. Bitte beim Partner ergänzen und erneut fragen."
            ),
        );
        return Ok(None);
    };
    let language = text(&partner["profile"]["language"])
        .unwrap_or(match run.language {
            Language::German => "de",
            _ => "en",
        })
        .to_owned();
    Ok(Some((name, code, to, language)))
}

pub(super) async fn prepare_purchase_order(
    run: &mut Run<'_>,
    number: &str,
) -> Result<(), StatusCode> {
    let (outcome, page) = run
        .read(
            Tool::PurchaseOrderByNumber,
            json!({"purchase_order_number": number}),
        )
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::PURCHASE_ORDERS);
            return Ok(());
        }
        _ => {
            run.say(
                format!("There is no purchase order {number} that you may see."),
                format!("Es gibt keine Bestellung {number}, die du sehen darfst."),
            );
            return Ok(());
        }
    }
    let purchase = &page["items"][0];
    let id = purchase["purchase_order_id"]
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let state = text(&purchase["state"]).unwrap_or("?");
    match state {
        "draft" => {
            run.say(
                format!("Purchase order {number} is still a draft; issue it before sending it."),
                format!("Bestellung {number} ist noch ein Entwurf; bitte zuerst auslösen."),
            );
            return Ok(());
        }
        "cancelled" => {
            run.say(
                format!("Purchase order {number} is cancelled."),
                format!("Bestellung {number} ist storniert."),
            );
            return Ok(());
        }
        _ => {}
    }
    if purchase["prices_withheld"] == true {
        run.missing_permissions
            .push(crate::workspace::intent::PURCHASE_PRICE_READ);
        run.say(
            format!("The printed purchase order {number} shows purchase prices, which you may not see. Someone from purchasing can send it."),
            format!("Die gedruckte Bestellung {number} zeigt Einkaufspreise, die du nicht sehen darfst. Senden kann sie jemand aus dem Einkauf."),
        );
        return Ok(());
    }
    let supplier = &purchase["supplier"];
    let supplier_id = supplier["id"]
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let Some((name, code, to, language)) = recipient(run, supplier_id, supplier).await? else {
        return Ok(());
    };
    let (subject, body) = if purchase["overdue"] == true {
        let due = text(&purchase["due_date"]);
        chase_template(&language, number, due)
    } else {
        purchase_template(&language, number, &name)
    };
    run.say(
        format!(
            "Send purchase order {number} to {name} ({code}) at {to}: subject \"{subject}\", with the purchase order PDF attached. The mail goes out from the company mailbox and is stored with the purchase order."
        ),
        format!(
            "Bestellung {number} an {name} ({code}) senden, an {to}: Betreff „{subject}“, mit dem Bestell-PDF im Anhang. Die Mail geht aus dem Firmenpostfach und wird bei der Bestellung abgelegt."
        ),
    );
    let reference = json!({"kind": "order-purchase-order", "id": id});
    run.prepared = Some(Prepared {
        kind: Kind::PurchaseOrderMail,
        path: "/v1/documents/mail/outbound".into(),
        body: json!({
            "command_id": Uuid::new_v4(),
            "to": [to],
            "subject": subject,
            "text": body,
            "attachments": [reference],
            "about": reference,
        }),
        summary: String::new(),
        details: json!({
            "purchase_order": {"id": id, "purchase_order_number": number, "state": state},
            "supplier": {"id": supplier_id, "code": code, "name": name},
            "to": to,
            "subject": subject,
            "text": body,
        }),
    });
    Ok(())
}

pub(super) async fn prepare_invoice(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    let (outcome, invoice) = run
        .read(Tool::InvoiceByNumber, json!({"invoice_number":number}))
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::INVOICES);
            return Ok(());
        }
        _ => {
            run.say(
                format!("I could not find invoice {number}."),
                format!("Ich konnte Rechnung {number} nicht finden."),
            );
            return Ok(());
        }
    }
    let id = |record: &Value| {
        record["id"]
            .as_str()
            .and_then(|id| Uuid::try_parse(id).ok())
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)
    };
    let invoice_id = id(&invoice)?;
    let customer = &invoice["customer"];
    let customer_id = id(customer)?;
    let Some((name, code, to, language)) = recipient(run, customer_id, customer).await? else {
        return Ok(());
    };
    let (subject, body) = if language == "de" {
        (
            format!("Rechnung {number}"),
            format!(
                "Guten Tag,\n\nanbei erhalten Sie unsere Rechnung {number} für {name}.\n\nMit freundlichen Grüßen\n"
            ),
        )
    } else {
        (
            format!("Invoice {number}"),
            format!(
                "Hello,\n\nPlease find attached our invoice {number} for {name}.\n\nKind regards\n"
            ),
        )
    };
    let reference = json!({"kind":"sales-invoice","id":invoice_id});
    let mut attachments = vec![reference.clone()];
    let mut files = vec![format!("{number}.pdf")];
    // Like the mail a person writes from the invoice: with the e-invoice whenever there is one.
    let e_invoice = run
        .owners
        .offers(
            Tool::InvoiceByNumber.owner(),
            &format!("/v1/sales/invoices/{invoice_id}/xml"),
            run.scope,
            run.bearer,
        )
        .await;
    if e_invoice {
        attachments.push(json!({"kind":"sales-invoice","id":invoice_id,"print":"xml"}));
        files.push(format!("{number}.xml"));
    }
    let (with, mit) = if e_invoice {
        (
            "as a PDF and an e-invoice (XML)",
            "als PDF und E-Rechnung (XML)",
        )
    } else {
        ("as a PDF", "als PDF")
    };
    run.say(
        format!("Send invoice {number} {with} to {name} ({code}) at {to}. Subject: {subject}."),
        format!("Rechnung {number} {mit} an {name} ({code}) senden: {to}. Betreff: {subject}."),
    );
    run.prepared = Some(Prepared {
        kind: Kind::InvoiceMail,
        path: "/v1/documents/mail/outbound".into(),
        summary: String::new(),
        body: json!({"command_id":Uuid::new_v4(),"to":[to],"subject":subject,"text":body,"attachments":attachments,"about":reference}),
        details: json!({"invoice":{"id":invoice_id,"invoice_number":number},"customer":{"id":customer_id,"code":code,"name":name},
            "to":to,"subject":subject,"text":body,"files":files}),
    });
    Ok(())
}

pub(super) async fn prepare(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    let (outcome, page) = run
        .read(Tool::QuotationByNumber, json!({"quotation_number": number}))
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::QUOTATIONS);
            return Ok(());
        }
        _ => {
            run.say(
                format!("There is no quotation {number} that you may see."),
                format!("Es gibt kein Angebot {number}, das du sehen darfst."),
            );
            return Ok(());
        }
    }
    let quotation = &page["items"][0];
    let id = quotation["id"]
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let status = text(&quotation["status"]).unwrap_or("?");
    if status == "draft" {
        run.say(
            format!("Quotation {number} is still a draft; issue it before sending it."),
            format!("Angebot {number} ist noch ein Entwurf; bitte zuerst ausstellen."),
        );
        return Ok(());
    }
    let customer = &quotation["offer"]["customer"];
    let customer_id = customer["id"]
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let Some((name, code, to, language)) = recipient(run, customer_id, customer).await? else {
        return Ok(());
    };
    let (subject, body) = template(&language, number, &name);
    run.say(
        format!(
            "Send quotation {number} to {name} ({code}) at {to}: subject \"{subject}\", with the quotation PDF attached. The mail goes out from the company mailbox and is stored with the quotation."
        ),
        format!(
            "Angebot {number} an {name} ({code}) senden, an {to}: Betreff „{subject}“, mit dem Angebots-PDF im Anhang. Die Mail geht aus dem Firmenpostfach und wird beim Angebot abgelegt."
        ),
    );
    let reference = json!({"kind": "sales-quotation", "id": id});
    run.prepared = Some(Prepared {
        kind: Kind::QuotationMail,
        path: "/v1/documents/mail/outbound".into(),
        body: json!({
            "command_id": Uuid::new_v4(),
            "to": [to],
            "subject": subject,
            "text": body,
            "attachments": [reference],
            "about": reference,
        }),
        summary: String::new(),
        details: json!({
            "quotation": {"id": id, "quotation_number": number, "status": status},
            "customer": {"id": customer_id, "code": code, "name": name},
            "to": to,
            "subject": subject,
            "text": body,
        }),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_mail_address_in_a_free_text_contact() {
        assert_eq!(
            mail_address("Erika Muster, Einkauf <einkauf@kunde.example>").as_deref(),
            Some("einkauf@kunde.example")
        );
        assert_eq!(
            mail_address("Tel. 0711 123; mail: e.muster@kunde.example.").as_deref(),
            Some("e.muster@kunde.example")
        );
        assert_eq!(mail_address("Erika Muster, Tel. 0711 123"), None);
        assert_eq!(mail_address("@kunde.example x@localhost"), None);
    }

    #[test]
    fn the_template_follows_the_customer_language() {
        let (subject, text) = template("de", "SQ-00000012", "Müller GmbH");
        assert_eq!(subject, "Angebot SQ-00000012");
        assert!(text.contains("unser Angebot SQ-00000012 für Müller GmbH"));
        assert_eq!(
            template("en", "SQ-00000012", "Acme").0,
            "Quotation SQ-00000012"
        );
        let (subject, text) = purchase_template("de", "PO-00000007", "Lieferant GmbH");
        assert_eq!(subject, "Bestellung PO-00000007");
        assert!(text.contains("unsere Bestellung PO-00000007 an Lieferant GmbH"));
        assert_eq!(
            purchase_template("en", "PO-00000007", "Acme").0,
            "Purchase order PO-00000007"
        );
    }

    #[test]
    fn an_overdue_order_asks_when_it_arrives() {
        let (subject, text) = chase_template("de", "PO-00000026", Some("2026-12-19"));
        assert_eq!(subject, "Liefertermin zu unserer Bestellung PO-00000026");
        assert!(text.contains(
            "unsere Bestellung PO-00000026 war für den 19.12.2026 vorgesehen und ist noch nicht \
             vollständig bei uns eingegangen."
        ));
        let (_, text) = chase_template("en", "PO-00000026", None);
        assert!(text.contains("our purchase order PO-00000026 has not fully arrived yet"));
    }
}
