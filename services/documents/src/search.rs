//! `POST /v1/documents/search`: passages of documents the caller may read.
//!
//! Candidates come from the MongoDB text index and, with an embedding model,
//! from the most recently indexed passages that carry a vector. At most
//! `MAX_KEYWORD + MAX_RECENT` candidates are ranked exactly in the service
//! (keyword score, cosine similarity). Every returned document passes the same
//! owner read check as `GET /v1/documents/{id}`.
mod embedding;
mod index;
mod status;
mod store;

pub(crate) use embedding::Embedder;
pub(crate) use index::{run_forever, version_text};
pub(crate) use status::status;
pub(crate) use store::{ChunkRecord, IndexJob};

use crate::{
    http::{App, Reply, db_error, invalid, json, parse_json, require},
    model::DocumentRecord,
    owners::Verdict,
};
use axum::{
    Extension,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

const MAX_QUERY_CHARS: usize = 300;
const MAX_TERMS: usize = 12;
const DEFAULT_LIMIT: usize = 5;
const MAX_LIMIT: usize = 10;
const MAX_KEYWORD: i64 = 200;
const MAX_RECENT: i64 = 500;
/// Distinct documents whose owners are asked per search.
const MAX_DOCUMENTS: usize = 25;
const PER_DOCUMENT: usize = 3;
const SNIPPET_CHARS: usize = 200;
/// Below this cosine similarity a passage without a keyword match is not relevant.
const MIN_SIMILARITY: f32 = 0.3;
const SEMANTIC_WEIGHT: f32 = 0.7;
const QUERY_EMBED_TIMEOUT: Duration = Duration::from_secs(5);
const OWNER_CHECKS: Duration = Duration::from_secs(4);

/// Words that carry no meaning for a document search, in English and German.
const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "can", "do", "does", "for", "from", "how",
    "in", "is", "it", "of", "on", "or", "our", "the", "this", "to", "we", "what", "when", "where",
    "which", "who", "with", "der", "die", "das", "den", "dem", "des", "ein", "eine", "einen",
    "und", "oder", "ist", "sind", "von", "zu", "mit", "für", "auf", "im", "in", "wie", "was", "wo",
    "welche", "welcher", "welches", "wir", "hat", "haben",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchRequest {
    query: String,
    limit: Option<usize>,
    /// `keyword`: rank by keywords only, so that no embedding model sees the query.
    ranking: Option<Ranking>,
}

#[derive(Serialize)]
struct Passage {
    document_id: String,
    version: i64,
    page: Option<i32>,
    title: String,
    file_name: String,
    media_type: String,
    snippet: String,
    score: f64,
    download_grant_path: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum Ranking {
    Keyword,
    Hybrid,
}

#[derive(Serialize)]
struct SearchResult {
    passages: Vec<Passage>,
    /// Received mail naming every word of the query, newest first; only with mail read.
    mails: Vec<crate::mail_search::MailHit>,
    ranking: Ranking,
    /// Some matching documents were left out because an owner could not answer.
    incomplete: bool,
}

pub(crate) fn is_stop_word(word: &str) -> bool {
    STOP_WORDS.contains(&word)
}

/// Business references in the query, such as `sim-663ad5f5` or `po-00000022`: words with a
/// digit and a letter or hyphen, as people copy them from a record.
fn references(query: &str) -> Vec<String> {
    crate::mail_search::words(query)
        .into_iter()
        .filter(|word| {
            word.chars().count() >= 4
                && word.chars().any(|c| c.is_ascii_digit())
                && word.chars().any(|c| c.is_alphabetic() || c == '-')
        })
        .collect()
}

/// Lowercase words of the query without stop words, for the text index.
fn terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for word in query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty() && !STOP_WORDS.contains(word))
    {
        let word: String = word.chars().take(40).collect();
        if !terms.contains(&word) && terms.len() < MAX_TERMS {
            terms.push(word);
        }
    }
    terms
}

fn cosine(a: &[f32], b: &[f32]) -> Option<f32> {
    if a.len() != b.len() || a.is_empty() {
        return None;
    }
    let (mut dot, mut aa, mut bb) = (0.0_f32, 0.0_f32, 0.0_f32);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        aa += x * x;
        bb += y * y;
    }
    let norm = (aa * bb).sqrt();
    (norm > 0.0 && norm.is_finite()).then(|| dot / norm)
}

