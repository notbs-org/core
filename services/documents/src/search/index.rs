//! Background indexing: text extraction, chunking and embeddings.
//!
//! Finalizing a version only commits an index job; this loop does the work, so
//! uploads are never slowed down. Every step is idempotent: a job replaces the
//! passages of its version, and an embedding is stored only for unchanged text.
//! Document text is never logged.
use super::{
    embedding::{Embedder, Failure},
    store::{ChunkRecord, DONE, FAILED, IndexJob, PENDING},
};
use crate::{
    content::{EML, PDF},
    downloads::verified_bytes,
    http::App,
    model::VersionRecord,
};
use mail_parser::MessageParser;
use mongodb::bson::DateTime;
use std::time::Duration;
use tokio::time::Instant;

/// Characters of extracted text kept per version.
const MAX_TEXT_CHARS: usize = 1024 * 1024;
const CHUNK_CHARS: usize = 700;
const MAX_CHUNKS: usize = 1500;
const MAX_ATTEMPTS: i32 = 6;
const CLAIM: Duration = Duration::from_secs(120);
const EMBED_BATCH: i64 = 16;
const EMBED_TIMEOUT: Duration = Duration::from_secs(20);
const EMBED_BACKOFF: Duration = Duration::from_secs(30);

/// What indexing a version found. Stored on the job for operators.
enum Outcome {
    Indexed(usize),
    NoText,
    Unsupported,
    Superseded,
    Missing,
}

impl Outcome {
    fn name(&self) -> &'static str {
        match self {
            Self::Indexed(_) => "indexed",
            Self::NoText => "no_text",
            Self::Unsupported => "unsupported",
            Self::Superseded => "superseded",
            Self::Missing => "missing",
        }
    }
}

/// A transient problem: storage, database or worker. The job is retried later.
struct Retry;

impl From<mongodb::error::Error> for Retry {
    fn from(_: mongodb::error::Error) -> Self {
        Self
    }
}

pub(crate) async fn run_forever(app: App, interval: Duration) {
    let mut embed_after = Instant::now();
    loop {
        let mut busy = match index_once(&app).await {
            Ok(worked) => worked,
            Err(Retry) => {
                tracing::warn!("Document indexing failed; retrying later");
                false
            }
        };
        if let Some(embedder) = app.embedder.as_deref()
            && Instant::now() >= embed_after
        {
            match embed_once(&app, embedder).await {
                Ok(count) => busy |= count > 0,
                Err(Retry) => {
                    tracing::warn!("Document embeddings are unavailable; retrying later");
                    embed_after = Instant::now() + EMBED_BACKOFF;
                }
            }
        }
        if !busy {
            tokio::time::sleep(interval).await;
        }
    }
}

/// Index one due version. Returns whether there was one.
async fn index_once(app: &App) -> Result<bool, Retry> {
    let Some(job) = app.store.claim_index_job(CLAIM).await? else {
        return Ok(false);
    };
    let (state, outcome, chunks, due) = match index(app, &job).await {
        Ok(outcome) => {
            let chunks = match outcome {
                Outcome::Indexed(count) => i32::try_from(count).ok(),
                _ => Some(0),
            };
            (DONE, outcome.name(), chunks, DateTime::now())
        }
        Err(Retry) if job.attempts >= MAX_ATTEMPTS => (FAILED, "failed", None, DateTime::now()),
        Err(Retry) => {
            let delay = 5_000_i64 << job.attempts.clamp(0, 10);
            let due = DateTime::from_millis(DateTime::now().timestamp_millis() + delay);
            (PENDING, "retrying", None, due)
        }
    };
    app.store
        .settle_index_job(&job, state, outcome, chunks, due)
        .await?;
    tracing::info!(outcome, "Document version indexed for search");
    Ok(true)
}

