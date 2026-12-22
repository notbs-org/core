//! One table as a file a spreadsheet program opens: XLSX, or CSV as Excel reads it in the
//! language of the person.
use axum::{
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use std::io::{Cursor, Write};
use time::{Date, Month, OffsetDateTime};

/// The rows a file holds, for whoever names them ("142 rows").
pub const ROWS_HEADER: &str = "nabs-rows";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Xlsx,
    Csv,
}

impl Format {
    fn media_type(self) -> &'static str {
        match self {
            Self::Xlsx => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            Self::Csv => "text/csv; charset=utf-8",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Xlsx => "xlsx",
            Self::Csv => "csv",
        }
    }
}

/// The language of headings, words, numbers and dates in the file.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    #[default]
    De,
    En,
}

impl Language {
    pub fn say(self, Label { en, de }: Label) -> &'static str {
        match self {
            Self::De => de,
            Self::En => en,
        }
    }
}

/// A word in both languages.
#[derive(Clone, Copy, Debug)]
pub struct Label {
    pub en: &'static str,
    pub de: &'static str,
}

pub const fn label(en: &'static str, de: &'static str) -> Label {
    Label { en, de }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Empty,
    Text(String),
    /// An exact decimal with a point, such as `-12.5`; every digit is kept.
    Number(String),
    /// An amount of money, shown with two decimals.
    Money(String),
    /// `YYYY-MM-DD`.
    Date(String),
}

impl Cell {
    pub fn text(value: impl Into<String>) -> Self {
        let value = value.into();
        if value.is_empty() {
            Self::Empty
        } else {
            Self::Text(value)
        }
    }

    /// The value as a number, or as text when it is none.
    pub(crate) fn checked(self) -> Self {
        match self {
            Self::Number(value) | Self::Money(value) if !decimal(&value) => Self::text(value),
            Self::Date(value) if day(&value).is_none() => Self::text(value),
            cell => cell,
        }
    }
}

fn decimal(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, "0"));
    !whole.is_empty()
        && !fraction.is_empty()
        && whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
}

fn day(value: &str) -> Option<Date> {
    let part = |range: std::ops::Range<usize>| value.get(range)?.parse::<u16>().ok();
    if value.len() != 10 {
        return None;
    }
    let month = Month::try_from(u8::try_from(part(5..7)?).ok()?).ok()?;
    Date::from_calendar_date(
        i32::from(part(0..4)?),
        month,
        u8::try_from(part(8..10)?).ok()?,
    )
    .ok()
}

/// A table with one heading row. `notes` stand above it, such as "Internal".
#[derive(Clone, Debug, Default)]
pub struct Table {
    /// Names the sheet and the file.
    pub name: String,
    pub notes: Vec<String>,
    pub header: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
}

