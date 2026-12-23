//! Every figure in a model's answer must come from what it read. Written forms differ between
//! the data and a sentence ("72179.10" and "72.179,10 €", "2026-12-27" and "27.12.2026"), so
//! both sides are compared by value.

use std::collections::HashSet;

use serde_json::Value;
use time::{Date, Month};

use super::{Step, conversation::Turn};

/// Micro units, so that amounts and quantities compare exactly.
const SCALE: i128 = 1_000_000;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Figure {
    Date(Date),
    /// A day without its year, as in "am 27.12.".
    Day(u8, u8),
    Number(i128),
    /// A record number, SKU or any other word with a digit.
    Name(String),
}

#[derive(Default)]
struct Known {
    figures: HashSet<Figure>,
    /// The longest list that was read: a count up to it can be a count of its rows.
    longest: usize,
}

impl Known {
    fn read(steps: &[Step], evidence: Option<&[u8]>) -> Self {
        let mut known = Self::default();
        for step in steps {
            if evidence.is_none_or(|cited| cited.contains(&step.step)) {
                known.collect(&step.data);
                if step.data_truncated || step.data["truncated"] == true {
                    known.longest = 0;
                }
            }
        }
        known
    }

    fn collect(&mut self, value: &Value) {
        match value {
            Value::String(text) => self
                .figures
                .extend(written(text).into_iter().flat_map(|(_, forms)| forms)),
            Value::Number(number) => self.figures.extend(forms(&number.to_string())),
            Value::Array(list) => {
                self.longest = self.longest.max(list.len());
                list.iter().for_each(|item| self.collect(item));
            }
            Value::Object(map) => map.values().for_each(|item| self.collect(item)),
            Value::Bool(_) | Value::Null => {}
        }
    }

    fn holds(&self, figure: &Figure) -> bool {
        match figure {
            Figure::Number(number) => {
                self.figures.contains(figure)
                    || (number % SCALE == 0
                        && usize::try_from(number / SCALE).is_ok_and(|n| n <= self.longest))
            }
            Figure::Day(month, day) => self.figures.iter().any(|known| {
                matches!(known, Figure::Date(date)
                    if u8::from(date.month()) == *month && date.day() == *day)
            }),
            _ => self.figures.contains(figure),
        }
    }
}

/// The figures of `answer` that nothing read supports, as written. Supported is what a cited
/// result says, a record number the person named, a figure of the question that the answer
/// denies, and what follows from other figures of the same answer. Earlier answers of the
/// conversation were checked the same way and count as read; earlier questions as asked.
pub(super) fn unsupported(
    answer: &str,
    question: &str,
    earlier: &[Turn],
    evidence: Option<&[u8]>,
    steps: &[Step],
) -> Vec<String> {
    let mut known = Known::read(steps, evidence);
    for turn in earlier {
        known.figures.extend(
            written(&turn.answer)
                .into_iter()
                .flat_map(|(_, forms)| forms),
        );
    }
    let asked: HashSet<Figure> = earlier
        .iter()
        .map(|turn| turn.question.as_str())
        .chain([question])
        .flat_map(written)
        .flat_map(|(_, forms)| forms)
        .collect();
    let figures = written(answer);
    let (backed, open): (Vec<_>, Vec<_>) = figures.into_iter().partition(|(_, forms)| {
        forms.iter().any(|form| {
            known.holds(form) || (matches!(form, Figure::Name(_)) && asked.contains(form))
        })
    });
    if open.is_empty() {
        return Vec::new();
    }
    let (asked_for, open): (Vec<_>, Vec<_>) = open
        .into_iter()
        .partition(|(_, forms)| forms.iter().any(|form| asked.contains(form)));
    let mut operands: Vec<Figure> = backed
        .iter()
        .chain(&asked_for)
        .flat_map(|(_, forms)| forms.clone())
        .collect();
    // A calculation may take several steps, each from what is shown before it.
    let mut open = open;
    let mut calculated = false;
    loop {
        let (derived, rest): (Vec<_>, Vec<_>) = open
            .into_iter()
            .partition(|(_, forms)| forms.iter().any(|form| follows(form, &operands)));
        open = rest;
        if derived.is_empty() {
            break;
        }
        calculated = true;
        operands.extend(derived.into_iter().flat_map(|(_, forms)| forms));
    }
    let mut missing: Vec<String> = open.into_iter().map(|(word, _)| word).collect();
    if !calculated && !denies(answer) {
        missing.extend(asked_for.into_iter().map(|(word, _)| word));
    }
    missing
}

