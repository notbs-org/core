//! Deterministic matching of received mail to business records, without a model.
//!
//! In this order: (1) the conversation: `In-Reply-To`/`References` name a mail we stored, so the
//! records of that mail are known for certain; (2) our own record numbers in the subject or the
//! text (`SQ-`, `SO-`, `PO-`, `INV-`, `DN-` with eight or more digits), resolved to a record
//! through the mail we sent or a person assigned before; (3) the sender's address, which a
//! person or a sent mail tied to a partner. Every reference keeps its source and how sure it is.
//! A weak signal (an unresolved number, a serial number) is only a candidate: nothing is
//! attached to a record on it, a person decides.
use crate::mail::Purpose;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Source {
    /// The mail answers a mail we stored.
    Thread,
    /// One of our record numbers is in the subject or the text.
    Number,
    /// The sender's address is known for a partner.
    Sender,
    /// The only partner tied to addresses of the sender's domain: a candidate.
    Domain,
    /// A person assigned it.
    Person,
    /// Created from the mail's e-invoice attachment.
    EInvoice,
    /// Given by the sender of an outgoing mail.
    Sent,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Confidence {
    Low,
    Medium,
    High,
}

/// A business record a mail is about.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct MailReference {
    pub(crate) kind: String,
    /// Unknown for a number we found but could not tie to a record yet.
    pub(crate) id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) number: Option<String>,
    pub(crate) source: Source,
    pub(crate) confidence: Confidence,
}

impl MailReference {
    /// Index keys: `kind:id` for the record and `kind#NUMBER` for its number.
    pub(crate) fn keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        if let Some(id) = self.id {
            keys.push(format!("{}:{id}", self.kind));
        }
        if let Some(number) = &self.number {
            keys.push(number_key(&self.kind, number));
        }
        keys
    }

    pub(crate) fn same_record(&self, other: &Self) -> bool {
        self.kind == other.kind
            && match (self.id, other.id) {
                (Some(a), Some(b)) => a == b,
                _ => self.number.is_some() && self.number == other.number,
            }
    }
}

pub(crate) fn number_key(kind: &str, number: &str) -> String {
    format!("{kind}#{number}")
}

/// Adds `reference` unless the list has that record already; a number fills a gap.
pub(crate) fn add(list: &mut Vec<MailReference>, reference: MailReference) {
    match list.iter_mut().find(|known| known.same_record(&reference)) {
        Some(known) => {
            if known.number.is_none() {
                known.number = reference.number;
            }
            if known.id.is_none() {
                known.id = reference.id;
            }
        }
        None => list.push(reference),
    }
}

/// Our record number prefixes and the record kind each names.
const NUMBERS: [(&str, &str); 5] = [
    ("INV-", "sales-invoice"),
    ("SQ-", "sales-quotation"),
    ("SO-", "sales-order"),
    ("PO-", "order-purchase-order"),
    ("DN-", "delivery-note"),
];

/// The record kind a number names, from its prefix.
#[cfg(test)]
fn number_kind(number: &str) -> Option<&'static str> {
    NUMBERS
        .iter()
        .find(|(prefix, _)| number.starts_with(prefix))
        .map(|(_, kind)| *kind)
}

