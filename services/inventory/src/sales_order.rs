//! Applies Sales order events to reservations. Each event carries the order at one revision
//! with all its lines, so Inventory brings the order's reservation rows to that state: new
//! lines are allocated, changed quantities are re-reserved and removed or cancelled lines are
//! released. Pieces a change or cancellation releases go to waiting order lines first, by the
//! same rule as a goods receipt. A partly shipped line may shrink down to what shipped (the
//! customer no longer wants the rest). Older and repeated revisions are ignored. A line that
//! warehouse work already holds (a receipt or fulfillment), or a
//! change below what shipped, is not applied: the order is marked blocked at that revision.
use crate::{
    allocate,
    consumer::{FactLine, Intent, OrderFact},
    line_key,
    order_receipt::{
        ArticleVersion,
        stock::{self, Drawn, Hold, Pool, adopt_holds},
    },
    preview::{Rule, Warehouse, reservations, scoped},
    stock_admission,
};
use futures_util::{FutureExt, TryStreamExt};
use mongodb::{
    ClientSession, Collection, Database,
    bson::{Bson, DateTime, Document, doc},
    error::{Error, Result},
};
use uuid::Uuid;

const ACTOR: &str = "inventory.sales-order";

/// Reservation fields of a line no warehouse step has touched yet.
const PLAIN_LINE: [&str; 18] = [
    "_id",
    "stock",
    "articleVersion",
    "reservedVersions",
    "offeredVersion",
    "requested",
    "reserved",
    "outstanding",
    "schemaVersion",
    "createdAt",
    "actor",
    "sourceEventId",
    "salesRevision",
    "updatedAt",
    // A component row of an assembly order (see `assembly`).
    "assemblyOrderId",
    "assembled",
    "exactVersion",
    // Which of its pieces were built from a revision.
    stock::DRAWN,
];

/// What applying one event did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Applied,
    /// Already applied, or an older revision than the one applied.
    Ignored,
    /// A line is held by warehouse work; nothing was changed.
    Blocked(&'static str),
}

impl Outcome {
    fn name(&self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Ignored => "ignored",
            Self::Blocked(_) => "blocked",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Allocate(usize),
    Adjust { row: usize, requested: i32 },
    Release(usize),
}

fn orders(db: &Database) -> Collection<Document> {
    db.collection("sales_orders")
}

fn line_id(row: &Document) -> Option<Uuid> {
    row.get_document("_id")
        .ok()?
        .get_str("lineId")
        .ok()
        .and_then(|id| Uuid::parse_str(id).ok())
}

pub(crate) fn plain(row: &Document) -> bool {
    row.keys().all(|key| PLAIN_LINE.contains(&key.as_str()))
}

/// A plain line, or one that already shipped part of its quantity (see `shipment`).
pub(crate) fn plain_or_shipped(row: &Document) -> bool {
    row.keys()
        .all(|key| key == "shipped" || PLAIN_LINE.contains(&key.as_str()))
}

/// What the line shipped so far.
fn shipped(row: &Document) -> Option<i32> {
    match row.get("shipped") {
        None => Some(0),
        Some(_) => row.get_i32("shipped").ok(),
    }
}

/// What the line ordered: what is still to ship plus what shipped.
fn ordered(row: &Document) -> Option<i32> {
    row.get_i32("requested").ok()?.checked_add(shipped(row)?)
}

/// The steps that bring `rows` (the order's reservation rows) to `fact`, or why they cannot.
fn plan(
    warehouse: Warehouse,
    fact: &OrderFact,
    rows: &[Document],
) -> Result<std::result::Result<Vec<Step>, &'static str>> {
    let wanted: &[FactLine] = if fact.intent == Intent::Cancelled {
        &[]
    } else {
        &fact.lines
    };
    let mut steps = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let id = line_id(row).ok_or_else(|| Error::custom("invalid reservation key"))?;
        if !fact.whole_order
            || row.contains_key("cancellation")
            || wanted.iter().any(|line| line.line_id == id)
        {
            continue;
        }
        if !plain(row) {
            return Ok(Err("line-in-progress"));
        }
        steps.push(Step::Release(index));
    }
    for (index, line) in wanted.iter().enumerate() {
        let Some((at, row)) = rows
            .iter()
            .enumerate()
            .find(|(_, row)| line_id(row) == Some(line.line_id))
        else {
            steps.push(Step::Allocate(index));
            continue;
        };
        let stock = warehouse.stock_key(&line.sku, line.product_revision.as_deref());
        let offered = line
            .article_version
            .as_ref()
            .map(|version| version.document());
        if row.contains_key("cancellation")
            || row.get_document("stock") != Ok(&stock)
            || row.get("offeredVersion") != offered.map(Bson::Document).as_ref()
        {
            return Ok(Err("line-conflict"));
        }
        if ordered(row) == Some(line.requested) {
            continue;
        }
        // What is still to ship; never less than nothing. A shipped line only shrinks.
        let shipped = shipped(row).ok_or_else(|| Error::custom("invalid shipped amount"))?;
        if !plain(row) && !(plain_or_shipped(row) && ordered(row) > Some(line.requested)) {
            return Ok(Err("line-in-progress"));
        }
        let Some(requested) = line
            .requested
            .checked_sub(shipped)
            .filter(|left| *left >= 0)
        else {
            return Ok(Err("below-shipped"));
        };
        steps.push(Step::Adjust { row: at, requested });
    }
    Ok(Ok(steps))
}

