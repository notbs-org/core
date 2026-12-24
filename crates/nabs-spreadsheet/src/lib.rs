//! Reads the cells of an uploaded spreadsheet: CSV (UTF-8 or Windows-1252, comma, semicolon or
//! tab separated) or a sheet of an XLSX workbook, by default the first. Everything becomes trimmed text; a
//! number cell is written the way Rust prints it, which keeps every digit the file holds.
use calamine::{Data, Range, Reader, Xlsx, open_workbook_from_rs};
use std::io::{Cursor, Read};

pub const CSV: &str = "text/csv";
pub const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
/// Uncompressed size of all parts of a workbook; a larger one is refused before parsing.
const MAX_UNPACKED_BYTES: u64 = 32 * 1024 * 1024;
const MAX_CELL_CHARS: usize = 1000;

/// The first non-empty row and every later row with at least one value.
#[derive(Debug, PartialEq, Eq)]
pub struct Table {
    pub header: Vec<String>,
    /// The spreadsheet row number (the header row is 1 in a file without leading blank rows)
    /// with the cells of that row.
    pub rows: Vec<(u32, Vec<String>)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Unreadable {
    MediaType,
    Content(&'static str),
}

pub fn read(media_type: &str, bytes: &[u8]) -> Result<Table, Unreadable> {
    read_fitting(media_type, bytes, |_| true)
}

/// Like [`read`], but of a workbook with several sheets the first one whose header `fits`; when
/// none does, the first one, so that the caller can say what is missing.
pub fn read_fitting(
    media_type: &str,
    bytes: &[u8],
    fits: impl Fn(&[String]) -> bool,
) -> Result<Table, Unreadable> {
    let essence = media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        CSV => table(csv_rows(bytes)?),
        XLSX => {
            let mut sheets = xlsx_sheets(bytes)?.into_iter().map(|sheet| table(sheet?));
            let first = sheets
                .next()
                .ok_or(Unreadable::Content("The XLSX file has no sheet"))?;
            let fitting =
                |table: &Result<Table, _>| table.as_ref().is_ok_and(|table| fits(&table.header));
            if fitting(&first) {
                return first;
            }
            sheets.find(fitting).unwrap_or(first)
        }
        _ => Err(Unreadable::MediaType),
    }
}

fn table(rows: Vec<(u32, Vec<String>)>) -> Result<Table, Unreadable> {
    let mut rows = rows
        .into_iter()
        .filter(|(_, cells)| cells.iter().any(|cell| !cell.is_empty()));
    let (_, header) = rows
        .next()
        .ok_or(Unreadable::Content("The file has no header row"))?;
    if rows
        .clone()
        .flat_map(|(_, cells)| cells)
        .chain(header.iter().cloned())
        .any(|cell| cell.chars().count() > MAX_CELL_CHARS)
    {
        return Err(Unreadable::Content("A cell is longer than 1000 characters"));
    }
    Ok(Table {
        header,
        rows: rows.collect(),
    })
}

fn decode(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        // Spreadsheet programs on Windows still save CSV in this code page by default.
        Err(_) => encoding_rs::WINDOWS_1252
            .decode_without_bom_handling(bytes)
            .0
            .into_owned(),
    }
}

/// The separator that occurs most often in the first line; a comma when none does.
fn delimiter(text: &str) -> u8 {
    let first = text.lines().next().unwrap_or_default();
    b";\t,"
        .iter()
        .copied()
        .max_by_key(|separator| first.bytes().filter(|b| b == separator).count())
        .filter(|separator| first.as_bytes().contains(separator))
        .unwrap_or(b',')
}

fn csv_rows(bytes: &[u8]) -> Result<Vec<(u32, Vec<String>)>, Unreadable> {
    // The reader counts lines only at line feeds.
    let text = decode(bytes).replace("\r\n", "\n");
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .delimiter(delimiter(&text))
        .from_reader(text.as_bytes());
    let mut rows = Vec::new();
    for record in reader.records() {
        let record = record.map_err(|_| Unreadable::Content("The CSV file cannot be read"))?;
        // Blank lines are skipped but still counted, as a spreadsheet numbers them.
        let number = record
            .position()
            .and_then(|position| u32::try_from(position.line()).ok())
            .ok_or(Unreadable::Content("The file has too many rows"))?;
        rows.push((
            number,
            record.iter().map(|cell| unquoted(cell.trim())).collect(),
        ));
    }
    Ok(rows)
}

/// An export writes an apostrophe before CSV text that would run as a formula
/// (`nabs-table-export`); it is not part of the value.
fn unquoted(cell: &str) -> String {
    match cell.strip_prefix('\'') {
        Some(text) if text.starts_with(['=', '+', '-', '@', '\t', '\r', '\'']) => text,
        _ => cell,
    }
    .to_owned()
}

type Rows = Vec<(u32, Vec<String>)>;