/// About `SNIPPET_CHARS` characters around the first query word in the passage.
fn snippet(text: &str, terms: &[String]) -> String {
    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = text.to_lowercase().chars().collect();
    let at = if lower.len() == chars.len() {
        terms
            .iter()
            .filter_map(|term| {
                let term: Vec<char> = term.chars().collect();
                lower.windows(term.len()).position(|window| window == term)
            })
            .min()
            .unwrap_or(0)
    } else {
        0
    };
    let mut start = at.saturating_sub(SNIPPET_CHARS / 4);
    let end = (start + SNIPPET_CHARS).min(chars.len());
    start = end.saturating_sub(SNIPPET_CHARS).min(start);
    // Start and end at word boundaries when the passage is cut.
    while start > 0 && start < at && !chars[start - 1].is_whitespace() {
        start += 1;
    }
    let mut stop = end;
    while stop < chars.len() && stop > start + SNIPPET_CHARS / 2 && !chars[stop].is_whitespace() {
        stop -= 1;
    }
    let body: String = chars[start..stop]
        .iter()
        .map(|c| if c.is_whitespace() { ' ' } else { *c })
        .collect();
    let mut snippet = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        snippet.insert_str(0, "… ");
    }
    if stop < chars.len() {
        snippet.push_str(" …");
    }
    snippet
}

struct Scored {
    chunk: ChunkRecord,
    score: f32,
}

/// Share of the query words found in the passage or its document's title.
fn coverage(terms: &[String], text: &str, title: &str) -> f32 {
    if terms.is_empty() {
        return 0.0;
    }
    let words: HashSet<String> = text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .chain(title.to_lowercase().split(|c: char| !c.is_alphanumeric()))
        .map(str::to_owned)
        .collect();
    terms.iter().filter(|term| words.contains(*term)).count() as f32 / terms.len() as f32
}

/// Exact ranking of the bounded candidate set. Only passages of a document's current
/// version count. The keyword part blends MongoDB's text score with how many query
/// words the passage and its title contain; with a model, meaning weighs most.
/// A passage that names a reference of the query exactly ranks above every other: it is the
/// record the person looks for, whatever the meaning of the other passages.
fn rank(
    keyword: Vec<ChunkRecord>,
    recent: Vec<ChunkRecord>,
    query: Option<&[f32]>,
    terms: &[String],
    exact: &[String],
    records: &HashMap<String, DocumentRecord>,
) -> Vec<Scored> {
    let best = keyword
        .iter()
        .filter_map(|chunk| chunk.score)
        .fold(0.0_f64, f64::max);
    let mut seen = HashSet::new();
    let mut scored = Vec::new();
    for chunk in keyword.into_iter().chain(recent) {
        let Some(record) = records
            .get(&chunk.document_id)
            .filter(|record| record.current_version == chunk.version)
        else {
            continue;
        };
        if !seen.insert(chunk.id.clone()) {
            continue;
        }
        let text = match chunk.score {
            Some(score) if best > 0.0 => (score / best) as f32,
            _ => 0.0,
        };
        let words = if text > 0.0 {
            (text + coverage(terms, &chunk.text, &record.title)) / 2.0
        } else {
            0.0
        };
        let score = match query {
            None => words,
            Some(query) => {
                let similarity = chunk
                    .values()
                    .and_then(|values| cosine(query, &values))
                    .unwrap_or(0.0)
                    .max(0.0);
                if words == 0.0 && similarity < MIN_SIMILARITY {
                    continue;
                }
                SEMANTIC_WEIGHT * similarity + (1.0 - SEMANTIC_WEIGHT) * words
            }
        };
        let named = !exact.is_empty() && {
            let found = crate::mail_search::words(&format!("{}\n{}", record.title, chunk.text));
            exact.iter().all(|reference| found.contains(reference))
        };
        let score = if named { score + 1.0 } else { score };
        if score > 0.0 {
            scored.push(Scored { chunk, score });
        }
    }
    scored.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.chunk.id.cmp(&b.chunk.id))
    });
    scored
}

pub(crate) async fn search(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    // Passages are document content: the same grants as reading a version.
    require(&app, &headers, "documents.version.read")?;
    let request: SearchRequest = parse_json(&headers, &body)?;
    let query = request.query.trim();
    if query.is_empty()
        || query.chars().count() > MAX_QUERY_CHARS
        || query.chars().any(char::is_control)
    {
        return Err(invalid("query must be 1-300 printable characters"));
    }
    let limit = request.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(invalid("limit must be between 1 and 10"));
    }
    let terms = terms(query);
    let keyword = if terms.is_empty() {
        Vec::new()
    } else {
        app.store
            .keyword_candidates(scope, &terms.join(" "), MAX_KEYWORD)
            .await
            .map_err(db_error)?
    };
    let mut ranking = Ranking::Keyword;
    let mut vector = None;
    let mut recent = Vec::new();
    if request.ranking != Some(Ranking::Keyword)
        && let Some(embedder) = app.embedder.as_deref()
        && let Ok(values) = embedder.embed(query, QUERY_EMBED_TIMEOUT).await
    {
        recent = app
            .store
            .vector_candidates(scope, &embedder.key_for(values.len()), MAX_RECENT)
            .await
            .map_err(db_error)?;
        ranking = Ranking::Hybrid;
        vector = Some(values);
    }
    let mut ids: Vec<String> = keyword
        .iter()
        .chain(&recent)
        .map(|chunk| chunk.document_id.clone())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let records: HashMap<String, DocumentRecord> = app
        .store
        .documents_by_id(scope, &ids)
        .await
        .map_err(db_error)?
        .into_iter()
        .map(|record| (record.id.clone(), record))
        .collect();
    let exact = references(query);
    let ranked = rank(keyword, recent, vector.as_deref(), &terms, &exact, &records);
    let (passages, incomplete) =
        visible(&app, &headers, scope, ranked, &records, &terms, limit).await?;
    // Received mail and its attachments are searched with the mail read grant.
    let mails = if app.auth.authorize(&headers, "documents.mail.read").is_ok() {
        crate::mail_search::find(&app, scope, query, limit, snippet)
            .await
            .map_err(db_error)?
    } else {
        Vec::new()
    };
    Ok(json(
        StatusCode::OK,
        &SearchResult {
            mails,
            passages,
            ranking,
            incomplete,
        },
    ))
}

