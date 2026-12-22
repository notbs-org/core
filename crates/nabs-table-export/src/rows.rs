//! The rows of a list as JSON, for whoever asks a question about it instead of opening a file:
//! the first ones that hold some words, how many there are and what they add up to.
use crate::{Cell, Column, Language, Show, text};
use serde_json::{Map, Value, json};
use std::{cmp::Ordering, collections::BTreeSet};

/// Rows of one answer.
const DEFAULT_LIMIT: usize = 25;
const MAX_LIMIT: usize = 50;
/// A table wider than this is no answer; the file has every column.
const MAX_COLUMNS: usize = 12;

/// Which rows come first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum First {
    Largest,
    Smallest,
    Newest,
    Oldest,
}

/// What a question asks of the rows, taken out of the query of the export.
#[derive(Clone)]
pub(crate) struct Asked {
    words: Vec<String>,
    from: Option<String>,
    until: Option<String>,
    first: Option<First>,
    /// Days mean the last date of a row, such as when an invoice is due, not its first one.
    due: bool,
    limit: usize,
}

impl Default for Asked {
    fn default() -> Self {
        Self {
            words: Vec::new(),
            from: None,
            until: None,
            first: None,
            due: false,
            limit: DEFAULT_LIMIT,
        }
    }
}

impl Asked {
    /// Takes one parameter; `None` when it is not one of these, `Some(false)` when it is wrong.
    pub(crate) fn take(&mut self, name: &str, value: &str) -> Option<bool> {
        let day = |value: &str| {
            matches!(Cell::Date(value.to_owned()).checked(), Cell::Date(_))
                .then(|| value.to_owned())
        };
        Some(match name {
            "contains" => {
                self.words = value
                    .to_lowercase()
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect();
                value.chars().count() <= 200
            }
            "from" => {
                self.from = day(value);
                self.from.is_some()
            }
            "until" => {
                self.until = day(value);
                self.until.is_some()
            }
            "first" => {
                self.first = match value {
                    "largest" => Some(First::Largest),
                    "smallest" => Some(First::Smallest),
                    "newest" => Some(First::Newest),
                    "oldest" => Some(First::Oldest),
                    _ => None,
                };
                self.first.is_some()
            }
            "by" => {
                self.due = value == "due";
                matches!(value, "issued" | "due")
            }
            "limit" => {
                self.limit = value.parse().unwrap_or(0);
                (1..=MAX_LIMIT).contains(&self.limit)
            }
            _ => return None,
        })
    }

    /// The answer about `items`.
    pub(crate) fn answer(&self, columns: &[Column], items: &[Value], language: Language) -> Value {
        let mut rows: Vec<Vec<Shown>> = items
            .iter()
            .map(|item| {
                columns
                    .iter()
                    .map(|column| Shown::of(column, columns, item, language))
                    .collect()
            })
            .collect();
        let of = |kind: fn(&Shown) -> bool| {
            (0..columns.len()).find(|&index| rows.iter().any(|row| kind(&row[index])))
        };
        let money = of(|shown| matches!(shown.cell, Cell::Money(_)))
            .or_else(|| of(|shown| matches!(shown.cell, Cell::Number(_))));
        let mut dates = (0..columns.len()).filter(|&index| {
            rows.iter()
                .any(|row| matches!(row[index].cell, Cell::Date(_)))
        });
        let date = if self.due {
            dates.next_back()
        } else {
            dates.next()
        };
        rows.retain(|row| self.keeps(row, date));
        if let Some(first) = self.first {
            let by = match first {
                First::Largest | First::Smallest => money,
                First::Newest | First::Oldest => date,
            };
            if let Some(by) = by {
                let last_first = matches!(first, First::Largest | First::Newest);
                rows.sort_by(|a, b| a[by].order(&b[by], last_first));
            } else if first == First::Newest {
                // Numbers count up, so without a date the last one is the newest.
                rows.reverse();
            }
        }
        // A money cell names its currency itself.
        let shown: Vec<usize> = (0..columns.len())
            .filter(|&index| {
                !is_currency(&columns[index])
                    && rows.iter().any(|row| row[index].cell != Cell::Empty)
            })
            .take(MAX_COLUMNS)
            .collect();
        // A second column of the same ID gets a number: `customer`, `customer_2`.
        let name = |index: usize| {
            let id = columns[index].id;
            match columns[..index]
                .iter()
                .filter(|column| column.id == id)
                .count()
            {
                0 => id.to_owned(),
                before => format!("{id}_{}", before + 1),
            }
        };
        let sums: Vec<Value> = shown
            .iter()
            .filter_map(|&index| {
                let (amount, currency) = sum(rows.iter().map(|row| &row[index]))?;
                Some(json!({
                    "key": name(index), "label": language.say(columns[index].label),
                    "sum": {"amount": amount, "currency": currency},
                }))
            })
            .collect();
        json!({
            "columns": shown.iter().map(|&index| json!({
                "key": name(index),
                "label": language.say(columns[index].label),
                "type": kind(rows.iter().map(|row| &row[index])),
            })).collect::<Vec<_>>(),
            "total": rows.len(),
            "sums": sums,
            "rows": rows.iter().take(self.limit).map(|row| {
                shown.iter().filter_map(|&index| Some((name(index), row[index].json()?)))
                    .collect::<Map<String, Value>>()
            }).collect::<Vec<_>>(),
        })
    }