fn intent(warehouse: Warehouse, fact: &OrderFact) -> Document {
    let scope = scoped(warehouse.tenant, warehouse.organization);
    let lines: Vec<Bson> = fact
        .lines
        .iter()
        .map(|line| {
            let mut item = doc! {
                "line": line_key(&scope, fact.order_id, line.line_id),
                "stock": warehouse.stock_key(&line.sku, line.product_revision.as_deref()),
                "requested": line.requested,
            };
            if let Some(version) = &line.article_version {
                item.insert("offeredVersion", version.document());
            }
            Bson::Document(item)
        })
        .collect();
    let mut intent = doc! {
        "order": fact.order_id.to_string(), "revision": i64::from(fact.revision),
        "kind": fact.intent.name(), "lines": lines,
    };
    if let Some(customer) = fact.customer_id {
        intent.insert("customerId", customer.to_string());
    }
    intent
}

/// The inbox intent a v1 confirmation recorded before order events.
fn line_intent(warehouse: Warehouse, fact: &OrderFact) -> Option<Document> {
    let [line] = fact.lines.as_slice() else {
        return None;
    };
    if fact.customer_id.is_some() || line.article_version.is_some() {
        return None;
    }
    let scope = scoped(warehouse.tenant, warehouse.organization);
    Some(doc! {
        "line": line_key(&scope, fact.order_id, line.line_id),
        "stock": warehouse.stock_key(&line.sku, line.product_revision.as_deref()),
        "requested": line.requested,
    })
}

/// The articles an order still has reservations for, parts of its assembly orders included.
pub(crate) async fn reserved_skus(
    db: &Database,
    warehouse: Warehouse,
    order: Uuid,
) -> Result<Vec<String>> {
    let rows: Vec<Document> = reservations(db)
        .find(doc! {
            "_id.tenantId": warehouse.tenant.to_string(),
            "_id.organizationId": warehouse.organization.to_string(),
            "_id.orderId": order.to_string(),
            "cancellation": {"$exists": false},
        })
        .await?
        .try_collect()
        .await?;
    let sku = |row: &Document| {
        let stock = row.get_document("stock").ok()?;
        stock.get_str("catalogSku").ok().map(str::to_owned)
    };
    Ok(rows.iter().filter_map(sku).collect())
}

