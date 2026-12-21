//! Quantity accounting for a confirmed partial-delivery line.

use super::{
    Admission, Commitment, Reject, admission, hold_available, key, lock_stock, stock, store,
};
use crate::{
    item::{Item, positive},
    preview, stock_admission,
    warehouse::journal,
};
use futures_util::FutureExt;
use mongodb::{
    ClientSession, Database,
    bson::{self, DateTime, Document, doc},
    error::{Error, Result as MongoResult},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Progress {
    revision: i32,
    shipped: i32,
    commitments: Vec<Commitment>,
}

impl Progress {
    fn held(&self) -> Result<i32, Reject> {
        self.commitments.iter().try_fold(0_i32, |sum, bin| {
            sum.checked_add(positive(&bin.quantity).ok_or(Reject::Conflict)?)
                .ok_or(Reject::Conflict)
        })
    }

    fn backordered(&self, ordered: i32) -> Result<i32, Reject> {
        let held = self.held()?;
        ordered
            .checked_sub(self.shipped)
            .and_then(|open| open.checked_sub(held))
            .filter(|missing| self.shipped >= 0 && *missing >= 0)
            .ok_or(Reject::Conflict)
    }

    fn allocate(&mut self, ordered: i32, added: Vec<Commitment>) -> Result<(), Reject> {
        let revision = self.revision.checked_add(1).ok_or(Reject::Conflict)?;
        let mut next = self.clone();
        for bin in added {
            if let Some(held) = next
                .commitments
                .iter_mut()
                .find(|held| held.location_id == bin.location_id)
            {
                let quantity = positive(&held.quantity)
                    .zip(positive(&bin.quantity))
                    .and_then(|(held, added)| held.checked_add(added))
                    .ok_or(Reject::Conflict)?;
                held.quantity = quantity.to_string();
            } else {
                next.commitments.push(bin);
            }
        }
        next.backordered(ordered)?;
        next.revision = revision;
        *self = next;
        Ok(())
    }

    fn dispatch(&mut self, quantity: i32) -> Result<Vec<Commitment>, Reject> {
        if quantity <= 0 || quantity > self.held()? {
            return Err(Reject::Conflict);
        }
        let revision = self.revision.checked_add(1).ok_or(Reject::Conflict)?;
        let shipped = self.shipped.checked_add(quantity).ok_or(Reject::Conflict)?;
        let mut remaining = quantity;
        let mut consumed = Vec::new();
        for bin in &mut self.commitments {
            if remaining == 0 {
                break;
            }
            let held = positive(&bin.quantity).ok_or(Reject::Conflict)?;
            let take = remaining.min(held);
            consumed.push(Commitment {
                location_id: bin.location_id,
                quantity: take.to_string(),
            });
            bin.quantity = (held - take).to_string();
            remaining -= take;
        }
        self.commitments.retain(|bin| bin.quantity != "0");
        self.revision = revision;
        self.shipped = shipped;
        Ok(consumed)
    }
}

pub(super) fn initial(admission: &Admission) -> MongoResult<Document> {
    bson::to_document(&Progress {
        revision: 1,
        shipped: 0,
        commitments: admission.commitments.clone(),
    })
    .map_err(Error::custom)
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::warehouse) enum Action {
    Allocate,
    Dispatch,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::warehouse) struct Command {
    pub action: Action,
    expected_revision: i32,
    expected_warehouse_revision: i32,
    #[serde(
        default,
        deserialize_with = "present_pieces",
        skip_serializing_if = "Option::is_none"
    )]
    pieces: Option<String>,
}

fn present_pieces<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<String>, D::Error> {
    String::deserialize(value).map(Some)
}

impl Command {
    pub(in crate::warehouse) fn valid(&self) -> bool {
        self.expected_revision > 0
            && self.expected_warehouse_revision > 0
            && match self.action {
                Action::Allocate => self.pieces.is_none(),
                Action::Dispatch => self.quantity().is_some(),
            }
    }

    fn quantity(&self) -> Option<i32> {
        positive(self.pieces.as_deref()?).filter(|quantity| *quantity <= 1000)
    }
}

#[derive(Deserialize, Serialize)]
pub(in crate::warehouse) struct Position {
    revision: i32,
    shipped: String,
    held: String,
    backordered: String,
    commitments: Vec<Commitment>,
}

impl Position {
    fn read(original: &Admission, progress: Progress) -> MongoResult<Self> {
        let ordered = ordered(original)?;
        Ok(Self {
            revision: progress.revision,
            shipped: progress.shipped.to_string(),
            held: progress.held().map_err(Error::custom)?.to_string(),
            backordered: progress
                .backordered(ordered)
                .map_err(Error::custom)?
                .to_string(),
            commitments: progress.commitments,
        })
    }
}

