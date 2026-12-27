//! PDF page text for the search index; the parser runs outside the HTTP server process.
use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
mod layout;
#[cfg(target_os = "linux")]
mod pages;
#[cfg(target_os = "linux")]
mod worker;
#[cfg(target_os = "linux")]
pub(crate) use worker::{TEXT_WORKER_ARG, page_text, run_text_worker};

/// Text of each page with text, for the search index.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum PdfText {
    Pages { pages: Vec<PageText> },
    NoText,
    Encrypted,
    Malformed,
    LimitExceeded,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PageText {
    pub(crate) page: u32,
    pub(crate) text: String,
}
