//! The booking-batch CSV that German tax advisors import ("Buchungsstapel", format 700,
//! category 21), and a ZIP with that file and the invoice documents it refers to.
//!
//! Not Another Business System keeps no ledger: a batch is generated on demand from invoices and holds one row per
//! invoice and VAT rate with the gross amount. Accounts stay empty unless the company configures
//! them; the advisor completes the rest in their own software.
use encoding_rs::WINDOWS_1252;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    io::{self, Cursor, Write},
};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

/// Largest booking text the format takes.
const MAX_TEXT: usize = 60;
/// Largest document field ("Belegfeld 1") the format takes.
const MAX_DOCUMENT: usize = 36;

/// A calendar date.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Date {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

impl Date {
    /// The date at the start of an ISO text: `2026-11-30` or `2026-11-30T12:00:00Z`.
    pub fn parse(text: &str) -> Option<Self> {
        let date = text.get(..10)?;
        let bytes = date.as_bytes();
        if bytes[4] != b'-' || bytes[7] != b'-' {
            return None;
        }
        let number = |range: std::ops::Range<usize>| -> Option<u16> {
            let part = date.get(range)?;
            part.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| part.parse().ok())?
        };
        let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
            2 => 28,
            _ => return None,
        };
        (year >= 1900 && (1..=days).contains(&day)).then_some(Self {
            year,
            month: month as u8,
            day: day as u8,
        })
    }

    fn compact(self) -> String {
        format!("{:04}{:02}{:02}", self.year, self.month, self.day)
    }
}

impl std::fmt::Display for Date {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// Whether a batch holds outgoing (sales) or incoming (supplier) invoices.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    /// Customer invoices: the customer account is debited.
    Outgoing,
    /// Supplier invoices: the supplier account is credited.
    Incoming,
}

impl Direction {
    /// The usual tax keys of the standard charts: output VAT 19 % = 3, 7 % = 2; input VAT
    /// 19 % = 9, 7 % = 8. Other rates get none.
    fn default_tax_key(self, rate: &str) -> Option<&'static str> {
        match (self, rate) {
            (Self::Outgoing, "19") => Some("3"),
            (Self::Outgoing, "7") => Some("2"),
            (Self::Incoming, "19") => Some("9"),
            (Self::Incoming, "7") => Some("8"),
            _ => None,
        }
    }
}

/// The company's minimal account mapping. Everything is optional; what is missing stays empty
/// in the batch for the advisor to complete.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The advisor's number in the header (1001–9999999).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_number: Option<String>,
    /// The company's client number at the advisor (1–99999).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_number: Option<String>,
    /// Length of general ledger account numbers (4–8, default 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_length: Option<u8>,
    /// The customer or supplier account for every row ("Konto").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partner_account: Option<String>,
    /// Revenue or expense account per VAT rate ("Gegenkonto"), e.g. `{"19": "8400"}`; for invoices
    /// without VAT also per reason: `eu_delivery`, `reverse_charge`, `export`. Granted cash
    /// discounts and what was billed in advance have their own with the prefixes [`DISCOUNT`] and
    /// [`PROGRESS`], e.g. `discount_19`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, String>,
    /// Tax key per VAT rate ("BU-Schlüssel"). Replaces the defaults (3/2 outgoing, 9/8
    /// incoming) when given; an empty map sends no tax keys, e.g. for automatic accounts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tax_keys: Option<BTreeMap<String, String>>,
}

fn digits(value: &str, lengths: std::ops::RangeInclusive<usize>) -> bool {
    lengths.contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
}

/// Invoices without VAT have an account of their own per reason instead of per rate.
const TAX_FREE: [&str; 3] = ["eu_delivery", "reverse_charge", "export"];

/// Before the key of a rate or reason: a cash discount granted on it.
pub const DISCOUNT: &str = "discount_";

/// Before the key of a rate or reason: what was billed in advance on it.
pub const PROGRESS: &str = "progress_";

/// The rate or reason a key is about.
fn base(key: &str) -> &str {
    let own = [DISCOUNT, PROGRESS];
    own.iter()
        .find_map(|own| key.strip_prefix(own))
        .unwrap_or(key)
}