fn ordered(original: &Admission) -> MongoResult<i32> {
    positive(&original.requested)
        .filter(|quantity| *quantity <= 1000)
        .ok_or_else(|| Error::custom("Invalid partial order quantity"))
}

#[derive(Serialize)]
pub(in crate::warehouse) struct Status {
    admission: Admission,
    current_warehouse_revision: i32,
    position: Position,
}

#[derive(Deserialize, Serialize)]
pub(in crate::warehouse) struct Entry {
    command_id: Uuid,
    actor: Uuid,
    recorded_at: String,
    intent: Command,
    position: Position,
    effects: Vec<Effect>,
}

#[derive(Deserialize, Serialize)]
struct Effect {
    location_id: Uuid,
    physical_delta: String,
    held_delta: String,
    free_delta: String,
}

async fn load(
    db: &Database,
    line: &Document,
    session: &mut ClientSession,
) -> MongoResult<(Admission, Progress)> {
    let row = preview::reservations(db)
        .find_one(doc! {"_id": line})
        .session(session)
        .await?
        .ok_or_else(|| Error::custom(Reject::Missing))?;
    let progress = row
        .get_document("fulfillment")
        .map_err(|_| Error::custom(Reject::Conflict))?;
    let original = admission(&row)?.ok_or_else(|| Error::custom("Missing original admission"))?;
    Ok((
        original,
        bson::from_document(progress.clone()).map_err(Error::custom)?,
    ))
}

pub(in crate::warehouse) async fn get(
    db: &Database,
    scope: Scope,
    order: Uuid,
    line: Uuid,
) -> MongoResult<Status> {
    let mut session = db.client().start_session().snapshot(true).await?;
    let (admission, progress) = load(db, &key(scope, order, line), &mut session).await?;
    let layout = store::snapshot(db, &store::key(scope, admission.warehouse_id), &mut session)
        .await?
        .ok_or_else(|| Error::custom("Missing admitted warehouse"))?;
    let position = Position::read(&admission, progress)?;
    Ok(Status {
        admission,
        current_warehouse_revision: layout.warehouse.revision,
        position,
    })
}

fn journal_id(line: &Document, command: Uuid) -> Document {
    // Keep these per-line facts addressable independently of the legacy
    // warehouse movement listing and the terminal settlement slot.
    doc! {"line": line, "kind": "located-order-fulfillment", "commandId": command.to_string()}
}

fn entry(row: &Document) -> MongoResult<Entry> {
    if row.get_i32("schemaVersion") != Ok(stock::SCHEMA) {
        return Err(Error::custom("Unsupported order fulfillment entry"));
    }
    bson::from_document(row.get_document("result").map_err(Error::custom)?.clone())
        .map_err(Error::custom)
}

pub(in crate::warehouse) async fn get_entry(
    db: &Database,
    scope: Scope,
    order: Uuid,
    line: Uuid,
    command_id: Uuid,
) -> MongoResult<Entry> {
    let row = store::ledger(db)
        .find_one(doc! {"_id": journal_id(&key(scope, order, line), command_id)})
        .await?
        .ok_or_else(|| Error::custom(Reject::Missing))?;
    entry(&row)
}

pub(in crate::warehouse) async fn apply(
    db: &Database,
    scope: Scope,
    order: Uuid,
    line: Uuid,
    command_id: Uuid,
    command: Command,
) -> MongoResult<(Entry, bool)> {
    stock_admission::transaction(
        db,
        (db, scope, key(scope, order, line), command_id, command),
        |session, ctx| apply_once(session, ctx).boxed(),
    )
    .await
}

