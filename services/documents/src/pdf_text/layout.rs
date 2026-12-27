//! Puts the text of a page together by where it stands, as a reader sees it. A PDF places runs of
//! any length, often single letters or table cells, and need not contain spaces or line ends.
use lopdf::{Dictionary, Document, Encoding, Error, Object, content::Content};
use std::collections::HashMap;

/// Of the font size: less room between two runs is no space, more is another column.
const SPACE: f32 = 0.17;
const COLUMN: f32 = 1.5;
const MAX_FORMS: usize = 256;
const MAX_FORM_DEPTH: usize = 4;

pub(super) fn text(
    pdf: &Document,
    page: lopdf::ObjectId,
    max_bytes: usize,
) -> Result<String, Error> {
    let mut layout = Layout {
        pdf,
        left: max_bytes,
        forms: 0,
        runs: Vec::new(),
    };
    let content = pdf.get_page_content_with_limit(page, max_bytes)?;
    let fonts = pdf.get_page_fonts(page)?;
    let resources = pdf.get_page_resources(page)?;
    let mut named: Vec<&Dictionary> = resources.0.into_iter().collect();
    named.extend(
        resources
            .1
            .iter()
            .filter_map(|id| pdf.get_dictionary(*id).ok()),
    );
    layout.show(&content, &fonts, &named, ONE, 0)?;
    Ok(lines(&layout.runs))
}

/// Text shown in one go, with where it starts and ends on the page.
#[derive(Debug)]
struct Run {
    text: String,
    start: (f32, f32),
    end: (f32, f32),
    size: f32,
    glyphs: usize,
}

type Matrix = [f32; 6];
const ONE: Matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// First `a`, then `b`.
fn then(a: Matrix, b: Matrix) -> Matrix {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

struct Font<'a> {
    encoding: Encoding<'a>,
    /// Codes of two bytes.
    wide: bool,
    widths: HashMap<u16, f32>,
    /// Of a code without a width; `None` for the standard fonts, whose widths a reader knows.
    other: Option<f32>,
}

impl Font<'_> {
    /// Glyphs, their width in thousandths of the size, and the spaces among them.
    fn measure(&self, bytes: &[u8]) -> (usize, f32, usize) {
        let codes: Vec<u16> = if self.wide {
            bytes
                .chunks(2)
                .map(|code| code.iter().fold(0, |sum, byte| sum << 8 | u16::from(*byte)))
                .collect()
        } else {
            bytes.iter().map(|byte| u16::from(*byte)).collect()
        };
        let width = codes
            .iter()
            .map(|code| match self.widths.get(code) {
                Some(width) => *width,
                None => self.other.unwrap_or_else(|| standard(*code)),
            })
            .sum();
        let spaces = codes
            .iter()
            .filter(|code| !self.wide && **code == 32)
            .count();
        (codes.len(), width, spaces)
    }
}

/// The width of a letter in Helvetica, close enough for every font that brings none.
fn standard(code: u16) -> f32 {
    match u8::try_from(code).map(char::from).unwrap_or('n') {
        'i' | 'j' | 'l' | '\'' => 222.0,
        ' ' | '!' | ',' | '.' | '/' | ':' | ';' | '[' | ']' | '\\' | 'I' | 'f' | 't' => 278.0,
        '(' | ')' | '-' | 'r' | '`' | '{' | '}' => 333.0,
        'c' | 'k' | 's' | 'v' | 'x' | 'y' | 'z' | 'J' => 500.0,
        '+' | '<' | '=' | '>' => 584.0,
        'F' | 'T' | 'Z' => 611.0,
        'A' | 'B' | 'E' | 'K' | 'P' | 'S' | 'V' | 'X' | 'Y' | '&' => 667.0,
        'C' | 'D' | 'H' | 'N' | 'R' | 'U' | 'w' => 722.0,
        'G' | 'O' | 'Q' => 778.0,
        'M' | 'm' => 833.0,
        'W' => 944.0,
        '%' => 889.0,
        '@' => 1015.0,
        _ => 556.0,
    }
}

struct Layout<'a> {
    pdf: &'a Document,
    /// Bytes forms may still unpack to.
    left: usize,
    forms: usize,
    runs: Vec<Run>,
}