/// The rows of every sheet, in the order of the workbook.
fn xlsx_sheets(bytes: &[u8]) -> Result<Vec<Result<Rows, Unreadable>>, Unreadable> {
    const UNREADABLE: Unreadable = Unreadable::Content("The XLSX file cannot be read");
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| UNREADABLE)?;
    let mut unpacked = 0_u64;
    for index in 0..archive.len() {
        let mut part = archive.by_index(index).map_err(|_| UNREADABLE)?;
        // Count what really inflates rather than trusting the declared sizes.
        let limit = MAX_UNPACKED_BYTES - unpacked + 1;
        unpacked += std::io::copy(&mut part.by_ref().take(limit), &mut std::io::sink())
            .map_err(|_| UNREADABLE)?;
        if unpacked > MAX_UNPACKED_BYTES {
            return Err(Unreadable::Content(
                "The XLSX file unpacks to more than 32 MiB",
            ));
        }
    }
    let mut workbook: Xlsx<_> =
        open_workbook_from_rs(Cursor::new(bytes)).map_err(|_| UNREADABLE)?;
    let names = workbook.sheet_names();
    Ok(names
        .iter()
        .map(|name| {
            let range = workbook.worksheet_range(name).map_err(|_| UNREADABLE)?;
            sheet_rows(&range)
        })
        .collect())
}

fn sheet_rows(range: &Range<Data>) -> Result<Rows, Unreadable> {
    let (first_row, first_column) = range.start().unwrap_or_default();
    let mut rows = Vec::new();
    for (index, cells) in range.rows().enumerate() {
        let number = u32::try_from(index)
            .ok()
            .and_then(|index| first_row.checked_add(index)?.checked_add(1))
            .ok_or(Unreadable::Content("The file has too many rows"))?;
        // Columns left of the first used one are empty; keep positions as in the sheet.
        let mut values = vec![String::new(); first_column as usize];
        for cell in cells {
            values.push(cell_text(cell)?);
        }
        rows.push((number, values));
    }
    Ok(rows)
}

/// A number cell knows its decimals, a typed `1.250` does not: with exactly three of them a zero
/// follows, so that readers of the text cannot take the point for a thousands sign.
fn number_text(value: f64) -> String {
    let mut text = value.to_string();
    if text
        .split_once('.')
        .is_some_and(|(_, decimals)| decimals.len() == 3)
    {
        text.push('0');
    }
    text
}

fn cell_text(cell: &Data) -> Result<String, Unreadable> {
    Ok(match cell {
        Data::Empty => String::new(),
        Data::String(text) => text.trim().to_owned(),
        Data::Int(value) => value.to_string(),
        Data::Float(value) if value.is_finite() => number_text(*value),
        Data::Bool(value) => value.to_string(),
        Data::DateTimeIso(text) | Data::DurationIso(text) => text.clone(),
        // Dates have no place in the templates; the row check names the column.
        Data::DateTime(value) => value.to_string(),
        Data::Float(_) | Data::Error(_) => "#ERROR".to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(table: &Table) -> Vec<(u32, Vec<&str>)> {
        table
            .rows
            .iter()
            .map(|(row, cells)| (*row, cells.iter().map(String::as_str).collect()))
            .collect()
    }

    #[test]
    fn reads_comma_and_semicolon_csv_with_quotes_bom_and_blank_rows() {
        let table = read(
            "text/csv; charset=utf-8",
            "\u{feff}sku,name\n\"P-1\",\" Bracket, steel \"\n\n,\nP-2,Gear\n".as_bytes(),
        )
        .unwrap();
        assert_eq!(table.header, ["sku", "name"]);
        assert_eq!(
            rows(&table),
            [(2, vec!["P-1", "Bracket, steel"]), (5, vec!["P-2", "Gear"])]
        );
        let table = read(CSV, "code;name\r\nK-1;Muster GmbH\r\n".as_bytes()).unwrap();
        assert_eq!(rows(&table), [(2, vec!["K-1", "Muster GmbH"])]);
    }

    #[test]
    fn takes_off_the_apostrophe_of_an_export() {
        let table = read(
            CSV,
            "code;name\nK-1;'+1 GmbH\nK-2;'s Eck\nK-3;''=x\n".as_bytes(),
        )
        .unwrap();
        let names: Vec<&str> = table
            .rows
            .iter()
            .map(|(_, cells)| cells[1].as_str())
            .collect();
        assert_eq!(names, ["+1 GmbH", "'s Eck", "'=x"]);
    }

    #[test]
    fn reads_windows_1252_text() {
        let table = read(CSV, b"code;name\nK-1;M\xfcller AG\n").unwrap();
        assert_eq!(rows(&table), [(2, vec!["K-1", "Müller AG"])]);
    }

    #[test]
    fn refuses_other_types_empty_files_and_broken_workbooks() {
        assert_eq!(read("application/json", b"{}"), Err(Unreadable::MediaType));
        assert!(matches!(read(CSV, b"\n\n"), Err(Unreadable::Content(_))));
        assert!(matches!(
            read(XLSX, b"PK\x03\x04"),
            Err(Unreadable::Content(_))
        ));
        let long = format!("sku\n{}\n", "A".repeat(1001));
        assert!(matches!(
            read(CSV, long.as_bytes()),
            Err(Unreadable::Content(_))
        ));
    }

    #[test]
    fn number_cells_keep_their_digits() {
        assert_eq!(cell_text(&Data::Float(12.5)).unwrap(), "12.5");
        assert_eq!(cell_text(&Data::Float(1001.0)).unwrap(), "1001");
        assert_eq!(cell_text(&Data::Float(0.1)).unwrap(), "0.1");
        assert_eq!(cell_text(&Data::Float(1.125)).unwrap(), "1.1250");
        assert_eq!(cell_text(&Data::Int(30)).unwrap(), "30");
    }
}