    fn keeps(&self, row: &[Shown], date: Option<usize>) -> bool {
        let day = date.and_then(|index| match &row[index].cell {
            Cell::Date(day) => Some(day),
            _ => None,
        });
        let holds = |part: &str| {
            row.iter().any(|shown| match &shown.cell {
                Cell::Text(text) => text.to_lowercase().contains(part),
                _ => false,
            })
        };
        self.from
            .as_ref()
            .is_none_or(|from| day.is_some_and(|day| day >= from))
            && self
                .until
                .as_ref()
                .is_none_or(|until| day.is_some_and(|day| day <= until))
            && self
                .words
                .iter()
                .all(|word| holds(word) || singular(word).is_some_and(&holds))
    }
}

/// "motoren" also finds "Drehstrommotor", "bearings" a "Ball bearing".
fn singular(word: &str) -> Option<&str> {
    ["en", "n", "e", "s"]
        .iter()
        .find_map(|ending| word.strip_suffix(ending))
        .filter(|stem| stem.chars().count() >= 4)
}

fn is_currency(column: &Column) -> bool {
    column.label.en == "Currency"
}

struct Shown {
    cell: Cell,
    currency: Option<String>,
}

impl Shown {
    fn of(column: &Column, columns: &[Column], item: &Value, language: Language) -> Self {
        let cell = column.show.cell(item, language).checked();
        // The currency stands beside the amount, in a column of the same ID.
        let beside = || {
            let beside = columns
                .iter()
                .find(|other| other.id == column.id && is_currency(other))?;
            match beside.show.cell(item, language) {
                Cell::Text(currency) => Some(currency),
                _ => None,
            }
        };
        let own = match column.show {
            Show::Money(pointer) => item.pointer(&format!("{pointer}/currency")).and_then(text),
            _ => None,
        };
        let currency = match &cell {
            Cell::Money(_) => own.or_else(beside),
            _ => None,
        };
        Self { cell, currency }
    }

    fn json(&self) -> Option<Value> {
        Some(match &self.cell {
            Cell::Empty => return None,
            Cell::Money(amount) => match &self.currency {
                Some(currency) => json!({"amount": amount, "currency": currency}),
                None => amount.as_str().into(),
            },
            Cell::Text(value) | Cell::Number(value) | Cell::Date(value) => value.as_str().into(),
        })
    }

    /// Rows without a value always come last.
    fn order(&self, other: &Self, last_first: bool) -> Ordering {
        let ordering = match (&self.cell, &other.cell) {
            (Cell::Empty, Cell::Empty) => return Ordering::Equal,
            (Cell::Empty, _) => return Ordering::Greater,
            (_, Cell::Empty) => return Ordering::Less,
            (Cell::Number(a) | Cell::Money(a), Cell::Number(b) | Cell::Money(b)) => {
                scaled(a).cmp(&scaled(b))
            }
            (Cell::Date(a) | Cell::Text(a), Cell::Date(b) | Cell::Text(b)) => a.cmp(b),
            _ => Ordering::Equal,
        };
        if last_first {
            ordering.reverse()
        } else {
            ordering
        }
    }
}