/// Applies one Sales order event once. Redelivery of the same message is a no-op; the same
/// message ID with another content is a conflict.
pub(crate) async fn apply(
    db: &Database,
    warehouse: Warehouse,
    fact: &OrderFact,
) -> Result<Outcome> {
    let outcome = stock_admission::transaction(db, (db, warehouse, fact), |session, ctx| {
        apply_once(session, *ctx).boxed()
    })
    .await?;
    if let Outcome::Blocked(reason) = outcome {
        tracing::warn!(
            reason,
            order = %fact.order_id,
            revision = fact.revision,
            "Inventory did not apply a Sales order change"
        );
    }
    Ok(outcome)
}

async fn apply_once(
    session: &mut ClientSession,
    (db, warehouse, fact): (&Database, Warehouse, &OrderFact),
) -> Result<Outcome> {
    let scope = scoped(warehouse.tenant, warehouse.organization);
    let mut inbox_key = scope.clone();
    inbox_key.insert("messageId", fact.message_id.to_string());
    let intent = intent(warehouse, fact);
    let inbox = db.collection::<Document>("sales_inbox");
    if let Some(receipt) = inbox
        .find_one(doc! {"_id": &inbox_key})
        .session(&mut *session)
        .await?
    {
        let recorded = receipt.get_document("intent").ok();
        let legacy = line_intent(warehouse, fact).filter(|_| fact.intent == Intent::Confirmed);
        if recorded == Some(&intent) || (legacy.is_some() && recorded == legacy.as_ref()) {
            return Ok(Outcome::Ignored);
        }
        return Err(Error::custom(Rule::ConflictingMessage));
    }
    let mut order_key = scope.clone();
    order_key.insert("orderId", fact.order_id.to_string());
    let record = orders(db)
        .find_one(doc! {"_id": &order_key})
        .session(&mut *session)
        .await?;
    let applied = record
        .as_ref()
        .and_then(|record| record.get_i64("revision").ok())
        .unwrap_or(0);
    // A v1 line confirmation names one line of the order; each is applied on its own.
    let outcome = if fact.whole_order && i64::from(fact.revision) <= applied {
        Outcome::Ignored
    } else {
        if let Some(customer) = fact.customer_id
            && let Some(previous) = record.as_ref().and_then(|row| row.get("customerId"))
            && previous.as_str() != Some(customer.to_string().as_str())
        {
            return Err(Error::custom(Rule::ConflictingMessage));
        }
        let rows: Vec<Document> = reservations(db)
            .find(doc! {
                "_id.tenantId": scope.get_str("tenantId").map_err(Error::custom)?,
                "_id.organizationId": scope.get_str("organizationId").map_err(Error::custom)?,
                "_id.orderId": fact.order_id.to_string(),
                // Assembly components belong to the assembly order, not to a Sales line.
                "assemblyOrderId": {"$exists": false},
            })
            .session(&mut *session)
            .await?
            .stream(&mut *session)
            .try_collect()
            .await?;
        match plan(warehouse, fact, &rows)? {
            Err(reason) if fact.intent == Intent::Confirmed => {
                // A confirmation never changes what an earlier one reserved.
                tracing::warn!(reason, "Sales confirmation conflicts with reservations");
                return Err(Error::custom(Rule::ConflictingLine));
            }
            Err(reason) => {
                orders(db)
                    .update_one(
                        doc! {"_id": &order_key},
                        doc! {
                            "$set": {"blocked": {
                                "revision": i64::from(fact.revision), "kind": fact.intent.name(),
                                "reason": reason, "messageId": fact.message_id.to_string(),
                                "recordedAt": DateTime::now(),
                            }},
                            "$setOnInsert": {"revision": 0_i64, "schemaVersion": 1},
                        },
                    )
                    .upsert(true)
                    .session(&mut *session)
                    .await?;
                Outcome::Blocked(reason)
            }
            Ok(mut steps) => {
                if fact.intent == Intent::Confirmed
                    && steps.iter().any(|step| !matches!(step, Step::Allocate(_)))
                {
                    return Err(Error::custom(Rule::ConflictingLine));
                }
                let mut rows = rows;
                if fact.intent == Intent::Cancelled {
                    // The order's open assembly orders build nothing more: their components
                    // still reserved or awaited are released with the order's lines.
                    let tenant = scope.get_str("tenantId").map_err(Error::custom)?;
                    let organization = scope.get_str("organizationId").map_err(Error::custom)?;
                    let parts: Vec<Document> = reservations(db)
                        .find(doc! {
                            "_id.tenantId": tenant, "_id.organizationId": organization,
                            "_id.orderId": fact.order_id.to_string(),
                            "assemblyOrderId": {"$exists": true},
                            "cancellation": {"$exists": false},
                        })
                        .session(&mut *session)
                        .await?
                        .stream(&mut *session)
                        .try_collect()
                        .await?;
                    for part in parts {
                        steps.push(Step::Release(rows.len()));
                        rows.push(part);
                    }
                    crate::assembly::cancel_with_order(
                        session,
                        db,
                        (tenant, organization),
                        fact.order_id,
                    )
                    .await?;
                }
                let mut freed = Vec::new();
                for step in steps {
                    freed.extend(run(session, db, warehouse, fact, &rows, step).await?);
                }
                hand_on(session, db, warehouse, freed).await?;
                let state = if fact.intent == Intent::Cancelled {
                    "cancelled"
                } else {
                    "active"
                };
                let mut set = doc! {
                    "state": state, "messageId": fact.message_id.to_string(),
                    "updatedAt": DateTime::now(), "schemaVersion": 1,
                };
                // Goods receipt serves waiting orders by this date.
                if let Some(customer) = fact.customer_id {
                    set.insert("customerId", customer.to_string());
                }
                if fact.whole_order && fact.intent != Intent::Cancelled {
                    set.insert(
                        "deliveryDate",
                        fact.delivery_date.clone().map_or(Bson::Null, Bson::String),
                    );
                }
                orders(db)
                    .update_one(
                        doc! {"_id": &order_key},
                        doc! {
                            "$set": set,
                            "$max": {"revision": i64::from(fact.revision)},
                            "$unset": {"blocked": ""},
                        },
                    )
                    .upsert(true)
                    .session(&mut *session)
                    .await?;
                Outcome::Applied
            }
        }
    };
    inbox
        .insert_one(doc! {
            "_id": inbox_key, "intent": &intent, "outcome": outcome.name(),
            "correlationId": fact.correlation_id.to_string(),
            "processedAt": DateTime::now(), "schemaVersion": 1,
        })
        .session(session)
        .await
        .map_err(stock_admission::retry_first_write)?;
    Ok(outcome)
}

