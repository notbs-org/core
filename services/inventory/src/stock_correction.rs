//! Stock corrections and opening stock.
//!
//! A person counts an article and states how many pieces are really there. Inventory compares
//! the count with the stock it keeps (the physical stock of the article in the company's one
//! warehouse) and books the difference as exactly one correction, in one transaction:
//!
//! - More than expected: the extra pieces are free stock and go to the Sales order lines still
//!   waiting for the article, in the order a goods receipt serves them (earliest delivery date
//!   first).
//! - Fewer than expected: free stock goes first. If that is not enough, reservations are taken
//!   back from the lines served last, and those lines wait for the pieces again. A correction
//!   never drops reserved quantities without naming the order lines that lost them.
//!
//! Opening stock is the first correction of an article: nothing was expected. A preview shows
//! the same result without writing anything, and a command may name the stock it expects so a
//! stock movement between preview and confirmation is refused rather than booked silently.
pub(crate) mod http;

use crate::warehouse::journal;
use crate::{
    order_receipt::{
        ArticleVersion, Waiting, delivery_dates, priority, row_ids, share,
        stock::{Hold, Pool, adopt_holds},
        waiting_filter,
    },
    preview::{self, Warehouse},
    sales_order, stock_admission,
    values::{is_pieces, pieces_unit, unit_of},
};
use futures_util::{FutureExt, TryStreamExt};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, DateTime, Document, doc},
    error::{Error, Result},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) const CORRECTIONS: &str = "stock_corrections";
const SCHEMA_VERSION: i32 = 1;
/// Bound on the corrections listed for one article.
pub(crate) const MAX_LISTED: i64 = 100;

/// Why a correction is refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Rejected {
    /// The counted quantity equals the stock Inventory keeps: there is nothing to book.
    NoDifference,
    /// The stock is no longer what the command expected, the command ID was used for another
    /// correction, or reserved pieces held by warehouse work would have to be taken back.
    Conflict,
    VersionRequired,
    /// A stored row does not have the shape Inventory writes.
    Inconsistent,
}

fn reject(rule: Rejected) -> Error {
    Error::custom(rule)
}

/// A correction as requested.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Request {
    pub sku: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<Uuid>,
    pub product_revision: Option<String>,
    /// Counted and expected are steps of this unit.
    #[serde(default = "pieces_unit", skip_serializing_if = "is_pieces")]
    pub unit: String,
    pub counted: i32,
    /// The physical stock the person saw before counting, if the command names it.
    pub expected: Option<i32>,
    pub reason: String,
}

impl Request {
    fn stock(&self, warehouse: Warehouse) -> Document {
        warehouse.stock_in(&self.sku, self.product_revision.as_deref(), &self.unit)
    }
}

/// What a correction does to one Sales order line: positive pieces are reserved for it,
/// negative pieces are taken back from it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LineChange {
    #[serde(with = "uuid::serde::hyphenated")]
    pub sales_order_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    pub line_id: Uuid,
    pub delivery_date: Option<String>,
    pub quantity: i32,
}

/// The result of a count, booked or not.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Outcome {
    #[serde(with = "uuid::serde::hyphenated")]
    pub warehouse_id: Uuid,
    /// All quantities are steps of this unit.
    #[serde(default = "pieces_unit", skip_serializing_if = "is_pieces")]
    pub unit: String,
    pub expected: i32,
    pub counted: i32,
    /// Free stock after the correction.
    pub available: i32,
    pub changes: Vec<LineChange>,
}

