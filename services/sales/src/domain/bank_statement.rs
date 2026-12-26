//! Reading a bank statement: the incoming payments of a CAMT.053 file (ISO 20022, any version)
//! and the invoice numbers their texts name.
//!
//! The XML parser never reads a document type declaration, so no entity is ever expanded; such a
//! file is refused like any malformed one. Nothing of the file is kept.
use super::{parse_date, payment::RecordPayment};
use nabs_values::{Currency, Money};
use roxmltree::{Document, Node, ParsingOptions};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use uuid::Uuid;

/// Largest file read; a month of a small company has a few hundred kilobytes.
pub(crate) const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_NODES: u32 = 200_000;
const MAX_PAYMENTS: usize = 1000;
const MAX_REFERENCE: usize = 140;

/// Money that came in, as the command that records it on an invoice.
#[derive(Debug)]
pub(crate) struct Incoming {
    pub payment: RecordPayment,
    pub payer: Option<String>,
    /// Every invoice number the payer's text may mean; not each of them needs to exist.
    pub numbers: BTreeSet<String>,
    /// The numbers with the lines of the text apart, and joined.
    pub readings: [BTreeSet<String>; 2],
    /// The sales orders the text names.
    pub orders: BTreeSet<String>,
    pub doubt: Option<Doubt>,
}

/// Why a person looks at an entry before it is recorded.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Doubt {
    /// The file has the same entry before, with the same reference of the bank.
    Repeated,
    /// The parts of a collective entry do not add up to it.
    Total,
    /// The text speaks of money that goes back.
    Reversal,
    /// The booking date is in the future or too long ago to record it.
    Date,
    /// Somebody else paid, and not what is open.
    Payer,
    /// The text also names an invoice that does not exist.
    Number,
    /// Together with the entries before it, more than what is open.
    Together,
    /// Exactly what is open less the cash discount, but paid after its last day.
    CashDiscountLate,
}

/// Why a file is not read as a bank statement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Unreadable {
    Malformed,
    NotStatement,
    Currency,
    Entry,
    TooMany,
}

impl Unreadable {
    pub(crate) fn detail(self) -> &'static str {
        match self {
            Self::Malformed => {
                "The file is not well-formed XML or has a document type declaration."
            }
            Self::NotStatement => {
                "The file is not a CAMT.053 bank statement. Export the statement from your online \
                 banking in the format CAMT.053 (XML)."
            }
            Self::Currency => {
                "An incoming payment is not in EUR. Record payments of this account on the invoice."
            }
            Self::Entry => "An incoming payment has no valid booking date or amount.",
            Self::TooMany => {
                "The statement has more than 1000 incoming payments. Export a shorter period."
            }
        }
    }
}