async fn index(app: &App, job: &IndexJob) -> Result<Outcome, Retry> {
    let Some((document, version)) = app.store.indexed_version(job).await? else {
        return Ok(Outcome::Missing);
    };
    if document.current_version > version.version {
        return Ok(Outcome::Superseded);
    }
    let (mut pages, unread) = match extract(app, &version).await? {
        Text::Pages(pages) => (pages, None),
        Text::None => (vec![(None, String::new())], Some(Outcome::NoText)),
        Text::Unsupported => (vec![(None, String::new())], Some(Outcome::Unsupported)),
    };
    // A file is also found by its name and its sender, even when its text cannot be read.
    if let Some((_, first)) = pages.first_mut() {
        *first = format!("{}\n{first}", names(&document));
    }
    let now = DateTime::now();
    let records: Vec<ChunkRecord> = chunks(&pages)
        .into_iter()
        .enumerate()
        .map(|(ordinal, (page, text))| ChunkRecord {
            id: format!("{}:{ordinal}", version.id),
            tenant_id: version.tenant_id.clone(),
            organization_id: version.organization_id.clone(),
            document_id: version.document_id.clone(),
            version: version.version,
            ordinal: ordinal as i32,
            page: page.and_then(|page| i32::try_from(page).ok()),
            text,
            indexed_at: now,
            embedding_key: None,
            vector: None,
            score: None,
        })
        .collect();
    app.store.replace_chunks(job, &records).await?;
    if let Some(outcome) = unread {
        return Ok(outcome);
    }
    Ok(if records.is_empty() {
        Outcome::NoText
    } else {
        Outcome::Indexed(records.len())
    })
}

/// Title, file name and sender, each once.
fn names(document: &crate::model::DocumentRecord) -> String {
    let mut names = vec![document.title.as_str()];
    if document.current.file_name != document.title {
        names.push(&document.current.file_name);
    }
    names.extend(document.received_from.as_deref());
    names.join("\n")
}

enum Text {
    /// Text per page; `None` for formats without pages.
    Pages(Vec<(Option<u32>, String)>),
    None,
    Unsupported,
}

/// The whole text of one version, read now: `Ok(None)` for a file without text or of a kind
/// that has none; `Err` when the bytes could not be read.
pub(crate) async fn version_text(app: &App, version: &VersionRecord) -> Result<Option<String>, ()> {
    match extract(app, version).await.map_err(|_| ())? {
        Text::Pages(pages) => Ok(Some(
            pages
                .into_iter()
                .map(|(_, text)| text)
                .collect::<Vec<_>>()
                .join("\n"),
        )),
        Text::None | Text::Unsupported => Ok(None),
    }
}

async fn extract(app: &App, version: &VersionRecord) -> Result<Text, Retry> {
    let media_type = version.media_type.as_str();
    if !matches!(media_type, PDF | EML | "text/plain" | "text/csv") {
        return Ok(Text::Unsupported);
    }
    let bytes = verified_bytes(app, version).await.map_err(|_| Retry)?;
    match media_type {
        PDF => pdf(bytes).await,
        EML => tokio::task::spawn_blocking(move || mail(&bytes))
            .await
            .map_err(|_| Retry),
        _ => Ok(match String::from_utf8(bytes) {
            Ok(text) => single(text),
            Err(_) => Text::None,
        }),
    }
}

#[cfg(target_os = "linux")]
async fn pdf(bytes: Vec<u8>) -> Result<Text, Retry> {
    use crate::pdf_text::{PdfText, page_text};
    Ok(match page_text(bytes).await.map_err(|_| Retry)? {
        PdfText::Pages { pages } => Text::Pages(
            pages
                .into_iter()
                .map(|page| (Some(page.page), page.text))
                .collect(),
        ),
        PdfText::NoText | PdfText::LimitExceeded => Text::None,
        PdfText::Encrypted | PdfText::Malformed => Text::Unsupported,
    })
}

#[cfg(not(target_os = "linux"))]
async fn pdf(_: Vec<u8>) -> Result<Text, Retry> {
    Ok(Text::Unsupported)
}

fn single(text: String) -> Text {
    if text.trim().is_empty() {
        Text::None
    } else {
        Text::Pages(vec![(None, text)])
    }
}

/// Subject, sender and first text body of a mail.
fn mail(bytes: &[u8]) -> Text {
    let parser = MessageParser::new()
        .max_depth(6)
        .max_parts(32)
        .max_encoded_nesting(0);
    let Some(message) = parser.parse(bytes) else {
        return Text::Unsupported;
    };
    let mut text = message.subject().unwrap_or_default().to_owned();
    if let Some(sender) = message.from().and_then(|from| from.first()) {
        let who = [sender.name(), sender.address()];
        text.push('\n');
        text.push_str(&who.into_iter().flatten().collect::<Vec<_>>().join(" "));
    }
    if let Some(body) = message.body_text(0) {
        text.push('\n');
        text.push_str(&body);
    }
    single(text)
}

