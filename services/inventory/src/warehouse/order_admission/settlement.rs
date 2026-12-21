//! Terminal Inventory decisions against verified, immutable Sales admissions.
use super::{Admission, Commitment, Reject, admission, key, stock, store};
use crate::{
    item::{Item, positive},
    preview, stock_admission,
    warehouse::{MAX_LOCATIONS, journal, reservation::Action, valid_name},
};
use futures_util::FutureExt;
use mongodb::{
    ClientSession, Database,
    bson::{self, DateTime, Document, doc},
    error::{Error, Result},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::warehouse) struct Command {
    action: Action,
    reason: String,
    warehouse_id: Uuid,
    expected_warehouse_revision: i32,
    expected_order_revision: u32,
    confirmation_event_id: Uuid,
    commitments: Vec<Commitment>,
}

impl Command {
    pub(in crate::warehouse) fn valid(&self) -> bool {
        valid_name(&self.reason)
            && !self.warehouse_id.is_nil()
            && !self.confirmation_event_id.is_nil()
            && self.expected_warehouse_revision > 0
            && self.expected_order_revision > 0
            && self.commitments.len() <= MAX_LOCATIONS
            && self.commitments.iter().all(|bin| {
                !bin.location_id.is_nil()
                    && positive(&bin.quantity).is_some_and(|quantity| quantity <= 1000)
            })
    }

    fn matches(&self, original: &Admission) -> bool {
        self.warehouse_id == original.warehouse_id
            && self.expected_order_revision == original.order_revision
            && self.confirmation_event_id == original.confirmation_event_id
            && self.commitments == original.commitments
    }
}

#[derive(Deserialize, Serialize)]
pub(in crate::warehouse) struct Settlement {
    intent: Command,
    actor: Uuid,
    recorded_at: String,
    quantity: String,
    physical_delta: String,
    effects: Vec<Effect>,
}

#[derive(Deserialize, Serialize)]
struct Effect {
    location_id: Uuid,
    physical_delta: String,
    held_delta: String,
    free_delta: String,
}

#[derive(Serialize)]
pub(in crate::warehouse) struct Lifecycle {
    admission: Admission,
    current_warehouse_revision: i32,
    settlement: Option<Settlement>,
}

fn journal_key(line: &Document) -> Document {
    // The line owns one terminal slot in the journal. Keep the key outside
    // the existing v1 movement-list index ranges, which have a fixed kind set.
    doc! {"line": line, "kind": "located-order-settlement"}
}

async fn load_admission(
    db: &Database,
    line: &Document,
    session: &mut ClientSession,
) -> Result<Admission> {
    let row = preview::reservations(db)
        .find_one(doc! {"_id": line})
        .session(session)
        .await?
        .ok_or_else(|| Error::custom(Reject::Missing))?;
    if row.contains_key("partialAdmission") {
        return Err(Error::custom(Reject::Conflict));
    }
    admission(&row)?.ok_or_else(|| Error::custom(Reject::Conflict))
}

async fn load_settlement(
    db: &Database,
    journal_id: &Document,
    session: &mut ClientSession,
) -> Result<Option<Settlement>> {
    store::ledger(db)
        .find_one(doc! {"_id": journal_id})
        .session(session)
        .await?
        .map(|row| {
            if row.get_i32("schemaVersion") != Ok(stock::SCHEMA) {
                return Err(Error::custom("Unsupported order warehouse settlement"));
            }
            let result = row.get_document("result").map_err(Error::custom)?;
            bson::from_document(result.clone()).map_err(Error::custom)
        })
        .transpose()
}