fn valid_rate(rate: &str) -> bool {
    let rate = base(rate);
    TAX_FREE.contains(&rate)
        || rate_key(rate) == rate
            && (1..=6).contains(&rate.len())
            && rate.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

/// The key of a VAT breakdown by its category in EN 16931: the reason where a business abroad
/// is billed without VAT, else the rate.
pub fn category_key(category: &str, percent: &str) -> String {
    match category {
        "K" => "eu_delivery".to_owned(),
        "AE" => "reverse_charge".to_owned(),
        "G" => "export".to_owned(),
        _ => rate_key(percent),
    }
}

impl Settings {
    pub fn valid(&self) -> bool {
        let length = usize::from(self.account_length.unwrap_or(4));
        (4..=8).contains(&length)
            && self.advisor_number.as_deref().is_none_or(|number| {
                digits(number, 4..=7) && number.parse::<u32>().is_ok_and(|n| n >= 1001)
            })
            && self.client_number.as_deref().is_none_or(|number| {
                digits(number, 1..=5) && number.parse::<u32>().is_ok_and(|n| n >= 1)
            })
            && self
                .partner_account
                .as_deref()
                .is_none_or(|account| digits(account, 1..=9))
            && self.accounts.len() <= 30
            && self
                .accounts
                .iter()
                .all(|(rate, account)| valid_rate(rate) && digits(account, 1..=9))
            && self.tax_keys.as_ref().is_none_or(|keys| {
                keys.len() <= 30
                    && keys
                        .iter()
                        .all(|(rate, key)| valid_rate(rate) && digits(key, 1..=4))
            })
    }

    fn tax_key(&self, direction: Direction, rate: &str) -> String {
        match &self.tax_keys {
            Some(keys) => {
                let key = keys.get(rate).or_else(|| keys.get(base(rate)));
                key.cloned().unwrap_or_default()
            }
            None => direction
                .default_tax_key(base(rate))
                .unwrap_or_default()
                .to_owned(),
        }
    }
}

/// A VAT rate as a map key: `19.00` → `19`, `7.0` → `7`, `5.50` → `5.5`.
pub fn rate_key(percent: &str) -> String {
    let percent = percent.trim();
    match percent.split_once('.') {
        Some((whole, fraction)) => {
            let fraction = fraction.trim_end_matches('0');
            if fraction.is_empty() {
                whole.to_owned()
            } else {
                format!("{whole}.{fraction}")
            }
        }
        None => percent.to_owned(),
    }
}

/// When the batch was made: an RFC 3339 UTC timestamp such as `2026-12-18T10:11:12.345Z`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Created {
    date: Date,
    time: [u8; 3],
    millis: u16,
}

impl Created {
    pub fn parse(text: &str) -> Option<Self> {
        let date = Date::parse(text)?;
        let rest = text.get(10..)?.strip_prefix('T')?.strip_suffix('Z')?;
        let (clock, fraction) = rest.split_once('.').unwrap_or((rest, ""));
        let mut time = [0u8; 3];
        let mut parts = clock.split(':');
        for (slot, max) in time.iter_mut().zip([23, 59, 60]) {
            let part = parts.next()?;
            if part.len() != 2 {
                return None;
            }
            *slot = part.parse().ok().filter(|value| *value <= max)?;
        }
        if parts.next().is_some() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let millis = format!("{:0<3}", fraction.get(..3).unwrap_or(fraction))
            .parse()
            .ok()?;
        Some(Self { date, time, millis })
    }

    fn compact(self) -> String {
        format!(
            "{}{:02}{:02}{:02}{:03}",
            self.date.compact(),
            self.time[0],
            self.time[1],
            self.time[2],
            self.millis
        )
    }
}

/// One invoice or credit note in a batch.
#[derive(Clone, Debug)]
pub struct Document {
    /// The invoice number as the document field shows it; see [`document_field`].
    pub number: String,
    pub date: Date,
    /// The due date goes into the second document field for open-item matching.
    pub due: Option<Date>,
    /// The customer's or supplier's name, the booking text.
    pub partner: String,
    /// A credit note reverses debit and credit.
    pub credit_note: bool,
    /// The gross amount (net plus VAT) in cents per VAT rate key, see [`rate_key`], or per
    /// reason for sales without VAT.
    pub gross_by_rate: Vec<(String, i128)>,
}

/// The documents that need an account for one VAT rate or tax case.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AccountCase {
    /// The key of the account in [`Settings::accounts`].
    pub key: String,
    pub document_numbers: Vec<String>,
}

/// Which accounts a batch of these documents asks for, by key.
pub fn account_cases(documents: &[Document]) -> Vec<AccountCase> {
    let mut cases = BTreeMap::<&str, Vec<String>>::new();
    for document in documents {
        for (key, cents) in &document.gross_by_rate {
            let numbers = cases.entry(key).or_default();
            if *cents != 0 && numbers.last() != Some(&document.number) {
                numbers.push(document.number.clone());
            }
        }
    }
    cases
        .into_iter()
        .filter(|(_, numbers)| !numbers.is_empty())
        .map(|(key, document_numbers)| AccountCase {
            key: key.to_owned(),
            document_numbers,
        })
        .collect()
}