/// Whether `figure` is the sum, difference, product, percentage or number of days between two
/// others, or how often one whole number goes into the other and what is left over.
fn follows(figure: &Figure, operands: &[Figure]) -> bool {
    let Figure::Number(result) = figure else {
        return false;
    };
    operands.iter().enumerate().any(|(index, first)| {
        operands[index + 1..]
            .iter()
            .any(|second| match (first, second) {
                (Figure::Number(a), Figure::Number(b)) => {
                    let product = a.checked_mul(*b);
                    let (small, large) = (*a.min(b), *a.max(b));
                    a + b == *result
                        || (small > 0
                            && small % SCALE == 0
                            && large % SCALE == 0
                            && (large / small * SCALE == *result || large % small == *result))
                        || (a - b).abs() == *result
                        || product == result.checked_mul(SCALE)
                        || product == result.checked_mul(SCALE * 100)
                }
                (Figure::Date(a), Figure::Date(b)) => {
                    i128::from((*a - *b).whole_days().abs()) * SCALE == *result
                }
                _ => false,
            })
    })
}

fn denies(answer: &str) -> bool {
    answer
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| {
            matches!(word, "nein" | "nicht" | "no" | "not" | "statt" | "instead")
                || word.starts_with("kein")
        })
}

/// Every word with a digit, with the values it can stand for.
fn written(text: &str) -> Vec<(String, Vec<Figure>)> {
    text.split(|c: char| c.is_whitespace() || "()[]{}\"'“”„‚‘’;!?/|–—=<>*`".contains(c))
        .map(|word| {
            word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-')
                .trim_end_matches('-')
        })
        .filter(|word| word.chars().any(|c| c.is_ascii_digit()))
        .map(|word| (word.to_owned(), forms(word)))
        .collect()
}

fn forms(word: &str) -> Vec<Figure> {
    if let Some(date) = date(word) {
        return vec![date];
    }
    let bare = word.trim_start_matches(['-', '−']);
    let bare = bare.strip_suffix(['x', '×']).unwrap_or(bare);
    let numbers = numbers(bare);
    if numbers.is_empty() {
        vec![Figure::Name(word.to_lowercase())]
    } else {
        numbers.into_iter().map(Figure::Number).collect()
    }
}