/// Our record numbers in `text`, uppercase, in order of appearance, each once. A number is a
/// known prefix and 8 to 19 digits, not glued to other letters or digits.
pub(crate) fn numbers(text: &str) -> Vec<(&'static str, String)> {
    let bytes = text.as_bytes();
    let mut found: Vec<(&'static str, String)> = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let before_ok = index == 0 || !bytes[index - 1].is_ascii_alphanumeric();
        let hit = before_ok
            .then(|| {
                NUMBERS.iter().find(|(prefix, _)| {
                    bytes
                        .get(index..index + prefix.len())
                        .is_some_and(|slice| slice.eq_ignore_ascii_case(prefix.as_bytes()))
                })
            })
            .flatten();
        let Some((prefix, kind)) = hit else {
            index += 1;
            continue;
        };
        let start = index + prefix.len();
        let digits = bytes[start..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let end = start + digits;
        let after_ok = bytes.get(end).is_none_or(|b| !b.is_ascii_alphanumeric());
        if (8..=19).contains(&digits) && after_ok {
            let number = format!("{prefix}{}", &text[start..end]);
            if !found.iter().any(|(_, known)| *known == number) {
                found.push((kind, number));
            }
            index = end;
        } else {
            index = start;
        }
    }
    found.truncate(20);
    found
}

const SERIAL_LABELS: [&str; 6] = [
    "serial number",
    "seriennummer",
    "serien-nr",
    "serial no",
    "s/n",
    "sn:",
];

/// Serial numbers after a label such as "Seriennummer:" or "S/N". Serial numbers have no fixed
/// format, so these are only ever candidates.
pub(crate) fn serials(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let mut found = Vec::new();
    for label in SERIAL_LABELS {
        let mut from = 0;
        while let Some(position) = lower[from..].find(label) {
            let start = from + position;
            from = start + label.len();
            if start > 0 && lower.as_bytes()[start - 1].is_ascii_alphanumeric() {
                continue;
            }
            let rest = text[from..].trim_start_matches(['.', ':', ' ']);
            let token: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || "-_./".contains(*c))
                .collect();
            let token = token.trim_end_matches(['.', '/']).to_owned();
            if (3..=40).contains(&token.len())
                && token.bytes().any(|b| b.is_ascii_digit())
                && !found.contains(&token)
            {
                found.push(token);
            }
        }
    }
    found.truncate(5);
    found
}

/// Message IDs of a header list, without angle brackets or control characters, at most 20,
/// the most recent kept.
pub(crate) fn message_ids<'a>(ids: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let id = id.trim().trim_matches(['<', '>']);
        if (1..=250).contains(&id.len()) && !id.chars().any(|c| c.is_control() || c == ' ') {
            let id = id.to_owned();
            if !out.contains(&id) {
                out.push(id);
            }
        }
    }
    let skip = out.len().saturating_sub(20);
    out.split_off(skip)
}