/// The booked incoming payments in the order of the file. Their command IDs follow from the
/// entry, so the same entry of another file with an overlapping period has the same ID.
pub(crate) fn read(file: &[u8], organization: Uuid) -> Result<Vec<Incoming>, Unreadable> {
    let text = std::str::from_utf8(file).map_err(|_| Unreadable::Malformed)?;
    let options = ParsingOptions {
        allow_dtd: false,
        nodes_limit: MAX_NODES,
        ..ParsingOptions::default()
    };
    let document =
        Document::parse_with_options(text.strip_prefix('\u{feff}').unwrap_or(text), options)
            .map_err(|_| Unreadable::Malformed)?;
    let statements =
        child(document.root_element(), "BkToCstmrStmt").ok_or(Unreadable::NotStatement)?;
    let mut incoming = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut references: HashSet<String> = HashSet::new();
    for statement in children(statements, "Stmt") {
        let account = at(statement, &["Acct", "Id"])
            .map(all_text)
            .unwrap_or_default();
        for entry in children(statement, "Ntry").filter(|entry| came_in(*entry)) {
            let date = ["Dt", "DtTm"]
                .iter()
                .find_map(|kind| at(entry, &["BookgDt", kind]))
                .map(all_text)
                .and_then(|date| date.get(..10).map(str::to_owned))
                .filter(|date| parse_date(date).is_some())
                .ok_or(Unreadable::Entry)?;
            let mut here = Vec::new();
            let mut here_references = Vec::new();
            let (parts, adds_up) = parts(entry);
            for (amount, details) in parts {
                if incoming.len() == MAX_PAYMENTS {
                    return Err(Unreadable::TooMany);
                }
                let amount = money(amount)?;
                // Some banks list the closing of an account as an entry of 0.00.
                if amount.minor_units() == 0 {
                    continue;
                }
                let bank_reference = child(details, "Refs")
                    .and_then(|refs| child(refs, "AcctSvcrRef"))
                    .or_else(|| child(entry, "AcctSvcrRef"))
                    .map(all_text)
                    .unwrap_or_default();
                let payer = payer(details);
                let texts = texts(details);
                let written = texts.iter().find(|texts| !texts.is_empty());
                let reference = [written.map(|texts| texts.join(" ")).unwrap_or_default()]
                    .into_iter()
                    .chain(payer.clone())
                    .find(|text| !text.is_empty())
                    .unwrap_or_else(|| account.clone());
                let reference = shortened(&reference);
                let key = [
                    &account,
                    &date,
                    &bank_reference,
                    &amount.amount(),
                    payer.as_deref().unwrap_or_default(),
                    &reference,
                ]
                .join("\n");
                // Equal parts of one entry are several payments. An entry listed twice may be one.
                let earlier = seen.get(&key).copied().unwrap_or_default();
                here.push(key.clone());
                // The bank gives every entry its own reference, however the payer is spelled.
                let same_reference = says_something(&bank_reference).then(|| {
                    [&account, &date, &bank_reference, &amount.amount()]
                        .map(|part| part.as_str())
                        .join("\n")
                });
                let repeated = same_reference
                    .as_ref()
                    .is_some_and(|reference| references.contains(reference));
                here_references.extend(same_reference);
                let count = earlier + here.iter().filter(|other| **other == key).count();
                let readings = [" ", ""].map(|between| {
                    texts
                        .iter()
                        .flat_map(|texts| invoice_numbers(&texts.join(between)))
                        .collect::<BTreeSet<_>>()
                });
                let orders = [" ", ""]
                    .iter()
                    .flat_map(|between| texts.iter().map(move |texts| texts.join(between)))
                    .flat_map(|text| order_numbers(&text))
                    .collect();
                let doubt = if earlier > 0 || repeated {
                    Some(Doubt::Repeated)
                } else if !adds_up {
                    Some(Doubt::Total)
                } else if goes_back(&reference) {
                    Some(Doubt::Reversal)
                } else {
                    None
                };
                incoming.push(Incoming {
                    payment: RecordPayment {
                        command_id: Uuid::new_v5(
                            &organization,
                            format!("bank-entry:{count}\n{key}").as_bytes(),
                        ),
                        amount,
                        payment_date: date.clone(),
                        reference,
                        refund: false,
                        cash_discount: false,
                        late_cash_discount: false,
                        second_payment: false,
                    },
                    payer,
                    // Banks break long texts anywhere, also within a number.
                    numbers: readings.iter().flatten().cloned().collect(),
                    readings,
                    orders,
                    doubt,
                });
            }
            for key in here {
                *seen.entry(key).or_default() += 1;
            }
            references.extend(here_references);
        }
    }
    // The bank itself says that equal payments came in more than once.
    let equal = |payment: &RecordPayment| {
        let RecordPayment {
            amount,
            payment_date,
            reference,
            ..
        } = payment;
        format!(
            "{}\n{payment_date}\n{}",
            amount.amount(),
            reference.to_ascii_lowercase()
        )
    };
    let mut times: HashMap<String, usize> = HashMap::new();
    for entry in &incoming {
        *times.entry(equal(&entry.payment)).or_default() += 1;
    }
    for entry in &mut incoming {
        entry.payment.second_payment = times[&equal(&entry.payment)] > 1;
    }
    Ok(incoming)
}

