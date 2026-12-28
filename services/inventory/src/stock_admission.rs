//! Serialize stock writers even when there is no balance document to lock.

use crate::{
    stock_identity::canonical_id,
    values::{count_unit, unit_of},
};
use futures_util::future::BoxFuture;
use mongodb::{
    ClientSession, Collection, Database,
    bson::{Document, doc},
    error::{Error, ErrorKind, Result, WriteFailure},
    options::ReturnDocument,
};
use std::borrow::Cow;
use uuid::Uuid;

const LEGACY: &str = "legacy-whole-ea";
const STEPS: &str = "steps:";

/// What a guard says about an article: one article is kept in one unit.
fn representation(unit: &str) -> Cow<'static, str> {
    if unit == count_unit() {
        LEGACY.into()
    } else {
        format!("{STEPS}{unit}").into()
    }
}

fn unit_kept(representation: &str) -> Option<&str> {
    if representation == LEGACY {
        Some(count_unit())
    } else {
        representation.strip_prefix(STEPS)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Denied {
    InvalidIdentity,
    IncompatibleRepresentation,
    /// The article is kept in another unit; says which one to use.
    OtherUnit(String),
    ConcurrentFirstWrite,
    HistoricalStock,
}

pub(crate) fn guards(db: &Database) -> Collection<Document> {
    db.collection("stock_admissions")
}

pub(crate) async fn legacy(
    db: &Database,
    balance_id: &Document,
    session: &mut ClientSession,
) -> Result<()> {
    let key = canonical_id(balance_id).ok_or_else(|| Error::custom(Denied::InvalidIdentity))?;
    crate::warehouse::lock_for_stock(db, &key, session).await?;
    let representation = representation(unit_of(balance_id)?);
    touch(&guards(db), &key, &representation, session)
        .await
        .map(|_| ())
}

/// The unit an article is kept in according to its guard, if it was used before.
async fn unit(db: &Database, balance_id: &Document) -> Result<Option<String>> {
    let key = canonical_id(balance_id).ok_or_else(|| Error::custom(Denied::InvalidIdentity))?;
    let guard = guards(db).find_one(doc! {"_id": key}).await?;
    Ok(guard
        .as_ref()
        .and_then(|row| row.get_str("representation").ok())
        .and_then(unit_kept)
        .map(str::to_owned))
}

/// Refuses a stock key in another unit than the article is kept in, for a read before a command.
pub(crate) async fn check_unit(db: &Database, balance_id: &Document) -> Result<()> {
    let asked = unit_of(balance_id)?;
    match unit(db, balance_id).await? {
        Some(kept) if kept != asked => Err(Error::custom(other_unit(balance_id, &kept, asked))),
        _ => Ok(()),
    }
}

/// Why a command cannot use the stock of an article, when trying again would not help.
pub(crate) fn refusal(error: &Error) -> Option<&str> {
    match error.get_custom::<Denied>()? {
        Denied::OtherUnit(reason) => Some(reason),
        Denied::IncompatibleRepresentation => {
            Some("The stock of this article is kept by measured runs and cannot be used here.")
        }
        _ => None,
    }
}

fn other_unit(key: &Document, kept: &str, asked: &str) -> Denied {
    let sku = key.get_str("catalogSku").unwrap_or("This article");
    Denied::OtherUnit(format!(
        "{sku} is kept in {kept}, not in {asked}. Name its quantity in {kept}."
    ))
}

async fn touch(
    guards: &Collection<Document>,
    key: &Document,
    representation: &str,
    session: &mut ClientSession,
) -> Result<bool> {
    let guard = guards
        .find_one_and_update(
            doc! {"_id": key},
            doc! {
                "$setOnInsert": {"representation": representation},
                // Force a real write, including for a zero-allocation result.
                "$set": {"writeToken": Uuid::new_v4().to_string()},
            },
        )
        .upsert(true)
        .return_document(ReturnDocument::Before)
        .session(session)
        .await
        .map_err(retry_first_write)?;
    match guard {
        None => Ok(true),
        Some(row) if row.get_str("representation") == Ok(representation) => Ok(false),
        Some(row) => {
            let kept = row.get_str("representation").ok().and_then(unit_kept);
            Err(Error::custom(match kept.zip(unit_kept(representation)) {
                Some((kept, asked)) => other_unit(key, kept, asked),
                None => Denied::IncompatibleRepresentation,
            }))
        }
    }
}

pub(crate) fn retry_first_write(error: Error) -> Error {
    let duplicate = match &*error.kind {
        ErrorKind::Command(error) => error.code == 11000,
        ErrorKind::Write(WriteFailure::WriteError(error)) => error.code == 11000,
        _ => false,
    };
    if duplicate && !error.contains_label("TransientTransactionError") {
        Error::custom(Denied::ConcurrentFirstWrite)
    } else {
        error
    }
}

pub(crate) fn concurrent_first_write(error: &Error) -> bool {
    error.get_custom::<Denied>() == Some(&Denied::ConcurrentFirstWrite)
}

pub(crate) async fn transaction<T, C>(
    db: &Database,
    context: C,
    operation: impl for<'a> Fn(&'a mut ClientSession, &'a C) -> BoxFuture<'a, Result<T>>,
) -> Result<T> {
    let mut session = db.client().start_session().await?;
    // The driver handles transient transactions and uncertain commits.
    // Retry an unlabelled duplicate only from a named first-write claim,
    // after and_run has aborted the attempt. No commit was attempted.
    for _ in 0..2 {
        match session
            .start_transaction()
            .and_run(&context, |session, ctx| operation(session, *ctx))
            .await
        {
            Err(error) if concurrent_first_write(&error) => (),
            result => return result,
        }
    }
    session
        .start_transaction()
        .and_run(&context, |session, ctx| operation(session, *ctx))
        .await
}

pub(crate) mod exact;
#[cfg(test)]
mod tests;
