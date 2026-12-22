//! Events a consumer could not apply. They are kept by their place in the stream, with a reason.
//! Before a company got its first warehouse by itself, the orders it placed earlier landed
//! here as foreign; each consumer applies those again when it starts, and events for an
//! article whose old stock could not join also while it runs.
use crate::consumer::Step;
use futures_util::TryStreamExt;
use mongodb::{
    Database,
    bson::{DateTime, Document, doc},
};
use nabs_messaging::{HeaderMap, stream};
use std::future::Future;

/// The reason of an event that names no valid fact of a company Inventory serves.
pub(crate) const FOREIGN: &str = "invalid-or-forbidden-envelope";

/// The reason of an event for an article whose stock from an older release could not join.
pub(crate) const UNJOINED: &str = "stock-not-joined";

pub(crate) async fn keep(
    db: &Database,
    collection: &str,
    (stream, sequence): (&str, u64),
    reason: &str,
    deliveries: i64,
) -> mongodb::error::Result<()> {
    db.collection::<Document>(collection)
        .update_one(
            doc! {"_id": format!("{stream}:{sequence}")},
            doc! {"$setOnInsert": {
                "reason": reason, "deliveryCount": deliveries,
                "recordedAt": DateTime::now(), "schemaVersion": 1,
            }},
        )
        .upsert(true)
        .await
        .map(|_| ())
}

/// Whether events wait for old stock to join, after trying to join it once more: an administrator
/// may have corrected it.
pub(crate) async fn stock_joined_since(db: &Database, collection: &str) -> bool {
    let waiting = db
        .collection::<Document>(collection)
        .find_one(doc! {"reason": UNJOINED})
        .await;
    matches!(waiting, Ok(Some(_))) && crate::warehouse::migrate(db).await.is_ok()
}

/// Applies the events kept as [`FOREIGN`] or [`UNJOINED`] once more, oldest first. Applied ones
/// leave the quarantine; those of a company Inventory does not serve stay for the next start, which finds
/// them if it is served by then. An unreachable broker or database postpones this, too.
pub(crate) async fn recover<F: Future<Output = Step>>(
    db: &Database,
    stream: &stream::Stream<()>,
    collection: &str,
    apply: impl Fn(String, HeaderMap, Vec<u8>) -> F,
) {
    if let Err(stage) = recover_all(db, stream, collection, apply).await {
        tracing::warn!(stage, "Inventory did not recheck its quarantined events");
    }
}

async fn recover_all<F: Future<Output = Step>>(
    db: &Database,
    stream: &stream::Stream<()>,
    collection: &str,
    apply: impl Fn(String, HeaderMap, Vec<u8>) -> F,
) -> Result<(), &'static str> {
    let rows = db.collection::<Document>(collection);
    let kept: Vec<Document> = rows
        .find(doc! {"reason": {"$in": [FOREIGN, UNJOINED]}})
        .await
        .map_err(|_| "read")?
        .try_collect()
        .await
        .map_err(|_| "read")?;
    let mut kept: Vec<(u64, String)> = kept
        .iter()
        .filter_map(|row| {
            let id = row.get_str("_id").ok()?;
            Some((id.rsplit_once(':')?.1.parse().ok()?, id.to_owned()))
        })
        .collect();
    kept.sort_unstable();
    for (sequence, id) in kept {
        let step = match stream.get_raw_message(sequence).await {
            Ok(message) => {
                apply(
                    message.subject.to_string(),
                    message.headers,
                    message.payload.to_vec(),
                )
                .await
            }
            // The stream keeps events for a limited time.
            Err(error) if error.kind() == stream::RawMessageErrorKind::NoMessageFound => {
                Step::Quarantine("no-longer-in-stream")
            }
            Err(_) => return Err("stream"),
        };
        match step {
            Step::Done => {
                rows.delete_one(doc! {"_id": &id})
                    .await
                    .map_err(|_| "clear")?;
                tracing::info!(event = id, "Inventory applied a quarantined event");
            }
            Step::Quarantine(FOREIGN) => {}
            Step::Quarantine(reason) => {
                rows.update_one(
                    doc! {"_id": &id},
                    doc! {"$set": {"reason": reason, "recheckedAt": DateTime::now()}},
                )
                .await
                .map_err(|_| "mark")?;
            }
            Step::Retry => return Err("apply"),
        }
    }
    Ok(())
}
