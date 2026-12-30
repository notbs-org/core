//! Where each customer order stands: its stage in the company's order process and how it is
//! doing (ok, at risk, blocked), for the order board and the process bar of the order file.
//!
//! The stage comes from what Sales keeps (confirmation, shipments, invoices, payments). Before
//! anything ships, Procurement's view of the order adds the supply: whether every part is
//! reserved or on order (else blocked) and whether a purchase order is due after the order
//! (at risk). Procurement is read with the caller's token; without it the order stays in
//! procurement and the board names Procurement as incomplete.
//!
//! An order line built by an open assembly order is at risk when the assembly is ready after
//! the delivery date: Procurement dates it as the day its last component is there (a supplier's
//! confirmed date, else the expected one) plus the assembly lead time. Manufacturing names the
//! assembly order. The supplier's date is entered once, on the purchase order.
//!
//! An order is in production once nothing is left to buy and the company still builds, or as
//! soon as its work has begun. Its work steps put it at risk like a late assembly, but only the
//! steps a person looked after: hours nobody reports on would make every order late.
use crate::{
    READ, Sales, invoice, scope, storage,
    store::{
        SavedOrder,
        invoice::SavedInvoice,
        timeline::{INVOICE, ORDER},
    },
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    routing::get,
};
use futures_util::{
    FutureExt, StreamExt,
    future::{BoxFuture, Shared, WeakShared},
    stream,
};
use nabs_identity::Scope;
use nabs_owner_http::{
    Method, Request, Scope as OwnerScope,
    hyper_transport::{Peer, check_no_store_json_response},
};
use nabs_record_file::{
    Actor, RecordRef, Title,
    stage::{Board, Health, NextStep, Progress, Reason, RecordStage, Stage},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use time::{Date, OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use crate::domain::{Fulfillment, ServiceStatus, ShipmentStatus, Status, fulfillment, parse_date};

const OWNER_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// The workload names every open order with its steps.
const MAX_WORKLOAD_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const PROCUREMENT: (&str, &str) = ("procurement:8094", "procurement");
const MANUFACTURING: (&str, &str) = ("manufacturing:8090", "manufacturing");
/// Registry knows who took over an open step (#826); it is optional, so without it cards have
/// no assignee.
pub(crate) const REGISTRY: (&str, &str) = ("registry-peer:8096", "registry-peer:8096");
/// Orders a board shows: the open ones first, and of those the ones whose work ends too late.
const MAX_ORDERS: usize = 300;
/// A page asks for the board, the tasks and their number at once; what is asked for this soon
/// after another one began shares its answer.
const SAME_MOMENT: Duration = Duration::from_secs(1);
const PARALLEL_LOOKUPS: usize = 8;

const ASSEMBLY_ORDER: &str = "assembly-order";
const RECEIVED: &str = "received";
const PROCUREMENT_STAGE: &str = "procurement";
const PRODUCTION: &str = "production";
const SHIPMENT: &str = "shipment";
const INVOICING: &str = "invoicing";
const PAYMENT: &str = "payment";
const DONE: &str = "done";

/// The company's customer order process. Who only buys and sells has no production.
fn stages(production: bool) -> Vec<Stage> {
    [
        (RECEIVED, "Order received"),
        (PROCUREMENT_STAGE, "Procurement"),
        (PRODUCTION, "Production"),
        (SHIPMENT, "Shipment"),
        (INVOICING, "Invoicing"),
        (PAYMENT, "Payment"),
        (DONE, "Done"),
    ]
    .into_iter()
    .filter(|(id, _)| production || *id != PRODUCTION)
    .map(|(id, text)| Stage::new(ORDER, id, text))
    .collect()
}

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route("/v1/sales/board/{kind}", get(board))
        .route("/v1/sales/stage/{kind}/{id}", get(one))
}

/// What Procurement knows about the supply of one order.
#[derive(Default)]
pub(crate) struct Supply {
    /// Parts whose need is reserved in full, of all parts; for an order with one part its
    /// pieces. `None` without availability.
    parts: Option<(u32, u32)>,
    /// Everything the order's own lines still need is reserved: only parts to be fitted later
    /// may be missing.
    shippable: bool,
    /// Parts nobody reserved or ordered.
    missing: u32,
    /// Those parts: SKU and missing pieces, in the order of the Sales lines.
    missing_parts: Vec<(String, i64)>,
    /// How the first missing part can come: bought, assembled or not yet at all.
    first_missing: Source,
    purchases: Vec<Purchase>,
    /// Open assembly orders of the order with the day they are ready.
    assemblies: Vec<Assembly>,
    /// An assembly order of the order is open.
    assembling: bool,
    /// The order's work steps on the machines.
    work: Option<Work>,
}

/// What the workload says about the work steps of one order.
#[derive(Clone, Default)]
struct Work {
    open: bool,
    /// A step began or is done, or some pieces are finished.
    begun: bool,
    /// The day the last step ends when that is too late for the delivery date; only of steps a
    /// person saved or reported on.
    late: Option<String>,
}

impl Supply {
    /// Building is what the order waits for, not buying.
    fn producing(&self) -> bool {
        let work = self.work.as_ref();
        work.is_some_and(|work| work.begun && work.open)
            || self.missing == 0
                && self.purchases.is_empty()
                && (self.assembling || work.is_some_and(|work| work.open))
    }
}

/// How a missing part can come in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Source {
    /// Bought with the purchase proposal.
    #[default]
    Buy,
    /// An order line with a released bill of materials: an assembly order builds it.
    Assemble,
    /// A component the company builds itself.
    Build,
    /// The purchase proposal cannot buy it: the article has no preferred supplier or price.
    NoSupplier,
    /// The person asking may not see purchase prices; someone who buys orders it.
    Buyer,
}

/// An open assembly order and when it can be finished, as Procurement dates it.
pub(crate) struct Assembly {
    record: RecordRef,
    /// The day the finished pieces are there.
    ready: String,
    lead_time_days: String,
    /// The component that comes last, the day it is there and the purchase order it is on.
    part: String,
    parts_date: String,
    purchase: Option<RecordRef>,
    /// `confirmed` by the supplier or `expected`.
    date_basis: Option<String>,
    /// Where the part comes from when it is on no purchase order.
    supply: Option<String>,
    /// That day once it has passed: the part is late and nobody knows when it comes.
    was_due: Option<String>,
}

pub(crate) struct Purchase {
    record: RecordRef,
    /// The supplier's confirmed date, else the expected date.
    due: String,
    /// The supplier gave this day.
    confirmed: bool,
    overdue: bool,
    /// Not sent to the supplier yet.
    draft: bool,
    supplier: Option<String>,
}

fn reason(severity: Health, key: &str, text: String, params: &[(&str, &str)]) -> Reason {
    Reason {
        severity,
        title: Title {
            key: key.to_owned(),
            params: params
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect::<BTreeMap<_, _>>(),
            text,
        },
        record: None,
        refs: Vec::new(),
    }
}

/// The card of one order with its next step; `None` for a cancelled order. `supply` is `None`
/// when Procurement was not asked or could not be read.
pub(crate) fn derive(
    order: &SavedOrder,
    invoices: &[&SavedInvoice],
    supply: Option<&Supply>,
    today: Date,
) -> Option<RecordStage> {
    let mut card = stage_of(order, invoices, supply, today)?;
    card.next_step = service_step(order, &card).or_else(|| next_step(&card, supply));
    Some(card)
}

/// Whether goods of the order still have to be shipped.
fn goods_open(state: &Fulfillment) -> bool {
    state.lines.iter().any(|line| !line.open.value.is_zero())
}

/// Once everything else is shipped and billed, the first service still to be done.
fn service_step(order: &SavedOrder, card: &RecordStage) -> Option<NextStep> {
    let current = order.current();
    let state = fulfillment(&current, &order.shipments, &order.services_done)?;
    if card.stage != SHIPMENT || goods_open(&state) {
        return None;
    }
    let open = state
        .services
        .iter()
        .find(|service| service.status == ServiceStatus::Open)?;
    let lines = current.offer().lines();
    let name = lines.iter().find(|line| line.id == open.line_id)?.name();
    Some(step(
        "sales-order.next.do-service",
        format!("Do the service {name} and mark it done"),
        &[("service", name)],
        None,
    ))
}

fn step(key: &str, text: String, params: &[(&str, &str)], record: Option<RecordRef>) -> NextStep {
    NextStep {
        title: reason(Health::Ok, key, text, params).title,
        record,
    }
}