impl Outcome {
    pub(crate) fn difference(&self) -> i32 {
        self.counted - self.expected
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct CorrectionKey {
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    correction_id: Uuid,
}

/// One booked correction: the stock movement.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Correction {
    #[serde(rename = "_id")]
    key: CorrectionKey,
    pub sku: String,
    pub product_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_version: Option<ArticleVersion>,
    request: Request,
    pub outcome: Outcome,
    pub reason: String,
    #[serde(with = "uuid::serde::hyphenated")]
    pub actor_id: Uuid,
    pub recorded_at: DateTime,
    schema_version: i32,
}

impl Correction {
    pub(crate) fn id(&self) -> Uuid {
        self.key.correction_id
    }
}

fn corrections(db: &Database) -> Collection<Correction> {
    db.collection(CORRECTIONS)
}

/// The index for an article's corrections, newest first.
pub(crate) async fn indexes(db: &Database) -> Result<()> {
    corrections(db)
        .create_index(
            IndexModel::builder()
                .keys(doc! {
                    "_id.tenantId": 1, "_id.organizationId": 1, "sku": 1, "recordedAt": -1,
                })
                .build(),
        )
        .await?;
    Ok(())
}

/// A Sales order line holding or waiting for the article.
#[derive(Clone, Debug, PartialEq)]
struct Line {
    waiting: Waiting,
    reserved: i32,
    /// No warehouse work holds the line, so a correction may change it.
    plain: bool,
}

/// How the counted quantity changes free stock and the order lines.
#[derive(Debug, PartialEq)]
struct Plan {
    available: i32,
    /// Index into the lines and the pieces reserved (positive) or taken back (negative).
    changes: Vec<(usize, i32)>,
}

/// Books `counted` against `physical` pieces, `available` of them free.
fn plan(
    available: i32,
    physical: i32,
    counted: i32,
    lines: &[Line],
) -> std::result::Result<Plan, Rejected> {
    let difference = counted - physical;
    if difference > 0 {
        let free = available
            .checked_add(difference)
            .filter(|free| *free <= i32::MAX / 2)
            .ok_or(Rejected::Inconsistent)?;
        let mut waiting: Vec<Waiting> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.plain && line.waiting.outstanding > 0)
            .map(|(index, line)| Waiting {
                row: index,
                ..line.waiting.clone()
            })
            .collect();
        let takes = share(free, &mut waiting);
        let given: i32 = takes.iter().map(|(_, take)| take).sum();
        return Ok(Plan {
            available: free - given,
            changes: takes
                .into_iter()
                .map(|(index, take)| (waiting[index].row, take))
                .collect(),
        });
    }
    let missing = -difference;
    let from_free = available.min(missing);
    let mut rest = missing - from_free;
    let mut changes = Vec::new();
    if rest > 0 {
        let mut holding: Vec<Waiting> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.plain && line.reserved > 0)
            .map(|(index, line)| Waiting {
                row: index,
                ..line.waiting.clone()
            })
            .collect();
        priority(&mut holding);
        // The line served last gives back first.
        for line in holding.iter().rev() {
            if rest == 0 {
                break;
            }
            let take = rest.min(lines[line.row].reserved);
            changes.push((line.row, -take));
            rest -= take;
        }
        if rest > 0 {
            return Err(Rejected::Conflict);
        }
    }
    Ok(Plan {
        available: available - from_free,
        changes,
    })
}

/// What Inventory reads to plan a correction, within or outside a transaction.
struct Stock {
    key: Document,
    pool: Pool,
    version: Option<ArticleVersion>,
    /// The release the count gives pieces that had none, see [`Pool::counted_as`].
    named: Option<ArticleVersion>,
    warehouse_id: Uuid,
    /// `None` before the article's first receipt, order or correction.
    balance: Option<Document>,
    rows: Vec<Document>,
    lines: Vec<Line>,
}

