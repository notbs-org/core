//! Labels as PDF, one per page, in the size of the label roll: a parcel label (100 × 150 mm)
//! and a small label (62 × 29 mm) for articles, shelves and serial numbers. The QR code holds
//! the plain number, so a hand scanner types it into the central search or any other field.
use axum::http::{HeaderMap, HeaderValue, header};
use nabs_letter::{BOLD, MM, REGULAR, fit, width, win_ansi};
use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref, Str};
use qrcodegen::{QrCode, QrCodeEcc};

/// Where a parcel goes and what is in it. Not a carrier's postage label.
pub struct Parcel {
    /// The sender in one line, printed small above the address.
    pub sender: Option<String>,
    pub name: String,
    pub address: Vec<String>,
    /// The delivery note, printed large and as the QR code.
    pub number: String,
    /// Label and value per row, for example the order number.
    pub facts: Vec<(String, String)>,
}

/// A number with a QR code and up to three lines that say what it is.
pub struct Small {
    pub number: String,
    pub lines: Vec<String>,
}

const REGULAR_REF: Ref = Ref::new(3);
const BOLD_REF: Ref = Ref::new(4);

/// Breaks text at spaces into at most `rows` lines; the last one is cut to fit.
fn wrap(text: &str, font: Name, size: f32, max: f32, rows: usize) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    let mut words = text.split_whitespace().peekable();
    while words.peek().is_some() && lines.len() + 1 < rows {
        let mut line = String::new();
        while let Some(word) = words.peek() {
            let longer = if line.is_empty() {
                (*word).to_owned()
            } else {
                format!("{line} {word}")
            };
            if !line.is_empty() && width(&win_ansi(&longer), font, size) > max {
                break;
            }
            line = longer;
            words.next();
        }
        lines.push(fit(&line, font, size, max));
    }
    let rest = words.collect::<Vec<_>>().join(" ");
    if !rest.is_empty() {
        lines.push(fit(&rest, font, size, max));
    }
    lines
}

/// The largest size up to `size` at which `text` fits, not below `least`.
fn shrunk(text: &str, font: Name, size: f32, least: f32, max: f32) -> f32 {
    let wide = width(&win_ansi(text), font, size);
    if wide > max {
        (size * max / wide).max(least)
    } else {
        size
    }
}

fn text(page: &mut Content, font: Name, size: f32, (x, y): (f32, f32), bytes: &[u8]) {
    page.begin_text();
    page.set_font(font, size);
    page.next_line(x, y);
    page.show(Str(bytes));
    page.end_text();
}

/// Draws the code with its lower left corner at `(x, y)`. Text too long for a code prints none.
fn code(page: &mut Content, value: &str, (x, y): (f32, f32), side: f32) {
    let Ok(code) = QrCode::encode_text(value, QrCodeEcc::Medium) else {
        return;
    };
    let count = code.size();
    let module = side / count as f32;
    for row in 0..count {
        for column in (0..count).filter(|&column| code.get_module(column, row)) {
            page.rect(
                x + column as f32 * module,
                y + (count - 1 - row) as f32 * module,
                module,
                module,
            );
        }
    }
    page.fill_nonzero();
}

fn document(size: (f32, f32), pages: Vec<Content>) -> Vec<u8> {
    let (catalog, tree) = (Ref::new(1), Ref::new(2));
    let mut pdf = Pdf::new();
    pdf.catalog(catalog).pages(tree);
    let page_ref = |index: usize| Ref::new(5 + 2 * index as i32);
    pdf.pages(tree)
        .kids((0..pages.len()).map(page_ref))
        .count(pages.len() as i32);
    for (id, name) in [
        (REGULAR_REF, Name(b"Helvetica")),
        (BOLD_REF, Name(b"Helvetica-Bold")),
    ] {
        pdf.type1_font(id)
            .base_font(name)
            .encoding_predefined(Name(b"WinAnsiEncoding"));
    }
    for (index, content) in pages.into_iter().enumerate() {
        let body = Ref::new(page_ref(index).get() + 1);
        let mut page = pdf.page(page_ref(index));
        page.parent(tree)
            .media_box(Rect::new(0.0, 0.0, size.0, size.1))
            .contents(body);
        page.resources()
            .fonts()
            .pair(REGULAR, REGULAR_REF)
            .pair(BOLD, BOLD_REF);
        page.finish();
        pdf.stream(body, &content.finish());
    }
    pdf.finish()
}