/// What to do next, from the card's reasons and the supply facts, most pressing first: confirm
/// a draft, order a part nobody ordered, send a drafted purchase order, chase a late supplier,
/// remind a late payer; else the stage's own step. Deterministic; the assistant may say more.
fn next_step(card: &RecordStage, supply: Option<&Supply>) -> Option<NextStep> {
    let param = |reason: &Reason, name: &str| reason.title.params.get(name).cloned();
    if card.stage == RECEIVED {
        return Some(step(
            "sales-order.next.confirm",
            "Confirm the order".to_owned(),
            &[],
            None,
        ));
    }
    if let Some(supply) = supply {
        if let Some((sku, missing)) = supply.missing_parts.first() {
            let missing = missing.to_string();
            let others = (supply.missing_parts.len() - 1).to_string();
            let more = match others.as_str() {
                "0" => String::new(),
                "1" => " (1 more article missing)".to_owned(),
                _ => format!(" ({others} more articles missing)"),
            };
            // The step names what is possible: assemble the line, set the article's supplier,
            // leave it to purchasing or order it from the purchase proposal.
            let (key, what) = match supply.first_missing {
                Source::Assemble => (
                    "sales-order.next.assemble-part",
                    format!("Create the assembly order for {missing} x {sku}"),
                ),
                Source::Build => (
                    "sales-order.next.build-part",
                    format!("Build {missing} x {sku}: the company makes this part itself"),
                ),
                Source::NoSupplier => (
                    "sales-order.next.set-supplier",
                    format!(
                        "Set the preferred supplier and purchase price of {sku}: the purchase proposal cannot order the {missing} missing yet"
                    ),
                ),
                Source::Buyer => (
                    "sales-order.next.ask-buyer",
                    "Someone from purchasing can order the missing parts".to_owned(),
                ),
                Source::Buy => (
                    "sales-order.next.order-part",
                    format!(
                        "Order {missing} x {sku}: nobody reserved or ordered it yet; create the purchase order from the purchase proposal"
                    ),
                ),
            };
            return Some(step(
                key,
                format!("{what}{more}"),
                &[("sku", sku), ("missing", &missing), ("more_parts", &others)],
                None,
            ));
        }
        if [PROCUREMENT_STAGE, PRODUCTION].contains(&card.stage.as_str())
            && let Some(draft) = supply.purchases.iter().find(|p| p.draft)
        {
            let supplier = draft.supplier.clone().unwrap_or_default();
            return Some(step(
                "sales-order.next.issue-purchase-order",
                format!("Send the drafted purchase order to {supplier}"),
                &[("supplier", &supplier), ("expected_date", &draft.due)],
                Some(draft.record.clone()),
            ));
        }
    }
    let supplier_of = |record: &Option<RecordRef>| {
        supply
            .zip(record.as_ref())
            .and_then(|(supply, record)| {
                supply
                    .purchases
                    .iter()
                    .find(|purchase| purchase.record.id == record.id)
            })
            .and_then(|purchase| purchase.supplier.clone())
            .unwrap_or_default()
    };
    for found in &card.reasons {
        let number = param(found, "purchase_order").unwrap_or_default();
        let supply_date = param(found, "supply_date").unwrap_or_default();
        let due = param(found, "due_date").unwrap_or_default();
        let supplier = supplier_of(&found.record);
        let was_due = param(found, "was_due");
        let next = match found.title.key.as_str() {
            "sales-order.reason.supply-after-due" => step(
                "sales-order.next.expedite-purchase-order",
                format!(
                    "Ask {supplier} to deliver {number} by {due} instead of {supply_date}, or agree a later delivery date with the customer"
                ),
                &[
                    ("purchase_order", &number),
                    ("supplier", &supplier),
                    ("supply_date", &supply_date),
                    ("due_date", &due),
                ],
                found.record.clone(),
            ),
            // Nobody knows yet when an overdue part comes, so there is no date to propose.
            "sales-order.reason.assembly-after-due" if was_due.is_none() => {
                let ready = param(found, "ready_date").unwrap_or_default();
                let part = param(found, "part").unwrap_or_default();
                if number.is_empty() {
                    return Some(step(
                        "sales-order.next.propose-new-date",
                        format!("Propose {ready} as the new delivery date to the customer"),
                        &[("ready_date", &ready), ("due_date", &due)],
                        None,
                    ));
                }
                step(
                    "sales-order.next.propose-date",
                    format!(
                        "Propose {ready} as the new delivery date to the customer, or ask {supplier} to deliver {part} earlier"
                    ),
                    &[
                        ("ready_date", &ready),
                        ("due_date", &due),
                        ("purchase_order", &number),
                        ("supplier", &supplier),
                        ("part", &part),
                    ],
                    None,
                )
            }
            "sales-order.reason.purchase-overdue" | "sales-order.reason.assembly-after-due" => {
                let since = was_due.unwrap_or(supply_date);
                step(
                    "sales-order.next.chase-purchase-order",
                    format!("Ask {supplier} when {number} arrives; it was due on {since}"),
                    &[
                        ("purchase_order", &number),
                        ("supplier", &supplier),
                        ("supply_date", &since),
                    ],
                    found.record.clone(),
                )
            }
            "sales-order.reason.work-after-due" => {
                let ready = param(found, "ready_date").unwrap_or_default();
                step(
                    "sales-order.next.advance-work",
                    format!(
                        "Bring the work forward, or agree a later delivery date with the customer: it ends on {ready}, delivery is on {due}"
                    ),
                    &[("ready_date", &ready), ("due_date", &due)],
                    None,
                )
            }
            "sales-order.reason.late" if card.stage == SHIPMENT => step(
                "sales-order.next.ship-late",
                format!("Ship the order now; its delivery date {due} has passed"),
                &[("due_date", &due)],
                None,
            ),
            "sales-order.reason.late" => step(
                "sales-order.next.agree-date",
                format!("Agree a new delivery date with the customer; {due} has passed"),
                &[("due_date", &due)],
                None,
            ),
            "sales-order.reason.invoice-overdue" => {
                let invoice = param(found, "invoice").unwrap_or_default();
                step(
                    "sales-order.next.remind-invoice",
                    format!("Remind the customer of invoice {invoice}, due on {due}"),
                    &[("invoice", &invoice), ("due_date", &due)],
                    found.record.clone(),
                )
            }
            _ => continue,
        };
        return Some(next);
    }
    match card.stage.as_str() {
        PROCUREMENT_STAGE => {
            let latest = supply?.purchases.iter().max_by(|a, b| a.due.cmp(&b.due))?;
            let number = latest.record.number.clone().unwrap_or_default();
            let supplier = latest.supplier.clone().unwrap_or_default();
            Some(step(
                "sales-order.next.await-goods",
                format!(
                    "Wait for {number} from {supplier}, expected on {}",
                    latest.due
                ),
                &[
                    ("purchase_order", &number),
                    ("supplier", &supplier),
                    ("supply_date", &latest.due),
                ],
                Some(latest.record.clone()),
            ))
        }
        PRODUCTION => Some(step(
            "sales-order.next.finish-work",
            "Build the order and report the finished pieces".to_owned(),
            &[],
            None,
        )),
        SHIPMENT => Some(step(
            "sales-order.next.ship",
            "Ship the order: every part is there".to_owned(),
            &[],
            None,
        )),
        INVOICING => Some(step(
            "sales-order.next.invoice",
            "Invoice what was delivered or done".to_owned(),
            &[],
            None,
        )),
        PAYMENT => Some(step(
            "sales-order.next.await-payment",
            "Wait for the customer's payment".to_owned(),
            &[],
            None,
        )),
        _ => None,
    }
}