/// Booked money to the account that does not merely take back a debit.
fn came_in(entry: Node<'_, '_>) -> bool {
    let is = |name, value: &str| child(entry, name).is_some_and(|node| all_text(node) == value);
    is("CdtDbtInd", "CRDT") && is("Sts", "BOOK") && !is("RvslInd", "true") && !is("RvslInd", "1")
}

type Part<'a, 'i> = (Option<Node<'a, 'i>>, Node<'a, 'i>);

/// A collective entry is one payment per transaction when each names its amount in the currency
/// of the account; every other entry is one payment. So is one whose transactions do not add up
/// to it or take money away, which the second value tells.
fn parts<'a, 'i>(entry: Node<'a, 'i>) -> (Vec<Part<'a, 'i>>, bool) {
    let transactions: Vec<_> = children(entry, "NtryDtls")
        .flat_map(|details| children(details, "TxDtls"))
        .collect();
    let takes = |part: &Node<'_, '_>| {
        child(*part, "CdtDbtInd").is_some_and(|node| all_text(node) == "DBIT")
    };
    if transactions.iter().any(takes) {
        return (vec![(child(entry, "Amt"), entry)], false);
    }
    if let [transaction] = transactions[..] {
        return (vec![(child(entry, "Amt"), transaction)], true);
    }
    let amounts: Vec<_> = transactions
        .iter()
        .map(|transaction| {
            child(*transaction, "Amt").or_else(|| at(*transaction, &["AmtDtls", "TxAmt", "Amt"]))
        })
        .collect();
    let whole = child(entry, "Amt");
    let currency = |amount: Option<Node<'a, 'i>>| amount.and_then(|node| node.attribute("Ccy"));
    if transactions.is_empty()
        || amounts
            .iter()
            .any(|amount| amount.is_none() || currency(*amount) != currency(whole))
    {
        return (vec![(whole, entry)], true);
    }
    let cents = |amount| money(amount).map(|money| money.minor_units());
    let total = amounts.iter().map(|amount| cents(*amount)).sum();
    if matches!((cents(whole), total), (Ok(whole), Ok::<i128, _>(total)) if whole != total) {
        return (vec![(whole, entry)], false);
    }
    (amounts.into_iter().zip(transactions).collect(), true)
}

fn money(amount: Option<Node<'_, '_>>) -> Result<Money, Unreadable> {
    let amount = amount.ok_or(Unreadable::Entry)?;
    if amount.attribute("Ccy") != Some(Currency::EUR.as_str()) {
        return Err(Unreadable::Currency);
    }
    let text = all_text(amount);
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
    let fraction = fraction.trim_end_matches('0');
    Money::parse(&format!("{whole}.{fraction:0<2}"), "EUR")
        .ok()
        .filter(|money| money.minor_units() >= 0)
        .ok_or(Unreadable::Entry)
}

fn payer(details: Node<'_, '_>) -> Option<String> {
    let debtor = at(details, &["RltdPties", "Dbtr"])?;
    // Since version 8 the name is one level deeper.
    child(debtor, "Nm")
        .or_else(|| at(debtor, &["Pty", "Nm"]))
        .map(all_text)
        .filter(|name| !name.is_empty())
}

/// What the payer wrote: the free text, then the structured references.
fn texts(details: Node<'_, '_>) -> [Vec<String>; 3] {
    ["Ustrd", "Nb", "Ref"].map(|name| {
        child(details, "RmtInf")
            .into_iter()
            .flat_map(|remittance| remittance.descendants())
            .filter(|node| node.tag_name().name() == name)
            .map(all_text)
            .filter(|text| !text.is_empty())
            .collect()
    })
}