/// Split page texts into passages of about `CHUNK_CHARS` characters at line or
/// word boundaries. Whitespace inside a line is collapsed.
fn chunks(pages: &[(Option<u32>, String)]) -> Vec<(Option<u32>, String)> {
    let mut out = Vec::new();
    let mut budget = MAX_TEXT_CHARS;
    for (page, text) in pages {
        let mut current = String::new();
        let mut length = 0;
        let mut flush = |current: &mut String, length: &mut usize| {
            if !current.trim().is_empty() && out.len() < MAX_CHUNKS {
                out.push((*page, current.trim().to_owned()));
            }
            current.clear();
            *length = 0;
        };
        for line in text.lines() {
            for word in line.split_whitespace() {
                let chars = word.chars().count();
                if chars > budget {
                    flush(&mut current, &mut length);
                    return out;
                }
                budget -= chars;
                if length + chars + 1 > CHUNK_CHARS && length > 0 {
                    flush(&mut current, &mut length);
                }
                if length > 0 && !current.ends_with('\n') {
                    current.push(' ');
                    length += 1;
                }
                // A single overlong word is cut rather than kept whole.
                let word: String = word.chars().take(CHUNK_CHARS).collect();
                length += word.chars().count();
                current.push_str(&word);
            }
            if length > 0 && !current.ends_with('\n') {
                current.push('\n');
                length += 1;
            }
        }
        flush(&mut current, &mut length);
    }
    out
}

/// Embed passages whose vector is missing or was made by another model configuration.
async fn embed_once(app: &App, embedder: &Embedder) -> Result<usize, Retry> {
    let key = embedder.key(EMBED_TIMEOUT).await.map_err(|_| Retry)?;
    let key = key.as_str();
    let pending = app.store.chunks_to_embed(key, EMBED_BATCH).await?;
    for chunk in &pending {
        match embedder.embed(&chunk.text, EMBED_TIMEOUT).await {
            // Another vector size: the model changed, the next batch starts over with its key.
            Ok(values) if embedder.key_for(values.len()) != key => break,
            Ok(values) => app.store.set_embedding(chunk, key, Some(&values)).await?,
            // The model refused this text: keep it keyword-only instead of retrying forever.
            Err(Failure::Rejected) => app.store.set_embedding(chunk, key, None).await?,
            Err(Failure::Unavailable) => return Err(Retry),
        }
    }
    if !pending.is_empty() {
        tracing::info!(count = pending.len(), "Document passages embedded");
    }
    Ok(pending.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_keep_pages_and_split_long_text() {
        let long = "word ".repeat(400);
        let pages = vec![
            (Some(1), "Synthetic   motor\n\nData sheet".to_owned()),
            (Some(2), long),
        ];
        let chunks = chunks(&pages);
        assert_eq!(
            chunks[0],
            (Some(1), "Synthetic motor\nData sheet".to_owned())
        );
        assert!(chunks.len() >= 4, "{}", chunks.len());
        assert!(
            chunks[1..]
                .iter()
                .all(|(page, text)| { *page == Some(2) && text.chars().count() <= CHUNK_CHARS })
        );
    }

    #[test]
    fn overlong_words_are_cut() {
        let chunks = chunks(&[(None, "x".repeat(2000))]);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].1.len(), CHUNK_CHARS);
    }

    #[test]
    fn mail_subject_and_body_are_text() {
        let mail = b"From: a@example.invalid\r\nDate: Mon, 1 Jan 2024 00:00:00 +0000\r\nSubject: Terms\r\n\r\nPayment within 30 days.\r\n";
        let Text::Pages(pages) = super::mail(mail) else {
            panic!("text expected");
        };
        assert_eq!(pages[0].0, None);
        assert!(
            pages[0]
                .1
                .starts_with("Terms\na@example.invalid\nPayment within 30 days.")
        );
    }
}