fn stage_of(
    order: &SavedOrder,
    invoices: &[&SavedInvoice],
    supply: Option<&Supply>,
    today: Date,
) -> Option<RecordStage> {
    let current = order.current();
    let offer = current.offer();
    let due = current.delivery_date().map(str::to_owned);
    let mut card = RecordStage {
        record: order.record(),
        title: offer.customer().name().to_owned(),
        subtitle: Some(offer.total_amount().to_string()),
        stage: RECEIVED.to_owned(),
        severity: Health::Ok,
        severity_since: None,
        reasons: Vec::new(),
        due: due.clone(),
        due_unchecked: false,
        assignee: None,
        progress: None,
        file: format!("/v1/sales/orders/{}/file", current.id),
        next_step: None,
    };
    match current.status() {
        Status::Cancelled => return None,
        Status::Draft => return Some(card),
        Status::Confirmed => {}
    }
    let shipped = fulfillment(&current, &order.shipments, &order.services_done);
    let status = shipped
        .as_ref()
        .map_or(ShipmentStatus::NotShipped, |f| f.status);
    let late = due
        .as_deref()
        .and_then(parse_date)
        .is_some_and(|due| due < today);
    // When each reason began: the day after a passed date, else (parts nobody ordered, a
    // supplier date after the delivery date) the order's confirmation.
    let confirmed = current.confirmed_at().map(str::to_owned);
    let mut starts: Vec<(Health, Option<String>)> = Vec::new();
    // Also before the delivery: a progress invoice.
    let open: Vec<_> = invoices
        .iter()
        .map(|saved| (saved, saved.item(today)))
        .filter(|(_, item)| item.remaining.minor_units() != 0)
        .collect();
    for (saved, item) in &open {
        if item.due_date < today.to_string() {
            let mut overdue = reason(
                Health::AtRisk,
                "sales-order.reason.invoice-overdue",
                format!(
                    "Invoice {} was due on {}",
                    item.invoice_number, item.due_date
                ),
                &[
                    ("invoice", &item.invoice_number),
                    ("due_date", &item.due_date),
                ],
            );
            overdue.record = Some(saved.record());
            card.reason(overdue);
            starts.push((Health::AtRisk, day_after(&item.due_date)));
        }
    }
    match status {
        ShipmentStatus::Shipped => {
            let billed = current.is_internal()
                || order.billed_shipments().len() >= order.shipments.len()
                    && order.billed_services().len() >= order.services_done.len();
            let services_open = shipped.as_ref().is_some_and(|state| {
                let mut services = state.services.iter();
                services.any(|service| service.status == ServiceStatus::Open)
            });
            card.stage = if !billed {
                INVOICING
            } else if !open.is_empty() {
                PAYMENT
            } else if services_open {
                SHIPMENT
            } else {
                DONE
            }
            .to_owned();
            card.severity_since = since(&starts, card.severity);
            return Some(card);
        }
        ShipmentStatus::PartlyShipped | ShipmentStatus::NotShipped => {
            // Services need no parts: they only wait to be done.
            let goods = shipped.as_ref().is_some_and(goods_open);
            card.stage = if !goods || supply.is_some_and(|supply| supply.shippable) {
                SHIPMENT
            } else if supply.is_some_and(Supply::producing) {
                PRODUCTION
            } else {
                PROCUREMENT_STAGE
            }
            .to_owned();
        }
    }
    if let Some(lines) = shipped.as_ref().map(|f| &f.lines)
        && status == ShipmentStatus::PartlyShipped
    {
        card.progress = Some(Progress {
            done: lines
                .iter()
                .filter(|line| line.open.value.is_zero())
                .count() as u32,
            total: lines.len() as u32,
        });
    }
    if late {
        let due = due.as_deref().unwrap_or_default();
        card.reason(reason(
            Health::AtRisk,
            "sales-order.reason.late",
            format!("Delivery date {due} has passed"),
            &[("due_date", due)],
        ));
        starts.push((Health::AtRisk, day_after(due)));
    }
    if let Some(supply) = supply {
        if status == ShipmentStatus::NotShipped
            && let Some((ready, total)) = supply.parts
        {
            card.progress = Some(Progress { done: ready, total });
        }
        if supply.missing > 0 {
            let missing = supply.missing.to_string();
            let health = if supply.shippable {
                Health::AtRisk
            } else {
                Health::Blocked
            };
            card.reason(reason(
                health,
                "sales-order.reason.missing-parts",
                match supply.missing {
                    1 => "1 article is neither in stock nor ordered".to_owned(),
                    _ => format!("{missing} articles are neither in stock nor ordered"),
                },
                &[("parts", &missing)],
            ));
            starts.push((health, confirmed.clone()));
        }
        // A late part of an assembly: one reason naming the assembly order and the part.
        let mut held = Vec::new();
        for built in &supply.assemblies {
            let Some(due) = due.as_deref().filter(|due| built.ready.as_str() > *due) else {
                continue;
            };
            let number = built.record.number.clone().unwrap_or_default();
            let order = built
                .purchase
                .as_ref()
                .and_then(|purchase| purchase.number.clone())
                .unwrap_or_default();
            let basis = built.date_basis.clone().unwrap_or_default();
            let (arrives, name, date) = match &built.was_due {
                Some(was_due) => ("has been overdue since", "was_due", was_due),
                None => ("arrives on", "supply_date", &built.parts_date),
            };
            let days = if built.lead_time_days == "1" {
                "day"
            } else {
                "days"
            };
            let mut params = vec![
                ("assembly_order", number.as_str()),
                ("ready_date", &built.ready),
                ("due_date", due),
                ("part", &built.part),
                ("lead_time_days", &built.lead_time_days),
            ];
            // Without a purchase order nobody promised a day for the part.
            let part = match built.supply.as_deref() {
                None => {
                    params.extend([
                        (name, date.as_str()),
                        ("date_basis", &basis),
                        ("purchase_order", &order),
                    ]);
                    format!("{arrives} {date} ({basis} on {order})")
                }
                Some(supply) => {
                    params.push((supply, "1"));
                    match supply {
                        "own_build" => "is built in-house, its date is open",
                        "to_order" => "is not ordered yet",
                        _ => "is there",
                    }
                    .to_owned()
                }
            };
            let mut found = reason(
                Health::AtRisk,
                "sales-order.reason.assembly-after-due",
                format!(
                    "Assembly order {number} is ready on {} after the delivery date {due}: {} {part}, plus {} {days} of assembly",
                    built.ready, built.part, built.lead_time_days
                ),
                &params,
            );
            found.record.clone_from(&built.purchase);
            found.refs.push(built.record.clone());
            if let Some(purchase) = &built.purchase {
                held.push(purchase.id);
            }
            card.reason(found);
            starts.push((Health::AtRisk, confirmed.clone()));
        }
        // Once the date has passed, that is the reason.
        if !late
            && let Some(due) = due.as_deref()
            && let Some(ready) = supply.work.as_ref().and_then(|work| work.late.as_deref())
        {
            card.reason(reason(
                Health::AtRisk,
                "sales-order.reason.work-after-due",
                format!("The work ends on {ready}, too late for the delivery date {due}"),
                &[("ready_date", ready), ("due_date", due)],
            ));
            starts.push((Health::AtRisk, confirmed.clone()));
        }
        for purchase in &supply.purchases {
            let number = purchase.record.number.clone().unwrap_or_default();
            let mut start = None;
            let mut found = if purchase.overdue {
                start = day_after(&purchase.due);
                Some(reason(
                    Health::AtRisk,
                    "sales-order.reason.purchase-overdue",
                    format!("Purchase order {number} is overdue since {}", purchase.due),
                    &[("purchase_order", &number), ("supply_date", &purchase.due)],
                ))
            } else {
                None
            };
            if let Some(due) = due
                .as_deref()
                .filter(|due| purchase.due.as_str() > *due)
                .filter(|_| !held.contains(&purchase.record.id))
            {
                start = confirmed.clone();
                // Nobody ordered what a draft holds: its date promises nothing.
                let (key, text) = if purchase.draft {
                    (
                        "sales-order.reason.draft-after-due",
                        format!(
                            "A purchase order is still a draft; it plans the goods for {}, after the delivery date {due}",
                            purchase.due
                        ),
                    )
                } else {
                    (
                        "sales-order.reason.supply-after-due",
                        format!(
                            "Purchase order {number} is expected on {}{}, after the delivery date {due}",
                            purchase.due,
                            if purchase.confirmed {
                                ""
                            } else {
                                " (not confirmed by the supplier)"
                            }
                        ),
                    )
                };
                found = Some(reason(
                    Health::AtRisk,
                    key,
                    text,
                    &[
                        ("purchase_order", &number),
                        ("supply_date", &purchase.due),
                        ("due_date", due),
                        (
                            "date_basis",
                            if purchase.confirmed {
                                "confirmed"
                            } else {
                                "expected"
                            },
                        ),
                    ],
                ));
            }
            if let Some(mut found) = found {
                found.record = Some(purchase.record.clone());
                card.reason(found);
                starts.push((Health::AtRisk, start));
            }
        }
    }
    card.severity_since = since(&starts, card.severity);
    Some(card)
}

/// `YYYY-MM-DD` → the next day's start, when that date counts as passed.
fn day_after(date: &str) -> Option<String> {
    Some(format!("{}T00:00:00Z", parse_date(date)?.next_day()?))
}

/// Since when the card has its severity: the earliest start of a reason of that severity.
/// Derived from the facts on every read; nothing is noted.
fn since(starts: &[(Health, Option<String>)], severity: Health) -> Option<String> {
    starts
        .iter()
        .filter(|(health, _)| *health == severity && severity != Health::Ok)
        .filter_map(|(_, start)| OffsetDateTime::parse(start.as_deref()?, &Rfc3339).ok())
        .min()?
        .format(&Rfc3339)
        .ok()
}

// --- Procurement --------------------------------------------------------------------------

#[derive(Deserialize)]
struct Pieces {
    value: String,
}

impl Pieces {
    fn count(&self) -> Option<i64> {
        self.value.parse().ok()
    }
}

/// What is ready of an order with one article: its pieces, so "2 of 5" shows that a part
/// delivery is possible where "0 of 1" hides it.
fn pieces(ready: i64, needed: i64) -> (u32, u32) {
    let count = |value: i64| u32::try_from(value.max(0)).unwrap_or(u32::MAX);
    (count(ready.min(needed)), count(needed))
}

/// The reserved and needed pieces of the only article the order sells; its components do not
/// make it several. `None` with several articles, or when only components are left to reserve.
fn sold_alone(parts: &[PartAvailability], lines: &[String]) -> Option<(i64, i64)> {
    let mut sold = parts.iter().filter(|part| lines.contains(&part.sku));
    match (sold.next(), sold.next()) {
        (Some(part), None) => Some((part.reserved.count()?, part.needed.count()?)),
        _ => None,
    }
}

#[derive(Deserialize)]
struct PartAvailability {
    sku: String,
    needed: Pieces,
    reserved: Pieces,
    missing: Pieces,
    #[serde(default)]
    in_assembly: Option<Pieces>,
}