/// The best passages of documents the caller may read, current versions only.
async fn visible(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    ranked: Vec<Scored>,
    records: &HashMap<String, DocumentRecord>,
    terms: &[String],
    limit: usize,
) -> Reply<(Vec<Passage>, bool)> {
    let mut incomplete = false;
    let mut allowed: HashMap<String, bool> = HashMap::new();
    let mut verdicts: HashMap<String, Verdict> = HashMap::new();
    let deadline = tokio::time::Instant::now() + OWNER_CHECKS;
    let mut passages = Vec::new();
    let mut per_document: HashMap<String, usize> = HashMap::new();
    for scored in ranked {
        if passages.len() == limit {
            break;
        }
        let chunk = scored.chunk;
        let Some(record) = records.get(&chunk.document_id) else {
            continue;
        };
        if per_document.get(&record.id).copied().unwrap_or(0) >= PER_DOCUMENT {
            continue;
        }
        let readable = match allowed.get(&record.id) {
            Some(readable) => *readable,
            // Owners are asked about a bounded number of documents per search.
            None if allowed.len() == MAX_DOCUMENTS => break,
            None => {
                let verdict = tokio::time::timeout_at(
                    deadline,
                    readable(app, headers, scope, record, &mut verdicts),
                )
                .await
                .unwrap_or(Verdict::Unavailable);
                incomplete |= verdict == Verdict::Unavailable;
                let readable = verdict == Verdict::Allowed;
                allowed.insert(record.id.clone(), readable);
                readable
            }
        };
        if !readable {
            continue;
        }
        *per_document.entry(record.id.clone()).or_default() += 1;
        passages.push(Passage {
            download_grant_path: format!(
                "/v1/documents/{}/versions/{}/download-grants",
                record.id, chunk.version
            ),
            document_id: record.id.clone(),
            version: chunk.version,
            page: chunk.page,
            title: record.title.clone(),
            file_name: record.current.file_name.clone(),
            media_type: record.current.media_type.clone(),
            snippet: snippet(&chunk.text, terms),
            score: (f64::from(scored.score) * 10_000.0).round() / 10_000.0,
        });
    }
    Ok((passages, incomplete))
}