impl Table {
    /// The download: `NAME-2026-12-22.xlsx`, never cached.
    pub fn download(self, format: Format, language: Language) -> Response {
        let rows = self.rows.len();
        let bytes = match format {
            Format::Xlsx => self.xlsx(),
            Format::Csv => self.csv(language),
        };
        let Ok(bytes) = bytes else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        let name: String = self
            .name
            .chars()
            .map(|c| match c {
                'ä' => "ae".to_owned(),
                'ö' => "oe".to_owned(),
                'ü' => "ue".to_owned(),
                'Ä' => "Ae".to_owned(),
                'Ö' => "Oe".to_owned(),
                'Ü' => "Ue".to_owned(),
                'ß' => "ss".to_owned(),
                c if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') => c.to_string(),
                _ => "-".to_owned(),
            })
            .collect();
        let today = OffsetDateTime::now_utc().date();
        let mut response = bytes.into_response();
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(format.media_type()),
        );
        if let Ok(value) = HeaderValue::try_from(format!(
            "attachment; filename=\"{name}-{today}.{}\"",
            format.extension()
        )) {
            headers.insert(header::CONTENT_DISPOSITION, value);
        }
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(ROWS_HEADER, HeaderValue::from(rows));
        response
    }

    /// As Excel opens it by a double click: German Excel splits at semicolons and reads a
    /// decimal comma, English Excel splits at commas; the byte order mark tells it the encoding.
    pub fn csv(&self, language: Language) -> std::io::Result<Vec<u8>> {
        let mut writer = csv::WriterBuilder::new()
            .flexible(true)
            .delimiter(match language {
                Language::De => b';',
                Language::En => b',',
            })
            .terminator(csv::Terminator::CRLF)
            .from_writer(b"\xEF\xBB\xBF".to_vec());
        for note in &self.notes {
            writer.write_record([inert(note)])?;
        }
        writer.write_record(self.header.iter().map(|name| inert(name)))?;
        for row in &self.rows {
            writer.write_record(row.iter().map(|cell| match cell.clone().checked() {
                Cell::Empty => String::new(),
                Cell::Text(text) => inert(&text),
                cell @ (Cell::Number(_) | Cell::Money(_)) => {
                    let value = plain(cell);
                    match language {
                        Language::De => value.replace('.', ","),
                        Language::En => value,
                    }
                }
                Cell::Date(value) if language == Language::De => {
                    format!("{}.{}.{}", &value[8..10], &value[5..7], &value[..4])
                }
                Cell::Date(value) => value,
            }))?;
        }
        writer.into_inner().map_err(|error| error.into_error())
    }

    pub fn xlsx(&self) -> std::io::Result<Vec<u8>> {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let sheet: String = self
            .name
            .chars()
            .filter(|c| !matches!(c, '[' | ']' | ':' | '*' | '?' | '/' | '\\' | '\''))
            .take(31)
            .collect();
        let workbook = format!(
            "{XML}<workbook xmlns=\"{MAIN}\" xmlns:r=\"{RELATIONS}\"><sheets><sheet name=\"{}\" \
             sheetId=\"1\" r:id=\"rId1\"/></sheets></workbook>",
            escape(&sheet)
        );
        for (path, content) in [
            ("[Content_Types].xml", format!("{XML}{CONTENT_TYPES}")),
            ("_rels/.rels", format!("{XML}{ROOT_RELATIONS}")),
            ("xl/workbook.xml", workbook),
            (
                "xl/_rels/workbook.xml.rels",
                format!("{XML}{BOOK_RELATIONS}"),
            ),
            ("xl/styles.xml", format!("{XML}{STYLES}")),
            ("xl/worksheets/sheet1.xml", self.sheet()),
        ] {
            archive.start_file(path, options)?;
            archive.write_all(content.as_bytes())?;
        }
        Ok(archive.finish()?.into_inner())
    }

    fn sheet(&self) -> String {
        let columns = self.header.len();
        let mut widths = vec![0; columns];
        let mut rows = String::new();
        let mut number = 0;
        let mut write = |cells: &[Cell], style: Option<u8>, measured: bool| {
            number += 1;
            rows.push_str(&format!("<row r=\"{number}\">"));
            for (index, cell) in cells.iter().enumerate() {
                let at = format!("{}{number}", column(index));
                let cell = cell.clone().checked();
                let (width, xml) = match &cell {
                    Cell::Empty => (0, String::new()),
                    Cell::Text(text) => (
                        text.lines()
                            .map(|line| line.chars().count())
                            .max()
                            .unwrap_or(0),
                        format!(
                            "<c r=\"{at}\" t=\"inlineStr\"{}><is><t xml:space=\"preserve\">{}</t></is></c>",
                            style.map(|s| format!(" s=\"{s}\"")).unwrap_or_default(),
                            escape(text)
                        ),
                    ),
                    Cell::Number(value) => {
                        (value.len(), format!("<c r=\"{at}\"><v>{value}</v></c>"))
                    }
                    Cell::Money(value) => (
                        value.len() + 3,
                        format!("<c r=\"{at}\" s=\"{MONEY}\"><v>{value}</v></c>"),
                    ),
                    Cell::Date(value) => (
                        10,
                        day(value)
                            .map(|day| {
                                let serial = day.to_julian_day() - EXCEL_EPOCH;
                                format!("<c r=\"{at}\" s=\"{DATE}\"><v>{serial}</v></c>")
                            })
                            .unwrap_or_default(),
                    ),
                };
                if measured && let Some(widest) = widths.get_mut(index) {
                    *widest = width.max(*widest);
                }
                rows.push_str(&xml);
            }
            rows.push_str("</row>");
            number
        };
        for note in &self.notes {
            write(&[Cell::text(note)], Some(BOLD), false);
        }
        let header: Vec<Cell> = self.header.iter().map(Cell::text).collect();
        let head = write(&header, Some(BOLD), true);
        let mut last = head;
        for row in &self.rows {
            last = write(row, None, true);
        }
        let widths: String = widths
            .iter()
            .enumerate()
            .map(|(index, width)| {
                let at = index + 1;
                let width = (width + 2).clamp(8, 60);
                format!("<col min=\"{at}\" max=\"{at}\" width=\"{width}\" customWidth=\"1\"/>")
            })
            .collect();
        let filter = if columns == 0 {
            String::new()
        } else {
            format!(
                "<autoFilter ref=\"A{head}:{}{last}\"/>",
                column(columns - 1)
            )
        };
        format!(
            "{XML}<worksheet xmlns=\"{MAIN}\"><sheetViews><sheetView workbookViewId=\"0\">\
             <pane ySplit=\"{head}\" topLeftCell=\"A{}\" activePane=\"bottomLeft\" state=\"frozen\"/>\
             </sheetView></sheetViews><cols>{widths}</cols><sheetData>{rows}</sheetData>{filter}\
             </worksheet>",
            head + 1
        )
    }
}

/// `1.234` reads as a thousand in one country and as one and a bit in the next; `1.2340` does
/// not. Money has at least two decimals.
fn plain(cell: Cell) -> String {
    let (mut value, money) = match cell {
        Cell::Money(value) => (value, true),
        Cell::Number(value) | Cell::Text(value) | Cell::Date(value) => (value, false),
        Cell::Empty => return String::new(),
    };
    match value.split_once('.').map(|(_, decimals)| decimals.len()) {
        None if money => value.push_str(".00"),
        Some(1) if money => value.push('0'),
        Some(3) => value.push('0'),
        _ => {}
    }
    value
}