/// What a line of Procurement's delivery date proposal says about assembly.
#[derive(Deserialize)]
struct ProposedLine {
    #[serde(default)]
    sources: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Proposal {
    lines: Vec<ProposedLine>,
}

#[derive(Deserialize)]
struct LatestPart {
    sku: String,
    purchase_order_id: Option<Uuid>,
    purchase_order_number: Option<String>,
    date_basis: Option<String>,
    supply: Option<String>,
    was_due: Option<String>,
}

#[derive(Deserialize)]
struct AssemblySource {
    date: String,
    assembly_order_id: Uuid,
    lead_time_days: u16,
    parts_date: String,
    latest_part: LatestPart,
}

#[derive(Deserialize)]
struct AssemblyOrder {
    id: Uuid,
    assembly_order_number: String,
}

#[derive(Deserialize)]
struct AssemblyPage {
    items: Vec<AssemblyOrder>,
}

/// The open assembly orders of an order, dated by Procurement and named by Manufacturing.
/// Without either read nothing is known about them; the order is not put at risk on a guess.
async fn assemblies(order: Uuid, bearer: &HeaderValue, scope: OwnerScope) -> Vec<Assembly> {
    let (proposal, named) = tokio::join!(
        fetch::<Proposal>(
            format!("/v1/procurement/sales-orders/{order}/delivery-date-proposal"),
            None,
            bearer,
            scope,
        ),
        fetch_from::<AssemblyPage>(
            MANUFACTURING,
            "/v1/manufacturing/assembly-orders".to_owned(),
            Some(serde_json::json!({"sales_order_id": order.to_string(), "state": "open"})),
            bearer,
            scope,
        ),
    );
    let Some(proposal) = proposal else {
        return Vec::new();
    };
    let named = named.map_or_else(Vec::new, |page| page.items);
    proposal
        .lines
        .into_iter()
        .flat_map(|line| line.sources)
        .filter(|source| source.get("source").and_then(|s| s.as_str()) == Some("assembly"))
        .filter_map(|source| serde_json::from_value::<AssemblySource>(source).ok())
        .map(|source| {
            let number = named
                .iter()
                .find(|order| order.id == source.assembly_order_id)
                .map(|order| order.assembly_order_number.as_str());
            let part = source.latest_part;
            Assembly {
                record: RecordRef::new(ASSEMBLY_ORDER, source.assembly_order_id, number),
                ready: source.date,
                lead_time_days: source.lead_time_days.to_string(),
                part: part.sku,
                parts_date: source.parts_date,
                purchase: part.purchase_order_id.map(|id| {
                    RecordRef::new(
                        crate::store::timeline::PURCHASE_ORDER,
                        id,
                        part.purchase_order_number.as_deref(),
                    )
                }),
                date_basis: part.date_basis,
                supply: part.supply,
                was_due: part.was_due,
            }
        })
        .collect()
}

/// Whether pieces were built for an order. Without the read nobody knows, and the order file
/// says nothing of production.
async fn built(order: Uuid, bearer: &HeaderValue, scope: OwnerScope) -> bool {
    fetch_from::<AssemblyPage>(
        MANUFACTURING,
        "/v1/manufacturing/assembly-orders".to_owned(),
        Some(serde_json::json!({"sales_order_id": order.to_string(), "state": "completed"})),
        bearer,
        scope,
    )
    .await
    .is_some_and(|page| !page.items.is_empty())
}

#[derive(Deserialize)]
struct Availability {
    parts: Vec<PartAvailability>,
}

#[derive(Deserialize)]
struct SupplierConfirmation {
    delivery_date: String,
}

#[derive(Deserialize)]
struct PurchaseSupplier {
    name: String,
}

#[derive(Deserialize)]
struct PurchaseOrder {
    supplier: Option<PurchaseSupplier>,
    purchase_order_id: Uuid,
    purchase_order_number: Option<String>,
    state: String,
    expected_date: String,
    overdue: bool,
    confirmation: Option<SupplierConfirmation>,
}

#[derive(Deserialize)]
struct PurchasePage {
    items: Vec<PurchaseOrder>,
}

async fn fetch<T: serde::de::DeserializeOwned>(
    path: String,
    query: Option<serde_json::Value>,
    bearer: &HeaderValue,
    scope: OwnerScope,
) -> Option<T> {
    fetch_from(PROCUREMENT, path, query, bearer, scope).await
}

pub(crate) async fn fetch_from<T: serde::de::DeserializeOwned>(
    owner: (&str, &str),
    path: String,
    query: Option<serde_json::Value>,
    bearer: &HeaderValue,
    scope: OwnerScope,
) -> Option<T> {
    fetch_up_to(owner, path, query, bearer, scope, MAX_RESPONSE_BYTES).await
}

async fn fetch_up_to<T: serde::de::DeserializeOwned>(
    (address, host): (&str, &str),
    path: String,
    query: Option<serde_json::Value>,
    bearer: &HeaderValue,
    scope: OwnerScope,
    bytes: usize,
) -> Option<T> {
    let peer = Peer::new(address, host, OWNER_TIMEOUT).ok()?;
    let request = Request {
        method: Method::Get,
        path,
        query,
        body: None,
    };
    let result = peer.send(bearer, scope, request, bytes, &[200]).await;
    check_no_store_json_response(result, bytes, &[200]).ok()
}

#[derive(Deserialize)]
struct UnresolvedPart {
    sku: String,
    reason: String,
}

#[derive(Deserialize)]
struct PurchaseProposal {
    unresolved: Vec<UnresolvedPart>,
}

#[derive(Deserialize)]
struct Assemblable {
    sku: String,
    assemblable: bool,
}

#[derive(Deserialize)]
struct AssemblablePage {
    items: Vec<Assemblable>,
}

/// How a missing part can come in: an order line Manufacturing can assemble is assembled; a
/// part the purchase proposal leaves unresolved needs its purchasing data first. Without either
/// read the part is bought, as before.
async fn source(
    order: Uuid,
    sku: &str,
    line: bool,
    bearer: &HeaderValue,
    scope: OwnerScope,
) -> Source {
    if line {
        let page = fetch_from::<AssemblablePage>(
            MANUFACTURING,
            "/v1/manufacturing/assemblable-articles".to_owned(),
            Some(serde_json::json!({"skus": sku})),
            bearer,
            scope,
        )
        .await;
        if page.is_some_and(|page| page.items.iter().any(|a| a.sku == sku && a.assemblable)) {
            return Source::Assemble;
        }
    }
    let proposal = fetch::<PurchaseProposal>(
        format!("/v1/procurement/sales-orders/{order}/purchase-proposal"),
        None,
        bearer,
        scope,
    )
    .await;
    let unresolved = proposal.map_or_else(Vec::new, |proposal| proposal.unresolved);
    match unresolved.iter().find(|part| part.sku == sku) {
        Some(part) if part.reason == "purchase_price_withheld" => Source::Buyer,
        Some(part) if part.reason == "assembled" => Source::Build,
        Some(_) => Source::NoSupplier,
        None => Source::Buy,
    }
}

/// Procurement's view of one order's supply, or `None` when it cannot be read. `lines` are the
/// SKUs of the order's lines.
async fn supply(
    order: Uuid,
    lines: &[String],
    bearer: &HeaderValue,
    scope: OwnerScope,
) -> Option<Supply> {
    let (availability, purchases) = tokio::join!(
        fetch::<Availability>(
            format!("/v1/procurement/sales-orders/{order}/availability"),
            None,
            bearer,
            scope,
        ),
        fetch::<PurchasePage>(
            "/v1/procurement/order-purchase-orders".to_owned(),
            Some(serde_json::json!({"sales_order_id": order.to_string(), "limit": 50})),
            bearer,
            scope,
        ),
    );
    let (availability, purchases) = (availability?, purchases?);
    let assembling = availability
        .parts
        .iter()
        .any(|part| part.in_assembly.as_ref().and_then(Pieces::count) > Some(0));
    let mut parts = (0, 0);
    let mut shippable = true;
    let mut missing = 0;
    let mut missing_parts = Vec::new();
    for part in &availability.parts {
        let (needed, reserved, short) = (
            part.needed.count()?,
            part.reserved.count()?,
            part.missing.count()?,
        );
        parts.1 += 1;
        if reserved >= needed {
            parts.0 += 1;
        } else if lines.contains(&part.sku) {
            shippable = false;
        }
        if short > 0 {
            missing += 1;
            missing_parts.push((part.sku.clone(), short));
        }
    }
    if let Some((reserved, needed)) = sold_alone(&availability.parts, lines) {
        parts = pieces(reserved, needed);
    }
    let (assemblies, first_missing) = tokio::join!(
        async {
            if assembling {
                assemblies(order, bearer, scope).await
            } else {
                Vec::new()
            }
        },
        async {
            match missing_parts.first() {
                Some((sku, _)) => source(order, sku, lines.contains(sku), bearer, scope).await,
                None => Source::Buy,
            }
        }
    );
    let purchases = purchases
        .items
        .into_iter()
        .filter(|order| matches!(order.state.as_str(), "draft" | "issued" | "partly_received"))
        .map(|order| Purchase {
            record: RecordRef::new(
                crate::store::timeline::PURCHASE_ORDER,
                order.purchase_order_id,
                order.purchase_order_number.as_deref(),
            ),
            confirmed: order.confirmation.is_some(),
            due: order
                .confirmation
                .map_or(order.expected_date, |confirmation| {
                    confirmation.delivery_date
                }),
            overdue: order.overdue,
            draft: order.state == "draft",
            supplier: order.supplier.map(|supplier| supplier.name),
        })
        .collect();
    Some(Supply {
        parts: Some(parts),
        shippable,
        missing,
        missing_parts,
        first_missing,
        purchases,
        assemblies,
        assembling,
        work: None,
    })
}

#[derive(Deserialize)]
struct WorkStep {
    begun: Option<serde::de::IgnoredAny>,
    done: Option<serde::de::IgnoredAny>,
    built: Option<BuiltPieces>,
}

#[derive(Deserialize)]
struct BuiltPieces {
    finished: u32,
    total: u32,
}

impl WorkStep {
    fn done(&self) -> bool {
        self.done.is_some()
            || (self.built.as_ref())
                .is_some_and(|pieces| pieces.total > 0 && pieces.finished >= pieces.total)
    }
    fn begun(&self) -> bool {
        self.begun.is_some() || self.done() || self.built.as_ref().is_some_and(|b| b.finished > 0)
    }
}

#[derive(Deserialize)]
struct WorkJob {
    kind: String,
    id: Uuid,
    ready: Option<String>,
    late: bool,
    revision: u32,
    steps: Vec<WorkStep>,
}

impl From<WorkJob> for Work {
    fn from(job: WorkJob) -> Self {
        let begun = job.steps.iter().any(WorkStep::begun);
        Self {
            open: job.steps.iter().any(|step| !step.done()),
            begun,
            late: job
                .ready
                .filter(|_| job.late && (begun || job.revision > 0)),
        }
    }
}

#[derive(Deserialize)]
struct WorkloadPage {
    jobs: Vec<WorkJob>,
}

/// The work steps of the open orders. Without the company function or the permission nothing is
/// known about them, and the cards say what they said before.
async fn work(bearer: &HeaderValue, scope: OwnerScope) -> BTreeMap<Uuid, Work> {
    let page = fetch_up_to::<WorkloadPage>(
        MANUFACTURING,
        "/v1/manufacturing/workload".to_owned(),
        Some(serde_json::json!({"weeks": 1})),
        bearer,
        scope,
        MAX_WORKLOAD_BYTES,
    )
    .await;
    page.map_or_else(BTreeMap::new, |page| {
        page.jobs
            .into_iter()
            .filter(|job| job.kind == "order")
            .map(|job| (job.id, Work::from(job)))
            .collect()
    })
}

// --- Registry: who took a step over --------------------------------------------------------

#[derive(Deserialize)]
struct TakenBy {
    id: String,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Taken {
    kind: String,
    record_id: Uuid,
    taken_over_by: TakenBy,
}

#[derive(Deserialize)]
struct TakenPage {
    items: Vec<Taken>,
}

/// Take-overs of order steps, read with the caller's token; none when Registry is not there.
async fn takers(bearer: &HeaderValue, scope: OwnerScope) -> Vec<Taken> {
    fetch_from::<TakenPage>(
        REGISTRY,
        "/v1/workspace/tasks/taken-over".to_owned(),
        Some(serde_json::json!({"record_kind": ORDER})),
        bearer,
        scope,
    )
    .await
    .map_or_else(Vec::new, |page| page.items)
}

/// Whether the work item kind is the card's current step; a take-over of a step that is done
/// does not name the person any more.
fn current_step(kind: &str, card: &RecordStage) -> bool {
    match kind {
        "sales-order-confirm" => card.stage == RECEIVED,
        "sales-order-blocked" => card.stage != RECEIVED && card.severity == Health::Blocked,
        "sales-order-at-risk" => card.stage != RECEIVED && card.severity == Health::AtRisk,
        _ => false,
    }
}

pub(crate) fn assign(cards: &mut [RecordStage], taken: &[Taken]) {
    for card in cards {
        card.assignee = taken
            .iter()
            .find(|taken| taken.record_id == card.record.id && current_step(&taken.kind, card))
            .map(|taken| Actor {
                id: Some(taken.taken_over_by.id.clone()),
                name: taken.taken_over_by.name.clone(),
            });
    }
}

// --- HTTP ---------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BoardQuery {
    stage: Option<String>,
    severity: Option<Health>,
    customer_id: Option<Uuid>,
    /// `YYYY-MM-DD`, inclusive.
    due_from: Option<String>,
    due_to: Option<String>,
    /// Only cards with an open step: a draft to confirm, an order blocked or at risk, or one
    /// ready to ship. One read for the Workspace's work instead of one per filter.
    open_step: Option<bool>,
}

/// One order's stage, with the process it moves through.
#[derive(Serialize)]
struct OneStage {
    stages: Vec<Stage>,
    item: RecordStage,
    incomplete: Vec<String>,
}

#[derive(Clone)]
struct Reader {
    scope: Scope,
    invoices: bool,
    bearer: HeaderValue,
}

impl Reader {
    /// The same person in the same company; the rest of the rights follow from the token.
    fn is(&self, other: &Self) -> bool {
        (self.scope.tenant, self.scope.organization, &self.bearer)
            == (other.scope.tenant, other.scope.organization, &other.bearer)
    }
}

/// The orders a board is about.
#[derive(Clone, PartialEq)]
struct Asked {
    customer: Option<Uuid>,
    due_from: Option<String>,
    due_to: Option<String>,
}

/// The cards of these orders, before the filters for stage and health.
struct Cards {
    cards: Vec<RecordStage>,
    production: bool,
    truncated: bool,
    incomplete: Vec<String>,
}

type Reading = BoxFuture<'static, Result<Arc<Cards>, StatusCode>>;

struct Running {
    reader: Reader,
    asked: Asked,
    since: Instant,
    reading: WeakShared<Reading>,
}

/// The boards being read right now.
#[derive(Clone, Default)]
pub(crate) struct Boards(Arc<Mutex<Vec<Running>>>);

impl Boards {
    /// The answer to a question the same person asked just now, else a new one. Nothing is
    /// kept: once everybody who waited has the answer, the next question reads again.
    fn share(
        &self,
        reader: &Reader,
        asked: &Asked,
        read: impl FnOnce() -> Reading,
    ) -> Shared<Reading> {
        let mut running = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        running.retain(|other| {
            other.since.elapsed() < SAME_MOMENT && other.reading.upgrade().is_some()
        });
        if let Some(reading) = running
            .iter()
            .find(|other| other.reader.is(reader) && other.asked == *asked)
            .and_then(|other| other.reading.upgrade())
        {
            return reading;
        }
        let reading = read().shared();
        running.extend(reading.downgrade().map(|weak| Running {
            reader: reader.clone(),
            asked: asked.clone(),
            since: Instant::now(),
            reading: weak,
        }));
        reading
    }
}

fn reader(app: &Sales, headers: &HeaderMap, kind: &str) -> Result<Reader, StatusCode> {
    if kind != ORDER {
        return Err(StatusCode::NOT_FOUND);
    }
    let scope = scope(&app.auth, headers, READ)?;
    Ok(Reader {
        scope,
        invoices: scope_ok(app, headers, invoice::VIEW),
        bearer: headers
            .get(header::AUTHORIZATION)
            .cloned()
            .ok_or(StatusCode::UNAUTHORIZED)?,
    })
}

fn scope_ok(app: &Sales, headers: &HeaderMap, permission: &str) -> bool {
    scope(&app.auth, headers, permission).is_ok()
}

pub(crate) fn owner(scope: Scope) -> OwnerScope {
    OwnerScope {
        tenant_id: scope.tenant,
        organization_id: scope.organization,
    }
}

/// Whether Procurement is needed to place the order: confirmed and goods still to be shipped.
fn needs_supply(order: &SavedOrder) -> bool {
    let current = order.current();
    current.status() == Status::Confirmed
        && fulfillment(&current, &order.shipments, &order.services_done)
            .as_ref()
            .is_some_and(goods_open)
}

/// The cards of these orders, reading Procurement for those not shipped in full yet, and
/// whether the company builds any of them.
async fn cards(
    orders: &[SavedOrder],
    invoices: &[SavedInvoice],
    reader: &Reader,
    today: Date,
    mut work: BTreeMap<Uuid, Work>,
    incomplete: &mut Vec<String>,
) -> (Vec<RecordStage>, bool) {
    let scope = owner(reader.scope);
    let wanted: Vec<Option<(Uuid, Vec<String>)>> = orders
        .iter()
        .map(|order| {
            needs_supply(order).then(|| {
                let lines = order.current();
                let skus = lines
                    .offer()
                    .lines()
                    .iter()
                    .map(|line| line.sku().to_owned())
                    .collect();
                (order.draft.id, skus)
            })
        })
        .collect();
    let lookups = wanted.into_iter().map(|id| {
        let bearer = reader.bearer.clone();
        async move {
            match id {
                Some((id, lines)) => supply(id, &lines, &bearer, scope).await,
                None => None,
            }
        }
    });
    let mut supplies: Vec<Option<Supply>> = stream::iter(lookups)
        .buffered(PARALLEL_LOOKUPS)
        .collect()
        .await;
    for (order, supply) in orders.iter().zip(&mut supplies) {
        if let Some(supply) = supply {
            supply.work = work.remove(&order.draft.id);
        }
    }
    let builds = |supply: &Supply| {
        supply.assembling || supply.work.as_ref().is_some_and(|w| w.open || w.begun)
    };
    let production = supplies.iter().flatten().any(builds);
    let mut cards = Vec::new();
    for (order, supply) in orders.iter().zip(&supplies) {
        if needs_supply(order) && supply.is_none() && !incomplete.iter().any(|o| o == "procurement")
        {
            incomplete.push("procurement".to_owned());
        }
        let mine: Vec<&SavedInvoice> = invoices
            .iter()
            .filter(|saved| saved.invoice.order_id == order.draft.id)
            .collect();
        if let Some(mut card) = derive(order, &mine, supply.as_ref(), today) {
            // No warning is no all-clear when nobody could look at the parts.
            if needs_supply(order) && supply.is_none() {
                card.due_unchecked = true;
                card.reasons.push(reason(
                    Health::Ok,
                    "sales-order.reason.date-unchecked",
                    "Whether the delivery date holds could not be checked".to_owned(),
                    &[],
                ));
            }
            cards.push(card);
        }
    }
    if !cards.is_empty() {
        assign(&mut cards, &takers(&reader.bearer, scope).await);
    }
    (cards, production)
}

async fn board(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(kind): Path<String>,
    query: Result<Query<BoardQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Board>, StatusCode> {
    let reader = reader(&app, &headers, &kind)?;
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let bad_date = |date: &Option<String>| date.as_deref().is_some_and(|d| parse_date(d).is_none());
    if query
        .stage
        .as_deref()
        .is_some_and(|stage| !stages(true).iter().any(|known| known.id == stage))
        || bad_date(&query.due_from)
        || bad_date(&query.due_to)
        || query.customer_id.is_some_and(|id| id.is_nil())
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let asked = Asked {
        customer: query.customer_id,
        due_from: query.due_from,
        due_to: query.due_to,
    };
    let read = {
        let (app, reader, asked) = (app.clone(), reader.clone(), asked.clone());
        || async move { read_board(app, reader, asked).await.map(Arc::new) }.boxed()
    };
    let found = app.boards.share(&reader, &asked, read).await?;
    let mut board = Board::new(
        ORDER,
        stages(found.production),
        found.cards.clone(),
        |item| {
            query
                .stage
                .as_deref()
                .is_none_or(|stage| item.stage == stage)
                && query
                    .severity
                    .is_none_or(|severity| item.severity == severity)
                && (query.open_step != Some(true)
                    || item.stage == RECEIVED
                    || item.stage == SHIPMENT
                    || item.severity != Health::Ok)
        },
    );
    board.truncated = found.truncated;
    board.incomplete.clone_from(&found.incomplete);
    Ok(Json(board))
}

async fn read_board(app: Sales, reader: Reader, asked: Asked) -> Result<Cards, StatusCode> {
    let (orders, work) = tokio::join!(
        app.orders
            .board_orders(reader.scope, asked.customer, MAX_ORDERS),
        work(&reader.bearer, owner(reader.scope)),
    );
    let (mut open, others, found) = orders.map_err(storage)?;
    // Many orders that only wait to be shipped must not hide one that will be late.
    open.sort_by_key(|order| {
        work.get(&order.draft.id)
            .is_none_or(|work| work.late.is_none())
    });
    open.extend(others);
    open.truncate(MAX_ORDERS);
    // Due filters first, so Procurement is asked only about orders the board shows.
    open.retain(|order| {
        let current = order.current();
        let due = current.delivery_date();
        (asked.due_from.as_deref()).is_none_or(|from| due.is_some_and(|due| due >= from))
            && (asked.due_to.as_deref()).is_none_or(|to| due.is_some_and(|due| due <= to))
    });
    let ids: Vec<Uuid> = open.iter().map(|order| order.draft.id).collect();
    let mut incomplete = Vec::new();
    let invoices = if reader.invoices {
        app.orders
            .invoices_of_orders(reader.scope, &ids)
            .await
            .map_err(storage)?
    } else {
        incomplete.push(INVOICE.to_owned());
        Vec::new()
    };
    let today = app
        .orders
        .company_today(reader.scope)
        .await
        .map_err(storage)?;
    let (mut cards, production) =
        cards(&open, &invoices, &reader, today, work, &mut incomplete).await;
    cards.sort_by(|a, b| {
        (a.due.is_none(), &a.due, &a.record.number).cmp(&(
            b.due.is_none(),
            &b.due,
            &b.record.number,
        ))
    });
    Ok(Cards {
        cards,
        production,
        truncated: found > MAX_ORDERS,
        incomplete,
    })
}

async fn one(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, Uuid)>,
) -> Result<Json<OneStage>, StatusCode> {
    let reader = reader(&app, &headers, &kind)?;
    if id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let order = app
        .orders
        .get(reader.scope, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let mut incomplete = Vec::new();
    let invoices = if reader.invoices {
        app.orders
            .saved_order_invoices(reader.scope, id)
            .await
            .map_err(storage)?
    } else {
        incomplete.push(INVOICE.to_owned());
        Vec::new()
    };
    let today = app
        .orders
        .company_today(reader.scope)
        .await
        .map_err(storage)?;
    let work = if needs_supply(&order) {
        work(&reader.bearer, owner(reader.scope)).await
    } else {
        BTreeMap::new()
    };
    let (mut items, production) = cards(
        std::slice::from_ref(&order),
        &invoices,
        &reader,
        today,
        work,
        &mut incomplete,
    )
    .await;
    // A cancelled order is in no stage of the process.
    let item = items.pop().ok_or(StatusCode::CONFLICT)?;
    // What was built stays a stage of the order once the last piece is there.
    let production = production || built(id, &reader.bearer, owner(reader.scope)).await;
    Ok(Json(OneStage {
        stages: stages(production),
        item,
        incomplete,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ServiceDone, shipment_fixture};
    use crate::store::timeline::tests::{confirmed, order};

    fn today() -> Date {
        parse_date("2026-12-18").unwrap()
    }

    fn purchase(due: &str, overdue: bool) -> Purchase {
        Purchase {
            record: RecordRef::new(
                "order-purchase-order",
                Uuid::from_u128(40),
                Some("PO-00000007"),
            ),
            due: due.into(),
            confirmed: false,
            overdue,
            draft: false,
            supplier: Some("Synthetic Supplier".into()),
        }
    }

    #[tokio::test]
    async fn who_asks_at_the_same_moment_shares_one_answer() {
        let boards = Boards::default();
        let reader = |bearer: &'static str| Reader {
            scope: Scope {
                tenant: Uuid::from_u128(1),
                organization: Uuid::from_u128(2),
                actor: Uuid::from_u128(3),
            },
            invoices: true,
            bearer: HeaderValue::from_static(bearer),
        };
        let asked = Asked {
            customer: None,
            due_from: None,
            due_to: None,
        };
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ask = |bearer| {
            let reads = reads.clone();
            boards.share(&reader(bearer), &asked, || {
                async move {
                    reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    Err(StatusCode::NOT_FOUND)
                }
                .boxed()
            })
        };
        let count = || reads.load(std::sync::atomic::Ordering::SeqCst);
        // The board and the tasks of one person; another person reads with their own rights.
        let _ = tokio::join!(ask("Bearer a"), ask("Bearer a"), ask("Bearer b"));
        assert_eq!(count(), 2);
        // Nothing is kept for later.
        let _ = ask("Bearer a").await;
        assert_eq!(count(), 3);
    }

    #[test]
    fn the_person_who_took_over_the_current_step_is_the_assignee() {
        let mut cards = vec![derive(&order(), &[], None, today()).unwrap()];
        let id = cards[0].record.id;
        let taken = |kind: &str| Taken {
            kind: kind.into(),
            record_id: id,
            taken_over_by: TakenBy {
                id: "00000000-0000-4000-8000-000000000001".into(),
                name: Some("Synthetic Person".into()),
            },
        };
        assign(&mut cards, &[taken("sales-order-blocked")]);
        assert_eq!(cards[0].assignee, None);
        assign(&mut cards, &[taken("sales-order-confirm")]);
        assert_eq!(
            cards[0].assignee.as_ref().and_then(|a| a.name.as_deref()),
            Some("Synthetic Person")
        );
    }

    #[test]
    fn a_draft_is_received_and_an_order_without_supply_facts_stays_in_procurement() {
        let draft = derive(&order(), &[], None, today()).unwrap();
        assert_eq!(
            (draft.stage.as_str(), draft.severity),
            (RECEIVED, Health::Ok)
        );
        assert_eq!(
            draft.file,
            "/v1/sales/orders/00000000-0000-0000-0000-000000000005/file"
        );
        let card = derive(&confirmed("2027-01-05"), &[], None, today()).unwrap();
        assert_eq!(
            (card.stage.as_str(), card.severity),
            (PROCUREMENT_STAGE, Health::Ok)
        );
        assert_eq!(card.due.as_deref(), Some("2027-01-05"));
        assert_eq!(card.title, "Synthetic");
    }

    #[test]
    fn an_order_of_services_waits_for_them_and_then_for_its_invoice() {
        let mut order = services_only(confirmed("2027-01-05"));
        let step = |order: &SavedOrder| {
            let card = derive(order, &[], None, today()).unwrap();
            let next = card
                .next_step
                .map(|step| step.title.key)
                .unwrap_or_default();
            (card.stage, next)
        };
        assert!(!needs_supply(&order));
        let waiting = (SHIPMENT.into(), "sales-order.next.do-service".into());
        assert_eq!(step(&order), waiting);
        order.services_done.push(ServiceDone {
            line_id: order.current().offer().lines()[0].id,
            done_at: "2026-12-18T10:00:00Z".into(),
            done_by: Uuid::from_u128(9),
            done_by_name: None,
        });
        let billing = (INVOICING.into(), "sales-order.next.invoice".into());
        assert_eq!(step(&order), billing);
    }

    /// The order with its line sold in hours instead.
    fn services_only(order: SavedOrder) -> SavedOrder {
        let mut saved = serde_json::to_value(&order).unwrap();
        for line in saved["draft"]["lines"].as_array_mut().unwrap() {
            line["quantity"] = serde_json::json!({"value": "1.5", "unit": "H"});
            line["unit_price"]["per"]["unit"] = "H".into();
        }
        serde_json::from_value(saved).unwrap()
    }

    #[test]
    fn a_part_nobody_ordered_blocks_and_a_late_supplier_date_puts_the_order_at_risk() {
        let order = confirmed("2027-01-05");
        let supply = Supply {
            parts: Some((8, 12)),
            shippable: false,
            missing: 1,
            missing_parts: vec![("BRG-6204".into(), 4)],
            first_missing: Source::Buy,
            purchases: vec![purchase("2027-01-10", false)],
            assemblies: Vec::new(),
            ..Supply::default()
        };
        let card = derive(&order, &[], Some(&supply), today()).unwrap();
        assert_eq!(card.stage, PROCUREMENT_STAGE);
        assert_eq!(card.severity, Health::Blocked);
        assert_eq!(card.progress, Some(Progress { done: 8, total: 12 }));
        let keys: Vec<&str> = card.reasons.iter().map(|r| r.title.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "sales-order.reason.missing-parts",
                "sales-order.reason.supply-after-due"
            ]
        );
        assert_eq!(
            card.reasons[0].title.text,
            "1 article is neither in stock nor ordered"
        );
        assert_eq!(
            card.reasons[1].record.as_ref().unwrap().number.as_deref(),
            Some("PO-00000007")
        );

        let on_time = Supply {
            parts: Some((12, 12)),
            shippable: true,
            missing: 0,
            missing_parts: Vec::new(),
            first_missing: Source::Buy,
            purchases: Vec::new(),
            assemblies: Vec::new(),
            ..Supply::default()
        };
        let ready = derive(&order, &[], Some(&on_time), today()).unwrap();
        assert_eq!(
            (ready.stage.as_str(), ready.severity),
            (SHIPMENT, Health::Ok)
        );
        let late = derive(&confirmed("2026-12-10"), &[], Some(&on_time), today()).unwrap();
        assert_eq!(late.severity, Health::AtRisk);
        assert_eq!(late.reasons[0].title.key, "sales-order.reason.late");
        // Since when: blocked since the confirmation, late since the day after the date.
        assert_eq!(card.severity_since.as_deref(), Some("2026-12-02T10:00:00Z"));
        assert_eq!(late.severity_since.as_deref(), Some("2026-12-11T00:00:00Z"));
        assert_eq!(ready.severity_since, None);
    }

    #[test]
    fn an_order_is_in_production_once_nothing_is_left_to_buy_or_its_work_began() {
        let order = confirmed("2027-01-05");
        let stage = |supply: &Supply| derive(&order, &[], Some(supply), today()).unwrap();
        let mut supply = Supply {
            assembling: true,
            ..Supply::default()
        };
        assert_eq!(stage(&supply).stage, PRODUCTION);
        assert_eq!(next(&stage(&supply)).0, "sales-order.next.finish-work");
        supply.purchases = vec![purchase("2026-12-30", false)];
        assert_eq!(stage(&supply).stage, PROCUREMENT_STAGE);

        let work = |more: serde_json::Value| {
            let mut job = serde_json::json!({"kind": "order", "id": Uuid::from_u128(1),
                "ready": "2027-01-08", "late": true, "revision": 0, "steps": [{"title": "Milling"}]});
            job.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            Some(Work::from(serde_json::from_value::<WorkJob>(job).unwrap()))
        };
        // Hours of the calculation nobody reports on make no order late.
        supply.work = work(serde_json::json!({}));
        let card = stage(&supply);
        assert_eq!(
            (card.stage.as_str(), card.severity),
            (PROCUREMENT_STAGE, Health::Ok)
        );
        // Begun although a part is still to come.
        let begun = serde_json::json!({"steps": [{"begun": {"day": "2026-12-17"}}, {}]});
        supply.work = work(begun.clone());
        let card = stage(&supply);
        assert_eq!(
            (card.stage.as_str(), card.severity),
            (PRODUCTION, Health::AtRisk)
        );
        assert_eq!(
            card.reasons[0].title.key,
            "sales-order.reason.work-after-due"
        );
        assert_eq!(next(&card).0, "sales-order.next.advance-work");
        // Once the date has passed that is said, not both.
        let late = derive(&confirmed("2026-12-10"), &[], Some(&supply), today()).unwrap();
        assert_eq!(late.reasons.len(), 1 + supply.purchases.len());
        assert_eq!(late.reasons[0].title.key, "sales-order.reason.late");
        // Everything done or finished: nothing is left to build.
        supply.work = work(
            serde_json::json!({"steps": [{"done": {}}, {"built": {"finished": 3, "total": 3}}]}),
        );
        assert!(!supply.work.as_ref().unwrap().open);
        supply.shippable = true;
        assert_eq!(stage(&supply).stage, SHIPMENT);
        assert_eq!(stages(false).len() + 1, stages(true).len());
    }

    fn next(card: &RecordStage) -> (&str, &BTreeMap<String, String>) {
        let step = card.next_step.as_ref().unwrap();
        (step.title.key.as_str(), &step.title.params)
    }

    #[test]
    fn the_next_step_names_the_missing_part_then_the_late_purchase_order() {
        let order = confirmed("2027-01-05");
        let mut supply = Supply {
            parts: Some((8, 12)),
            shippable: false,
            missing: 1,
            missing_parts: vec![("BRG-6204".into(), 4)],
            first_missing: Source::Buy,
            purchases: vec![purchase("2027-01-10", false)],
            assemblies: Vec::new(),
            ..Supply::default()
        };
        let card = derive(&order, &[], Some(&supply), today()).unwrap();
        let (key, params) = next(&card);
        assert_eq!(key, "sales-order.next.order-part");
        assert_eq!(params["sku"], "BRG-6204");
        assert_eq!(params["missing"], "4");
        assert_eq!(params["more_parts"], "0");
        // The step names what is possible for the part.
        supply.first_missing = Source::NoSupplier;
        let card = derive(&order, &[], Some(&supply), today()).unwrap();
        assert_eq!(next(&card).0, "sales-order.next.set-supplier");
        supply.first_missing = Source::Buyer;
        let card = derive(&order, &[], Some(&supply), today()).unwrap();
        assert_eq!(next(&card).0, "sales-order.next.ask-buyer");
        supply.first_missing = Source::Build;
        let card = derive(&order, &[], Some(&supply), today()).unwrap();
        assert_eq!(next(&card).0, "sales-order.next.build-part");
        supply.first_missing = Source::Assemble;
        let card = derive(&order, &[], Some(&supply), today()).unwrap();
        assert_eq!(next(&card).0, "sales-order.next.assemble-part");

        supply.missing = 0;
        supply.missing_parts.clear();
        let card = derive(&order, &[], Some(&supply), today()).unwrap();
        let (key, params) = next(&card);
        assert_eq!(key, "sales-order.next.expedite-purchase-order");
        assert_eq!(params["purchase_order"], "PO-00000007");
        assert_eq!(params["supplier"], "Synthetic Supplier");
        assert_eq!(params["supply_date"], "2027-01-10");
        assert_eq!(params["due_date"], "2027-01-05");
        let step = card.next_step.as_ref().unwrap();
        assert_eq!(step.record.as_ref().unwrap().id, Uuid::from_u128(40));
        assert_eq!(
            step.title.text,
            "Ask Synthetic Supplier to deliver PO-00000007 by 2027-01-05 instead of 2027-01-10, or agree a later delivery date with the customer"
        );

        supply.purchases[0].draft = true;
        let card = derive(&order, &[], Some(&supply), today()).unwrap();
        assert_eq!(next(&card).0, "sales-order.next.issue-purchase-order");
        assert_eq!(
            card.reasons[0].title.key,
            "sales-order.reason.draft-after-due"
        );

        supply.purchases = vec![purchase("2027-01-02", false)];
        let card = derive(&order, &[], Some(&supply), today()).unwrap();
        let (key, params) = next(&card);
        assert_eq!(key, "sales-order.next.await-goods");
        assert_eq!(params["supply_date"], "2027-01-02");
    }

    #[test]
    fn a_draft_is_confirmed_next_and_a_ready_order_shipped() {
        let draft = derive(&order(), &[], None, today()).unwrap();
        assert_eq!(next(&draft).0, "sales-order.next.confirm");
        let ready = Supply {
            parts: Some((2, 2)),
            shippable: true,
            ..Supply::default()
        };
        let card = derive(&confirmed("2027-01-05"), &[], Some(&ready), today()).unwrap();
        assert_eq!(next(&card).0, "sales-order.next.ship");
        let late = derive(&confirmed("2026-12-10"), &[], Some(&ready), today()).unwrap();
        assert_eq!(next(&late).0, "sales-order.next.ship-late");
        let unknown = derive(&confirmed("2027-01-05"), &[], None, today()).unwrap();
        assert_eq!(unknown.next_step, None);
    }

    #[test]
    fn an_order_with_one_article_counts_its_pieces() {
        assert_eq!(pieces(2, 5), (2, 5));
        assert_eq!(pieces(7, 5), (5, 5));
        let part = |sku: &str, reserved: &str, needed: &str| -> PartAvailability {
            let count = |value: &str| serde_json::json!({"value": value, "unit": "EA"});
            serde_json::from_value(serde_json::json!({
                "sku": sku, "needed": count(needed), "reserved": count(reserved),
                "missing": count("0"),
            }))
            .unwrap()
        };
        let hood = ["HOOD".to_owned()];
        let parts = [part("HOOD", "0", "30"), part("SHEET", "60", "60")];
        assert_eq!(sold_alone(&parts, &hood), Some((0, 30)));
        assert_eq!(sold_alone(&parts[1..], &hood), None);
        let both = ["HOOD".to_owned(), "SHEET".to_owned()];
        assert_eq!(sold_alone(&parts, &both), None);
    }

    #[test]
    fn the_open_rest_of_a_partly_shipped_order_waits_for_its_parts() {
        let mut order = confirmed("2027-01-05");
        let line = order.draft.offer().lines()[0].id;
        order
            .shipments
            .push(shipment_fixture(9, "DN-00000004", &[(line, "1", "1")]));
        assert!(needs_supply(&order));
        let mut supply = Supply {
            parts: Some((0, 1)),
            purchases: vec![purchase("2027-01-10", false)],
            ..Supply::default()
        };
        let card = derive(&order, &[], Some(&supply), today()).unwrap();
        assert_eq!(
            (card.stage.as_str(), card.severity),
            (PROCUREMENT_STAGE, Health::AtRisk)
        );
        assert_eq!(next(&card).0, "sales-order.next.expedite-purchase-order");
        // The progress stays the order lines shipped in full.
        assert_eq!(card.progress, Some(Progress { done: 0, total: 1 }));
        supply.missing = 1;
        supply.missing_parts = vec![("NM-1000".into(), 1)];
        let card = derive(&order, &[], Some(&supply), today()).unwrap();
        assert_eq!(card.severity, Health::Blocked);

        let ready = Supply {
            parts: Some((1, 1)),
            shippable: true,
            ..Supply::default()
        };
        let card = derive(&order, &[], Some(&ready), today()).unwrap();
        assert_eq!((card.stage.as_str(), card.severity), (SHIPMENT, Health::Ok));
        assert_eq!(next(&card).0, "sales-order.next.ship");
        // A machine finished before its last part ships; the part is still to be ordered.
        let late_part = Supply {
            parts: Some((1, 2)),
            shippable: true,
            missing: 1,
            missing_parts: vec![("SPR-2005".into(), 1)],
            ..Supply::default()
        };
        let card = derive(&order, &[], Some(&late_part), today()).unwrap();
        assert_eq!(
            (card.stage.as_str(), card.severity),
            (SHIPMENT, Health::AtRisk)
        );
        assert_eq!(next(&card).0, "sales-order.next.order-part");
        // Nobody claims that the parts are there when that cannot be read.
        let unknown = derive(&order, &[], None, today()).unwrap();
        assert_eq!(
            (unknown.stage.as_str(), unknown.next_step),
            (PROCUREMENT_STAGE, None)
        );

        order
            .shipments
            .push(shipment_fixture(10, "DN-00000005", &[(line, "1", "2")]));
        assert!(!needs_supply(&order));
    }

    fn assembly(ready: &str) -> Assembly {
        Assembly {
            record: RecordRef::new(ASSEMBLY_ORDER, Uuid::from_u128(60), Some("AO-00000012")),
            ready: ready.into(),
            lead_time_days: "2".into(),
            part: "SPR-2005".into(),
            parts_date: "2027-01-04".into(),
            purchase: Some(purchase("2027-01-04", false).record),
            date_basis: Some("confirmed".into()),
            supply: None,
            was_due: None,
        }
    }

    #[test]
    fn a_late_part_of_an_assembly_puts_the_order_at_risk_once_with_the_assembly_order() {
        let order = confirmed("2027-01-05");
        let late = Supply {
            parts: Some((1, 3)),
            // The part itself comes before the delivery date; the assembly does not.
            purchases: vec![purchase("2027-01-04", false)],
            assemblies: vec![assembly("2027-01-06")],
            ..Supply::default()
        };
        let card = derive(&order, &[], Some(&late), today()).unwrap();
        assert_eq!(card.severity, Health::AtRisk);
        let [found] = &card.reasons[..] else {
            panic!("one reason: {:?}", card.reasons)
        };
        assert_eq!(found.title.key, "sales-order.reason.assembly-after-due");
        assert_eq!(found.title.params["assembly_order"], "AO-00000012");
        assert_eq!(found.title.params["ready_date"], "2027-01-06");
        assert_eq!(found.title.params["purchase_order"], "PO-00000007");
        assert_eq!(found.title.params["date_basis"], "confirmed");
        assert_eq!(
            found.title.text,
            "Assembly order AO-00000012 is ready on 2027-01-06 after the delivery date 2027-01-05: SPR-2005 arrives on 2027-01-04 (confirmed on PO-00000007), plus 2 days of assembly"
        );
        assert_eq!(found.record.as_ref().unwrap().id, Uuid::from_u128(40));
        assert_eq!(found.refs[0].number.as_deref(), Some("AO-00000012"));
        // Since the order's confirmation: a repeated supplier confirmation is the same exception.
        assert_eq!(card.severity_since.as_deref(), Some("2026-12-02T10:00:00Z"));
        let (key, params) = next(&card);
        assert_eq!(key, "sales-order.next.propose-date");
        assert_eq!(params["ready_date"], "2027-01-06");

        // On no purchase order: nobody claims a day it arrives on.
        let own = Supply {
            assemblies: vec![Assembly {
                purchase: None,
                date_basis: None,
                supply: Some("own_build".into()),
                ..assembly("2027-01-06")
            }],
            ..Supply::default()
        };
        let card = derive(&order, &[], Some(&own), today()).unwrap();
        let title = &card.reasons[0].title;
        assert_eq!(title.params["own_build"], "1");
        assert!(!title.params.contains_key("supply_date"));
        assert_eq!(
            title.text,
            "Assembly order AO-00000012 is ready on 2027-01-06 after the delivery date 2027-01-05: SPR-2005 is built in-house, its date is open, plus 2 days of assembly"
        );
        let step = card.next_step.unwrap().title;
        assert_eq!(
            step.text,
            "Propose 2027-01-06 as the new delivery date to the customer"
        );
        assert!(!step.params.contains_key("supplier"));

        // The part after the delivery date as well: still one reason for one root cause.
        let later = Supply {
            purchases: vec![purchase("2027-01-08", false)],
            assemblies: vec![assembly("2027-01-10")],
            ..Supply::default()
        };
        let card = derive(&order, &[], Some(&later), today()).unwrap();
        assert_eq!(card.reasons.len(), 1);

        // An overdue part has no day it arrives on: the supplier is asked for one first.
        let overdue = Supply {
            assemblies: vec![Assembly {
                was_due: Some("2026-12-20".into()),
                ..assembly("2027-01-06")
            }],
            ..Supply::default()
        };
        let card = derive(&order, &[], Some(&overdue), today()).unwrap();
        let title = &card.reasons[0].title;
        assert_eq!(title.params["was_due"], "2026-12-20");
        assert!(!title.params.contains_key("supply_date"));
        assert_eq!(
            title.text,
            "Assembly order AO-00000012 is ready on 2027-01-06 after the delivery date 2027-01-05: SPR-2005 has been overdue since 2026-12-20 (confirmed on PO-00000007), plus 2 days of assembly"
        );
        let (key, params) = next(&card);
        assert_eq!(key, "sales-order.next.chase-purchase-order");
        assert_eq!(params["supply_date"], "2026-12-20");

        // Back in time, or the order moved to the ready date: nothing at risk.
        for (due, ready) in [("2027-01-05", "2027-01-05"), ("2027-01-06", "2027-01-06")] {
            let supply = Supply {
                purchases: vec![purchase("2027-01-03", false)],
                assemblies: vec![assembly(ready)],
                ..Supply::default()
            };
            let card = derive(&confirmed(due), &[], Some(&supply), today()).unwrap();
            assert_eq!(card.severity, Health::Ok, "{due} {ready}");
        }
    }
}