/// The document read rule: every current reference must be readable to the caller; a
/// document in the inbox only to its owner and whoever looks after everyone's inbox.
async fn readable(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    record: &DocumentRecord,
    verdicts: &mut HashMap<String, Verdict>,
) -> Verdict {
    if record.in_inbox() {
        return crate::uploads::inbox_access(app, headers, scope, record);
    }
    let Some(references) = record.references() else {
        return Verdict::Hidden;
    };
    for entity in references {
        let key = entity.key();
        let verdict = match verdicts.get(&key) {
            Some(verdict) => *verdict,
            None => {
                let verdict = app.owners.authorize(headers, scope, &entity).await;
                verdicts.insert(key, verdict);
                verdict
            }
        };
        if verdict != Verdict::Allowed {
            return verdict;
        }
    }
    Verdict::Allowed
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::DateTime;

    fn chunk(id: &str, score: Option<f64>, vector: Option<&[f32]>) -> ChunkRecord {
        ChunkRecord {
            id: id.into(),
            tenant_id: String::new(),
            organization_id: String::new(),
            document_id: id.into(),
            version: 1,
            ordinal: 0,
            page: Some(1),
            text: String::new(),
            indexed_at: DateTime::now(),
            embedding_key: None,
            vector: vector.map(store::binary),
            score,
        }
    }

    #[test]
    fn query_terms_drop_stop_words_and_duplicates() {
        assert_eq!(
            terms("What is the max. torque of motor SM-48? Torque!"),
            ["max", "torque", "motor", "sm", "48"]
        );
        assert!(terms("was ist das").is_empty());
    }

    fn records(ids: &[&str]) -> HashMap<String, DocumentRecord> {
        ids.iter()
            .map(|id| {
                let record: DocumentRecord = mongodb::bson::from_document(mongodb::bson::doc! {
                    "_id": *id, "tenant_id": "t", "organization_id": "o",
                    "title": format!("{id} data sheet"), "title_key": "", "search_terms": [],
                    "description": null, "category": null, "revision": 1, "current_version": 1,
                    "current": {"file_name": "f.pdf", "media_type": "application/pdf", "size_bytes": 1},
                    "links": [], "link_keys": [], "created_at": DateTime::now(), "created_by": "a",
                    "updated_at": DateTime::now(), "updated_by": "a",
                })
                .unwrap();
                (id.to_string(), record)
            })
            .collect()
    }

    fn ids(ranked: &[Scored]) -> Vec<&str> {
        ranked.iter().map(|s| s.chunk.id.as_str()).collect()
    }

    #[test]
    fn ranks_by_keywords_without_a_model() {
        let ranked = rank(
            vec![chunk("a", Some(1.0), None), chunk("b", Some(2.0), None)],
            Vec::new(),
            None,
            &[],
            &[],
            &records(&["a", "b"]),
        );
        assert_eq!(ids(&ranked), ["b", "a"]);
        assert_eq!(ranked[0].score, 0.5);
    }

    #[test]
    fn query_words_in_the_passage_or_title_lift_a_passage() {
        let mut torque = chunk("torque", Some(1.0), None);
        torque.text = "Max. torque: 12 Nm".into();
        let mut motor = chunk("motor", Some(1.2), None);
        motor.text = "Synthetic motor".into();
        let terms = terms("max torque motor sm 48");
        let ranked = rank(
            vec![motor, torque],
            Vec::new(),
            None,
            &terms,
            &[],
            &records(&["torque", "motor"]),
        );
        assert_eq!(ids(&ranked), ["torque", "motor"]);
    }

    #[test]
    fn only_current_versions_of_known_documents_rank() {
        let mut old = chunk("old", Some(1.0), None);
        old.version = 0;
        let ranked = rank(
            vec![
                old,
                chunk("gone", Some(1.0), None),
                chunk("a", Some(1.0), None),
            ],
            Vec::new(),
            None,
            &[],
            &[],
            &records(&["old", "a"]),
        );
        assert_eq!(ids(&ranked), ["a"]);
    }

    #[test]
    fn hybrid_ranking_prefers_meaning_and_drops_unrelated_passages() {
        let query = [1.0, 0.0];
        let ranked = rank(
            vec![chunk("word", Some(1.0), Some(&[0.0, 1.0]))],
            vec![
                chunk("meaning", None, Some(&[0.9, 0.1])),
                chunk("unrelated", None, Some(&[0.0, 1.0])),
                chunk("word", Some(1.0), Some(&[0.0, 1.0])),
            ],
            Some(&query),
            &[],
            &[],
            &records(&["word", "meaning", "unrelated"]),
        );
        assert_eq!(ids(&ranked), ["meaning", "word"]);
    }

    #[test]
    fn an_exact_reference_ranks_above_meaning() {
        let query = [1.0, 0.0];
        let mut named = chunk("named", Some(0.2), Some(&[0.0, 1.0]));
        named.text = "Anfrage SIM-663AD5F5 über 2 Prüfzellen".into();
        let exact = references("SIM-663AD5F5");
        assert_eq!(exact, ["sim-663ad5f5"]);
        let ranked = rank(
            vec![named],
            vec![chunk("meaning", None, Some(&[1.0, 0.0]))],
            Some(&query),
            &terms("SIM-663AD5F5"),
            &exact,
            &records(&["named", "meaning"]),
        );
        assert_eq!(ids(&ranked), ["named", "meaning"]);
    }

    #[test]
    fn snippets_center_on_the_first_match_and_stay_short() {
        let text = format!(
            "{} Max. torque: 12 Nm {}",
            "lead ".repeat(80),
            "tail ".repeat(80)
        );
        let cut = snippet(&text, &["torque".into()]);
        assert!(cut.contains("Max. torque: 12 Nm"), "{cut}");
        assert!(cut.starts_with("… ") && cut.ends_with(" …"));
        assert!(cut.chars().count() <= SNIPPET_CHARS + 4);
        assert_eq!(snippet("Short text", &[]), "Short text");
    }

    #[test]
    fn cosine_needs_equal_non_zero_vectors() {
        assert_eq!(cosine(&[1.0, 0.0], &[2.0, 0.0]), Some(1.0));
        assert_eq!(cosine(&[1.0], &[1.0, 0.0]), None);
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 0.0]), None);
    }
}
