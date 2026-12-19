//! Isolated owner rehearsal. The waiting row is provisioned from frozen
//! Inventory and Procurement evidence, with no external entry point.

use super::{Basis, Pack, Quantity, Sourcing, View, frozen_stock};
use crate::values::{MICRO, StockQuantity};
use crate::{preview::scoped, stock_admission, stock_identity::CatalogStock};
use futures_util::FutureExt;
use mongodb::{
    ClientSession, Database, IndexModel,
    bson::{self, Document, doc},
    error::{Error, Result},
    options::IndexOptions,
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

pub(super) mod joined;
pub(super) mod outbox;
mod source_receiver;
mod stock;
mod tests;

const WAITING: &str = "exact_receipt_waiting";
const RECEIPTS: &str = "purchase_receipts";
const VERSION: i32 = 2;

#[derive(Debug, PartialEq, Eq)]
enum Reject {
    Missing,
    ChangedIntent,
    InvalidState,
    WrongLine,
    Sequence,
    Quantity,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct SourceLine {
    #[serde(with = "super::id")]
    purchase_line_id: Uuid,
    #[serde(with = "super::id")]
    demand_id: Uuid,
    #[serde(with = "super::id")]
    allocation_id: Uuid,
    sku: String,
    #[serde(deserialize_with = "super::required_revision")]
    revision: Option<String>,
    #[serde(deserialize_with = "super::object")]
    ordered_purchase: Quantity,
    #[serde(deserialize_with = "super::object")]
    ordered_stock: Quantity,
    #[serde(deserialize_with = "super::object")]
    conversion: Conversion,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Conversion {
    kind: String,
    #[serde(with = "super::id")]
    article_id: Uuid,
    unit_roles_revision: i32,
    purchase_increment: Quantity,
    stock_increment: Quantity,
    from: Quantity,
    to: Quantity,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::optional_id"
    )]
    rule_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rule_revision: Option<i32>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Binding {
    warehouse: Uuid,
    plan: Uuid,
    sales_order: Uuid,
    sales_line: Uuid,
    purchase_order: Uuid,
    source: SourceLine,
}

impl Binding {
    fn checked(plan: &View, source_plan: Uuid, order: Uuid, source: SourceLine) -> Option<Self> {
        let Basis::Material { warehouse_id, .. } = plan.evidence.basis else {
            return None;
        };
        let allocation = plan
            .allocations
            .iter()
            .find(|allocation| allocation.allocation_id == source.allocation_id)?;
        let demands = plan.remaining()?;
        let (leaf, _) = demands.get(&source.demand_id)?;
        let Sourcing::Buy {
            purchase,
            purchase_increment,
            pack,
            ..
        } = &allocation.intent.sourcing
        else {
            return None;
        };
        let conversion = &source.conversion;
        let expected = match pack {
            Some(pack) => (
                "fixed-pack",
                pack.stock_per_pack.clone(),
                Some(pack.rule_id),
                Some(pack.rule_revision),
            ),
            None => (
                "inherited",
                Quantity::from_micros(MICRO, leaf.stock_increment.unit.as_str())?,
                None,
                None,
            ),
        };
        (plan.plan_id == source_plan
            && !source_plan.is_nil()
            && !order.is_nil()
            && !source.purchase_line_id.is_nil()
            && allocation.intent.demand_id == source.demand_id
            && leaf.sku == source.sku
            && leaf.revision == source.revision
            && leaf.article_id == conversion.article_id
            && leaf.unit_roles_revision == conversion.unit_roles_revision
            && &source.ordered_purchase == purchase
            && source.ordered_stock == allocation.intent.allocated_stock
            && &conversion.purchase_increment == purchase_increment
            && conversion.stock_increment == leaf.stock_increment
            && conversion.from.value.to_string() == "1"
            && conversion.from.unit == purchase.unit
            && (
                conversion.kind.as_str(),
                &conversion.to,
                conversion.rule_id,
                conversion.rule_revision,
            ) == (expected.0, &expected.1, expected.2, expected.3))
            .then_some(Self {
                warehouse: warehouse_id,
                plan: source_plan,
                sales_order: plan.order_id,
                sales_line: plan.line_id,
                purchase_order: order,
                source,
            })
    }

    fn delta(&self, accepted: &Quantity) -> Option<Quantity> {
        let conversion = &self.source.conversion;
        let pack = match conversion.kind.as_str() {
            "fixed-pack" => Some(Pack {
                rule_id: conversion.rule_id?,
                rule_revision: conversion.rule_revision?,
                stock_per_pack: conversion.to.clone(),
            }),
            "inherited" => None,
            _ => return None,
        };
        quantity(
            frozen_stock(
                accepted,
                &conversion.purchase_increment,
                pack.as_ref(),
                &conversion.stock_increment,
            )?,
            conversion.stock_increment.unit.as_str(),
        )
    }
}

fn quantity(micros: u128, unit: &str) -> Option<Quantity> {
    Quantity::from_micros(micros, unit)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Request {
    order: Uuid,
    line: Uuid,
    allocation: Uuid,
    receipt: Uuid,
    predecessor: Option<Uuid>,
    accepted: Quantity,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Progress {
    sequence: i32,
    last: Option<Uuid>,
    purchase: Quantity,
    held: Quantity,
}

impl Progress {
    fn advance(&self, lot: &Lot) -> Result<Self> {
        let source = &lot.binding.source;
        let conversion = &source.conversion;
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| Error::custom(Reject::Sequence))?;
        if self.sequence < 0
            || (self.sequence == 0) != self.last.is_none()
            || self.last != lot.request.predecessor
            || sequence != lot.sequence
        {
            return Err(Error::custom(Reject::Sequence));
        }
        let add = |current: &Quantity, delta: &Quantity, limit: &Quantity, increment: &Quantity| {
            let total = current
                .on_increment(increment)?
                .checked_add(delta.on_increment(increment)?)?;
            (total <= limit.on_increment(increment)?).then_some(())?;
            quantity(total, limit.unit.as_str())
        };
        let purchase = add(
            &self.purchase,
            &lot.request.accepted,
            &source.ordered_purchase,
            &conversion.purchase_increment,
        )
        .ok_or_else(|| Error::custom(Reject::Quantity))?;
        let held = add(
            &self.held,
            &lot.stock,
            &source.ordered_stock,
            &conversion.stock_increment,
        )
        .ok_or_else(|| Error::custom(Reject::Quantity))?;
        if lot.binding.delta(&purchase).as_ref() != Some(&held) {
            return Err(Error::custom(Reject::InvalidState));
        }
        Ok(Self {
            sequence,
            last: Some(lot.request.receipt),
            purchase,
            held,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Lot {
    actor: Uuid,
    binding: Binding,
    request: Request,
    stock: Quantity,
    sequence: i32,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Posted {
    lot: Lot,
    progress: Progress,
    physical: stock::Balance,
}

fn record<T: Serialize>(value: &T) -> Result<Document> {
    bson::to_document(value).map_err(Error::custom)
}

fn field<T: DeserializeOwned>(row: &Document, name: &str) -> Result<T> {
    let value = row
        .get_document(name)
        .map_err(|_| Error::custom(Reject::InvalidState))?;
    bson::from_document(value.clone()).map_err(|_| Error::custom(Reject::InvalidState))
}

fn version(row: &Document) -> Result<()> {
    (row.get_i32("schemaVersion") == Ok(VERSION))
        .then_some(())
        .ok_or_else(|| Error::custom(Reject::InvalidState))
}

fn key(scope: Scope, field: &str, id: Uuid) -> Document {
    let mut key = scoped(scope.tenant, scope.organization);
    key.insert(field, id.to_string());
    key
}

async fn provision(db: &Database, scope: Scope, binding: &Binding) -> Result<()> {
    initialize_waiting(db).await?;
    db.collection::<Document>(WAITING)
        .insert_one(waiting_row(scope, binding)?)
        .await?;
    Ok(())
}

async fn initialize_waiting(db: &Database) -> Result<()> {
    db.collection::<Document>(WAITING)
        .create_index(
            IndexModel::builder()
                .keys(doc! {"purchaseKey": 1})
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .await?;
    Ok(())
}

fn waiting_row(scope: Scope, binding: &Binding) -> Result<Document> {
    let mut purchase = key(scope, "purchaseOrderId", binding.purchase_order);
    purchase.insert(
        "purchaseLineId",
        binding.source.purchase_line_id.to_string(),
    );
    let progress = Progress {
        sequence: 0,
        last: None,
        purchase: quantity(0, binding.source.ordered_purchase.unit.as_str())
            .ok_or_else(|| Error::custom(Reject::InvalidState))?,
        held: quantity(0, binding.source.ordered_stock.unit.as_str())
            .ok_or_else(|| Error::custom(Reject::InvalidState))?,
    };
    Ok(doc! {
        "_id": key(scope, "allocationId", binding.source.allocation_id),
        "schemaVersion": VERSION, "purchaseKey": purchase,
        "binding": record(binding)?, "progress": record(&progress)?,
    })
}

struct Receipt<'a> {
    db: &'a Database,
    scope: Scope, // Already verified receiver identity; never a request field.
    request: &'a Request,
}

impl Receipt<'_> {
    fn receipt_id(&self) -> Document {
        key(self.scope, "receiptId", self.request.receipt)
    }

    fn waiting_id(&self) -> Document {
        key(self.scope, "allocationId", self.request.allocation)
    }

    async fn stored(&self, session: &mut ClientSession) -> Result<Option<(Lot, Option<Posted>)>> {
        let Some(row) = self
            .db
            .collection::<Document>(RECEIPTS)
            .find_one(doc! {"_id": self.receipt_id()})
            .session(session)
            .await?
        else {
            return Ok(None);
        };
        version(&row)?;
        let lot: Lot = field(&row, "lot")?;
        if lot.actor != self.scope.actor || lot.request != *self.request {
            return Err(Error::custom(Reject::ChangedIntent));
        }
        let posted = if row.contains_key("posted") {
            let saved: Posted = field(&row, "posted")?;
            if saved.lot != lot {
                return Err(Error::custom(Reject::InvalidState));
            }
            Some(saved)
        } else {
            None
        };
        Ok(Some((lot, posted)))
    }

    async fn waiting(
        &self,
        session: &mut ClientSession,
    ) -> Result<(Binding, Progress, Option<Uuid>)> {
        let row = self
            .db
            .collection::<Document>(WAITING)
            .find_one(doc! {"_id": self.waiting_id()})
            .session(session)
            .await?
            .ok_or_else(|| Error::custom(Reject::Missing))?;
        version(&row)?;
        let binding: Binding = field(&row, "binding")?;
        if binding.purchase_order != self.request.order
            || binding.source.purchase_line_id != self.request.line
            || binding.source.allocation_id != self.request.allocation
        {
            return Err(Error::custom(Reject::WrongLine));
        }
        let pending = row
            .get("pending")
            .map(|_| {
                row.get_str("pending")
                    .ok()
                    .and_then(|value| Uuid::try_parse(value).ok())
                    .ok_or_else(|| Error::custom(Reject::InvalidState))
            })
            .transpose()?;
        Ok((binding, field(&row, "progress")?, pending))
    }

    async fn prepare(&self) -> Result<Lot> {
        stock_admission::transaction(self.db, self, |session, receipt| {
            receipt.prepare_in(session, None).boxed()
        })
        .await
    }

    async fn prepare_in(
        &self,
        session: &mut ClientSession,
        source: Option<&Binding>,
    ) -> Result<Lot> {
        if self.request.receipt.is_nil() || self.scope.actor.is_nil() {
            return Err(Error::custom(Reject::InvalidState));
        }
        if let Some((lot, _)) = self.stored(session).await? {
            if source.is_some_and(|source| *source != lot.binding) {
                return Err(Error::custom(Reject::ChangedIntent));
            }
            return Ok(lot);
        }
        if let Some(source) = source {
            self.db
                .collection::<Document>(WAITING)
                .update_one(
                    doc! {"_id": self.waiting_id()},
                    doc! {"$setOnInsert": waiting_row(self.scope, source)?},
                )
                .upsert(true)
                .session(&mut *session)
                .await?;
        }
        let (binding, progress, pending) = self.waiting(session).await?;
        if source.is_some_and(|source| *source != binding) {
            return Err(Error::custom(Reject::ChangedIntent));
        }
        if pending.is_some() {
            return Err(Error::custom(Reject::Sequence));
        }
        let stock = binding
            .delta(&self.request.accepted)
            .ok_or_else(|| Error::custom(Reject::Quantity))?;
        let lot = Lot {
            actor: self.scope.actor,
            binding,
            request: self.request.clone(),
            stock,
            sequence: progress
                .sequence
                .checked_add(1)
                .ok_or_else(|| Error::custom(Reject::Sequence))?,
        };
        progress.advance(&lot)?;
        self.db
            .collection::<Document>(WAITING)
            .update_one(
                doc! {"_id": self.waiting_id()},
                doc! {"$set": {"pending": self.request.receipt.to_string()}},
            )
            .session(&mut *session)
            .await?;
        self.db
            .collection::<Document>(RECEIPTS)
            .insert_one(doc! {
                "_id": self.receipt_id(), "schemaVersion": VERSION, "lot": record(&lot)?,
            })
            .session(session)
            .await?;
        Ok(lot)
    }

    async fn confirm(&self) -> Result<Posted> {
        stock_admission::transaction(self.db, self, |session, receipt| {
            receipt.confirm_in(session).boxed()
        })
        .await
    }

    async fn confirm_in(&self, session: &mut ClientSession) -> Result<Posted> {
        let (lot, posted) = self
            .stored(session)
            .await?
            .ok_or_else(|| Error::custom(Reject::Missing))?;
        if let Some(posted) = posted {
            return Ok(posted);
        }
        let (binding, progress, pending) = self.waiting(session).await?;
        if binding != lot.binding
            || pending != Some(self.request.receipt)
            || binding.delta(&self.request.accepted).as_ref() != Some(&lot.stock)
        {
            return Err(Error::custom(Reject::InvalidState));
        }
        let progress = progress.advance(&lot)?;
        let destination = CatalogStock {
            tenant: self.scope.tenant,
            organization: self.scope.organization,
            warehouse: binding.warehouse,
            sku: &binding.source.sku,
            revision: binding.source.revision.as_deref(),
        };
        let physical = stock::increase(self.db, &destination, &lot, &progress, session).await?;
        self.db
            .collection::<Document>(WAITING)
            .update_one(
                doc! {"_id": self.waiting_id()},
                doc! {"$set": {"progress": record(&progress)?}, "$unset": {"pending": ""}},
            )
            .session(&mut *session)
            .await?;
        let posted = Posted {
            lot,
            progress,
            physical,
        };
        self.db
            .collection::<Document>(RECEIPTS)
            .update_one(
                doc! {"_id": self.receipt_id()},
                doc! {"$set": {
                    "posted": record(&posted)?, "destination": destination.balance_id(),
                    "exactOutbox": record(&outbox::prepare(self.scope, &posted.lot)?)?,
                }},
            )
            .session(&mut *session)
            .await?;
        stock::insert_movement(self.db, &destination, &posted.lot, session).await?;
        Ok(posted)
    }
}