/// Pieces a row gave back go to waiting order lines first, as received goods do.
async fn hand_on(
    session: &mut ClientSession,
    db: &Database,
    warehouse: Warehouse,
    freed: Vec<(Document, Vec<Drawn>)>,
) -> Result<()> {
    let mut released: Vec<Document> = Vec::new();
    let mut returned: Vec<Document> = Vec::new();
    for (stock, drawn) in freed {
        for home in crate::warehouse::return_built(db, session, &stock, drawn).await? {
            if !returned.contains(&home) {
                returned.push(home);
            }
        }
        if !released.contains(&stock) {
            released.push(stock);
        }
    }
    for stock in &released {
        serve_waiting(session, db, warehouse, stock).await?;
    }
    for home in &returned {
        crate::warehouse::serve_built(db, session, home).await?;
    }
    Ok(())
}

/// Lowers what component rows of an assembly order still need, each to its new amount, and hands
/// on what they no longer hold.
pub(crate) async fn shrink(
    session: &mut ClientSession,
    db: &Database,
    warehouse: Warehouse,
    rows: &[(Document, i32)],
) -> Result<()> {
    let mut freed = Vec::new();
    for (row, requested) in rows {
        let before = row.get_i32("reserved").map_err(Error::custom)?;
        let mut set = doc! {"requested": requested, "updatedAt": DateTime::now()};
        // An awaited part may have no stock pool yet: only what is held goes back to one.
        if before <= *requested {
            set.insert("outstanding", requested - before);
            guarded(session, db, row, doc! {"$set": set}).await?;
            continue;
        }
        let hold = rebalance(session, db, warehouse, row, *requested).await?;
        set.insert("outstanding", requested - hold.reserved);
        let back = Hold::read(row)?.give_back(before - hold.reserved);
        guarded(session, db, row, hold.update(set)?).await?;
        freed.push((stock_of(row)?, back));
    }
    hand_on(session, db, warehouse, freed).await
}