fn date(word: &str) -> Option<Figure> {
    let day = |year: &str, month: &str, day: &str| {
        let month = Month::try_from(month.parse::<u8>().ok()?).ok()?;
        Date::from_calendar_date(year.parse().ok()?, month, day.parse().ok()?).ok()
    };
    // "2026-12-27", also at the start of a time stamp.
    if let Some(iso) = word.get(..10).filter(|iso| iso.as_bytes()[4] == b'-') {
        let mut parts = iso.split('-');
        if let (Some(y), Some(m), Some(d), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
            && let Some(date) = day(y, m, d)
        {
            return Some(Figure::Date(date));
        }
    }
    let parts: Vec<&str> = word.split('.').collect();
    match parts[..] {
        [d, m, y] if y.len() == 4 => day(y, m, d).map(Figure::Date),
        // "27.12." loses its last point as punctuation; 27.12 may also be a number, but data
        // writes amounts with their currency and the date is what a sentence means here.
        [d, m] if d.len() == 2 && m.len() == 2 => {
            let (d, m): (u8, u8) = (d.parse().ok()?, m.parse().ok()?);
            // 2024 has a 29 February.
            Month::try_from(m)
                .ok()
                .and_then(|month| Date::from_calendar_date(2024, month, d).ok())
                .map(|_| Figure::Day(m, d))
        }
        _ => None,
    }
}

/// "1.234,50", "1,234.50", "1234.5" and "1.234", which can be read two ways.
fn numbers(word: &str) -> Vec<i128> {
    if !word
        .chars()
        .all(|c| c.is_ascii_digit() || c == '.' || c == ',')
        || !word.starts_with(|c: char| c.is_ascii_digit())
    {
        return Vec::new();
    }
    let decimal = |whole: &str, fraction: &str| -> Option<i128> {
        let fraction = fraction.trim_end_matches('0');
        if fraction.len() > 6 || !fraction.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let whole: String = whole.chars().filter(char::is_ascii_digit).collect();
        whole
            .parse::<i128>()
            .ok()?
            .checked_mul(SCALE)?
            .checked_add(format!("{fraction:0<6}").parse().ok()?)
    };
    let grouped = |mark: char| {
        let mut groups = word.split(mark);
        groups.next().is_some_and(|first| first.len() <= 3) && groups.all(|group| group.len() == 3)
    };
    match word.rfind(['.', ',']) {
        None => decimal(word, "").into_iter().collect(),
        Some(last) => {
            let mark = if word.as_bytes()[last] == b',' {
                ','
            } else {
                '.'
            };
            let other = if mark == ',' { '.' } else { ',' };
            let mut found = Vec::new();
            if word.matches(mark).count() == 1 {
                found.extend(decimal(&word[..last], &word[last + 1..]));
            }
            if !word.contains(other) && grouped(mark) {
                found.extend(decimal(word, ""));
            }
            found
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn missing(answer: &str, question: &str, data: Value) -> Vec<String> {
        let step = Step {
            step: 1,
            tool: "sales_order_by_number".to_owned(),
            arguments: json!({}),
            evidence: String::new(),
            outcome: super::super::Outcome::Found,
            data,
            data_truncated: false,
            sources: Vec::new(),
        };
        unsupported(answer, question, &[], Some(&[1]), &[step])
    }

    #[test]
    fn calculates_in_steps_and_remembers_the_conversation() {
        let turn = Turn {
            question: "Wir haben 27 Bücher und 2 Displays, je Paket 10 und 1.".into(),
            answer: "Das sind zwei Pakete für SO-00000003.".into(),
        };
        let check = |answer: &str, question: &str, earlier: &[Turn]| {
            unsupported(answer, question, earlier, None, &[])
        };
        assert!(
            check(
                "5 % von 137.800 € sind 6.890 €, es bleiben 130.910 €.",
                "Was sind 5 % Rabatt auf 137.800 €?",
                &[],
            )
            .is_empty()
        );
        let later = "Für SO-00000003: 27 geteilt durch 10 sind 2 Pakete, 7 Bücher bleiben übrig.";
        assert!(check(later, "Und was bleibt übrig?", std::slice::from_ref(&turn)).is_empty());
        assert!(!check(later, "Und was bleibt übrig?", &[]).is_empty());
        assert_eq!(
            check("Es sind 4.711 Stück.", "Und was bleibt übrig?", &[turn]),
            ["4.711"]
        );
    }

    #[test]
    fn a_sentence_may_write_figures_its_own_way() {
        let order = json!({"order_number": "SO-00000001", "net": {"amount": "292928.00",
            "currency": "EUR"}, "delivery_date": "2026-12-27", "created_at": "2026-12-01T08:30:00Z",
            "lines": [{"sku": "MCH-1007", "quantity": {"value": "1", "unit": "EA"}},
                      {"sku": "SRV-5002", "quantity": {"value": "8", "unit": "H"}}],
            "name": "Motorspindel 7,5 kW 18000 1/min"});
        for answer in [
            "SO-00000001 kostet 292.928,00 € und kommt am 27.12.2026.",
            "SO-00000001: 292.928 EUR, due 2026-12-27, created 1.12.2026.",
            "Bis 27.12. liefern wir 1x MCH-1007; 8 Stunden (SRV-5002) kommen dazu, also 2 Positionen.",
            "Die Motorspindel hat 7,5 kW und 18.000 1/min.",
        ] {
            assert_eq!(missing(answer, "", order.clone()), [""; 0], "{answer}");
        }
        assert_eq!(
            missing("Er kostet 292.982,00 € am 28.12.2026.", "", order),
            ["292.982,00", "28.12.2026"]
        );
    }

    #[test]
    fn the_question_may_be_repeated_and_denied_but_never_confirmed() {
        let order = json!({"net": "292928.00"});
        let asked = "Sind es genau 69.857,00 € für SO-00000051?";
        assert_eq!(
            missing(
                "Nein, nicht 69.857,00 €, sondern 292.928,00 €.",
                asked,
                order.clone()
            ),
            [""; 0]
        );
        assert_eq!(
            missing("SO-00000051 finde ich.", asked, order.clone()),
            [""; 0]
        );
        assert_eq!(missing("Ja, 69.857,00 €.", asked, order), ["69.857,00"]);
    }

    #[test]
    fn a_result_stands_with_the_figures_it_follows_from() {
        let data = json!({"ordered": "40", "price": "137800.00", "wish": "2027-02-15",
            "ready": "2027-02-20"});
        for answer in [
            "40 bestellt und 25 dazu sind 65.",
            "5 % von 137.800 € sind 6.890 €.",
            "Statt am 15.02.2027 erst am 20.02.2027, 5 Tage später.",
        ] {
            assert_eq!(
                missing(
                    answer,
                    "Wenn ich 25 dazu bestelle, 5 % Nachlass?",
                    data.clone()
                ),
                [""; 0],
                "{answer}"
            );
        }
        assert_eq!(missing("Es sind 65.", "", data), ["65"]);
    }
}
