//! Every figure in a model's answer must come from what it read. Written forms differ between
//! the data and a sentence ("72179.10" and "72.179,10 €", "2026-12-27" and "27.12.2026"), so
//! both sides are compared by value.

use std::collections::HashSet;

use serde_json::Value;
use time::{Date, Month, Weekday};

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
    /// Whether an amount of nothing was read, such as a balance of 0.00.
    settled: bool,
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
            Value::String(text) => {
                self.settled |= text == "0.00";
                self.figures
                    .extend(written(text).into_iter().flat_map(|(_, forms)| forms));
            }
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
                    // "Dezember 2026" is the year of a date that was read.
                    || self.figures.iter().any(|known| {
                        matches!(known, Figure::Date(date)
                            if i128::from(date.year()) * SCALE == *number)
                    })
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
    let longest = known.longest;
    for turn in earlier {
        turn.read.iter().for_each(|read| known.collect(&read.told));
        turn.became.iter().for_each(|report| known.collect(report));
        known.figures.extend(
            written(&turn.answer)
                .into_iter()
                .flat_map(|(_, forms)| forms),
        );
    }
    // Only a list read now says how many there are.
    known.longest = longest;
    let asked: HashSet<Figure> = earlier
        .iter()
        .map(|turn| turn.question.as_str())
        .chain([question])
        .flat_map(written)
        .flat_map(|(_, forms)| forms)
        .collect();
    let mut stale = strayed(answer, question, earlier, steps);
    stale.extend(misdated(answer));
    // An empty list is no settled account: "0,00 €" needs an amount that was read as nothing.
    if owes_nothing(answer) && !known.settled && !earlier.iter().any(|t| owes_nothing(&t.answer)) {
        stale.push("0,00".to_owned());
    }
    let figures = written(answer);
    let (backed, open): (Vec<_>, Vec<_>) = figures.into_iter().partition(|(_, forms)| {
        forms.iter().any(|form| {
            known.holds(form) || (matches!(form, Figure::Name(_)) && asked.contains(form))
        })
    });
    if open.is_empty() {
        return stale;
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
    let mut missing = stale;
    missing.extend(open.into_iter().map(|(word, _)| word));
    if !calculated && !denies(answer) {
        missing.extend(asked_for.into_iter().map(|(word, _)| word));
    }
    missing
}

/// The answer with the company names as the records write them: "Womenta Metallbearbeitung KG"
/// becomes "Wenmenta Metallbearbeitung KG" when only that was read.
pub(super) fn named_right(answer: &str, question: &str, steps: &[Step]) -> String {
    fn collect<'a>(value: &'a Value, names: &mut HashSet<&'a str>) {
        match value {
            Value::String(text) if text.len() <= 120 => {
                names.insert(text);
            }
            Value::Array(list) => list.iter().for_each(|item| collect(item, names)),
            Value::Object(map) => map.values().for_each(|item| collect(item, names)),
            _ => {}
        }
    }
    let mut names = HashSet::new();
    steps
        .iter()
        .for_each(|step| collect(&step.data, &mut names));
    let mut answer = answer.to_owned();
    for name in &names {
        let Some((first, rest)) = name.split_once(' ') else {
            continue;
        };
        if first.chars().count() < 5 || !first.chars().all(char::is_alphabetic) || rest.len() < 5 {
            continue;
        }
        // The name also counts without its legal form: "Wamentea Metallbearbeitung".
        let rest = rest
            .split(' ')
            .next()
            .filter(|word| word.len() >= 5)
            .unwrap_or(rest);
        let rest = format!(" {rest}");
        let mut from = 0;
        while let Some(at) = answer[from..].find(&rest).map(|at| from + at) {
            let start = answer[..at]
                .rfind(|c: char| !c.is_alphabetic())
                .map_or(0, |before| {
                    before + answer[before..].chars().next().map_or(1, char::len_utf8)
                });
            let said = answer[start..at].to_owned();
            from = at + rest.len();
            if said != first
                && near(&said, first)
                && !question.contains(&said)
                && !names.iter().any(|name| name.contains(&said))
            {
                answer.replace_range(start..at, first);
                from = start + first.len() + rest.len();
            }
        }
    }
    answer
}