/// Applies one step. Returns the stock that got pieces back, and which of them were built from
/// a revision.
async fn run(
    session: &mut ClientSession,
    db: &Database,
    warehouse: Warehouse,
    fact: &OrderFact,
    rows: &[Document],
    step: Step,
) -> Result<Option<(Document, Vec<Drawn>)>> {
    let revision = i64::from(fact.revision);
    match step {
        Step::Allocate(index) => {
            let line = &fact.lines[index];
            let scope = scoped(warehouse.tenant, warehouse.organization);
            let key = line_key(&scope, fact.order_id, line.line_id);
            let stock = warehouse.stock_key(&line.sku, line.product_revision.as_deref());
            // Sales names only articles it sells, so the first order for an article opens its
            // stock, as its first receipt does.
            let offered = line.article_version.as_ref();
            let drawn = draw(session, db, &stock, line.requested, offered).await?;
            allocate(
                session,
                db,
                &stock,
                &key,
                line.requested,
                line.article_version.as_ref(),
            )
            .await?;
            let metadata = doc! {
                "sourceEventId": fact.message_id.to_string(),
                "actor": "inventory.sales-confirmed", "salesRevision": revision,
            };
            reservations(db)
                .update_one(
                    doc! {"_id": &key, "sourceEventId": {"$exists": false}},
                    doc! {"$set": metadata},
                )
                .session(&mut *session)
                .await?;
            crate::warehouse::note_drawn(db, session, &key, drawn).await?;
        }
        Step::Adjust { row, requested } => {
            let row = &rows[row];
            let before = row.get_i32("reserved").map_err(Error::custom)?;
            let offered = ArticleVersion::read(row, "offeredVersion")?;
            let stock = row.get_document("stock").map_err(Error::custom)?;
            let drawn = draw(session, db, stock, requested - before, offered.as_ref()).await?;
            let mut hold = rebalance(session, db, warehouse, row, requested).await?;
            hold.draw(drawn);
            let set = doc! {
                "requested": requested,
                "outstanding": requested - hold.reserved, "salesRevision": revision,
                "updatedAt": DateTime::now(),
            };
            guarded(session, db, row, hold.update(set)?).await?;
            if hold.reserved < before {
                let back = Hold::read(row)?.give_back(before - hold.reserved);
                return Ok(Some((stock_of(row)?, back)));
            }
        }
        Step::Release(row) => {
            let row = &rows[row];
            let released = row.get_i32("reserved").map_err(Error::custom)?;
            let withdrawn = row.get_i32("outstanding").map_err(Error::custom)?;
            // Nothing held, nothing to return: an awaited part may have no stock pool yet.
            if released > 0 {
                rebalance(session, db, warehouse, row, 0).await?;
            }
            guarded(
                session,
                db,
                row,
                doc! {"$set": {"reserved": 0, "outstanding": 0, "cancellation": {
                    "released": released, "withdrawnDemand": withdrawn,
                    "recordedAt": DateTime::now(), "actor": ACTOR,
                    "kind": fact.intent.name(), "salesRevision": revision,
                    "messageId": fact.message_id.to_string(),
                }}, "$unset": {stock::DRAWN: ""}},
            )
            .await?;
            if released > 0 {
                let back = Hold::read(row)?.give_back(released);
                return Ok(Some((stock_of(row)?, back)));
            }
        }
    }
    Ok(None)
}