/// A spreadsheet program runs CSV text that starts like a formula. An apostrophe in front
/// keeps it text; the import takes it off again (`nabs-spreadsheet`).
fn inert(text: &str) -> String {
    if text.starts_with(['=', '+', '-', '@', '\t', '\r', '\'']) {
        format!("'{text}")
    } else {
        text.to_owned()
    }
}

const XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";
const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const RELATIONS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const CONTENT_TYPES: &str = "<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
<Default Extension=\"xml\" ContentType=\"application/xml\"/>\
<Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>\
<Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>\
<Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/>\
</Types>";
const ROOT_RELATIONS: &str = "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/>\
</Relationships>";
const BOOK_RELATIONS: &str = "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/>\
<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>\
</Relationships>";
/// The cell styles, by position: plain, bold, money (`#,##0.00`), date (the reader's own way).
const STYLES: &str = "<styleSheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
<fonts count=\"2\"><font><sz val=\"11\"/><name val=\"Calibri\"/></font><font><b/><sz val=\"11\"/><name val=\"Calibri\"/></font></fonts>\
<fills count=\"2\"><fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill></fills>\
<borders count=\"1\"><border><left/><right/><top/><bottom/><diagonal/></border></borders>\
<cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs>\
<cellXfs count=\"4\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/>\
<xf numFmtId=\"0\" fontId=\"1\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyFont=\"1\"/>\
<xf numFmtId=\"4\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/>\
<xf numFmtId=\"14\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/></cellXfs>\
<cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles>\
</styleSheet>";
const BOLD: u8 = 1;
const MONEY: u8 = 2;
const DATE: u8 = 3;
/// The Julian day Excel counts days from (30 December 1899).
const EXCEL_EPOCH: i32 = 2_415_019;

/// `A`, `B`, … `Z`, `AA`.
fn column(index: usize) -> String {
    let letter = char::from(b'A' + u8::try_from(index % 26).unwrap_or(0));
    match index / 26 {
        0 => letter.to_string(),
        before => format!("{}{letter}", column(before - 1)),
    }
}

fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\n' | '\t' => escaped.push(c),
            // XML has no other control characters.
            c if c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}') => {}
            c => escaped.push(c),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Table {
        Table {
            name: "Angebote".to_owned(),
            notes: Vec::new(),
            header: vec![
                "Nummer".into(),
                "Name".into(),
                "Betrag".into(),
                "Bis".into(),
            ],
            rows: vec![
                vec![
                    Cell::text("0012"),
                    Cell::text("Müller; \"Söhne\"\nGmbH & Co"),
                    Cell::Money("-1234.50".into()),
                    Cell::Date("2027-01-20".into()),
                ],
                vec![
                    Cell::text("=1+1"),
                    Cell::Empty,
                    Cell::Money("0.125".into()),
                    Cell::Date("bald".into()),
                ],
            ],
        }
    }

    #[test]
    fn german_excel_reads_the_csv_and_nothing_runs_as_a_formula() {
        let csv = String::from_utf8(table().csv(Language::De).unwrap()).unwrap();
        assert_eq!(
            csv,
            "\u{feff}Nummer;Name;Betrag;Bis\r\n0012;\"Müller; \"\"Söhne\"\"\nGmbH & Co\";-1234,50;\
             20.01.2027\r\n'=1+1;;0,1250;bald\r\n"
        );
        let csv = String::from_utf8(table().csv(Language::En).unwrap()).unwrap();
        assert!(csv.contains("-1234.50,2027-01-20\r\n"), "{csv}");
        for text in ["=A1", "+49 30", "-x", "@SUM(1)", "\tx", "\rx", "'x"] {
            assert_eq!(inert(text), format!("'{text}"));
        }
        assert_eq!(inert("a=b"), "a=b");
        // What only looks like a number is text and made inert too.
        assert_eq!(Cell::Number("-1+1".into()).checked(), Cell::text("-1+1"));
    }

    #[test]
    fn the_workbook_reads_back_with_typed_cells() {
        let bytes = table().xlsx().unwrap();
        let read = nabs_spreadsheet::read(nabs_spreadsheet::XLSX, &bytes).unwrap();
        assert_eq!(read.header, ["Nummer", "Name", "Betrag", "Bis"]);
        assert_eq!(
            read.rows[0].1[..3],
            ["0012", "Müller; \"Söhne\"\nGmbH & Co", "-1234.5"]
        );
        assert_eq!(read.rows[1].1[0], "=1+1");
        assert_eq!(read.rows[1].1[2], "0.1250");
    }

    #[test]
    fn columns_are_counted_like_a_spreadsheet_does() {
        for (index, name) in [(0, "A"), (25, "Z"), (26, "AA"), (701, "ZZ"), (702, "AAA")] {
            assert_eq!(column(index), name);
        }
        assert_eq!(
            day("2027-01-01").unwrap().to_julian_day() - EXCEL_EPOCH,
            46388
        );
    }
}