const WEEKDAYS: [(&str, &str, Weekday); 7] = [
    ("Montag", "Monday", Weekday::Monday),
    ("Dienstag", "Tuesday", Weekday::Tuesday),
    ("Mittwoch", "Wednesday", Weekday::Wednesday),
    ("Donnerstag", "Thursday", Weekday::Thursday),
    ("Freitag", "Friday", Weekday::Friday),
    ("Samstag", "Saturday", Weekday::Saturday),
    ("Sonntag", "Sunday", Weekday::Sunday),
];

/// The answer with the weekday that belongs to a date: "Sonntag, 04.01.2027" becomes
/// "Montag, 04.01.2027". The date was read, the weekday beside it is only guessed.
pub(super) fn right_weekdays(answer: &str) -> String {
    let mut right = String::with_capacity(answer.len());
    let mut rest = answer;
    while let Some((at, said, german)) = WEEKDAYS
        .iter()
        .flat_map(|(german, english, _)| [(*german, true), (*english, false)])
        .filter_map(|(name, german)| rest.find(name).map(|at| (at, name, german)))
        .min_by_key(|(at, ..)| *at)
    {
        let after = &rest[at + said.len()..];
        // "Montag, den 04.01.2027", "Montag (04.01.2027)"
        let named = after.trim_start_matches([' ', ',', '(']);
        let named = named.strip_prefix("den ").unwrap_or(named);
        let end = named
            .find(|c: char| !c.is_ascii_digit() && !matches!(c, '.' | '-'))
            .unwrap_or(named.len());
        let day = match date(named[..end].trim_end_matches(['.', '-'])) {
            Some(Figure::Date(day)) => Some(day.weekday()),
            _ => None,
        };
        let name = WEEKDAYS
            .iter()
            .find(|(.., weekday)| Some(*weekday) == day)
            .map_or(said, |(own, english, _)| if german { own } else { english });
        right.push_str(&rest[..at]);
        right.push_str(name);
        rest = after;
    }
    right + rest
}

/// Weekdays that nothing backs: "Komm am Montag wieder" when nobody said Monday, and no date
/// that was read or stands in the answer is one.
pub(super) fn guessed_weekdays(
    answer: &str,
    question: &str,
    earlier: &[Turn],
    steps: &[Step],
    today: Date,
) -> Vec<String> {
    let mut known = Known::read(steps, None);
    for turn in earlier {
        turn.read.iter().for_each(|read| known.collect(&read.told));
        turn.became.iter().for_each(|report| known.collect(report));
    }
    let texts = || {
        earlier
            .iter()
            .flat_map(|turn| [turn.question.as_str(), turn.answer.as_str()])
            .chain([question])
    };
    known.figures.extend(
        texts()
            .chain([answer])
            .flat_map(written)
            .flat_map(|(_, forms)| forms),
    );
    known
        .figures
        .extend((0..2).map(|days| Figure::Date(today + time::Duration::days(days))));
    let says = |text: &str, name: &str| {
        text.split(|c: char| !c.is_alphanumeric())
            .any(|word| word.eq_ignore_ascii_case(name))
    };
    WEEKDAYS
        .iter()
        .filter(|(german, english, weekday)| {
            !texts().any(|text| says(text, german) || says(text, english))
                && !known.figures.iter().any(
                    |figure| matches!(figure, Figure::Date(date) if date.weekday() == *weekday),
                )
        })
        .flat_map(|(german, english, _)| [*german, *english])
        .filter(|name| says(answer, name))
        .map(str::to_owned)
        .collect()
}