fn stock_of(row: &Document) -> Result<Document> {
    row.get_document("stock").cloned().map_err(Error::custom)
}

/// Hands the free stock of a pool to its waiting order lines.
async fn serve_waiting(
    session: &mut ClientSession,
    db: &Database,
    warehouse: Warehouse,
    stock: &Document,
) -> Result<()> {
    let balance = db
        .collection::<Document>("balances")
        .find_one(doc! {"_id": stock})
        .session(&mut *session)
        .await?
        .ok_or_else(|| Error::custom("missing stock balance"))?;
    crate::order_receipt::serve(
        session,
        db,
        (warehouse.tenant, warehouse.organization),
        &balance,
        Pool::read(&balance)?,
    )
    .await?;
    Ok(())
}

/// Before a line reserves `wanted` pieces more: what is not free yet comes from pieces built
/// for stock.
async fn draw(
    session: &mut ClientSession,
    db: &Database,
    stock: &Document,
    wanted: i32,
    offered: Option<&ArticleVersion>,
) -> Result<Vec<Drawn>> {
    let free = match crate::warehouse::pool_row(db, session, stock, true).await? {
        Some(row) => {
            let mut pool = Pool::read(&row)?;
            if let Some(offered) = offered {
                pool.adopt(offered);
            }
            pool.compatible(offered).1
        }
        None => 0,
    };
    crate::warehouse::draw_built(db, session, stock, wanted - free, offered).await
}

/// Returns the row's reservation to the balance and reserves up to `requested` again.
/// Returns the new reserved amount.
async fn rebalance(
    session: &mut ClientSession,
    db: &Database,
    warehouse: Warehouse,
    row: &Document,
    requested: i32,
) -> Result<Hold> {
    let stock = row.get_document("stock").map_err(Error::custom)?;
    for (field, expected) in [
        ("tenantId", warehouse.tenant),
        ("organizationId", warehouse.organization),
    ] {
        if stock.get_str(field) != Ok(expected.to_string().as_str()) {
            return Err(Error::custom(stock_admission::Denied::InvalidIdentity));
        }
    }
    stock_admission::legacy(db, stock, session).await?;
    let balances = db.collection::<Document>("balances");
    let balance = balances
        .find_one(doc! {"_id": stock})
        .session(&mut *session)
        .await?
        .ok_or_else(|| Error::custom("missing stock balance"))?;
    let mut pool = Pool::read(&balance)?;
    if requested > 0
        && let Some(offered) = ArticleVersion::read(row, "offeredVersion")?
        && pool.adopt(&offered)
    {
        adopt_holds(db, stock, &offered.document(), session).await?;
    }
    let hold = pool.resize(row, requested)?;
    pool.save(session, db, &balance).await?;
    Ok(hold)
}

