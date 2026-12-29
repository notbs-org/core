use crate::domain::{ArticleSummary, validate_sku};
use mongodb::bson::{Bson, Regex};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use unicode_normalization::UnicodeNormalization;

pub(crate) mod page;

const MAX_TERMS: usize = 8;
const MAX_QUERY_CHARS: usize = 120;
pub(crate) const MAX_RESULT_LIMIT: u8 = 20;
const MIN_PREFIX: usize = 2;
/// From this many characters on, a text is also found inside a word: German names are
/// compounds, and people know the digits of a number rather than what stands before them.
const MIN_INSIDE: usize = 3;
const FUZZY_LENGTH: std::ops::RangeInclusive<usize> = 4..=32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    query: String,
    #[serde(default = "default_limit")]
    limit: u8,
    #[serde(default)]
    exact_sku_first: bool,
}

const fn default_limit() -> u8 {
    10
}

#[derive(Serialize)]
pub(crate) struct Results {
    pub(crate) matches: Vec<ArticleSummary>,
    pub(crate) truncated: bool,
}

pub(crate) struct Query {
    text: String,
    terms: Vec<String>,
    normalized_name: String,
    normalized_sku: Option<String>,
    code: Option<String>,
    exact_sku_first: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Rank {
    ExactSku,
    BinaryExact,
    NormalizedExact,
    Token,
    Prefix,
    Inside,
    Fuzzy,
}

impl Query {
    pub(crate) fn from_request(request: Request) -> Option<(Self, usize)> {
        if !(1..=MAX_RESULT_LIMIT).contains(&request.limit) {
            return None;
        }
        let query = Self::parse(&request.query, request.exact_sku_first)?;
        Some((query, usize::from(request.limit)))
    }

    /// A text search as the assistant's article tool runs it: exact SKU first.
    pub(crate) fn text(text: &str) -> Option<Self> {
        Self::parse(text, true)
    }

    fn pageable(text: &str) -> Option<Self> {
        Self::parse(text, true)
    }

    fn parse(text: &str, exact_sku_first: bool) -> Option<Self> {
        if text.chars().count() > MAX_QUERY_CHARS || text.chars().any(char::is_control) {
            return None;
        }
        let text = text.trim().to_owned();
        let terms = tokenize(&text);
        if !(1..=MAX_TERMS).contains(&terms.len()) {
            return None;
        }
        let sku = text.to_ascii_uppercase();
        Some(Self {
            normalized_name: terms.join(" "),
            normalized_sku: validate_sku(&sku).is_ok().then(|| sku.to_ascii_lowercase()),
            code: number_code(&text),
            exact_sku_first,
            text,
            terms,
        })
    }

    // Keep exact lanes independent of the term budget. A common prefix or a
    // fuzzy collision must not evict an exact hit from the candidate set.
    pub(crate) fn lanes(&self) -> impl Iterator<Item = Vec<Bson>> + '_ {
        let binary = vec![key('b', &self.text).into()];
        let normalized = std::iter::once(self.normalized_name.as_str())
            .chain(self.normalized_sku.as_deref())
            .chain(self.code.as_deref())
            .map(|value| key('e', value).into())
            .collect();
        let terms: BTreeSet<&str> = self
            .terms
            .iter()
            .map(String::as_str)
            .chain(self.normalized_sku.as_deref())
            .collect();
        let words = terms.clone().into_iter().map(|term| {
            let mut keys = deletion_keys(term);
            keys.insert(key('t', term));
            keys.insert(key('p', term));
            keys.into_iter().map(Bson::from).collect()
        });
        let insides = terms.into_iter().filter_map(inside).map(|key| vec![key]);
        [binary, normalized].into_iter().chain(words).chain(insides)
    }

    /// The best rank over SKU and name and the Article's text attribute values (an ISBN, an
    /// author, a brand): each value is searched like a second name.
    pub(crate) fn rank_with(&self, sku: &str, name: &str, texts: &[String]) -> Option<Rank> {
        std::iter::once(self.rank_fields(sku, name))
            .chain(texts.iter().map(|text| self.rank_fields(sku, text)))
            .flatten()
            .min()
    }