/// Not `NONREF` or `0`, which banks write when they have no reference.
fn says_something(reference: &str) -> bool {
    reference.chars().any(|ch| matches!(ch, '1'..='9'))
}

fn goes_back(text: &str) -> bool {
    let text = text.to_lowercase();
    [
        "storn",
        "erstatt",
        "rückzahl",
        "rueckzahl",
        "rückbuch",
        "rueckbuch",
        "gutschrift",
        "refund",
        "reversal",
        "credit note",
    ]
    .iter()
    .any(|word| text.contains(word))
}

/// `INV-00000006`, also as people type it: `inv 6`, `INV00000006`, and the second one of
/// `INV-00000006 und 00000007`.
fn invoice_numbers(text: &str) -> Vec<String> {
    let text = text.to_ascii_uppercase();
    let further = text
        .replace("SO-", "SO")
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .map(str::to_owned)
        .collect::<Vec<_>>()
        .into_iter()
        .filter(|word| {
            text.contains("INV")
                && word.len() == 8
                && word.starts_with("00")
                && word.bytes().all(|byte| byte.is_ascii_digit())
        })
        .map(|number| format!("INV-{number}"));
    text.split("INV")
        .skip(1)
        .filter_map(|rest| {
            let rest = rest.trim_start_matches([' ', '-']);
            let end = rest
                .find(|ch: char| !ch.is_ascii_digit())
                .unwrap_or(rest.len());
            let number: u64 = rest[..end].parse().ok()?;
            Some(format!("INV-{number:08}"))
        })
        .chain(further)
        .collect()
}

/// `SO-00000006`, also as people type it: `so-6` or `SO00000006`.
fn order_numbers(text: &str) -> Vec<String> {
    let text = text.to_ascii_uppercase();
    text.match_indices("SO")
        .filter(|(at, _)| !text[..*at].ends_with(|ch: char| ch.is_alphanumeric()))
        .filter_map(|(at, _)| {
            let rest = &text[at + 2..];
            let digits = rest.trim_start_matches('-');
            let end = digits
                .find(|ch: char| !ch.is_ascii_digit())
                .unwrap_or(digits.len());
            // `SO 6` may be any text; the hyphen or all eight digits make it a number.
            (rest.starts_with('-') || end == 8)
                .then(|| digits[..end].parse::<u64>().ok())?
                .map(|number| format!("SO-{number:08}"))
        })
        .collect()
}

fn shortened(text: &str) -> String {
    let text: String = text.chars().take(MAX_REFERENCE).collect();
    text.trim_end().to_owned()
}

fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name() == name)
}

fn children<'a, 'i>(node: Node<'a, 'i>, name: &'a str) -> impl Iterator<Item = Node<'a, 'i>> {
    node.children()
        .filter(move |child| child.is_element() && child.tag_name().name() == name)
}

fn at<'a, 'i>(node: Node<'a, 'i>, path: &[&str]) -> Option<Node<'a, 'i>> {
    path.iter().try_fold(node, |node, name| child(node, name))
}

