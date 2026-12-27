//! "Können wir drei Pakete mit je zehn CW-BUCH und einem CW-DISPLAY verschicken?": need, free
//! stock and what is left or missing per article, computed here and never by a model. "Nur zwei
//! Pakete" afterwards asks the same for another number of packages.
use super::{
    Language,
    conversation::Turn,
    process::{bare, pieces},
};
use nabs_assistant_tools::Table;
use nabs_values::Quantity;
use serde_json::Value;

const MAX_ARTICLES: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Packages {
    count: u32,
    /// Article number and pieces in one package.
    pub(super) contents: Vec<(String, u32)>,
}

const PACKAGE: &[&str] = &[
    "paket",
    "pakete",
    "paketen",
    "päckchen",
    "set",
    "sets",
    "bündel",
    "karton",
    "kartons",
    "package",
    "packages",
    "parcel",
    "parcels",
    "bundle",
    "bundles",
    "kit",
    "kits",
    "box",
    "boxes",
];

/// "zwei", "2" or "ein".
fn counted(word: &str) -> Option<u32> {
    if ["ein", "eine", "einen", "einem", "einer", "one", "a", "an"].contains(&word) {
        return Some(1);
    }
    pieces(word)
}

/// How many packages: a count right before the word.
fn packages(words: &[&str]) -> Option<(usize, u32)> {
    let at = words.iter().position(|word| PACKAGE.contains(word))?;
    let count = counted(words[..at].last()?)?;
    Some((at, count))
}