impl Stock {
    async fn read(
        db: &Database,
        warehouse: Warehouse,
        key: Document,
        version_id: Option<Uuid>,
        mut session: Option<&mut ClientSession>,
    ) -> Result<Self> {
        let balances = db.collection::<Document>("balances");
        let balance = match session.as_mut() {
            Some(session) => {
                balances
                    .find_one(doc! {"_id": &key})
                    .session(&mut **session)
                    .await?
            }
            None => balances.find_one(doc! {"_id": &key}).await?,
        };
        let reservations = preview::reservations(db);
        let query = reservations.find(waiting_filter(&key, false));
        let mut rows: Vec<Document> = match session.as_mut() {
            Some(session) => {
                query
                    .session(&mut **session)
                    .await?
                    .stream(session)
                    .try_collect()
                    .await?
            }
            None => query.await?.try_collect().await?,
        };
        let order_ids: Vec<Uuid> = rows
            .iter()
            .filter_map(|row| row_ids(row).map(|ids| ids.0))
            .collect();
        let dates = delivery_dates(
            db,
            warehouse.tenant,
            warehouse.organization,
            order_ids.into_iter(),
            session,
        )
        .await?;
        let mut pool = Pool::read(
            balance
                .as_ref()
                .unwrap_or(&doc! {"available": 0, "onHand": 0}),
        )?;
        let mut offered = Vec::new();
        for row in &rows {
            if row.get_i32("outstanding").is_ok_and(|pieces| pieces > 0) {
                offered.extend(ArticleVersion::read(row, "offeredVersion")?);
            }
        }
        let named = pool.counted_as(version_id, &offered);
        if let Some(version) = &named {
            pool.name(version);
            // What the orders hold already is that release, too, see `adopt_holds`.
            for row in &mut rows {
                if !row.contains_key("articleVersion") {
                    row.insert("articleVersion", version.document());
                }
            }
        }
        let version = pool
            .counted_layer(version_id)
            .ok_or_else(|| reject(Rejected::VersionRequired))?
            .version
            .clone();
        let mut lines = Vec::with_capacity(rows.len());
        for (index, row) in rows.iter().enumerate() {
            let (order_id, line_id) = row_ids(row).ok_or_else(|| reject(Rejected::Inconsistent))?;
            let amount = |field| {
                row.get_i32(field)
                    .ok()
                    .filter(|value| *value >= 0)
                    .ok_or_else(|| reject(Rejected::Inconsistent))
            };
            let takes = ArticleVersion::taken_by(row)?;
            let reserved = pool.held(row)?.quantity(version.as_ref());
            lines.push(Line {
                waiting: Waiting {
                    row: index,
                    order_id,
                    line_id,
                    delivery_date: dates.get(&order_id).cloned().flatten(),
                    reserved_since: row
                        .get_datetime("createdAt")
                        .map(|at| at.timestamp_millis())
                        .unwrap_or(i64::MAX),
                    outstanding: amount("outstanding")?,
                },
                reserved,
                plain: sales_order::plain_or_shipped(row) && takes(version.as_ref()),
            });
        }
        Ok(Self {
            key,
            pool,
            version,
            named,
            warehouse_id: warehouse.id,
            balance,
            rows,
            lines,
        })
    }

    /// Free and physical stock. A pool that does not track physical stock holds what is free
    /// and what is reserved.
    fn amounts(&self) -> Result<(i32, i32)> {
        let layer = self
            .pool
            .counted_layer(self.version.as_ref().map(|v| v.version_id))
            .ok_or_else(|| reject(Rejected::Inconsistent))?;
        let available = layer.available;
        let physical = layer.on_hand.or_else(|| {
            self.lines
                .iter()
                .try_fold(available, |sum, line| sum.checked_add(line.reserved))
        });
        let physical = physical
            .filter(|physical| *physical >= available)
            .ok_or_else(|| reject(Rejected::Inconsistent))?;
        Ok((available, physical))
    }

    fn outcome(&self, counted: i32) -> Result<(Outcome, Plan)> {
        let (available, physical) = self.amounts()?;
        let plan = plan(available, physical, counted, &self.lines).map_err(reject)?;
        let changes = plan
            .changes
            .iter()
            .map(|(index, quantity)| {
                let line = &self.lines[*index].waiting;
                LineChange {
                    sales_order_id: line.order_id,
                    line_id: line.line_id,
                    delivery_date: line.delivery_date.clone(),
                    quantity: *quantity,
                }
            })
            .collect();
        Ok((
            Outcome {
                warehouse_id: self.warehouse_id,
                unit: unit_of(&self.key)?.to_owned(),
                expected: physical,
                counted,
                available: plan.available,
                changes,
            },
            plan,
        ))
    }
}

/// What a count of `counted` steps would book now. Writes nothing.
pub(crate) async fn preview(
    db: &Database,
    warehouse: Warehouse,
    request: &Request,
    counted: i32,
) -> Result<(Outcome, Option<ArticleVersion>)> {
    let key = request.stock(warehouse);
    stock_admission::check_unit(db, &key).await?;
    let stock = Stock::read(db, warehouse, key, request.version_id, None).await?;
    Ok((stock.outcome(counted)?.0, stock.version))
}

