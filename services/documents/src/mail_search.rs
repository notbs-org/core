//! Received mail in the document search: its subject, text and the text of its accepted
//! attachments are kept with the mail when it comes in, with their words for an exact lookup;
//! older mail is indexed once from its stored message after start.
//! A business reference such as `SIM-663AD5F5` or `PO-00000022` is one word, so the search
//! finds the mail that names it, and the attachment it is written in.
use crate::{http::App, mail_api::MailRecord, mail_intake::Kind};
use mongodb::bson::doc;
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};

/// Text kept per mail for the search.
const MAX_TEXT_CHARS: usize = 40_000;
const MAX_WORDS: usize = 4_000;
const MAX_WORD_CHARS: usize = 64;
const MAX_QUERY_WORDS: usize = 8;

/// One part of a received mail: its subject and text (no file name) or an attachment.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Section {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) file_name: Option<String>,
    pub(crate) text: String,
}

/// Reads of mail leave the search text out: it is up to 40,000 characters a mail and only
/// the search needs it.
pub(crate) fn without_search() -> mongodb::bson::Document {
    doc! { "search": 0, "search_terms": 0 }
}

/// Lowercase words, references with their hyphens kept whole: `SIM-663AD5F5,` → `sim-663ad5f5`.
pub(crate) fn words(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for word in text
        .to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '-'))
        .map(|word| word.trim_matches('-'))
        .filter(|word| !word.is_empty() && word.chars().count() <= MAX_WORD_CHARS)
    {
        if !found.iter().any(|known| known == word) {
            found.push(word.to_owned());
        }
    }
    found
}

/// The sections of a received mail and their words, bounded.
pub(crate) fn index(
    subject: &str,
    text: &str,
    attachments: Vec<Section>,
) -> (Vec<Section>, Vec<String>) {
    let mut budget = MAX_TEXT_CHARS;
    let mut sections = Vec::new();
    let mail = Section {
        file_name: None,
        text: format!("{subject}\n{text}"),
    };
    for section in std::iter::once(mail).chain(attachments) {
        if budget == 0 {
            break;
        }
        let text: String = section.text.chars().take(budget).collect();
        budget -= text.chars().count();
        if !text.trim().is_empty() {
            sections.push(Section {
                file_name: section.file_name,
                text,
            });
        }
    }
    let mut terms: Vec<String> = Vec::new();
    for section in &sections {
        for word in words(&section.text) {
            if terms.len() == MAX_WORDS {
                break;
            }
            if !terms.contains(&word) {
                terms.push(word);
            }
        }
    }
    (sections, terms)
}

/// The text of an accepted attachment; images have none.
pub(crate) async fn attachment_text(kind: Kind, bytes: &[u8]) -> Option<String> {
    match kind {
        Kind::Text | Kind::Csv | Kind::EInvoice => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
        Kind::Pdf => pdf(bytes.to_vec()).await,
        Kind::Png | Kind::Jpeg => None,
    }
}