/// One parcel label, 100 × 150 mm.
pub fn parcel(label: &Parcel) -> Vec<u8> {
    const EDGE: f32 = 7.0 * MM;
    let size = (100.0 * MM, 150.0 * MM);
    let max = size.0 - 2.0 * EDGE;
    let mut page = Content::new();
    let mut y = size.1 - 11.0 * MM;
    if let Some(sender) = &label.sender {
        let small = shrunk(sender, REGULAR, 7.5, 5.0, max);
        text(
            &mut page,
            REGULAR,
            small,
            (EDGE, y),
            &fit(sender, REGULAR, small, max),
        );
        page.move_to(EDGE, y - 5.0);
        page.line_to(size.0 - EDGE, y - 5.0);
        page.set_line_width(0.5);
        page.stroke();
    }
    y -= 14.0 * MM;
    for line in wrap(&label.name, BOLD, 17.0, max, 3) {
        text(&mut page, BOLD, 17.0, (EDGE, y), &line);
        y -= 21.0;
    }
    for line in &label.address {
        let size = shrunk(line, REGULAR, 16.0, 10.0, max);
        text(
            &mut page,
            REGULAR,
            size,
            (EDGE, y),
            &fit(line, REGULAR, size, max),
        );
        y -= 20.0;
    }
    let side = 34.0 * MM;
    let low = 8.0 * MM;
    page.move_to(EDGE, low + side + 5.0 * MM);
    page.line_to(size.0 - EDGE, low + side + 5.0 * MM);
    page.set_line_width(1.0);
    page.stroke();
    code(&mut page, &label.number, (EDGE, low), side);
    let x = EDGE + side + 5.0 * MM;
    let max = size.0 - EDGE - x;
    let mut y = low + side - 13.0;
    let large = shrunk(&label.number, BOLD, 15.0, 8.0, max);
    text(
        &mut page,
        BOLD,
        large,
        (x, y),
        &fit(&label.number, BOLD, large, max),
    );
    for (name, value) in &label.facts {
        y -= 17.0;
        text(
            &mut page,
            REGULAR,
            7.0,
            (x, y),
            &fit(name, REGULAR, 7.0, max),
        );
        y -= 11.0;
        text(
            &mut page,
            REGULAR,
            10.0,
            (x, y),
            &fit(value, REGULAR, 10.0, max),
        );
    }
    document(size, vec![page])
}

/// Small labels, 62 × 29 mm, one page each.
pub fn small(labels: &[Small]) -> Vec<u8> {
    const EDGE: f32 = 3.0 * MM;
    let size = (62.0 * MM, 29.0 * MM);
    let side = size.1 - 2.0 * EDGE;
    let x = EDGE + side + 3.0 * MM;
    let max = size.0 - EDGE - x;
    let pages = labels
        .iter()
        .map(|label| {
            let mut page = Content::new();
            code(&mut page, &label.number, (EDGE, EDGE), side);
            let large = shrunk(&label.number, BOLD, 13.0, 6.0, max);
            let mut y = size.1 - EDGE - 10.0;
            text(
                &mut page,
                BOLD,
                large,
                (x, y),
                &fit(&label.number, BOLD, large, max),
            );
            y -= 3.0;
            let mut left: usize = 5;
            for line in &label.lines {
                for row in wrap(line, REGULAR, 7.5, max, left.min(3)) {
                    y -= 9.0;
                    text(&mut page, REGULAR, 7.5, (x, y), &row);
                    left -= 1;
                }
                if left == 0 {
                    break;
                }
            }
            page
        })
        .collect();
    document(size, pages)
}

/// A label response: a PDF the browser opens, named after what it labels.
pub fn response(name: &str, pdf: Vec<u8>) -> (HeaderMap, Vec<u8>) {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/pdf"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(value) = HeaderValue::try_from(format!("inline; filename=\"{name}.pdf\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    (headers, pdf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn printed(pdf: &[u8], text: &str) -> bool {
        pdf.windows(text.len()).any(|part| part == text.as_bytes())
    }

    #[test]
    fn a_parcel_label_names_sender_receiver_and_delivery_note() {
        let pdf = parcel(&Parcel {
            sender: Some("Example Books · Example 1 · 10115 Berlin".into()),
            name: "Synthetic Bookshop with a name that needs a second line".into(),
            address: vec!["Example 6".into(), "12345 Example City".into()],
            number: "DN-00000002".into(),
            facts: vec![("Order".into(), "SO-00000002".into())],
        });
        for text in [
            "Synthetic Bookshop",
            "12345 Example City",
            "DN-00000002",
            "SO-00000002",
        ] {
            assert!(printed(&pdf, text), "{text}");
        }
        if let Ok(folder) = std::env::var("LABEL_PREVIEW") {
            std::fs::write(format!("{folder}/parcel.pdf"), pdf).unwrap();
        }
    }

    #[test]
    fn small_labels_print_one_page_each_and_long_text_stays_inside() {
        let label = |number: &str, line: &str| Small {
            number: number.into(),
            lines: vec![line.into(), "Rack 1".into()],
        };
        let long = "A very long synthetic article name ".repeat(9);
        let pdf = small(&[label("A-01-02", "Main store"), label("NM-1000", &long)]);
        assert!(printed(&pdf, "/Count 2"));
        assert!(printed(&pdf, "A-01-02") && printed(&pdf, "NM-1000"));
        assert!(printed(&pdf, "...") && printed(&pdf, "Rack 1"));
        if let Ok(folder) = std::env::var("LABEL_PREVIEW") {
            std::fs::write(format!("{folder}/small.pdf"), pdf).unwrap();
        }
    }

    #[test]
    fn a_file_name_never_breaks_the_header() {
        let (headers, _) = response("A \"1\"/ü", Vec::new());
        assert_eq!(
            headers[header::CONTENT_DISPOSITION],
            "inline; filename=\"A--1---.pdf\""
        );
    }
}