/// The answer without the sentences that hold one of these words. `None` when its first
/// sentence is one of them, since the rest only explains that one, or when little is left.
pub(super) fn without(answer: &str, wrong: &[String]) -> Option<String> {
    let mut first = true;
    let mut lines = Vec::new();
    for line in answer.lines() {
        let mut kept: Vec<&str> = Vec::new();
        for sentence in sentences(line) {
            let holds = written(sentence)
                .iter()
                .any(|(word, _)| wrong.iter().any(|wrong| wrong == word));
            if holds && first {
                return None;
            }
            if !holds {
                kept.push(sentence);
            }
            first = false;
        }
        if !kept.is_empty() || line.trim().is_empty() {
            lines.push(kept.join(" "));
        }
    }
    renumber(&mut lines);
    let kept = lines.join("\n").trim().to_owned();
    // An answer that ends in the announcement of a list lost the list.
    (kept.chars().count() >= 20 && !kept.ends_with(':') && kept != answer.trim()).then_some(kept)
}

/// Closes the gaps in a numbered list that lost entries: "1., 2., 4." becomes "1., 2., 3.".
fn renumber(lines: &mut [String]) {
    let mut next = 1;
    for line in lines {
        let Some((number, rest)) = line.split_once(". ") else {
            continue;
        };
        let Ok(number) = number.parse::<usize>() else {
            continue;
        };
        // Another list begins.
        if number == 1 {
            next = 1;
        } else if next == 1 || number < next {
            // "3. Januar" begins no list.
            continue;
        }
        *line = format!("{next}. {rest}");
        next += 1;
    }
}

/// The sentences of a line. The point in "am 27. Dezember" or "ca. 8" ends none.
fn sentences(line: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut start = 0;
    for (at, _) in line.match_indices(['.', '!', '?']) {
        let rest = &line[at + 1..];
        let word = line[start..at].split_whitespace().next_back().unwrap_or("");
        if rest.starts_with(' ')
            && rest.trim_start().starts_with(|c: char| c.is_uppercase())
            && word.chars().count() > 3
            && !word.ends_with(|c: char| c.is_ascii_digit())
        {
            found.push(line[start..=at].trim());
            start = at + 1;
        }
    }
    let rest = line[start..].trim();
    if !rest.is_empty() {
        found.push(rest);
    }
    found
}

/// At most two letters apart, in a long word three.
fn near(a: &str, b: &str) -> bool {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, letter) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, other) in b.iter().enumerate() {
            let changed = diagonal + usize::from(letter != *other);
            diagonal = row[j + 1];
            row[j + 1] = changed.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[b.len()] <= if b.len() >= 8 { 3 } else { 2 }
}

/// Whether a text names a record or an article by its number.
pub(super) fn names_record(text: &str) -> bool {
    written(text)
        .iter()
        .any(|(word, forms)| word.contains('-') && matches!(forms[..], [Figure::Name(_)]))
}

/// Whether results of earlier turns name every record this text names.
pub(super) fn read_before(text: &str, turns: &[Turn]) -> bool {
    let told: Vec<String> = turns
        .iter()
        .flat_map(|turn| turn.read.iter())
        .map(|read| read.told.to_string().to_lowercase())
        .collect();
    written(text)
        .iter()
        .filter(|(word, forms)| word.contains('-') && matches!(forms[..], [Figure::Name(_)]))
        .all(|(word, _)| told.iter().any(|told| told.contains(&word.to_lowercase())))
}

/// Record numbers of an earlier turn that the answer carries over to a question about something
/// else: the question names its own subject, no earlier turn names both, and nothing read for
/// this question names the number.
fn strayed(answer: &str, question: &str, earlier: &[Turn], steps: &[Step]) -> Vec<String> {
    let names = |text: &str| -> HashSet<String> {
        written(text)
            .into_iter()
            .filter(|(word, forms)| word.contains('-') && matches!(forms[..], [Figure::Name(_)]))
            .map(|(word, _)| word.to_lowercase())
            .collect()
    };
    let subject = names(question);
    if subject.is_empty() || steps.is_empty() {
        return Vec::new();
    }
    let mut read = Known::read(steps, None);
    for step in steps {
        read.collect(&step.arguments);
    }
    let turns: Vec<HashSet<String>> = earlier
        .iter()
        .map(|turn| names(&format!("{} {}", turn.question, turn.answer)))
        .collect();
    let mut found: Vec<String> = names(answer)
        .into_iter()
        .filter(|name| {
            !subject.contains(name)
                && !read.holds(&Figure::Name(name.clone()))
                && turns.iter().any(|turn| turn.contains(name))
                && !turns
                    .iter()
                    .any(|turn| turn.contains(name) && !turn.is_disjoint(&subject))
        })
        .map(|name| name.to_uppercase())
        .collect();
    found.sort_unstable();
    found
}