/// The text of a node and its children on one line, without control characters.
fn all_text(node: Node<'_, '_>) -> String {
    let text: String = node
        .descendants()
        .filter(Node::is_text)
        .filter_map(|text| text.text())
        .collect();
    text.split(|ch: char| ch.is_whitespace() || ch.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str =
        include_str!("../../../../contracts/examples/sales/bank-statement-camt053.xml");

    fn payments(file: &str) -> Vec<Incoming> {
        read(file.as_bytes(), Uuid::from_u128(1)).unwrap()
    }

    #[test]
    fn reads_booked_incoming_payments_with_the_numbers_they_name() {
        let read: Vec<_> = payments(EXAMPLE)
            .into_iter()
            .map(|entry| {
                (
                    entry.payment.amount.amount(),
                    entry.payment.payment_date,
                    entry.payer.unwrap_or_default(),
                    entry.payment.reference,
                    entry.numbers.into_iter().collect::<Vec<_>>().join(","),
                )
            })
            .collect();
        let expected = [
            (
                "9.69",
                "2027-01-11",
                "Synthetic Customer",
                "Rechnung INV-00000001 vom 17.12.2026",
                "INV-00000001",
            ),
            (
                "250.00",
                "2027-01-11",
                "Example Trading GmbH",
                "inv 7 Teilzahlung",
                "INV-00000007",
            ),
            (
                "19.90",
                "2027-01-12",
                "Example Payer A",
                "INV-0000 0012",
                "INV-00000000,INV-00000012",
            ),
            ("5.00", "2027-01-12", "Example Payer B", "Danke", ""),
            (
                "1200.50",
                "2027-01-13",
                "Example Holding",
                "INV-00000003 INV-00000004",
                "INV-00000003,INV-00000004",
            ),
        ]
        .map(|(amount, date, payer, text, numbers)| {
            (
                amount.into(),
                date.into(),
                payer.into(),
                text.into(),
                numbers.into(),
            )
        });
        assert_eq!(read, expected);
    }

    #[test]
    fn the_same_entry_keeps_its_id_and_equal_payments_differ() {
        let ids = |file: &str| -> Vec<Uuid> {
            payments(file)
                .iter()
                .map(|entry| entry.payment.command_id)
                .collect()
        };
        let all = ids(EXAMPLE);
        // Another file that starts later holds the same entries.
        let start = EXAMPLE.find("<Ntry>").unwrap();
        let second = start + 1 + EXAMPLE[start + 1..].find("<Ntry>").unwrap();
        let later = format!("{}{}", &EXAMPLE[..start], &EXAMPLE[second..]);
        assert_eq!(ids(&later), all[1..]);
        let entry = &EXAMPLE[start..second];
        let doubled = EXAMPLE.replace(entry, &entry.repeat(2));
        let twice = ids(&doubled);
        assert_eq!(twice[0], all[0]);
        assert_ne!(twice[1], all[0]);
        // Both can be recorded, the second one after a look at it.
        let doubts: Vec<_> = payments(&doubled).iter().map(|entry| entry.doubt).collect();
        assert_eq!(doubts[..3], [None, Some(Doubt::Repeated), None]);
        // The same reference of the bank is the same entry, however the payer is spelled.
        let name = entry.split("<Nm>").nth(1).unwrap();
        let name = name.split("</Nm>").next().unwrap();
        let respelled = entry.replace(name, &name.to_uppercase());
        assert_ne!(respelled, entry);
        let both = payments(&EXAMPLE.replace(entry, &format!("{entry}{respelled}")));
        assert_eq!(both[1].doubt, Some(Doubt::Repeated));
        let second: Vec<bool> = payments(&doubled)
            .iter()
            .map(|entry| entry.payment.second_payment)
            .collect();
        assert_eq!(second[..3], [true, true, false]);
        let elsewhere = read(EXAMPLE.as_bytes(), Uuid::from_u128(2)).unwrap();
        assert_ne!(elsewhere[0].payment.command_id, all[0]);
    }

    #[test]
    fn every_payment_can_be_recorded_as_it_is() {
        let long = EXAMPLE.replace("Danke", &"ä ".repeat(200));
        let today = parse_date("2027-01-31").unwrap();
        assert!(
            payments(&long)
                .iter()
                .all(|entry| entry.payment.valid(today))
        );
    }

    #[test]
    fn an_entry_of_nothing_and_a_foreign_part_do_not_stop_the_file() {
        let whole = r#"<Amt Ccy="EUR">250</Amt>"#;
        let part = r#"<Amt Ccy="EUR">19.90</Amt>"#;
        assert!(EXAMPLE.contains(whole) && EXAMPLE.contains(part));
        let changed = EXAMPLE
            .replace(whole, r#"<Amt Ccy="EUR">0.00</Amt>"#)
            .replace(part, r#"<Amt Ccy="CHF">19.90</Amt>"#);
        let amounts: Vec<_> = payments(&changed)
            .iter()
            .map(|entry| entry.payment.amount.amount())
            .collect();
        assert_eq!(amounts, ["9.69", "24.90", "1200.50"]);
    }

    #[test]
    fn parts_that_do_not_add_up_stay_one_payment() {
        let part = r#"<Amt Ccy="EUR">19.90</Amt>"#;
        let changed = EXAMPLE.replace(part, r#"<Amt Ccy="EUR">29.90</Amt>"#);
        let entry = &payments(&changed)[2];
        assert_eq!(entry.payment.amount.amount(), "24.90");
        assert_eq!(entry.doubt, Some(Doubt::Total));
        assert!(entry.numbers.is_empty());
    }

    #[test]
    fn a_part_that_takes_money_away_leaves_the_whole_to_a_person() {
        let part = r#"<Amt Ccy="EUR">19.90</Amt>"#;
        assert!(EXAMPLE.contains(part));
        let changed = EXAMPLE.replace(part, &format!("{part}<CdtDbtInd>DBIT</CdtDbtInd>"));
        let entry = &payments(&changed)[2];
        assert_eq!(entry.payment.amount.amount(), "24.90");
        assert_eq!(entry.doubt, Some(Doubt::Total));
    }

    #[test]
    fn reads_every_number_and_that_money_goes_back() {
        let of = |text: &str| payments(&EXAMPLE.replace("Danke", text)).remove(3);
        let numbers = |text: &str| Vec::from_iter(of(text).numbers);
        assert_eq!(
            numbers("Rechnungen INV-00000004 und 00000003"),
            ["INV-00000003", "INV-00000004"]
        );
        assert!(numbers("Kunde 00000003").is_empty());
        let orders = |text: &str| Vec::from_iter(of(text).orders);
        assert_eq!(
            orders("Anzahlung SO-00000021, so-7"),
            ["SO-00000007", "SO-00000021"]
        );
        assert!(orders("Also 12 Stück, so 5 wie besprochen, ISO-9001").is_empty());
        assert_eq!(
            numbers("INV-00000004 zu SO-00000021"),
            ["INV-00000004"],
            "an order number is no invoice number"
        );
        assert_eq!(of("Storno INV-00000004").doubt, Some(Doubt::Reversal));
        assert_eq!(of("Gutschrift INV-00000004").doubt, Some(Doubt::Reversal));
        let both =
            "<Ustrd>siehe Anlage</Ustrd><Strd><RfrdDocInf><Nb>INV-4</Nb></RfrdDocInf></Strd>";
        let entry = payments(&EXAMPLE.replace("<Ustrd>Danke</Ustrd>", both)).remove(3);
        assert_eq!(entry.payment.reference, "siehe Anlage");
        assert_eq!(Vec::from_iter(entry.numbers), ["INV-00000004"]);
    }

    #[test]
    fn refuses_what_it_cannot_read_exactly() {
        let refused = |file: &str| read(file.as_bytes(), Uuid::from_u128(1)).unwrap_err();
        assert_eq!(refused("Date;Amount"), Unreadable::Malformed);
        assert_eq!(refused("<!DOCTYPE a><a/>"), Unreadable::Malformed);
        assert_eq!(refused("<Document/>"), Unreadable::NotStatement);
        let amount = r#"<Amt Ccy="EUR">9.69</Amt>"#;
        assert!(EXAMPLE.contains(amount));
        for (changed, reason) in [
            (r#"<Amt Ccy="CHF">9.69</Amt>"#, Unreadable::Currency),
            (r#"<Amt Ccy="EUR">9.695</Amt>"#, Unreadable::Entry),
            ("", Unreadable::Entry),
        ] {
            assert_eq!(refused(&EXAMPLE.replace(amount, changed)), reason);
        }
    }
}