async fn apply_once(
    session: &mut ClientSession,
    (db, scope, line, command_id, command): &(&Database, Scope, Document, Uuid, Command),
) -> MongoResult<(Entry, bool)> {
    let (original, mut progress) = load(db, line, session).await?;
    let ledger = store::ledger(db);
    let journal_id = journal_id(line, *command_id);
    if let Some(row) = ledger
        .find_one(doc! {"_id": &journal_id})
        .session(&mut *session)
        .await?
    {
        let saved = entry(&row)?;
        let created_at = row.get_datetime("createdAt").map_err(Error::custom)?;
        return if saved.actor == scope.actor && saved.intent == *command && replayable(*created_at)
        {
            Ok((saved, false))
        } else {
            Err(Error::custom(Reject::Conflict))
        };
    }
    if progress.revision != command.expected_revision {
        return Err(Error::custom(Reject::Conflict));
    }
    let warehouse = original.warehouse_id;
    let layout = store::load_for_update(db, &store::key(*scope, warehouse), session).await?;
    if !layout.warehouse.active || layout.warehouse.revision != command.expected_warehouse_revision
    {
        return Err(Error::custom(Reject::Conflict));
    }
    let item = Item {
        sku: original.sku.clone(),
        revision: Some(original.product_revision.clone()),
    };
    let stock = stock::stock_key(*scope, warehouse, &item);
    lock_stock(db, session, &stock).await?;
    let ordered = ordered(&original)?;
    let missing = progress.backordered(ordered).map_err(Error::custom)?;
    let effects = match command.action {
        Action::Allocate => {
            let (added, _) = hold_available(db, session, &stock, layout, missing).await?;
            if added.is_empty() {
                return Err(Error::custom(Reject::Conflict));
            }
            let effects = added
                .iter()
                .map(|bin| Effect {
                    location_id: bin.location_id,
                    physical_delta: "0".into(),
                    held_delta: bin.quantity.clone(),
                    free_delta: format!("-{}", bin.quantity),
                })
                .collect();
            progress.allocate(ordered, added).map_err(Error::custom)?;
            effects
        }
        Action::Dispatch => {
            let quantity = command
                .quantity()
                .ok_or_else(|| Error::custom(Reject::Invalid))?;
            let consumed = progress.dispatch(quantity).map_err(Error::custom)?;
            let mut effects = Vec::with_capacity(consumed.len());
            for bin in consumed {
                let location = layout.location(bin.location_id).map_err(Error::custom)?;
                if !location.active {
                    return Err(Error::custom(Reject::Conflict));
                }
                let quantity =
                    positive(&bin.quantity).ok_or_else(|| Error::custom(Reject::Conflict))?;
                let bucket = stock.located_balance_id(bin.location_id);
                stock::settle_hold(db, session, &bucket, 0, -quantity).await?;
                let delta = (-quantity).to_string();
                effects.push(Effect {
                    location_id: bin.location_id,
                    physical_delta: delta.clone(),
                    held_delta: delta,
                    free_delta: "0".into(),
                });
            }
            effects
        }
    };
    let progress_doc = bson::to_document(&progress).map_err(Error::custom)?;
    let now = DateTime::now();
    let result = Entry {
        command_id: *command_id,
        actor: scope.actor,
        recorded_at: journal::timestamp(now)?,
        intent: command.clone(),
        position: Position::read(&original, progress)?,
        effects,
    };
    let update = preview::reservations(db)
        .update_one(
            doc! {"_id": line, "fulfillment.revision": command.expected_revision},
            doc! {"$set": {"fulfillment": progress_doc}},
        )
        .session(&mut *session)
        .await?;
    if update.matched_count != 1 {
        return Err(Error::custom(Reject::Conflict));
    }
    ledger.insert_one(doc! {
        "_id": journal_id, "schemaVersion": stock::SCHEMA, "createdAt": now,
        "sku": original.sku, "productRevision": original.product_revision, "unit": original.unit,
        "result": bson::to_document(&result).map_err(Error::custom)?,
    }).session(session).await.map_err(stock_admission::retry_first_write)?;
    Ok((result, true))
}

pub(super) fn replayable(created_at: DateTime) -> bool {
    const WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1000;
    DateTime::now()
        .timestamp_millis()
        .saturating_sub(created_at.timestamp_millis())
        < WINDOW_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bin(id: u128, quantity: i32) -> Commitment {
        Commitment {
            location_id: Uuid::from_u128(id),
            quantity: quantity.to_string(),
        }
    }

    #[test]
    fn partial_dispatch_keeps_the_unshipped_hold_and_backorder_distinct() {
        let mut line = Progress::default();
        line.allocate(10, vec![bin(1, 4), bin(2, 2)]).unwrap();
        assert!(line.dispatch(7).is_err());
        assert_eq!(line.revision, 1);
        assert_eq!(line.dispatch(5).unwrap(), [bin(1, 4), bin(2, 1)]);
        assert_eq!(
            (
                line.shipped,
                line.held().unwrap(),
                line.backordered(10).unwrap()
            ),
            (5, 1, 4)
        );
        assert!(line.allocate(10, vec![bin(2, 5)]).is_err());
        line.allocate(10, vec![bin(2, 4)]).unwrap();
        assert_eq!(line.dispatch(5).unwrap(), [bin(2, 5)]);
        assert_eq!(
            (
                line.shipped,
                line.held().unwrap(),
                line.backordered(10).unwrap()
            ),
            (10, 0, 0)
        );
    }
}