/// What a batch is for and who made it.
pub struct Batch<'a> {
    pub direction: Direction,
    pub created: Created,
    pub exported_by: &'a str,
    pub from: Date,
    pub to: Date,
    pub label: &'a str,
    pub settings: &'a Settings,
}

/// The document field: at most 36 of the characters the format allows (letters, digits and
/// `$ & % * + - / .`); every other character becomes `-`.
pub fn document_field(number: &str) -> String {
    number
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || "$&%*+-/.".contains(ch) {
                ch
            } else {
                '-'
            }
        })
        .take(MAX_DOCUMENT)
        .collect()
}

/// A text field: quoted, without quotes, control characters or characters Windows-1252 lacks.
fn text(value: &str, max: usize) -> String {
    let mut buffer = [0u8; 4];
    let cleaned: String = value
        .chars()
        .map(|ch| match ch {
            '"' => '\'',
            ch if ch.is_control() => ' ',
            ch if WINDOWS_1252.encode(ch.encode_utf8(&mut buffer)).2 => '?',
            ch => ch,
        })
        .take(max)
        .collect();
    format!("\"{}\"", cleaned.trim_end())
}

fn amount(cents: i128) -> String {
    let cents = cents.unsigned_abs();
    format!("{},{:02}", cents / 100, cents % 100)
}

const COLUMNS: [&str; 14] = [
    "Umsatz (ohne Soll/Haben-Kz)",
    "Soll/Haben-Kennzeichen",
    "WKZ Umsatz",
    "Kurs",
    "Basis-Umsatz",
    "WKZ Basis-Umsatz",
    "Konto",
    "Gegenkonto (ohne BU-Schlüssel)",
    "BU-Schlüssel",
    "Belegdatum",
    "Belegfeld 1",
    "Belegfeld 2",
    "Skonto",
    "Buchungstext",
];

impl Batch<'_> {
    fn header(&self) -> String {
        let settings = self.settings;
        let fiscal_year = Date {
            year: self.from.year,
            month: 1,
            day: 1,
        };
        [
            "\"EXTF\"".to_owned(),
            "700".into(),
            "21".into(),
            "\"Buchungsstapel\"".into(),
            "13".into(),
            self.created.compact(),
            String::new(),
            "\"RE\"".into(),
            text(self.exported_by, 25),
            "\"\"".into(),
            settings.advisor_number.clone().unwrap_or_default(),
            settings.client_number.clone().unwrap_or_default(),
            fiscal_year.compact(),
            settings.account_length.unwrap_or(4).to_string(),
            self.from.compact(),
            self.to.compact(),
            text(self.label, 30),
            "\"\"".into(),
            "1".into(),
            "0".into(),
            "0".into(),
            "\"EUR\"".into(),
            String::new(),
            "\"\"".into(),
            String::new(),
            String::new(),
            "\"\"".into(),
            String::new(),
            String::new(),
            "\"\"".into(),
            "\"\"".into(),
        ]
        .join(";")
    }

    /// The partner's name. A company that names accounts reads there which one is missing; one
    /// that names none leaves them all to the advisor.
    fn booking_text(&self, key: &str, partner: &str) -> String {
        let accounts = &self.settings.accounts;
        if accounts.is_empty() || accounts.contains_key(key) {
            return partner.to_owned();
        }
        let what = match base(key) {
            "eu_delivery" => "EU-Lieferung".to_owned(),
            "reverse_charge" => "Kunde schuldet USt.".to_owned(),
            "export" => "Ausfuhr".to_owned(),
            rate => format!("{} % USt.", rate.replace('.', ",")),
        };
        let kind = if key.starts_with(DISCOUNT) {
            "Skonto "
        } else if key.starts_with(PROGRESS) {
            "Abschlag "
        } else {
            ""
        };
        format!("KONTO FEHLT ({kind}{what}) {partner}")
    }

    /// The rows of one document: one per VAT rate with a non-zero amount.
    fn rows(&self, document: &Document) -> Vec<String> {
        let settings = self.settings;
        let outgoing = self.direction == Direction::Outgoing;
        document
            .gross_by_rate
            .iter()
            .filter(|(_, cents)| *cents != 0)
            .map(|(rate, cents)| {
                let debit = outgoing ^ document.credit_note ^ (*cents < 0);
                [
                    amount(*cents),
                    if debit { "\"S\"" } else { "\"H\"" }.to_owned(),
                    "\"EUR\"".into(),
                    String::new(),
                    String::new(),
                    "\"\"".into(),
                    settings.partner_account.clone().unwrap_or_default(),
                    settings.accounts.get(rate).cloned().unwrap_or_default(),
                    text(&settings.tax_key(self.direction, rate), 4),
                    format!("{:02}{:02}", document.date.day, document.date.month),
                    text(&document_field(&document.number), MAX_DOCUMENT),
                    text(
                        &document.due.map_or_else(String::new, |due| {
                            format!("{:02}{:02}{:02}", due.day, due.month, due.year % 100)
                        }),
                        12,
                    ),
                    String::new(),
                    text(&self.booking_text(rate, &document.partner), MAX_TEXT),
                ]
                .join(";")
            })
            .collect()
    }

    /// The batch file in Windows-1252 with CRLF line ends, as the import expects.
    pub fn render(&self, documents: &[Document]) -> Vec<u8> {
        let mut lines = vec![self.header(), COLUMNS.join(";")];
        for document in documents {
            lines.extend(self.rows(document));
        }
        let mut csv = lines.join("\r\n");
        csv.push_str("\r\n");
        WINDOWS_1252.encode(&csv).0.into_owned()
    }

    /// The file name: `EXTF_Buchungsstapel_<label>_<from>_<to>.csv`.
    pub fn file_name(&self, label: &str) -> String {
        format!(
            "EXTF_Buchungsstapel_{label}_{}_{}.csv",
            self.from.compact(),
            self.to.compact()
        )
    }
}

