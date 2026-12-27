//! Page text for the search index. Runs only inside the sandboxed worker
//! process; lopdf decodes fonts and operators, `layout` puts the lines together.
use super::{PageText, PdfText, layout};
use lopdf::{DecompressError, Document, Error, LoadOptions};

pub(super) const MAX_PAGES: usize = 300;
pub(super) const MAX_TEXT_BYTES: usize = 1024 * 1024;
const MAX_STREAM_BYTES: usize = 4 * 1024 * 1024;
const MAX_OBJECTS: usize = 100_000;

pub(super) fn extract(bytes: &[u8]) -> PdfText {
    let options = LoadOptions {
        max_decompressed_size: Some(MAX_STREAM_BYTES),
        ..LoadOptions::default()
    };
    let pdf = match Document::load_mem_with_options(bytes, options) {
        Ok(pdf) => pdf,
        Err(error) => return failure(&error),
    };
    if pdf.trailer.has(b"Encrypt") || pdf.was_encrypted() {
        return PdfText::Encrypted;
    }
    if pdf.objects.len() > MAX_OBJECTS {
        return PdfText::LimitExceeded;
    }
    let pages = pdf.get_pages();
    if pages.len() > MAX_PAGES {
        return PdfText::LimitExceeded;
    }
    let mut out = Vec::new();
    let mut total = 0;
    for (number, id) in pages {
        // A page that cannot be read is skipped; the others stay searchable.
        let Ok(text) = layout::text(&pdf, id, MAX_STREAM_BYTES) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        total += text.len();
        if total > MAX_TEXT_BYTES {
            return PdfText::LimitExceeded;
        }
        out.push(PageText {
            page: number,
            text: text.to_owned(),
        });
    }
    if out.is_empty() {
        PdfText::NoText
    } else {
        PdfText::Pages { pages: out }
    }
}

fn failure(error: &Error) -> PdfText {
    match error {
        Error::InvalidPassword | Error::Decryption(_) | Error::UnsupportedSecurityHandler(_) => {
            PdfText::Encrypted
        }
        Error::Decompress(DecompressError::MemoryLimitExceeded { .. })
        | Error::RecursionLimit
        | Error::ReferenceLimit => PdfText::LimitExceeded,
        _ => PdfText::Malformed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{
        Object, Stream,
        content::{Content, Operation},
        dictionary,
    };

    /// A synthetic two-page data sheet with positioned (`Td`) lines.
    fn data_sheet() -> Vec<u8> {
        let mut pdf = Document::with_version("1.4");
        let pages = pdf.new_object_id();
        let font = pdf.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let resources = pdf.add_object(dictionary! { "Font" => dictionary! { "F1" => font } });
        let mut kids = Vec::new();
        for lines in [
            ["Synthetic motor SM-48", "Data sheet"],
            ["Max. torque: 12 Nm", "Rated speed: 3000 rpm"],
        ] {
            let mut operations = vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
            ];
            for (index, line) in lines.iter().enumerate() {
                let y = if index == 0 { 700 } else { -20 };
                operations.push(Operation::new("Td", vec![72.into(), y.into()]));
                operations.push(Operation::new("Tj", vec![Object::string_literal(*line)]));
            }
            operations.push(Operation::new("ET", vec![]));
            let content = Content { operations }.encode().expect("content");
            let stream = pdf.add_object(Stream::new(dictionary! {}, content));
            kids.push(
                pdf.add_object(dictionary! {
                    "Type" => "Page", "Parent" => pages, "Contents" => stream,
                    "Resources" => resources,
                    "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                })
                .into(),
            );
        }
        pdf.objects.insert(
            pages,
            dictionary! { "Type" => "Pages", "Count" => 2, "Kids" => kids }.into(),
        );
        let catalog = pdf.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        pdf.trailer.set("Root", catalog);
        let mut bytes = Vec::new();
        pdf.save_to(&mut bytes).expect("serialize");
        bytes
    }

    #[test]
    fn extracts_text_per_page_with_line_breaks() {
        let PdfText::Pages { pages } = extract(&data_sheet()) else {
            panic!("text expected");
        };
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[1].page, 2);
        assert!(
            pages[1].text.contains("Max. torque: 12 Nm\n"),
            "{}",
            pages[1].text
        );
        assert!(pages[1].text.contains("Rated speed: 3000 rpm"));
    }

    /// One page whose text stands where `at` says, each piece in a text object of its own.
    fn page(pieces: &[(f32, f32, &str)]) -> Vec<u8> {
        let mut bytes = data_sheet();
        let mut pdf = Document::load_mem(&bytes).expect("own page");
        let mut operations = Vec::new();
        for (x, y, text) in pieces {
            operations.extend([
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 10.into()]),
                Operation::new(
                    "Tm",
                    vec![
                        1.into(),
                        0.into(),
                        0.into(),
                        1.into(),
                        (*x).into(),
                        (*y).into(),
                    ],
                ),
                Operation::new("Tj", vec![Object::string_literal(*text)]),
                Operation::new("ET", vec![]),
            ]);
        }
        let content = Content { operations }.encode().expect("content");
        let first = pdf.get_pages()[&1];
        pdf.change_page_content(first, content).expect("page");
        bytes.clear();
        pdf.save_to(&mut bytes).expect("serialize");
        bytes
    }

    fn first_page(bytes: &[u8]) -> String {
        match extract(bytes) {
            PdfText::Pages { mut pages } => pages.remove(0).text,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn letters_set_one_by_one_are_words() {
        // Where a printer driver puts them: every letter alone, a space only as room.
        for spacing in [0.0, 2.5] {
            let mut letters = Vec::new();
            let mut x = 50.0;
            let text = "Artikel 0815-0042 Menge 3";
            let widths = [
                667, 333, 278, 222, 500, 556, 222, 278, 556, 556, 556, 556, 333, 556, 556, 556,
                556, 278, 833, 556, 556, 556, 556, 278, 556,
            ];
            for (index, width) in widths.iter().enumerate() {
                let letter = &text[index..=index];
                if letter != " " {
                    letters.push((x, 700.0, letter));
                }
                x += *width as f32 / 100.0 + spacing;
            }
            assert_eq!(first_page(&page(&letters)), text, "{spacing}");
        }
    }

    #[test]
    fn the_cells_of_a_row_stay_apart_on_one_line() {
        let cells = [
            (50.0, 700.0, "1"),
            (90.0, 700.0, "0815-0042"),
            (170.0, 700.0, "Servoantrieb SA-200"),
            (400.0, 700.0, "3"),
            (50.0, 684.0, "2"),
        ];
        assert_eq!(
            first_page(&page(&cells)),
            "1  0815-0042  Servoantrieb SA-200  3\n2"
        );
    }

    #[test]
    fn reports_unreadable_input() {
        assert_eq!(extract(b"not a pdf"), PdfText::Malformed);
    }
}