/// The purpose whose people work mail about a record of `kind`.
pub(crate) fn purpose_of_kind(kind: &str) -> Option<Purpose> {
    match kind {
        "sales-quotation" | "sales-order" | "delivery-note" => Some(Purpose::Sales),
        "order-purchase-order" | "purchase-order" => Some(Purpose::Purchasing),
        "sales-invoice" | "payment-reminder" => Some(Purpose::InvoicesOut),
        "supplier-invoice" => Some(Purpose::InvoicesIn),
        "complaint" | "service-case" | "delivered-unit" | "serial-number" => Some(Purpose::Service),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Priority {
    High,
    Normal,
    Low,
}

const URGENT: [&str; 10] = [
    "mahnung",
    "zahlungserinnerung",
    "reminder",
    "reklamation",
    "beschwerde",
    "complaint",
    "dringend",
    "urgent",
    "storno",
    "änderung",
];

/// The rule-based default: payment reminders, complaints, cancellations, changes and urgent
/// mail high; mailing-list and bulk mail low; the rest normal.
pub(crate) fn priority(subject: &str, bulk: bool) -> Priority {
    let subject = subject.to_lowercase();
    if URGENT.iter().any(|word| subject.contains(word)) {
        Priority::High
    } else if bulk {
        Priority::Low
    } else {
        Priority::Normal
    }
}

/// The subject of a reply: "Re: " once, also over a German "AW:".
pub(crate) fn reply_subject(subject: &str) -> String {
    let trimmed = subject.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("re:") || lower.starts_with("aw:") {
        trimmed.to_owned()
    } else {
        format!("Re: {trimmed}")
    }
}

/// Where a received mail goes when no record decides it: one specific purpose of its mailbox,
/// else `general`.
pub(crate) fn purpose_of_mailbox(purposes: &[Purpose]) -> Purpose {
    let specific: Vec<Purpose> = purposes
        .iter()
        .copied()
        .filter(|purpose| *purpose != Purpose::General)
        .collect();
    match specific.as_slice() {
        [only] if purposes.len() <= 2 => *only,
        _ => Purpose::General,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_our_numbers_but_not_lookalikes() {
        let text = "Ihre Bestellung po-00000007 / PO-00000007, Angebot SQ-00000012.\n\
                    Rechnung INV-00000003; XPO-00000009, PO-1234, SO-000000012a, DN-00000001";
        assert_eq!(
            numbers(text),
            vec![
                ("order-purchase-order", "PO-00000007".to_owned()),
                ("sales-quotation", "SQ-00000012".to_owned()),
                ("sales-invoice", "INV-00000003".to_owned()),
                ("delivery-note", "DN-00000001".to_owned()),
            ]
        );
        assert_eq!(number_kind("SO-00000001"), Some("sales-order"));
        assert!(numbers("").is_empty());
    }

    #[test]
    fn reads_labelled_serial_numbers_only() {
        assert_eq!(
            serials("Gerät defekt, Seriennummer: NM-2026-0042. Bitte melden. S/N 77"),
            vec!["NM-2026-0042".to_owned()]
        );
        assert!(serials("Serial number: none").is_empty());
    }

    #[test]
    fn cleans_message_ids_and_keeps_the_latest() {
        let ids = message_ids(["<a@x>", " <b@x> ", "<a@x>", "bad id", ""].into_iter());
        assert_eq!(ids, ["a@x", "b@x"]);
        let many: Vec<String> = (0..30).map(|n| format!("<{n}@x>")).collect();
        let kept = message_ids(many.iter().map(String::as_str));
        assert_eq!(kept.len(), 20);
        assert_eq!(kept.last().map(String::as_str), Some("29@x"));
    }

    #[test]
    fn rules_for_priority_subject_and_purpose() {
        assert_eq!(
            priority("2. Mahnung zu INV-00000003", false),
            Priority::High
        );
        assert_eq!(priority("Unser Newsletter", true), Priority::Low);
        assert_eq!(priority("Auftragsbestätigung", false), Priority::Normal);
        assert_eq!(reply_subject("AW: Bestellung"), "AW: Bestellung");
        assert_eq!(
            reply_subject("Bestellung PO-00000007"),
            "Re: Bestellung PO-00000007"
        );
        assert_eq!(purpose_of_mailbox(&Purpose::ALL), Purpose::General);
        assert_eq!(
            purpose_of_mailbox(&[Purpose::InvoicesIn, Purpose::General]),
            Purpose::InvoicesIn
        );
        assert_eq!(
            purpose_of_mailbox(&[Purpose::InvoicesIn, Purpose::InvoicesOut]),
            Purpose::General
        );
        assert_eq!(
            purpose_of_kind("order-purchase-order"),
            Some(Purpose::Purchasing)
        );
    }

    #[test]
    fn merges_the_same_record_once() {
        let id = Uuid::from_u128(7);
        let mut list = vec![MailReference {
            kind: "order-purchase-order".into(),
            id: Some(id),
            number: None,
            source: Source::Thread,
            confidence: Confidence::High,
        }];
        add(
            &mut list,
            MailReference {
                kind: "order-purchase-order".into(),
                id: Some(id),
                number: Some("PO-00000007".into()),
                source: Source::Number,
                confidence: Confidence::Medium,
            },
        );
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].source, Source::Thread);
        assert_eq!(list[0].number.as_deref(), Some("PO-00000007"));
        assert_eq!(
            list[0].keys(),
            [
                format!("order-purchase-order:{id}"),
                "order-purchase-order#PO-00000007".to_owned()
            ]
        );
    }
}