/// A ZIP archive with the batch and the documents, each named after its document field.
pub struct Archive {
    writer: ZipWriter<Cursor<Vec<u8>>>,
    names: HashSet<String>,
}

impl Default for Archive {
    fn default() -> Self {
        Self {
            writer: ZipWriter::new(Cursor::new(Vec::new())),
            names: HashSet::new(),
        }
    }
}

impl Archive {
    /// Adds a file under `name`; a name already used gets `_2`, `_3`, … before its extension.
    /// Returns the name used.
    pub fn add(&mut self, name: &str, bytes: &[u8]) -> io::Result<String> {
        let (stem, extension) = name.rsplit_once('.').unwrap_or((name, ""));
        let dot = if extension.is_empty() { "" } else { "." };
        let mut unique = name.to_owned();
        let mut counter = 1;
        while !self.names.insert(unique.clone()) {
            counter += 1;
            unique = format!("{stem}_{counter}{dot}{extension}");
        }
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        self.writer
            .start_file(unique.as_str(), options)
            .map_err(io::Error::other)?;
        self.writer.write_all(bytes)?;
        Ok(unique)
    }

    pub fn finish(self) -> io::Result<Vec<u8>> {
        Ok(self.writer.finish().map_err(io::Error::other)?.into_inner())
    }
}