fn kind<'a>(cells: impl Iterator<Item = &'a Shown>) -> &'static str {
    let kinds: BTreeSet<&str> = cells
        .filter_map(|shown| {
            Some(match &shown.cell {
                Cell::Empty => return None,
                Cell::Text(_) => "text",
                Cell::Number(_) => "number",
                Cell::Money(_) if shown.currency.is_some() => "money",
                Cell::Money(_) => "number",
                Cell::Date(_) => "date",
            })
        })
        .collect();
    // A column with a word among its numbers is one of words.
    match kinds.len() {
        1 => kinds.first().copied().unwrap_or("text"),
        _ => "text",
    }
}

const SCALE: usize = 6;

/// An exact decimal in millionths; `None` beyond that.
fn scaled(value: &str) -> Option<i128> {
    let (negative, digits) = value
        .strip_prefix('-')
        .map_or((false, value), |digits| (true, digits));
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if fraction.len() > SCALE {
        return None;
    }
    let units: i128 = format!("{whole}{fraction:0<SCALE$}").parse().ok()?;
    Some(if negative { -units } else { units })
}

/// The exact sum of a money column in one currency.
fn sum<'a>(cells: impl Iterator<Item = &'a Shown>) -> Option<(String, String)> {
    let mut currency: Option<&str> = None;
    let mut sum: i128 = 0;
    for shown in cells {
        match &shown.cell {
            Cell::Empty => {}
            Cell::Money(amount) => {
                let this = shown.currency.as_deref()?;
                if currency.is_some_and(|known| known != this) {
                    return None;
                }
                currency = Some(this);
                sum = sum.checked_add(scaled(amount)?)?;
            }
            _ => return None,
        }
    }
    let sign = if sum < 0 { "-" } else { "" };
    let unit = 10_i128.pow(6);
    let fraction = format!("{:06}", (sum % unit).abs());
    let cents = fraction.trim_end_matches('0');
    Some((
        format!("{sign}{}.{cents:0<2}", (sum / unit).abs()),
        currency?.to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{column, key};

    const COLUMNS: &[Column] = &[
        key("number", "Order", "Auftrag", Show::Text("/number")),
        column("name", "Customer", "Kunde", Show::Text("/name")),
        column("total", "Total", "Summe", Show::Money("/total")),
        column(
            "total",
            "Currency",
            "Währung",
            Show::Text("/total/currency"),
        ),
        column("due", "Due", "Fällig", Show::Date("/due")),
        column("tags", "Tags", "Tags", Show::Texts("/tags")),
    ];

    fn ask(query: &[(&str, &str)]) -> Value {
        let mut asked = Asked::default();
        for (name, value) in query {
            assert_eq!(asked.take(name, value), Some(true), "{name}");
        }
        let item = |number: &str, name: &str, total: &str, due: &str| json!({"number": number, "name": name, "due": due, "total": {"amount": total, "currency": "EUR"}});
        let items = [
            item("1", "Drehstrommotor Nord", "9.50", "2026-12-01"),
            item("2", "Süd", "100.05", "2026-12-24"),
            json!({"number": "3", "name": "Motor West"}),
        ];
        asked.answer(COLUMNS, &items, Language::De)
    }

    #[test]
    fn rows_are_counted_added_up_and_put_in_order() {
        let all = ask(&[]);
        assert_eq!(all["total"], 3);
        assert_eq!(
            all["sums"][0]["sum"],
            json!({"amount": "109.55", "currency": "EUR"})
        );
        let labels: Vec<_> = all["columns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| &c["label"])
            .collect();
        // Neither the currency beside its amount nor the empty tags.
        assert_eq!(labels, ["Auftrag", "Kunde", "Summe", "Fällig"]);
        let largest = ask(&[("first", "largest"), ("limit", "1")]);
        assert_eq!(
            (&largest["total"], &largest["rows"][0]["number"]),
            (&json!(3), &json!("2"))
        );
        assert_eq!(ask(&[("first", "smallest")])["rows"][2]["number"], "3");
        assert_eq!(ask(&[("contains", "Motoren")])["total"], 2);
        assert_eq!(ask(&[("contains", "motoren nord")])["total"], 1);
        assert_eq!(
            ask(&[("from", "2026-12-02"), ("until", "2026-12-31")])["rows"][0]["number"],
            "2"
        );
    }

    #[test]
    fn what_is_no_question_is_refused() {
        for (name, value) in [
            ("limit", "0"),
            ("limit", "51"),
            ("from", "soon"),
            ("first", "x"),
        ] {
            assert_eq!(
                Asked::default().take(name, value),
                Some(false),
                "{name}={value}"
            );
        }
        assert_eq!(Asked::default().take("customer_id", "1"), None);
    }
}