    pub(crate) fn rank_fields(&self, sku: &str, name: &str) -> Option<Rank> {
        let sku_exact = self
            .normalized_sku
            .as_deref()
            .is_some_and(|query| sku.eq_ignore_ascii_case(query));
        if self.exact_sku_first && sku_exact {
            return Some(Rank::ExactSku);
        }
        if self.text == name || self.text == sku {
            return Some(Rank::BinaryExact);
        }
        let name_terms = tokenize(name);
        let article_sku = sku.to_ascii_lowercase();
        let same_code = |value| self.code.is_some() && self.code == number_code(value);
        if self.normalized_name == name_terms.join(" ")
            || sku_exact
            || same_code(name)
            || same_code(sku)
        {
            return Some(Rank::NormalizedExact);
        }
        let name_rank = self
            .terms
            .iter()
            .map(|term| {
                name_terms
                    .iter()
                    .filter_map(|word| term_rank(term, word))
                    .min()
            })
            .try_fold(Rank::Token, |worst, rank| rank.map(|rank| worst.max(rank)));
        let sku_rank = self
            .normalized_sku
            .as_deref()
            .and_then(|query| term_rank(query, &article_sku));
        name_rank.into_iter().chain(sku_rank).min()
    }

    pub(crate) fn exact_sku(&self) -> Option<String> {
        if self.exact_sku_first {
            self.normalized_sku.as_deref().map(str::to_ascii_uppercase)
        } else {
            None
        }
    }

    fn page_keys(&self, rank: Option<Rank>) -> Vec<Bson> {
        let strict_prefix = self.single_sku_term() && rank == Some(Rank::Prefix);
        let fuzzy_only = self.terms.len() == 1 && rank == Some(Rank::Fuzzy);
        let mut keys = BTreeSet::new();
        let mut insides = Vec::new();
        if matches!(rank, None | Some(Rank::BinaryExact)) {
            keys.insert(key('b', &self.text));
        }
        if matches!(rank, None | Some(Rank::NormalizedExact)) {
            keys.insert(key('e', &self.normalized_name));
            if let Some(sku) = &self.normalized_sku {
                keys.insert(key('e', sku));
            }
            if let Some(code) = &self.code {
                keys.insert(key('e', code));
            }
        }
        if matches!(
            rank,
            None | Some(Rank::Token | Rank::Prefix | Rank::Inside | Rank::Fuzzy)
        ) {
            // Every name match must satisfy this term. The whole-SKU lane is
            // independent, including when its punctuation produced multiple terms.
            let anchor = self.terms.iter().max_by_key(|term| term.len());
            for term in anchor.into_iter().chain(self.normalized_sku.iter()) {
                if !strict_prefix && !fuzzy_only {
                    keys.insert(key('t', term));
                }
                if rank != Some(Rank::Token) && !fuzzy_only {
                    keys.insert(key('p', term));
                }
                if matches!(rank, None | Some(Rank::Inside | Rank::Fuzzy)) && !fuzzy_only {
                    insides.extend(inside(term));
                }
                if matches!(rank, None | Some(Rank::Fuzzy)) {
                    keys.extend(deletion_keys(term));
                }
            }
        }
        keys.into_iter().map(Bson::from).chain(insides).collect()
    }

    fn single_sku_term(&self) -> bool {
        matches!((self.terms.as_slice(), &self.normalized_sku), ([term], Some(sku)) if term == sku)
    }

    fn fuzzy_exclusions(&self) -> Vec<String> {
        // When name and SKU use the same single term, either field's token
        // or prefix key proves a better rank. The keys do not identify a field.
        if self.single_sku_term() {
            return vec![
                key('t', &self.normalized_name),
                key('p', &self.normalized_name),
            ];
        }
        Vec::new()
    }
}

pub(crate) fn normalize_name(value: &str) -> String {
    // Lowercase before splitting so German and English use the same path.
    value.to_lowercase().replace('ß', "ss").nfc().collect()
}