/// The archive path of a document: `documents/<document field>.<extension>`, with `/`
/// replaced so the field stays one file name.
pub fn document_path(number: &str, extension: &str) -> String {
    format!(
        "documents/{}.{extension}",
        document_field(number).replace('/', "-")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(text: &str) -> Date {
        Date::parse(text).unwrap()
    }

    #[test]
    fn renders_header_columns_and_rows() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "advisor_number": "1001", "client_number": "1",
            "partner_account": "10000", "accounts": {"19": "8400"}
        }))
        .unwrap();
        assert!(settings.valid());
        let batch = Batch {
            direction: Direction::Outgoing,
            created: Created::parse("2026-12-01T08:09:10.5Z").unwrap(),
            exported_by: "Erika \"E\" Muster",
            from: date("2026-11-01"),
            to: date("2026-11-30"),
            label: "Customer invoices",
            settings: &settings,
        };
        let documents = [Document {
            number: "INV-00000001".into(),
            date: date("2026-11-05"),
            due: Some(date("2026-12-05")),
            partner: "Müller Maschinen GmbH; Werk 2".into(),
            credit_note: false,
            gross_by_rate: vec![("19".into(), 11900), ("7".into(), 107), ("0".into(), 0)],
        }];
        let cases = account_cases(&documents);
        let keys: Vec<&str> = cases.iter().map(|case| case.key.as_str()).collect();
        assert_eq!(keys, ["19", "7"], "no account for a zero amount");
        assert_eq!(cases[0].document_numbers, ["INV-00000001"]);
        let bytes = batch.render(&documents);
        let (csv, _, errors) = WINDOWS_1252.decode(&bytes);
        assert!(!errors);
        let lines: Vec<_> = csv.split("\r\n").collect();
        assert_eq!(
            lines[0],
            "\"EXTF\";700;21;\"Buchungsstapel\";13;20261201080910500;;\"RE\";\"Erika 'E' Muster\";\"\";1001;1;20260101;4;20261101;20261130;\"Customer invoices\";\"\";1;0;0;\"EUR\";;\"\";;;\"\";;;\"\";\"\""
        );
        assert_eq!(lines[0].split(';').count(), 31);
        assert!(lines[1].starts_with("Umsatz (ohne Soll/Haben-Kz);Soll/Haben-Kennzeichen;"));
        assert_eq!(
            lines[2],
            "119,00;\"S\";\"EUR\";;;\"\";10000;8400;\"3\";0511;\"INV-00000001\";\"051226\";;\"Müller Maschinen GmbH; Werk 2\""
        );
        assert_eq!(
            lines[3],
            "1,07;\"S\";\"EUR\";;;\"\";10000;;\"2\";0511;\"INV-00000001\";\"051226\";;\"KONTO FEHLT (7 % USt.) Müller Maschinen GmbH; Werk 2\""
        );
        assert_eq!(
            batch.booking_text("discount_19", "A"),
            "KONTO FEHLT (Skonto 19 % USt.) A"
        );
        assert_eq!(
            lines.len(),
            5,
            "no row for a zero amount, then a final CRLF"
        );
        assert_eq!(
            bytes.iter().filter(|b| **b == 0xFC).count(),
            4,
            "ü in Windows-1252"
        );
    }

    #[test]
    fn incoming_credit_notes_and_tax_key_overrides() {
        let settings = Settings {
            tax_keys: Some(BTreeMap::new()),
            ..Settings::default()
        };
        let batch = Batch {
            direction: Direction::Incoming,
            created: Created::parse("2026-12-01T08:09:10Z").unwrap(),
            exported_by: "",
            from: date("2026-11-01"),
            to: date("2026-11-30"),
            label: "Supplier invoices",
            settings: &settings,
        };
        let invoice = Document {
            number: "RE 2026/17 – A".into(),
            date: date("2026-11-05"),
            due: None,
            partner: "Example Sensors GmbH".into(),
            credit_note: false,
            gross_by_rate: vec![("19".into(), 5950)],
        };
        let credit = Document {
            credit_note: true,
            ..invoice.clone()
        };
        let rows = batch.rows(&invoice);
        assert_eq!(
            rows[0],
            "59,50;\"H\";\"EUR\";;;\"\";;;\"\";0511;\"RE-2026/17---A\";\"\";;\"Example Sensors GmbH\""
        );
        assert!(batch.rows(&credit)[0].starts_with("59,50;\"S\";"));
        assert_eq!(Settings::default().tax_key(Direction::Incoming, "19"), "9");
        assert_eq!(
            Settings::default().tax_key(Direction::Outgoing, "discount_19"),
            "3"
        );
        assert_eq!(
            document_path("RE 2026/17", "pdf"),
            "documents/RE-2026-17.pdf"
        );
    }

    #[test]
    fn validates_settings_dates_and_rates() {
        assert_eq!(rate_key("19.00"), "19");
        assert_eq!(rate_key("5.50"), "5.5");
        assert!(Date::parse("2026-02-29").is_none());
        assert!(Date::parse("2028-02-29").is_some());
        assert!(Created::parse("2026-12-01T08:09:10+01:00").is_none());
        let bad = [
            serde_json::json!({"advisor_number": "999"}),
            serde_json::json!({"client_number": "123456"}),
            serde_json::json!({"accounts": {"19.0": "8400"}}),
            serde_json::json!({"accounts": {"19": "84a0"}}),
            serde_json::json!({"accounts": {"K": "3425"}}),
            serde_json::json!({"accounts": {"discount_": "8730"}}),
            serde_json::json!({"account_length": 9}),
        ];
        for value in bad {
            let settings: Settings = serde_json::from_value(value).unwrap();
            assert!(!settings.valid());
        }
    }

    #[test]
    fn invoices_without_vat_go_by_their_reason() {
        assert_eq!(category_key("K", "0.00"), "eu_delivery");
        assert_eq!(category_key("AE", "0"), "reverse_charge");
        assert_eq!(category_key("G", "0"), "export");
        assert_eq!(category_key("E", "0.00"), "0");
        assert_eq!(category_key("S", "19.00"), "19");
    }

    #[test]
    fn archive_names_are_unique() {
        let mut archive = Archive::default();
        assert_eq!(
            archive.add("documents/A.pdf", b"1").unwrap(),
            "documents/A.pdf"
        );
        assert_eq!(
            archive.add("documents/A.pdf", b"2").unwrap(),
            "documents/A_2.pdf"
        );
        let bytes = archive.finish().unwrap();
        assert!(bytes.starts_with(b"PK"));
    }
}