pub(in crate::warehouse) async fn get(
    db: &Database,
    scope: Scope,
    order: Uuid,
    line: Uuid,
) -> Result<Lifecycle> {
    let line = key(scope, order, line);
    let mut session = db.client().start_session().snapshot(true).await?;
    let admission = load_admission(db, &line, &mut session).await?;
    let layout = store::snapshot(db, &store::key(scope, admission.warehouse_id), &mut session)
        .await?
        .ok_or_else(|| Error::custom("Missing admitted warehouse"))?;
    let settlement = load_settlement(db, &journal_key(&line), &mut session).await?;
    Ok(Lifecycle {
        admission,
        current_warehouse_revision: layout.warehouse.revision,
        settlement,
    })
}

pub(in crate::warehouse) async fn close(
    db: &Database,
    scope: Scope,
    order: Uuid,
    line: Uuid,
    command: Command,
) -> Result<(Settlement, bool)> {
    stock_admission::transaction(
        db,
        (db, scope, key(scope, order, line), command),
        |session, ctx| close_once(session, ctx).boxed(),
    )
    .await
}

async fn close_once(
    session: &mut ClientSession,
    (db, scope, line, command): &(&Database, Scope, Document, Command),
) -> Result<(Settlement, bool)> {
    let original = load_admission(db, line, session).await?;
    let journal_id = journal_key(line);
    if let Some(saved) = load_settlement(db, &journal_id, session).await? {
        return if saved.actor == scope.actor && saved.intent == *command {
            Ok((saved, false))
        } else {
            Err(Error::custom(Reject::Conflict))
        };
    }
    if !command.matches(&original) {
        return Err(Error::custom(Reject::Conflict));
    }
    let allocated = crate::values::count_or_zero(&original.allocated, 1000)
        .ok_or_else(|| Error::custom("Invalid recorded allocation"))?;
    let (_, physical_delta) = command.action.deltas(allocated)?;
    let layout =
        store::load_for_update(db, &store::key(*scope, original.warehouse_id), session).await?;
    if layout.warehouse.revision != command.expected_warehouse_revision {
        return Err(Error::custom(Reject::Conflict));
    }

    let effects = settle_bins(db, session, *scope, &original, command.action).await?;
    let recorded_at = DateTime::now();
    let settlement = Settlement {
        intent: command.clone(),
        actor: scope.actor,
        recorded_at: journal::timestamp(recorded_at)?,
        quantity: original.allocated,
        physical_delta: physical_delta.to_string(),
        effects,
    };
    store::ledger(db)
        .insert_one(doc! {
            "_id": journal_id, "schemaVersion": stock::SCHEMA, "createdAt": recorded_at,
            "sku": original.sku, "productRevision": original.product_revision, "unit": original.unit,
            "result": bson::to_document(&settlement).map_err(Error::custom)?,
        })
        .session(session)
        .await
        .map_err(stock_admission::retry_first_write)?;
    Ok((settlement, true))
}

async fn settle_bins(
    db: &Database,
    session: &mut ClientSession,
    scope: Scope,
    original: &Admission,
    action: Action,
) -> Result<Vec<Effect>> {
    if original.commitments.is_empty() {
        return Ok(Vec::new());
    }
    let item = Item {
        sku: original.sku.clone(),
        revision: Some(original.product_revision.clone()),
    };
    let stock = stock::stock_key(scope, original.warehouse_id, &item);
    stock_admission::legacy(db, &stock.balance_id(), session).await?;
    let mut effects = Vec::with_capacity(original.commitments.len());
    for bin in &original.commitments {
        let quantity = positive(&bin.quantity)
            .filter(|quantity| *quantity <= 1000)
            .ok_or_else(|| Error::custom("Invalid recorded bin allocation"))?;
        let (free_delta, physical_delta) = action.deltas(quantity)?;
        let bucket = stock.located_balance_id(bin.location_id);
        stock::settle_hold(db, session, &bucket, free_delta, physical_delta).await?;
        effects.push(Effect {
            location_id: bin.location_id,
            physical_delta: physical_delta.to_string(),
            held_delta: (-quantity).to_string(),
            free_delta: free_delta.to_string(),
        });
    }
    Ok(effects)
}