/// Updates the row only if its amounts are still as read.
async fn guarded(
    session: &mut ClientSession,
    db: &Database,
    row: &Document,
    change: Document,
) -> Result<()> {
    let mut filter = doc! {"_id": row.get("_id")};
    for field in ["requested", "reserved", "outstanding"] {
        filter.insert(field, row.get_i32(field).map_err(Error::custom)?);
    }
    let result = reservations(db)
        .update_one(filter, change)
        .session(&mut *session)
        .await?;
    if result.matched_count != 1 {
        return Err(Error::custom("reservation changed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consumer::OrderFact;

    const WAREHOUSE: Warehouse = Warehouse {
        tenant: Uuid::from_u128(1),
        organization: Uuid::from_u128(2),
        id: Uuid::from_u128(3),
    };

    fn line(id: u128, requested: i32) -> FactLine {
        FactLine {
            line_id: Uuid::from_u128(id),
            sku: "NM-2000".into(),
            product_revision: Some("A".into()),
            article_version: None,
            requested,
        }
    }

    fn fact(intent: Intent, lines: Vec<FactLine>) -> OrderFact {
        OrderFact {
            message_id: Uuid::from_u128(9),
            correlation_id: Uuid::from_u128(9),
            order_id: Uuid::from_u128(7),
            customer_id: None,
            revision: 3,
            intent,
            lines,
            whole_order: true,
            delivery_date: None,
        }
    }

    fn row(id: u128, requested: i32) -> Document {
        let scope = scoped(WAREHOUSE.tenant, WAREHOUSE.organization);
        doc! {
            "_id": line_key(&scope, Uuid::from_u128(7), Uuid::from_u128(id)),
            "stock": WAREHOUSE.stock_key("NM-2000", Some("A")),
            "requested": requested, "reserved": requested, "outstanding": 0,
            "schemaVersion": 1, "createdAt": DateTime::from_millis(0),
            "actor": "inventory.sales-confirmed", "sourceEventId": "x",
        }
    }

    #[test]
    fn changes_preserve_the_offered_version_even_if_reserved_stock_differs() {
        let version = doc! {"articleId": Uuid::from_u128(20).to_string(),
        "versionId": Uuid::from_u128(21).to_string(), "label": "v1.1"};
        let mut saved = row(10, 2);
        saved.insert("stock", WAREHOUSE.stock_key("NM-2000", None));
        saved.insert("offeredVersion", version.clone());
        saved.insert(
            "articleVersion",
            doc! {"articleId": Uuid::from_u128(20).to_string(),
            "versionId": Uuid::from_u128(22).to_string(), "label": "v1.2"},
        );
        let mut wanted = line(10, 3);
        wanted.product_revision = None;
        wanted.article_version = Some(mongodb::bson::from_document(version).unwrap());
        let mut change = fact(Intent::Changed, vec![wanted]);
        let original = intent(WAREHOUSE, &change);
        let rows = [saved];
        assert!(matches!(plan(WAREHOUSE, &change, &rows), Ok(Ok(_))));
        change.lines[0].article_version = None;
        assert_ne!(intent(WAREHOUSE, &change), original);
        assert_eq!(
            plan(WAREHOUSE, &change, &rows).unwrap(),
            Err("line-conflict")
        );
    }

    #[test]
    fn plans_new_changed_and_removed_lines() {
        let rows = [row(10, 2), row(11, 3), row(12, 1)];
        let change = fact(Intent::Changed, vec![line(10, 2), line(11, 5), line(13, 1)]);
        assert_eq!(
            plan(WAREHOUSE, &change, &rows).unwrap(),
            Ok(vec![
                Step::Release(2),
                Step::Adjust {
                    row: 1,
                    requested: 5
                },
                Step::Allocate(2),
            ])
        );
        let cancel = fact(Intent::Cancelled, vec![line(10, 2), line(11, 3)]);
        assert_eq!(
            plan(WAREHOUSE, &cancel, &rows).unwrap(),
            Ok(vec![Step::Release(0), Step::Release(1), Step::Release(2)])
        );
        let same = fact(
            Intent::Confirmed,
            vec![line(10, 2), line(11, 3), line(12, 1)],
        );
        assert_eq!(plan(WAREHOUSE, &same, &rows).unwrap(), Ok(vec![]));
        let mut released = row(12, 1);
        released.insert("cancellation", doc! {"released": 1});
        assert_eq!(
            plan(WAREHOUSE, &cancel, &[released.clone()]).unwrap(),
            Ok(vec![])
        );
        let mut first_line = fact(Intent::Confirmed, vec![line(13, 1)]);
        first_line.whole_order = false;
        assert_eq!(
            plan(WAREHOUSE, &first_line, &rows).unwrap(),
            Ok(vec![Step::Allocate(0)])
        );
        let again = fact(Intent::Changed, vec![line(12, 1)]);
        assert_eq!(
            plan(WAREHOUSE, &again, &[released]).unwrap(),
            Err("line-conflict")
        );
    }

    #[test]
    fn leaves_lines_held_by_warehouse_work_alone() {
        for field in [
            "materialPlanId",
            "allocation",
            "fulfillment",
            "productionGuard",
        ] {
            let mut held = row(11, 3);
            held.insert(field, "x");
            let rows = [row(10, 2), held];
            for change in [
                fact(Intent::Changed, vec![line(10, 2), line(11, 4)]),
                fact(Intent::Changed, vec![line(10, 2)]),
                fact(Intent::Cancelled, vec![line(10, 2), line(11, 3)]),
            ] {
                assert_eq!(
                    plan(WAREHOUSE, &change, &rows).unwrap(),
                    Err("line-in-progress"),
                    "{field}"
                );
            }
            let unchanged = fact(Intent::Changed, vec![line(10, 1), line(11, 3)]);
            assert_eq!(
                plan(WAREHOUSE, &unchanged, &rows).unwrap(),
                Ok(vec![Step::Adjust {
                    row: 0,
                    requested: 1
                }])
            );
        }
        let mut other = line(10, 2);
        other.sku = "NM-1000".into();
        assert_eq!(
            plan(
                WAREHOUSE,
                &fact(Intent::Changed, vec![other]),
                &[row(10, 2)]
            )
            .unwrap(),
            Err("line-conflict")
        );
    }

    #[test]
    fn a_partly_shipped_line_only_shrinks_down_to_what_shipped() {
        let mut shipped = row(11, 1);
        shipped.insert("shipped", 2);
        assert!(!plain(&shipped) && plain_or_shipped(&shipped));
        assert_eq!(ordered(&shipped), Some(3));
        let rows = [row(10, 2), shipped];
        let unchanged = fact(Intent::Changed, vec![line(10, 1), line(11, 3)]);
        assert_eq!(
            plan(WAREHOUSE, &unchanged, &rows).unwrap(),
            Ok(vec![Step::Adjust {
                row: 0,
                requested: 1
            }])
        );
        for change in [
            fact(Intent::Changed, vec![line(10, 2), line(11, 4)]),
            fact(Intent::Changed, vec![line(10, 2)]),
            fact(Intent::Cancelled, vec![line(10, 2), line(11, 3)]),
        ] {
            assert_eq!(
                plan(WAREHOUSE, &change, &rows).unwrap(),
                Err("line-in-progress")
            );
        }
        // The customer no longer wants the rest: the line shrinks to what shipped, never below.
        let rest = fact(Intent::Changed, vec![line(10, 2), line(11, 2)]);
        assert_eq!(
            plan(WAREHOUSE, &rest, &rows).unwrap(),
            Ok(vec![Step::Adjust {
                row: 1,
                requested: 0
            }])
        );
        let below = fact(Intent::Changed, vec![line(10, 2), line(11, 1)]);
        assert_eq!(
            plan(WAREHOUSE, &below, &rows).unwrap(),
            Err("below-shipped")
        );
        let mut held = row(12, 1);
        held.insert("materialPlanId", "x");
        assert!(!plain_or_shipped(&held));
    }

    #[test]
    fn a_redelivered_v1_confirmation_matches_its_old_inbox_intent() {
        let confirmed = fact(Intent::Confirmed, vec![line(10, 2)]);
        let old = line_intent(WAREHOUSE, &confirmed).unwrap();
        assert_eq!(old.get_i32("requested"), Ok(2));
        assert!(
            line_intent(
                WAREHOUSE,
                &fact(Intent::Changed, vec![line(1, 1), line(2, 1)])
            )
            .is_none()
        );
        let intent = intent(WAREHOUSE, &confirmed);
        assert_eq!(intent.get_str("kind"), Ok("confirmed"));
        assert_eq!(intent.get_array("lines").unwrap().len(), 1);
    }
}
