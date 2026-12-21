//! Page text for the search index. Runs only inside the sandboxed worker
//! process; lopdf decodes fonts and text operators. Unlike evidence, any page
//! layout is accepted, so the text is a best effort without positions.
use super::{PageText, PdfText};
use lopdf::{
    DecompressError, Document, Error, LoadOptions, Object,
    content::{Content, Operation},
};

pub(super) const MAX_PAGES: usize = 300;
pub(super) const MAX_TEXT_BYTES: usize = 1024 * 1024;
const MAX_STREAM_BYTES: usize = 4 * 1024 * 1024;
const MAX_OBJECTS: usize = 100_000;

pub(super) fn extract(bytes: &[u8]) -> PdfText {
    let options = LoadOptions {
        max_decompressed_size: Some(MAX_STREAM_BYTES),
        ..LoadOptions::default()
    };
    let mut pdf = match Document::load_mem_with_options(bytes, options) {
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
        if mark_lines(&mut pdf, id).is_err() {
            continue;
        }
        let text: String = pdf
            .extract_text_chunks_with_limit(&[number], MAX_STREAM_BYTES)
            .into_iter()
            .filter_map(Result::ok)
            .collect();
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

/// lopdf starts a new line only for `T*`, `'`, `"` and `ET`. Positioned lines
/// (`Td`, `TD`, `Tm` with a vertical move) would otherwise run together.
fn mark_lines(pdf: &mut Document, id: lopdf::ObjectId) -> Result<(), Error> {
    let content = pdf.get_page_content_with_limit(id, MAX_STREAM_BYTES)?;
    let content = Content::decode(&content)?;
    let moves_down = |op: &Operation| match (op.operator.as_str(), op.operands.as_slice()) {
        ("Td" | "TD", [_, y]) => y.as_float().is_ok_and(|y| y != 0.0),
        ("Tm", _) => true,
        _ => false,
    };
    if !content.operations.iter().any(moves_down) {
        return Ok(());
    }
    let mut operations = Vec::with_capacity(content.operations.len() * 2);
    for op in content.operations {
        let line = moves_down(&op);
        operations.push(op);
        if line {
            operations.push(Operation::new("T*", Vec::<Object>::new()));
        }
    }
    let encoded = Content { operations }.encode()?;
    pdf.change_page_content(id, encoded)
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
    use lopdf::{Stream, dictionary};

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

    #[test]
    fn reports_unreadable_input() {
        assert_eq!(extract(b"not a pdf"), PdfText::Malformed);
    }
}