pub(crate) fn tokenize(value: &str) -> Vec<String> {
    normalize_name(value)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The digits of a printed number such as an ISBN or EAN: a scanner reads them without the
/// hyphens or spaces a person sees and types.
fn number_code(value: &str) -> Option<String> {
    let digits: String = value
        .trim()
        .chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let body = digits.strip_suffix('x').unwrap_or(&digits);
    ((8..=14).contains(&digits.len()) && body.bytes().all(|b| b.is_ascii_digit())).then_some(digits)
}

/// Finds the words that hold this text after their first character.
fn inside(term: &str) -> Option<Bson> {
    // Terms and SKUs are letters, digits and hyphens, so nothing needs escaping.
    (term.chars().count() >= MIN_INSIDE).then(|| {
        Bson::RegularExpression(Regex {
            pattern: format!("^{}", key('s', term)),
            options: String::new(),
        })
    })
}

fn key(kind: char, value: &str) -> String {
    format!("{kind}:{value}")
}

pub(crate) fn index_keys(sku: &str, name: &str) -> Vec<String> {
    let sku_normalized = sku.to_ascii_lowercase();
    let terms = tokenize(name);
    let mut keys = BTreeSet::from([
        key('b', sku),
        key('b', name),
        key('e', &sku_normalized),
        key('e', &terms.join(" ")),
    ]);
    keys.extend(
        [sku, name]
            .into_iter()
            .filter_map(number_code)
            .map(|code| key('e', &code)),
    );
    for term in terms.iter().chain(std::iter::once(&sku_normalized)) {
        keys.insert(key('t', term));
        for (byte, _) in term.char_indices().skip(MIN_PREFIX) {
            // The terminal prefix is already represented by the token key.
            keys.insert(key('p', &term[..byte]));
        }
        let length = term.chars().count();
        for (byte, _) in term
            .char_indices()
            .take((length + 1).saturating_sub(MIN_INSIDE))
            .skip(1)
        {
            keys.insert(key('s', &term[byte..]));
        }
        keys.extend(deletion_keys(term));
    }
    keys.into_iter().collect()
}

/// The keys of SKU and name plus those of each text attribute value.
pub(crate) fn index_keys_with(sku: &str, name: &str, texts: &[String]) -> Vec<String> {
    let mut keys: BTreeSet<String> = index_keys(sku, name).into_iter().collect();
    for text in texts {
        keys.extend(index_keys(sku, text));
    }
    keys.into_iter().collect()
}

fn fuzzy_term(term: &str) -> bool {
    FUZZY_LENGTH.contains(&term.chars().count()) && term.chars().any(char::is_alphabetic)
}

fn deletion_keys(term: &str) -> BTreeSet<String> {
    if !fuzzy_term(term) {
        return BTreeSet::new();
    }
    let chars: Vec<_> = term.chars().collect();
    // Sharing a signature is only a way to find candidates, never a match.
    let mut keys = BTreeSet::from([key('d', term)]);
    for i in 0..chars.len() {
        let shortened: String = chars[..i].iter().chain(&chars[i + 1..]).collect();
        keys.insert(key('d', &shortened));
    }
    keys
}

fn term_rank(query: &str, term: &str) -> Option<Rank> {
    if query == term {
        return Some(Rank::Token);
    }
    if term.starts_with(query) && query.chars().count() >= MIN_PREFIX {
        return Some(Rank::Prefix);
    }
    if term.contains(query) && query.chars().count() >= MIN_INSIDE {
        return Some(Rank::Inside);
    }
    if !fuzzy_term(query) || !fuzzy_term(term) {
        return None;
    }
    let query: Vec<_> = query.chars().collect();
    let term: Vec<_> = term.chars().collect();
    one_edit_apart(&query, &term).then_some(Rank::Fuzzy)
}

fn one_edit_apart(left: &[char], right: &[char]) -> bool {
    let common = left.iter().zip(right).take_while(|(a, b)| a == b).count();
    let (left, right) = (&left[common..], &right[common..]);
    match (left, right) {
        ([_, rest @ ..], shorter) if rest.len() == shorter.len() => rest == shorter,
        (shorter, [_, rest @ ..]) if rest.len() == shorter.len() => rest == shorter,
        ([_, a @ ..], [_, b @ ..]) if a == b => true,
        ([a, b, tail @ ..], [c, d, rest @ ..]) => a == d && b == c && tail == rest,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As the database compares a stored key with one that is looked for.
    fn found(keys: &[String], wanted: &Bson) -> bool {
        match wanted {
            Bson::RegularExpression(regex) => {
                keys.iter().any(|key| key.starts_with(&regex.pattern[1..]))
            }
            wanted => keys.iter().any(|key| Some(key.as_str()) == wanted.as_str()),
        }
    }

    #[test]
    fn edits_are_verified_after_index_signature_collisions() {
        for typo in ["motro", "motr", "motorr", "moter"] {
            assert_eq!(term_rank(typo, "motor"), Some(Rank::Fuzzy));
            assert!(!deletion_keys(typo).is_disjoint(&deletion_keys("motor")));
        }
        assert!(!deletion_keys("otorm").is_disjoint(&deletion_keys("motor")));
        assert!(term_rank("otorm", "motor").is_none());
        assert!(term_rank("1234", "1235").is_none());
        assert_eq!(term_rank("mot", "motor"), Some(Rank::Prefix));
        assert!(term_rank("m", "motor").is_none());
    }

    #[test]
    fn query_keys_cover_german_case_normalization_and_sku_prefixes() {
        let keys = index_keys("NM-4812", "Großes Gehäuse");
        for query in ["GROSSES GEHÄUSE", "nm-48", "GEHA\u{0308}U"] {
            let (query, _) = Query::from_request(Request {
                query: query.to_owned(),
                limit: 10,
                exact_sku_first: false,
            })
            .unwrap();
            assert!(query.lanes().flatten().any(|key| found(&keys, &key)));
        }
    }

    #[test]
    fn text_attribute_values_are_found_like_a_second_name() {
        let texts = vec!["978-3-00-000001-1".to_owned(), "Erika Beispiel".to_owned()];
        let keys = index_keys_with("BK-1001", "Der stille Hafen", &texts);
        for (text, expected) in [
            ("978-3-00-000001-1", Rank::BinaryExact),
            ("9783000000011", Rank::NormalizedExact),
            ("978 3 00 0000011", Rank::NormalizedExact),
            ("beispiel", Rank::Token),
            ("Hafen", Rank::Token),
        ] {
            let query = Query::pageable(text).unwrap();
            assert_eq!(
                query.rank_with("BK-1001", "Der stille Hafen", &texts),
                Some(expected),
                "{text}"
            );
            assert!(query.page_keys(None).iter().any(|key| found(&keys, key)));
        }
        let query = Query::pageable("Beispiel").unwrap();
        assert_eq!(query.rank_with("BK-1001", "Der stille Hafen", &[]), None);
    }

    #[test]
    fn pageable_candidate_lanes_cover_the_verified_ranks() {
        for (text, sku, name, expected) in [
            ("motor", "MOTOR", "Pump", Rank::ExactSku),
            ("Motor", "A", "Motor", Rank::BinaryExact),
            (
                "grosses gehäuse",
                "A",
                "Großes Gehäuse",
                Rank::NormalizedExact,
            ),
            ("M8 bolt", "A", "Bolt Steel M8", Rank::Token),
            ("m8 bol", "A", "Bolt M8", Rank::Prefix),
            ("mot", "A", "A motor", Rank::Prefix),
            ("nm-48", "NM-4812", "Pump", Rank::Prefix),
            ("profil", "A", "Aluminium-Strebenprofil 40x80", Rank::Inside),
            ("alu profil", "A", "Aluminium-Strebenprofil", Rank::Inside),
            ("fuß", "A", "Stellfuß M16", Rank::Inside),
            ("3042", "PRT-3042", "Pump", Rank::Inside),
            ("m8 blot", "A", "Bolt M8", Rank::Fuzzy),
            ("profil blot", "A", "Strebenprofil Bolt", Rank::Fuzzy),
            ("motro", "A", "Motor", Rank::Fuzzy),
            ("nm-4813", "NM-4812", "Pump", Rank::Fuzzy),
            ("motor!", "MOTOR", "Motro", Rank::Fuzzy),
            ("bolt motor", "MOTOR", "Bolt Motro", Rank::Fuzzy),
        ] {
            let query = Query::pageable(text).unwrap();
            let keys = index_keys(sku, name);
            assert_eq!(query.rank_fields(sku, name), Some(expected), "{text}");
            assert!(query.page_keys(None).iter().any(|key| found(&keys, key)));
            if expected != Rank::ExactSku {
                assert!(
                    query
                        .page_keys(Some(expected))
                        .iter()
                        .any(|key| found(&keys, key))
                );
            }
            if expected == Rank::Fuzzy {
                assert!(
                    query
                        .fuzzy_exclusions()
                        .iter()
                        .all(|key| !keys.contains(key))
                );
            }
        }
    }
}