/// What `q` keeps and `Q` brings back.
#[derive(Clone)]
struct State {
    place: Matrix,
    font: Option<Vec<u8>>,
    size: f32,
    letter: f32,
    word: f32,
    stretch: f32,
    leading: f32,
    rise: f32,
}

impl<'a> Layout<'a> {
    fn font(&self, font: &'a Dictionary, max: usize) -> Result<Font<'a>, Error> {
        let wide = matches!(font.get(b"Subtype").and_then(Object::as_name), Ok(b"Type0"));
        let number = |from: &Dictionary, key: &[u8]| {
            from.get_deref(key, self.pdf)
                .and_then(Object::as_float)
                .ok()
        };
        let mut widths = HashMap::new();
        let other;
        if wide {
            let inner = font
                .get_deref(b"DescendantFonts", self.pdf)
                .and_then(Object::as_array)
                .ok()
                .and_then(|fonts| fonts.first())
                .and_then(|font| self.pdf.dereference(font).ok())
                .and_then(|(_, font)| font.as_dict().ok());
            other = Some(inner.and_then(|font| number(font, b"DW")).unwrap_or(1000.0));
            if let Some(list) =
                inner.and_then(|font| font.get_deref(b"W", self.pdf).ok()?.as_array().ok())
            {
                self.wide_widths(list, &mut widths);
            }
        } else {
            let first = number(font, b"FirstChar").unwrap_or_default() as u16;
            if let Ok(list) = font
                .get_deref(b"Widths", self.pdf)
                .and_then(Object::as_array)
            {
                // The glyphs of a Type 3 font have their own scale.
                let scale = font
                    .get_deref(b"FontMatrix", self.pdf)
                    .and_then(Object::as_array)
                    .ok()
                    .and_then(|matrix| matrix.first()?.as_float().ok())
                    .map_or(1.0, |scale| scale * 1000.0);
                for (code, width) in (first..=255).zip(list) {
                    if let Some(width) = self.number(width) {
                        widths.insert(code, width * scale);
                    }
                }
            }
            other = (!widths.is_empty()).then(|| {
                font.get_deref(b"FontDescriptor", self.pdf)
                    .and_then(Object::as_dict)
                    .ok()
                    .and_then(|about| number(about, b"MissingWidth"))
                    .unwrap_or_default()
            });
        }
        Ok(Font {
            encoding: font.get_font_encoding_with_limit(self.pdf, max)?,
            wide,
            widths,
            other,
        })
    }

    fn number(&self, object: &Object) -> Option<f32> {
        self.pdf.dereference(object).ok()?.1.as_float().ok()
    }

    /// `first [w w w]` or `first last w`.
    fn wide_widths(&self, list: &[Object], widths: &mut HashMap<u16, f32>) {
        let mut rest = list.iter();
        while let Some(first) = rest.next().and_then(|first| self.number(first)) {
            let first = first as u16;
            let Some(Ok((_, next))) = rest.next().map(|next| self.pdf.dereference(next)) else {
                return;
            };
            if let Ok(each) = next.as_array() {
                for (code, width) in (first..=u16::MAX).zip(each) {
                    if let Some(width) = self.number(width) {
                        widths.insert(code, width);
                    }
                }
            } else if let (Ok(last), Some(width)) = (
                next.as_float(),
                rest.next().and_then(|width| self.number(width)),
            ) {
                widths.extend((first..=last as u16).map(|code| (code, width)));
            }
        }
    }

    fn show(
        &mut self,
        content: &[u8],
        dictionaries: &std::collections::BTreeMap<Vec<u8>, &'a Dictionary>,
        resources: &[&'a Dictionary],
        place: Matrix,
        depth: usize,
    ) -> Result<(), Error> {
        let content = Content::decode(content)?;
        let mut fonts: HashMap<&[u8], Font<'_>> = HashMap::new();
        for (name, font) in dictionaries {
            // Text in a font that cannot be read is left out; the rest of the page stays.
            if let Ok(font) = self.font(font, self.left) {
                fonts.insert(name, font);
            }
        }
        let mut state = State {
            place,
            font: None,
            size: 0.0,
            letter: 0.0,
            word: 0.0,
            stretch: 1.0,
            leading: 0.0,
            rise: 0.0,
        };
        let mut kept: Vec<State> = Vec::new();
        let (mut line, mut at) = (ONE, ONE);
        for operation in &content.operations {
            let operands = operation.operands.as_slice();
            let number = |index: usize| {
                operands
                    .get(index)
                    .and_then(|operand| operand.as_float().ok())
                    .unwrap_or_default()
            };
            let matrix = || -> Matrix { std::array::from_fn(number) };
            let next = |line: &mut Matrix, x: f32, y: f32| {
                *line = then([1.0, 0.0, 0.0, 1.0, x, y], *line);
                *line
            };
            match operation.operator.as_str() {
                "q" if kept.len() < 256 => kept.push(state.clone()),
                "Q" => state = kept.pop().unwrap_or(state),
                "cm" => state.place = then(matrix(), state.place),
                "BT" => (line, at) = (ONE, ONE),
                "Tf" => {
                    state.font = operands
                        .first()
                        .and_then(|name| name.as_name().ok())
                        .map(<[u8]>::to_vec);
                    state.size = number(1);
                }
                "Tc" => state.letter = number(0),
                "Tw" => state.word = number(0),
                "Tz" => state.stretch = number(0) / 100.0,
                "TL" => state.leading = number(0),
                "Ts" => state.rise = number(0),
                "Tm" => {
                    line = matrix();
                    at = line;
                }
                "Td" => at = next(&mut line, number(0), number(1)),
                "TD" => {
                    state.leading = -number(1);
                    at = next(&mut line, number(0), number(1));
                }
                "T*" => at = next(&mut line, 0.0, -state.leading),
                "Tj" | "TJ" | "'" | "\"" => {
                    if operation.operator == "\"" {
                        (state.word, state.letter) = (number(0), number(1));
                    }
                    if matches!(operation.operator.as_str(), "'" | "\"") {
                        at = next(&mut line, 0.0, -state.leading);
                    }
                    let Some(font) = state.font.as_deref().and_then(|name| fonts.get(name)) else {
                        continue;
                    };
                    match operands.last() {
                        Some(Object::Array(parts)) => {
                            for part in parts {
                                match part {
                                    Object::String(bytes, _) => {
                                        self.run(font, &state, &mut at, bytes);
                                    }
                                    part => {
                                        let back = part.as_float().unwrap_or_default() / 1000.0;
                                        let x = -back * state.size * state.stretch;
                                        at = then([1.0, 0.0, 0.0, 1.0, x, 0.0], at);
                                    }
                                }
                            }
                        }
                        Some(Object::String(bytes, _)) => self.run(font, &state, &mut at, bytes),
                        _ => {}
                    }
                }
                "Do" if depth < MAX_FORM_DEPTH && self.forms < MAX_FORMS => {
                    let Some(name) = operands.first().and_then(|name| name.as_name().ok()) else {
                        continue;
                    };
                    let form = resources.iter().find_map(|resources| {
                        let all = resources.get_deref(b"XObject", self.pdf).ok()?;
                        let form = all.as_dict().ok()?.get_deref(name, self.pdf).ok()?;
                        form.as_stream().ok()
                    });
                    if let Some(form) = form {
                        self.form(form, dictionaries, resources, state.place, depth)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// A part of the page kept as its own object, such as a letterhead.
    fn form(
        &mut self,
        form: &'a lopdf::Stream,
        fonts: &std::collections::BTreeMap<Vec<u8>, &'a Dictionary>,
        resources: &[&'a Dictionary],
        place: Matrix,
        depth: usize,
    ) -> Result<(), Error> {
        if !matches!(
            form.dict.get(b"Subtype").and_then(Object::as_name),
            Ok(b"Form")
        ) {
            return Ok(());
        }
        self.forms += 1;
        let content = form.get_plain_content_with_limit(self.left)?;
        self.left = self.left.saturating_sub(content.len());
        let place = match form
            .dict
            .get_deref(b"Matrix", self.pdf)
            .and_then(Object::as_array)
        {
            Ok(matrix) if matrix.len() == 6 => then(
                std::array::from_fn(|index| self.number(&matrix[index]).unwrap_or_default()),
                place,
            ),
            _ => place,
        };
        let Ok(own) = form
            .dict
            .get_deref(b"Resources", self.pdf)
            .and_then(Object::as_dict)
        else {
            return self.show(&content, fonts, resources, place, depth + 1);
        };
        let fonts = own
            .get_deref(b"Font", self.pdf)
            .and_then(Object::as_dict)
            .map(|fonts| {
                fonts
                    .iter()
                    .filter_map(|(name, font)| {
                        let font = self.pdf.dereference(font).ok()?.1.as_dict().ok()?;
                        Some((name.clone(), font))
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.show(&content, &fonts, &[own], place, depth + 1)
    }

    fn run(&mut self, font: &Font<'_>, state: &State, at: &mut Matrix, bytes: &[u8]) {
        let (glyphs, width, spaces) = font.measure(bytes);
        let moved = (width / 1000.0 * state.size
            + state.letter * glyphs as f32
            + state.word * spaces as f32)
            * state.stretch;
        // The room after the last letter belongs to the gap, not to the letter.
        let printed = moved - state.letter * state.stretch;
        let on_page = then(*at, state.place);
        let point = |x: f32| {
            let at = then([1.0, 0.0, 0.0, 1.0, x, state.rise], on_page);
            (at[4], at[5])
        };
        let text = Document::decode_text(&font.encoding, bytes).unwrap_or_default();
        if !text.is_empty() {
            self.runs.push(Run {
                text,
                start: point(0.0),
                end: point(printed),
                size: (state.size * on_page[2].hypot(on_page[3])).abs().max(0.1),
                glyphs,
            });
        }
        *at = then([1.0, 0.0, 0.0, 1.0, moved, 0.0], *at);
    }
}

/// How far `run` starts after the end of `before` along its line, in font sizes; `None` when it
/// stands on another line or before it.
fn gap(before: &Run, run: &Run) -> Option<f32> {
    let size = before.size.max(run.size);
    let along = |line: &Run| {
        let (x, y) = (line.end.0 - line.start.0, line.end.1 - line.start.1);
        let length = x.hypot(y);
        if length > 0.01 {
            (x / length, y / length)
        } else {
            (1.0, 0.0)
        }
    };
    let way = along(before);
    let (x, y) = (run.start.0 - before.end.0, run.start.1 - before.end.1);
    let ahead = (x * way.0 + y * way.1) / size;
    let aside = (y * way.0 - x * way.1).abs() / size;
    (aside < 0.4 && ahead > -0.6).then_some(ahead)
}

fn lines(runs: &[Run]) -> String {
    let mut out = String::new();
    let mut index = 0;
    while index < runs.len() {
        let mut gaps = Vec::new();
        let mut end = index + 1;
        while let Some(gap) = runs.get(end).and_then(|run| gap(&runs[end - 1], run)) {
            gaps.push(gap);
            end += 1;
        }
        let space = room_for_a_space(&runs[index..end], &gaps);
        out.push_str(&runs[index].text);
        for (run, gap) in runs[index + 1..end].iter().zip(&gaps) {
            if *gap > COLUMN.max(space) {
                out.push_str("  ");
            } else if *gap > space && !out.ends_with(' ') && !run.text.starts_with(' ') {
                out.push(' ');
            }
            out.push_str(&run.text);
        }
        out.push('\n');
        index = end;
    }
    out
}

/// In a line set letter by letter with wide spacing, the usual room between two letters is no
/// space between words.
fn room_for_a_space(runs: &[Run], gaps: &[f32]) -> f32 {
    let mut between: Vec<f32> = runs
        .windows(2)
        .zip(gaps)
        .filter(|(pair, _)| pair.iter().all(|run| run.glyphs == 1))
        .map(|(_, gap)| *gap)
        .collect();
    if between.len() < 6 || between.len() * 2 < gaps.len() {
        return SPACE;
    }
    between.sort_by(f32::total_cmp);
    let usual = between[between.len() / 2];
    if usual < COLUMN {
        SPACE.max(usual * 1.4)
    } else {
        SPACE
    }
}