#[cfg(target_os = "linux")]
async fn pdf(bytes: Vec<u8>) -> Option<String> {
    use crate::pdf_evidence::{PdfText, page_text};
    match page_text(bytes).await.ok()? {
        PdfText::Pages { pages } => Some(
            pages
                .into_iter()
                .map(|page| page.text)
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

#[cfg(not(target_os = "linux"))]
async fn pdf(_: Vec<u8>) -> Option<String> {
    None
}

/// A received mail that names every word of the query.
#[derive(Serialize)]
pub(crate) struct MailHit {
    mail_id: String,
    subject: String,
    from: String,
    received_at: String,
    /// The attachment the words were found in; absent when in the mail itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    file_name: Option<String>,
    snippet: String,
}

/// Received mail of the scope naming every word of the query exactly, newest first.
pub(crate) async fn find(
    app: &App,
    scope: Scope,
    query: &str,
    limit: usize,
    snippet: impl Fn(&str, &[String]) -> String,
) -> mongodb::error::Result<Vec<MailHit>> {
    let wanted: Vec<String> = words(query)
        .into_iter()
        .filter(|word| !super::search::is_stop_word(word))
        .take(MAX_QUERY_WORDS)
        .collect();
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let mut filter = doc! {
        "tenant_id": scope.tenant.to_string(),
        "organization_id": scope.organization.to_string(),
        "direction": "inbound",
        "work.state": { "$ne": "deleted" },
    };
    filter.insert("$or", matching(query, &wanted));
    let mut cursor = app
        .mail
        .messages
        .find(filter)
        // The words matched already; the sections give the snippet.
        .projection(doc! { "search_terms": 0 })
        .sort(doc! { "created_at": -1 })
        .limit(limit as i64)
        .await?;
    let mut hits = Vec::new();
    while cursor.advance().await? {
        let mail: MailRecord = cursor.deserialize_current()?;
        let section = mail
            .search
            .iter()
            .find(|section| {
                let found = words(&section.text);
                wanted.iter().all(|word| found.contains(word))
            })
            .or(mail.search.first());
        hits.push(MailHit {
            mail_id: mail.id.clone(),
            subject: mail.subject.clone(),
            from: mail.from.clone(),
            received_at: crate::model::rfc3339(mail.created_at),
            file_name: section.and_then(|section| section.file_name.clone()),
            snippet: section
                .map(|section| snippet(&section.text, &wanted))
                .unwrap_or_default(),
        });
    }
    Ok(hits)
}

/// A mail matches when it names every word, when a person or the intake tied it to the
/// quotation, order or other record whose number is asked, or when its analysis found the
/// customer's own order reference that is asked.
fn matching(query: &str, wanted: &[String]) -> Vec<mongodb::bson::Document> {
    let mut any = vec![doc! { "search_terms": { "$all": wanted } }];
    let numbers: Vec<String> = crate::mail_match::numbers(query)
        .into_iter()
        .map(|(kind, number)| crate::mail_match::number_key(kind, &number))
        .collect();
    if !numbers.is_empty() {
        any.push(doc! { "reference_keys": { "$in": numbers } });
    }
    let reference = query.trim().to_ascii_uppercase();
    if (3..=40).contains(&reference.len())
        && reference.bytes().any(|byte| byte.is_ascii_digit())
        && reference
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-/._".contains(&byte))
    {
        any.push(doc! { "analysis.customer_order_number": reference });
    }
    any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_number_or_customer_reference_also_finds_the_mail_tied_to_it() {
        let wanted = words("SQ-00000012");
        let any = matching("SQ-00000012", &wanted);
        assert_eq!(any.len(), 3);
        assert_eq!(
            any[1],
            doc! { "reference_keys": { "$in": ["sales-quotation#SQ-00000012"] } }
        );
        assert_eq!(
            any[2],
            doc! { "analysis.customer_order_number": "SQ-00000012" }
        );
        // Words alone are searched as words only.
        assert_eq!(matching("motor plate", &words("motor plate")).len(), 1);
    }

    #[test]
    fn references_stay_one_word() {
        assert_eq!(
            words("Anfrage SIM-663AD5F5, bitte 2 x MCH-1001."),
            ["anfrage", "sim-663ad5f5", "bitte", "2", "x", "mch-1001"]
        );
    }

    #[test]
    fn the_mail_and_its_attachments_are_kept_with_their_words() {
        let (sections, terms) = index(
            "Anfrage SIM-663AD5F5",
            "Bitte um ein Angebot.",
            vec![Section {
                file_name: Some("anfrage.pdf".into()),
                text: "2 Prüfzellen MCH-1001".into(),
            }],
        );
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[1].file_name.as_deref(), Some("anfrage.pdf"));
        assert!(terms.contains(&"sim-663ad5f5".to_owned()));
        assert!(terms.contains(&"mch-1001".to_owned()));
        assert!(terms.contains(&"prüfzellen".to_owned()));
    }
}
