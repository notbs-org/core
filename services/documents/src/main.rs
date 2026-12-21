mod assistant_mail;
mod cleanup;
mod content;
mod documents;
mod downloads;
mod http;
mod mail;
mod mail_analysis;
mod mail_api;
mod mail_events;
mod mail_evidence;
mod mail_intake;
mod mail_match;
mod mail_search;
mod mail_settings;
mod mail_work;
mod model;
mod model_endpoint;
mod owners;
mod pdf_evidence;
mod purchase_order_evidence;
mod search;
mod storage;
mod store;
mod timeline;
mod uploads;

use nabs_service_runtime::{config, lifecycle::ShutdownSignal, mongo};
use std::{env, io, net::SocketAddr, sync::Arc, time::Duration};
use tokio::net::TcpListener;

const HARD_MAX_BYTES: usize = 64 * 1024 * 1024;

fn number(name: &str, default: u64, min: u64, max: u64) -> io::Result<u64> {
    match env::var(name) {
        Err(_) => Ok(default),
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .filter(|value| (min..=max).contains(value))
            .ok_or_else(|| io::Error::other(format!("{name} must be between {min} and {max}"))),
    }
}

fn main() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    match env::args_os().nth(1) {
        Some(arg) if arg == pdf_evidence::WORKER_ARG => return pdf_evidence::run_worker(),
        Some(arg) if arg == pdf_evidence::TEXT_WORKER_ARG => {
            return pdf_evidence::run_text_worker();
        }
        _ => {}
    }
    if env::args_os().nth(1).is_some_and(|arg| arg == "relay") {
        return relay();
    }
    serve()
}

/// `documents relay`: publishes the mail outbox to the business event stream.
#[tokio::main]
async fn relay() -> io::Result<()> {
    tracing_subscriber::fmt()
        .json()
        .try_init()
        .map_err(|_| io::Error::other("Could not initialize Documents tracing"))?;
    let uri = config::required("DOCUMENTS_MONGODB_URI").map_err(io::Error::other)?;
    let store = store::Store::open(&uri)
        .await
        .map_err(|_| io::Error::other("Cannot initialize the Documents MongoDB database"))?;
    mail_events::relay(store.database.collection("mail_messages")).await
}

#[tokio::main]
async fn serve() -> io::Result<()> {
    tracing_subscriber::fmt()
        .json()
        .try_init()
        .map_err(|_| io::Error::other("Could not initialize Documents tracing"))?;
    let uri = config::required("DOCUMENTS_MONGODB_URI").map_err(io::Error::other)?;
    let identity_policy = config::required("NABS_IDENTITY_POLICY").map_err(io::Error::other)?;
    let issuer_keys = config::required("NABS_ISSUER_JWKS").map_err(io::Error::other)?;
    let auth = nabs_identity::Auth::load(&identity_policy, &issuer_keys)?;
    let max_bytes = number(
        "DOCUMENTS_MAX_BYTES",
        10 * 1024 * 1024,
        1,
        HARD_MAX_BYTES as u64,
    )? as usize;
    let config = http::Config {
        max_bytes,
        upload_ttl: Duration::from_secs(number("DOCUMENTS_UPLOAD_TTL_SECONDS", 900, 1, 86_400)?),
        grant_ttl: Duration::from_secs(number("DOCUMENTS_GRANT_TTL_SECONDS", 60, 1, 900)?),
    };
    let sweep = Duration::from_secs(number("DOCUMENTS_SWEEP_SECONDS", 30, 1, 3600)?);
    let index = Duration::from_secs(number("DOCUMENTS_INDEX_SECONDS", 5, 1, 3600)?);
    let mailboxes = mail::Mailboxes::from_env()?;
    let poll = Duration::from_secs(number("DOCUMENTS_MAIL_POLL_SECONDS", 60, 1, 3600)?);
    let store = store::Store::open(&uri)
        .await
        .map_err(|_| io::Error::other("Cannot initialize the Documents MongoDB database"))?;
    let panel = mail_settings::Panel::from_env(&store.database)?;
    let mut mail = mail_api::Mail::open(&store.database, mailboxes, panel)
        .await
        .map_err(|_| io::Error::other("Cannot initialize the Documents mail store"))?;
    assistant_mail::prepare(&store.database)
        .await
        .map_err(|_| io::Error::other("Cannot initialize the assistant mail log"))?;
    mail.intake = mail_work::Intake::from_env()?.map(Arc::new);
    mail.analyzer = mail_analysis::Analyzer::from_env()?.map(Arc::new);
    // A broken embedding file must not stop documents and mail: search ranks by keywords,
    // and the administration says why.
    let (embedder, embedding_invalid) = match search::Embedder::from_env() {
        Ok(embedder) => (embedder.map(Arc::new), false),
        Err(error) => {
            tracing::warn!(%error, "Search embeddings are off; search ranks by keywords");
            (None, true)
        }
    };
    let app = http::App {
        store,
        storage: Arc::new(storage::Storage::from_env(max_bytes)?),
        owners: Arc::new(owners::Owners::from_env()?),
        auth,
        config,
        embedder,
        embedding_invalid,
        mail,
    };
    let address = env::var("NABS_BIND").unwrap_or_else(|_| "127.0.0.1:8100".into());
    let address: SocketAddr = address
        .parse()
        .map_err(|_| io::Error::other("NABS_BIND must be a socket address"))?;
    let listener = TcpListener::bind(address).await?;
    let signal = ShutdownSignal::install()?;
    tracing::info!(address = %listener.local_addr()?, "Documents listening");
    let client = app.store.client().clone();
    let sweeper = tokio::spawn(cleanup::sweep_forever(app.clone(), sweep));
    let indexer = tokio::spawn(search::run_forever(app.clone(), index));
    let poller = tokio::spawn(mail_api::poll_forever(app.clone(), poll));
    let backfill = tokio::spawn(mail_api::backfill_search(app.clone()));
    let result = axum::serve(
        listener,
        http::router(app).layer(axum::middleware::map_response(
            nabs_owner_http::problem::fill_empty_errors,
        )),
    )
    .with_graceful_shutdown(signal.recv())
    .await;
    sweeper.abort();
    indexer.abort();
    poller.abort();
    backfill.abort();
    let _ = poller.await;
    let _ = sweeper.await;
    let _ = indexer.await;
    if let Err(error) = mongo::shutdown(client, Duration::from_secs(5)).await {
        tracing::warn!(%error, "Documents storage cleanup did not complete");
    }
    result
}