/// A correction command, validated.
pub(crate) struct Command {
    pub warehouse: Warehouse,
    pub actor: Uuid,
    pub correction_id: Uuid,
    pub request: Request,
}

/// The corrections of one article, newest first.
pub(crate) async fn list(
    db: &Database,
    scope: nabs_identity::Scope,
    sku: &str,
) -> Result<Vec<Correction>> {
    corrections(db)
        .find(doc! {
            "_id.tenantId": scope.tenant.to_string(),
            "_id.organizationId": scope.organization.to_string(),
            "sku": sku,
        })
        .sort(doc! {"recordedAt": -1})
        .limit(MAX_LISTED)
        .await?
        .try_collect()
        .await
}

/// Books a correction once. Returns it and whether this call booked it.
pub(crate) async fn correct(db: &Database, command: &Command) -> Result<(Correction, bool)> {
    stock_admission::transaction(db, (db, command), |session, (db, command)| {
        correct_once(session, db, command).boxed()
    })
    .await
}

async fn correct_once(
    session: &mut ClientSession,
    db: &Database,
    command: &Command,
) -> Result<(Correction, bool)> {
    let warehouse = command.warehouse;
    let key = bson::to_bson(&CorrectionKey {
        tenant_id: warehouse.tenant,
        organization_id: warehouse.organization,
        correction_id: command.correction_id,
    })
    .map_err(Error::custom)?;
    if let Some(correction) = corrections(db)
        .find_one(doc! {"_id": &key})
        .session(&mut *session)
        .await?
    {
        if correction.actor_id != command.actor || correction.request != command.request {
            return Err(reject(Rejected::Conflict));
        }
        return Ok((correction, false));
    }
    let request = &command.request;
    let stock_key = request.stock(warehouse);
    // Serializes this pool's writers before the read.
    stock_admission::legacy(db, &stock_key, session).await?;
    let mut stock = Stock::read(
        db,
        warehouse,
        stock_key.clone(),
        request.version_id,
        Some(&mut *session),
    )
    .await?;
    let (outcome, plan) = stock.outcome(request.counted)?;
    if request
        .expected
        .is_some_and(|expected| expected != outcome.expected)
    {
        return Err(reject(Rejected::Conflict));
    }
    if outcome.difference() == 0 {
        return Err(reject(Rejected::NoDifference));
    }
    let balances = db.collection::<Document>("balances");
    match &stock.balance {
        None => {
            let mut balance = doc! {
                "_id": &stock.key, "available": plan.available, "expected": 0,
                "onHand": request.counted, "schemaVersion": SCHEMA_VERSION,
            };
            if let Some(version) = &stock.version {
                balance.insert("articleVersion", version.document());
            }
            balances
                .insert_one(balance)
                .session(&mut *session)
                .await
                .map_err(stock_admission::retry_first_write)?;
        }
        Some(balance) => {
            stock
                .pool
                .correct(stock.version.as_ref(), plan.available, request.counted)?;
            stock.pool.save(session, db, balance).await?;
        }
    }
    if let Some(version) = &stock.named {
        adopt_holds(db, &stock_key, &version.document(), session).await?;
    }
    for (index, quantity) in &plan.changes {
        let row = &stock.rows[*index];
        let line = &stock.lines[*index];
        let mut filter = doc! {"_id": row.get("_id")};
        for field in ["requested", "reserved", "outstanding"] {
            filter.insert(
                field,
                row.get_i32(field)
                    .map_err(|_| reject(Rejected::Inconsistent))?,
            );
        }
        let set = doc! {
            "outstanding": line.waiting.outstanding - quantity,
            "updatedAt": DateTime::now(),
        };
        let mut hold = Hold::read(row)?;
        hold.adjust(stock.version.as_ref(), *quantity)?;
        let result = preview::reservations(db)
            .update_one(filter, hold.update(set)?)
            .session(&mut *session)
            .await?;
        if result.matched_count != 1 {
            return Err(Error::custom("reservation changed during the correction"));
        }
    }
    let correction = Correction {
        key: CorrectionKey {
            tenant_id: warehouse.tenant,
            organization_id: warehouse.organization,
            correction_id: command.correction_id,
        },
        sku: request.sku.clone(),
        article_version: stock.version,
        product_revision: request.product_revision.clone(),
        request: request.clone(),
        outcome,
        reason: request.reason.clone(),
        actor_id: command.actor,
        recorded_at: DateTime::now(),
        schema_version: SCHEMA_VERSION,
    };
    journal::book(
        session,
        db,
        journal::Booked {
            kind: journal::CORRECTION,
            id: command.correction_id,
            line: 0,
            stock: &stock_key,
            location: None,
            delta: correction.outcome.difference(),
            actor: command.actor,
            at: correction.recorded_at,
            number: None,
            reason: Some(&correction.reason),
        },
    )
    .await?;
    corrections(db)
        .insert_one(&correction)
        .session(&mut *session)
        .await
        .map_err(stock_admission::retry_first_write)?;
    Ok((correction, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(order: u128, date: Option<&str>, reserved: i32, outstanding: i32) -> Line {
        Line {
            waiting: Waiting {
                row: 0,
                order_id: Uuid::from_u128(order),
                line_id: Uuid::from_u128(order + 100),
                delivery_date: date.map(str::to_owned),
                reserved_since: 0,
                outstanding,
            },
            reserved,
            plain: true,
        }
    }

    #[test]
    fn found_pieces_go_to_the_order_due_first() {
        let lines = [
            line(1, Some("2030-03-01"), 0, 4),
            line(2, Some("2030-02-01"), 1, 2),
        ];
        // Two free, three expected in all; seven counted: four more pieces.
        assert_eq!(
            plan(2, 3, 7, &lines),
            Ok(Plan {
                available: 0,
                changes: vec![(1, 2), (0, 4)],
            })
        );
        assert_eq!(
            plan(0, 1, 2, &lines),
            Ok(Plan {
                available: 0,
                changes: vec![(1, 1)],
            })
        );
    }

    #[test]
    fn missing_pieces_come_from_free_stock_then_from_the_order_served_last() {
        let lines = [
            line(1, Some("2030-02-01"), 3, 0),
            line(2, None, 2, 1),
            line(3, Some("2030-03-01"), 2, 0),
        ];
        // Nine on hand: two free, seven reserved.
        assert_eq!(
            plan(2, 9, 8, &lines),
            Ok(Plan {
                available: 1,
                changes: vec![],
            })
        );
        assert_eq!(
            plan(2, 9, 5, &lines),
            Ok(Plan {
                available: 0,
                changes: vec![(1, -2)],
            })
        );
        assert_eq!(
            plan(2, 9, 1, &lines),
            Ok(Plan {
                available: 0,
                changes: vec![(1, -2), (2, -2), (0, -2)],
            })
        );
    }

    #[test]
    fn pieces_held_by_warehouse_work_are_not_taken_back() {
        let mut held = line(1, None, 3, 0);
        held.plain = false;
        let lines = [held, line(2, None, 1, 0)];
        assert_eq!(
            plan(0, 4, 3, &lines).map(|plan| plan.changes),
            Ok(vec![(1, -1)])
        );
        assert_eq!(plan(0, 4, 2, &lines), Err(Rejected::Conflict));
        // Found pieces do not go to a held line either.
        let mut waiting = line(3, None, 0, 5);
        waiting.plain = false;
        assert_eq!(
            plan(0, 0, 2, &[waiting]),
            Ok(Plan {
                available: 2,
                changes: vec![],
            })
        );
    }

    #[test]
    fn opening_stock_is_a_count_where_nothing_was_expected() {
        assert_eq!(
            plan(0, 0, 12, &[]),
            Ok(Plan {
                available: 12,
                changes: vec![],
            })
        );
        assert_eq!(
            plan(0, 0, 0, &[]),
            Ok(Plan {
                available: 0,
                changes: vec![],
            })
        );
    }
}