/// "Zwei Tage nach dem zugesagten Termin 15.02.2027" beside the 20.02.2027: numbers of days
/// before or after a date that lead to none of the other dates in the sentence.
fn misdated(answer: &str) -> Vec<String> {
    const COUNTS: &[&[&str]] = &[
        &["ein", "einen", "one"],
        &["zwei", "two"],
        &["drei", "three"],
        &["vier", "four"],
        &["fünf", "five"],
        &["sechs", "six"],
        &["sieben", "seven"],
        &["acht", "eight"],
        &["neun", "nine"],
        &["zehn", "ten"],
    ];
    /// Between the number of days and its date stand an article and what the date is.
    const NEAR: usize = 5;
    let mut found = Vec::new();
    for sentence in answer
        .split(['\n', '!', '?', ';'])
        .flat_map(|line| line.split(". "))
    {
        let words: Vec<&str> = sentence.split_whitespace().collect();
        let dates: Vec<Option<Date>> = words
            .iter()
            .map(
                |word| match date(word.trim_matches(|c: char| !c.is_ascii_digit())) {
                    Some(Figure::Date(date)) => Some(date),
                    _ => None,
                },
            )
            .collect();
        for (index, pair) in words.windows(3).enumerate() {
            let count = pair[0]
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase();
            let Some(days) = count.parse::<i64>().ok().or_else(|| {
                (1..)
                    .zip(COUNTS)
                    .find_map(|(days, names)| names.contains(&count.as_str()).then_some(days))
            }) else {
                continue;
            };
            let side = match (
                pair[1].to_lowercase().as_str(),
                pair[2].to_lowercase().as_str(),
            ) {
                ("tag" | "tage" | "day" | "days", "nach" | "after") => 1,
                ("tag" | "tage" | "day" | "days", "vor" | "before") => -1,
                _ => continue,
            };
            let Some((at, from)) = (index + 3..words.len().min(index + 3 + NEAR))
                .find_map(|at| Some((at, dates[at]?)))
            else {
                continue;
            };
            let mut others = dates
                .iter()
                .enumerate()
                .filter(|(other, date)| *other != at && **date != Some(from))
                .filter_map(|(_, date)| *date)
                .peekable();
            if others.peek().is_some()
                && !others.any(|other| (other - from).whole_days() == side * days)
            {
                found.push(format!("{} {}", pair[0], pair[1]));
            }
        }
    }
    found
}

/// Whether the answer states an amount of nothing: "0,00", "0 €" or "0 EUR".
fn owes_nothing(answer: &str) -> bool {
    let words: Vec<&str> = answer.split_whitespace().collect();
    words.iter().enumerate().any(|(index, word)| {
        let bare = word.trim_matches(|c: char| !c.is_ascii_digit());
        matches!(bare, "0,00" | "0.00")
            || (bare == "0"
                && (word.contains('€')
                    || words.get(index + 1).is_some_and(|next| {
                        ["€", "eur"]
                            .iter()
                            .any(|unit| next.to_lowercase().starts_with(unit))
                    })))
    })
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
    // Line by line: "early January" and the "3." of the next line are no date.
    text.lines().flat_map(written_in_line).collect()
}