/// An article number behind a count: letters with a digit or a hyphen inside.
fn article(word: &str) -> Option<String> {
    let inner = word.split('-').count() > 1 && !word.starts_with('-') && !word.ends_with('-');
    let record = ["so-", "po-", "ao-", "sq-", "inv-"]
        .iter()
        .any(|prefix| word.starts_with(prefix));
    (word.len() <= 64
        && !record
        && word.bytes().any(|b| b.is_ascii_alphabetic())
        && (inner || word.bytes().any(|b| b.is_ascii_digit()))
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
    .then(|| word.to_ascii_uppercase())
}

fn question(lower: &str) -> Option<Packages> {
    // Whether it can be done, not a request to do it.
    const ASKING: &[&str] = &[
        "kann", "können", "könnten", "reicht", "reichen", "genug", "genügt", "möglich", "schaffen",
        "haben", "fehlt", "fehlen", "can", "could", "enough", "possible", "do", "missing",
    ];
    let words: Vec<&str> = lower.split_whitespace().map(bare).collect();
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    // "Insgesamt 30" is no count per package.
    if !has(ASKING) || has(&["insgesamt", "zusammen", "altogether", "total"]) {
        return None;
    }
    let (at, count) = packages(&words)?;
    let mut contents: Vec<(String, u32)> = Vec::new();
    for (index, word) in words.iter().enumerate() {
        let Some(sku) = article(word) else {
            continue;
        };
        // "zehn CW-BUCH", "10 x CW-BUCH", "10 Stück CW-BUCH"
        let per = words[..index]
            .iter()
            .rev()
            .find(|word| {
                !matches!(
                    **word,
                    "x" | "×" | "stück" | "stk" | "mal" | "pieces" | "pcs" | "of" | ""
                )
            })
            .and_then(|word| counted(word))?;
        if index < at || contents.iter().any(|(known, _)| *known == sku) {
            return None;
        }
        contents.push((sku, per));
    }
    (!contents.is_empty() && contents.len() <= MAX_ARTICLES).then_some(Packages { count, contents })
}

pub(super) fn recognize(text: &str) -> Option<(Packages, Language)> {
    let lower = text.to_lowercase();
    let german = lower.split_whitespace().map(bare).any(|word| {
        [
            "mit", "und", "wir", "ich", "je", "pakete", "können", "reicht",
        ]
        .contains(&word)
    });
    let language = if german {
        Language::German
    } else {
        Language::English
    };
    Some((question(&lower)?, language))
}

/// "Nur zwei Pakete", "And with two packages?": the last such question with this count.
pub(super) fn corrected(question: &str, turns: &[Turn]) -> Option<String> {
    let lower = question.to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().map(bare).collect();
    let (at, count) = packages(&words)?;
    if words.len() > 10
        || words
            .iter()
            .enumerate()
            // Another figure or article is another question.
            .any(|(index, word)| index + 1 != at && word.bytes().any(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let (packages, language) = turns
        .iter()
        .rev()
        .find_map(|turn| recognize(&turn.question))?;
    let list = |and: &str| {
        let each = packages.contents.iter();
        let each: Vec<String> = each.map(|(sku, per)| format!("{per} {sku}")).collect();
        each.join(and)
    };
    Some(match language {
        Language::German => format!(
            "Können wir {count} Pakete mit je {} liefern?",
            list(" und ")
        ),
        Language::English => format!("Can we ship {count} packages with {} each?", list(" and ")),
    })
}

/// Need, free stock and the difference per article. `known` has the articles that exist;
/// `None` when a figure cannot be compared exactly.
pub(super) fn text(
    asked: &Packages,
    stock: &Table,
    known: Option<&Table>,
    english: bool,
) -> Option<String> {
    let unknown: Vec<&str> = asked
        .contents
        .iter()
        .map(|(sku, _)| sku.as_str())
        .filter(|sku| {
            let lists = |table: &Table| {
                let mut skus = table.rows.iter().map(|row| &row["sku"]);
                skus.any(|known| known.as_str().is_some_and(|k| k.eq_ignore_ascii_case(sku)))
            };
            known.is_some_and(|known| !lists(known)) && !lists(stock)
        })
        .collect();
    if !unknown.is_empty() {
        let unknown = unknown.join(", ");
        return Some(if english {
            format!("There is no article {unknown}; nothing was calculated.")
        } else {
            format!("Es gibt keinen Artikel {unknown}; ich habe nichts berechnet.")
        });
    }
    let zero = Quantity::parse("0", "EA").ok()?;
    let mut lines = Vec::new();
    let mut possible = u64::MAX;
    let mut short = false;
    for (sku, per) in &asked.contents {
        let row = stock.rows.iter().find(|row| {
            row.get("sku")
                .and_then(Value::as_str)
                .is_some_and(|known| known.eq_ignore_ascii_case(sku))
        });
        let field = |key: &str| match row.and_then(|row| row.get(key)) {
            Some(value) => serde_json::from_value::<Quantity>(value.clone()).ok(),
            None => Some(zero.clone()),
        };
        let (free, on_hand) = (field("available")?, field("on_hand")?);
        if free.unit != zero.unit {
            return None;
        }
        let free = if free.value.is_positive() {
            free
        } else {
            zero.clone()
        };
        let need = u64::from(asked.count) * u64::from(*per);
        let need = Quantity::parse(&need.to_string(), "EA").ok()?;
        let left = free.value.checked_sub(&need.value).ok()?;
        let whole: u64 = free.value.to_string().split('.').next()?.parse().ok()?;
        possible = possible.min(whole / u64::from(*per));
        let held = if free.value == on_hand.value {
            String::new()
        } else if english {
            format!(" (of {} in stock)", on_hand.value)
        } else {
            format!(" (von {} auf Lager)", on_hand.value)
        };
        let missing = need.value.checked_sub(&free.value).ok()?;
        let (need, free) = (need.value, free.value);
        let rest = match (missing.is_positive(), english) {
            (true, true) => format!("{missing} missing"),
            (true, false) => format!("{missing} fehlen"),
            (false, true) => format!("{left} left over"),
            (false, false) => format!("{left} bleiben übrig"),
        };
        short |= missing.is_positive();
        lines.push(if english {
            format!("{sku}: {need} needed, {free} free{held}, {rest}")
        } else {
            format!("{sku}: {need} benötigt, {free} frei{held}, {rest}")
        });
    }
    let (count, lines) = (asked.count, lines.join("; "));
    let one = count == 1;
    let mut text = match (short, english) {
        (true, true) => format!(
            "No, the free stock is not enough for {count} package{}. {lines}.",
            if one { "" } else { "s" }
        ),
        (true, false) => format!(
            "Nein, der freie Bestand reicht nicht für {count} Paket{}. {lines}.",
            if one { "" } else { "e" }
        ),
        (false, true) => format!(
            "Yes, the free stock is enough for {count} package{}. {lines}.",
            if one { "" } else { "s" }
        ),
        (false, false) => format!(
            "Ja, der freie Bestand reicht für {count} Paket{}. {lines}.",
            if one { "" } else { "e" }
        ),
    };
    if short {
        text.push_str(&match (possible, english) {
            (0, true) => " Not a single complete package is possible.".to_owned(),
            (0, false) => " Kein einziges vollständiges Paket ist möglich.".to_owned(),
            (_, true) => format!(" Complete packages possible now: {possible}."),
            (_, false) => format!(" Jetzt möglich sind vollständige Pakete: {possible}."),
        });
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contents() -> Vec<(String, u32)> {
        vec![("CW-BUCH".into(), 10), ("CW-DISPLAY".into(), 1)]
    }

    #[test]
    fn packages_and_their_contents_are_read_in_both_languages() {
        for text in [
            "Können wir drei Pakete mit je zehn CW-BUCH und einem CW-DISPLAY verschicken?",
            "Der Kunde will 3 Pakete mit je 10 x CW-BUCH und 1 Stück CW-DISPLAY. Reicht der Bestand?",
            "Can we ship three packages with ten CW-BUCH and one CW-DISPLAY each?",
        ] {
            let (packages, _) = recognize(text).expect(text);
            assert_eq!(packages.count, 3, "{text}");
            assert_eq!(packages.contents, contents(), "{text}");
        }
        for text in [
            "Schicke drei Pakete mit je zehn CW-BUCH an K-10001",
            "Können wir drei Pakete mit insgesamt zehn CW-BUCH verschicken?",
            "Können wir drei Pakete mit CW-BUCH verschicken?",
            "Können wir die Pakete für SO-00000015 verschicken?",
            "Haben wir zehn CW-BUCH?",
        ] {
            assert!(recognize(text).is_none(), "{text}");
        }
    }

    #[test]
    fn a_correction_keeps_the_contents() {
        let turns = |question: &str| {
            vec![Turn {
                question: question.into(),
                answer: String::new(),
                ..Turn::default()
            }]
        };
        let german =
            turns("Können wir drei Pakete mit je zehn CW-BUCH und einem CW-DISPLAY verschicken?");
        for text in ["Korrektur: nur zwei Pakete.", "Und mit 2 Paketen?"] {
            let question = corrected(text, &german).expect(text);
            let (packages, _) = recognize(&question).unwrap();
            assert_eq!((packages.count, packages.contents), (2, contents()));
        }
        let english = turns("Can we ship three packages with ten CW-BUCH and one CW-DISPLAY each?");
        let question = corrected("Only one package", &english).unwrap();
        let (packages, language) = recognize(&question).unwrap();
        assert_eq!((packages.count, packages.contents), (1, contents()));
        assert_eq!(language, Language::English);
        assert_eq!(corrected("Nur zwei Pakete", &[]), None);
        assert_eq!(corrected("Zwei Pakete mit je 5 CW-BUCH", &german), None);
    }
}