fn written_in_line(text: &str) -> Vec<(String, Vec<Figure>)> {
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || "()[]{}\"'“”„‚‘’;!?/|–—=<>*`".contains(c))
        .map(|word| {
            word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-')
                .trim_end_matches('-')
        })
        .filter(|word| !word.is_empty())
        .collect();
    let mut found = Vec::new();
    // "3. Invoice" counts the entries of a list; "3. Januar" is a date.
    let entry = text
        .trim_start()
        .split_once(". ")
        .is_some_and(|(number, _)| {
            number.len() <= 2 && !number.is_empty() && number.bytes().all(|c| c.is_ascii_digit())
        });
    let mut at = usize::from(entry && spoken(&words).is_none());
    while at < words.len() {
        if let Some((length, date)) = spoken(&words[at..]) {
            found.push((words[at..at + length].join(" "), vec![date]));
            at += length;
            continue;
        }
        if words[at].chars().any(|c| c.is_ascii_digit()) {
            found.push((words[at].to_owned(), forms(words[at])));
        }
        at += 1;
    }
    found
}

/// "7. Januar 2027", "7 January" or "January 7, 2027" at the start of these words: how many
/// of them, and the date.
fn spoken(words: &[&str]) -> Option<(usize, Figure)> {
    const MONTHS: [&[&str]; 12] = [
        &["januar", "january", "jan"],
        &["februar", "february", "feb"],
        &["märz", "march", "mar"],
        &["april", "apr"],
        &["mai", "may"],
        &["juni", "june", "jun"],
        &["juli", "july", "jul"],
        &["august", "aug"],
        &["september", "sept", "sep"],
        &["oktober", "october", "okt", "oct"],
        &["november", "nov"],
        &["dezember", "december", "dez", "dec"],
    ];
    let month = |word: &str| {
        let word = word.to_lowercase();
        (1_u8..)
            .zip(MONTHS)
            .find_map(|(month, names)| names.contains(&word.as_str()).then_some(month))
    };
    let day = |word: &str| {
        let bare = word.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        let ending = &word[bare.len()..];
        matches!(ending, "" | "st" | "nd" | "rd" | "th")
            .then(|| bare.parse::<u8>().ok())
            .flatten()
    };
    let (first, second) = (words.first()?, words.get(1)?);
    let (day, month) = match month(second) {
        Some(month) => (day(first)?, month),
        None => (day(second)?, month(first)?),
    };
    let month = Month::try_from(month).ok()?;
    let year = words
        .get(2)
        .filter(|year| year.len() == 4)
        .and_then(|year| year.parse().ok());
    // 2024 has a 29 February.
    let date = Date::from_calendar_date(year.unwrap_or(2024), month, day).ok()?;
    Some(match year {
        Some(_) => (3, Figure::Date(date)),
        None => (2, Figure::Day(month.into(), day)),
    })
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
    fn a_sentence_with_a_wrong_figure_goes_and_the_rest_stays() {
        let cut = |answer: &str, wrong: &str| without(answer, &[wrong.to_owned()]);
        let answer = "Nein, am 15. Februar geht es nicht. Es fehlen 4 Ventile. Sie kosten 99,00 €.";
        assert_eq!(
            cut(answer, "99,00").as_deref(),
            Some("Nein, am 15. Februar geht es nicht. Es fehlen 4 Ventile.")
        );
        assert_eq!(
            cut("Zwei Aufträge sind offen:\n- SO-1 bis 7\n- SO-2 bis 9", "9").as_deref(),
            Some("Zwei Aufträge sind offen:\n- SO-1 bis 7")
        );
        // The answer itself is wrong, or nothing of it is left.
        assert_eq!(cut("Es fehlen 5 Ventile. Sie kommen später.", "5"), None);
        assert_eq!(cut("Das sind die Aufträge:\n- SO-2 bis 9", "9"), None);
    }

    #[test]
    fn a_list_that_loses_an_entry_has_no_gap() {
        let answer = "Two things:\n1. PO-1 is late.\n2. It costs 77 EUR.\n3. SO-3 waits.\n\nAlso:\n1. Call them.";
        assert_eq!(
            super::without(answer, &["77".to_owned()]).as_deref(),
            Some("Two things:\n1. PO-1 is late.\n2. SO-3 waits.\n\nAlso:\n1. Call them.")
        );
        let day = "It is late, sorry.\n3. Januar is the new day.\nThat is 77 EUR.";
        assert_eq!(
            super::without(day, &["77".to_owned()]).as_deref(),
            Some("It is late, sorry.\n3. Januar is the new day.")
        );
    }

    #[test]
    fn a_month_and_the_number_of_the_next_line_are_no_date() {
        let answer = "1. Bestellung für Anfang Januar\n2. Rechnung";
        assert!(missing(answer, "Was ist dringend?", json!({})).is_empty());
        assert_eq!(
            missing("Sie kommt am 3. Januar.", "Wann?", json!({})).len(),
            1
        );
    }

    #[test]
    fn a_read_date_backs_its_year() {
        let read = json!({"date": "2026-12-28"});
        let check = |answer: &str| missing(answer, "Was war diesen Monat?", read.clone());
        assert!(check("Im Dezember 2026 gab es eine Rechnung.").is_empty());
        assert_eq!(check("Im Dezember 2025 gab es eine Rechnung."), ["2025"]);
    }

    #[test]
    fn a_company_keeps_the_name_it_has_in_the_records() {
        let step = Step {
            step: 1,
            tool: "orders_to_bill".to_owned(),
            arguments: json!({}),
            evidence: String::new(),
            outcome: super::super::Outcome::Found,
            data: json!({"rows": [{"customer": "Wenmenta Metallbearbeitung KG"},
                {"customer": "Zarmora Metallbearbeitung GmbH"}]}),
            data_truncated: false,
            sources: Vec::new(),
        };
        let steps = [step];
        assert_eq!(
            named_right("Für Womenta Metallbearbeitung KG: 100 €.", "", &steps),
            "Für Wenmenta Metallbearbeitung KG: 100 €."
        );
        for (answer, question) in [
            (
                "Zarmora Metallbearbeitung GmbH und Wenmenta Metallbearbeitung KG",
                "",
            ),
            // Another company, and one the person named that way.
            ("Lumlith Metallbearbeitung KG", ""),
            ("Womenta Metallbearbeitung KG gibt es nicht.", "Womenta?"),
        ] {
            assert_eq!(named_right(answer, question, &steps), answer);
        }
    }

    #[test]
    fn a_date_has_its_own_weekday() {
        for (said, right) in [
            (
                "Frühestens (Sonntag 04.01.2027), sonst Dienstag, den 05.01.2027.",
                "Frühestens (Montag 04.01.2027), sonst Dienstag, den 05.01.2027.",
            ),
            ("On Sunday, 2027-01-04.", "On Monday, 2027-01-04."),
            // Without a whole date nothing is known better.
            (
                "Am Freitag um 10, am 04.01. Montag.",
                "Am Freitag um 10, am 04.01. Montag.",
            ),
        ] {
            assert_eq!(super::right_weekdays(said), right);
        }
    }

    #[test]
    fn a_weekday_nobody_named_is_guessed() {
        let thursday = Date::from_calendar_date(2026, Month::December, 31).unwrap();
        let guessed = |answer: &str, question: &str| {
            super::guessed_weekdays(answer, question, &[], &[], thursday)
        };
        let question = "Wie sag ich das dem Fahrer?";
        assert_eq!(
            guessed("Bitte komm am Montag wieder.", question),
            ["Montag"]
        );
        // Asked for, the day of a date in the answer, or tomorrow.
        assert!(guessed("Am Montag geht es.", "Geht es Montag?").is_empty());
        assert!(guessed("Am 04.01.2027, also am Montag.", question).is_empty());
        assert!(guessed("Morgen ist Freitag.", question).is_empty());
    }

    #[test]
    fn calculates_in_steps_and_remembers_the_conversation() {
        let turn = Turn {
            question: "Wir haben 27 Bücher und 2 Displays, je Paket 10 und 1.".into(),
            answer: "Das sind zwei Pakete für SO-00000003.".into(),
            ..Turn::default()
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
    fn days_before_or_after_a_date_lead_to_the_other_date() {
        for (answer, wrong) in [
            (
                "Frühestens am 20.02.2027, zwei Tage nach dem zugesagten Liefertermin 15.02.2027.",
                &["zwei Tage"][..],
            ),
            (
                "Frühestens am 20.02.2027, fünf Tage nach dem zugesagten Liefertermin 15.02.2027.",
                &[],
            ),
            ("On 2027-02-13, 3 days before 2027-02-15.", &["3 days"]),
            ("On 2027-02-13, 2 days before 2027-02-15.", &[]),
            // The other date is not in the sentence, or the days are something else.
            ("Das sind zwei Tage nach dem 15.02.2027.", &[]),
            (
                "Zwei Tage Montage nach dem 18.02.2027, zugesagt war der 15.02.2027.",
                &[],
            ),
        ] {
            assert_eq!(misdated(answer), wrong, "{answer}");
        }
    }

    #[test]
    fn an_empty_list_settles_no_account() {
        let empty = json!({"rows": [], "total": 0});
        assert_eq!(
            missing("Ja, die offene Summe beträgt 0,00 EUR.", "", empty.clone()),
            ["0,00"]
        );
        assert_eq!(missing("Offen sind 0 €.", "", empty.clone()), ["0,00"]);
        assert_eq!(missing("Es gibt 0 Treffer.", "", empty), [""; 0]);
        let paid = json!({"rows": [], "total": 0, "sums": [
            {"key": "remaining", "sum": {"amount": "0.00", "currency": "EUR"}}]});
        assert_eq!(missing("Offen sind 0,00 €.", "", paid), [""; 0]);
    }

    #[test]
    fn a_record_of_the_last_subject_is_not_carried_over() {
        let turn = Turn {
            question: "Wann kommt SO-00000015?".into(),
            answer: "SO-00000015 wartet auf PO-00000030.".into(),
            ..Turn::default()
        };
        let step = |arguments: Value, data: Value| Step {
            step: 1,
            tool: "article_stock".to_owned(),
            arguments,
            evidence: String::new(),
            outcome: super::super::Outcome::Found,
            data,
            data_truncated: false,
            sources: Vec::new(),
        };
        let check = |answer: &str, question: &str, step: Step| {
            unsupported(answer, question, std::slice::from_ref(&turn), None, &[step])
        };
        let stock = || {
            step(
                json!({"skus": ["MCH-1009"]}),
                json!({"rows": [{"sku": "MCH-1009"}]}),
            )
        };
        let asked = "Bei der Inventur fehlt MCH-1009. Wer verliert die Reservierung?";
        assert_eq!(
            check("SO-00000015 verliert sie.", asked, stock()),
            ["SO-00000015"]
        );
        // The question goes on about the same record, or its own read names it.
        assert!(check("SO-00000015 wartet noch.", "Und warum?", stock()).is_empty());
        assert!(
            check(
                "Er ist für SO-00000015.",
                "Und PO-00000030?",
                step(json!({}), json!({"number": "PO-00000030"})),
            )
            .is_empty()
        );
        let read = step(json!({}), json!({"order_number": "SO-00000015"}));
        assert!(check("SO-00000015 verliert sie.", asked, read).is_empty());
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
            "Am 27. Dezember 2026, also dem 27. Dezember.",
            "Due 27 December 2026; December 27, 2026 is fixed.",
            "Bis 27.12. liefern wir 1x MCH-1007; 8 Stunden (SRV-5002) kommen dazu, also 2 Positionen.",
            "Die Motorspindel hat 7,5 kW und 18.000 1/min.",
        ] {
            assert_eq!(missing(answer, "", order.clone()), [""; 0], "{answer}");
        }
        assert_eq!(
            missing("Er kommt am 28. Dezember 2026.", "", order.clone()),
            ["28 Dezember 2026"]
        );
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
