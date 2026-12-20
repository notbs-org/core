//! Formation of a local purchase issuance record; no supplier or inventory effects.

use crate::{
    Scope,
    budget_approvals::{self, Record, Review},
    budget_policy::Policy,
    drafts::Draft,
    material_plan::{BuyRow, canonical_id, revision, sku},
    order_purchasing::{
        document::{PrintLine, Printable},
        store::{PostalAddress, Printed},
    },
    terms::{Currency, Eur, MAX_LINES, RequestedDelivery, Saved, StoredLine, Supplier},
};
use mongodb::bson::DateTime;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Failure {
    InvalidIntent,
    TermsMismatch,
    InvalidSnapshot,
    InvalidLineKey,
    DuplicateLineKey,
    InconsistentSupplier,
    InconsistentTotal,
    Overflow,
    InvalidAllocatedId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum IssueFailure {
    Invalid,
    Forbidden,
    NotFound,
    Conflict,
    Unavailable,
}

impl From<budget_approvals::Failure> for IssueFailure {
    fn from(error: budget_approvals::Failure) -> Self {
        match error {
            budget_approvals::Failure::Invalid => Self::Invalid,
            budget_approvals::Failure::Forbidden => Self::Forbidden,
            budget_approvals::Failure::NotFound => Self::NotFound,
            budget_approvals::Failure::Conflict => Self::Conflict,
            budget_approvals::Failure::Unavailable => Self::Unavailable,
        }
    }
}

/// Explicit command identity and reviewed versions. Not evidence of approval or permission.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Intent {
    #[serde(with = "canonical_id")]
    pub command_id: Uuid,
    pub terms_revision: i32,
    #[serde(with = "canonical_id")]
    pub policy_id: Uuid,
    pub policy_revision: i32,
}

impl Intent {
    pub(super) fn validate(self) -> Result<Self, IssueFailure> {
        if self.command_id.is_nil()
            || self.policy_id.is_nil()
            || self.terms_revision < 1
            || self.policy_revision < 1
        {
            return Err(IssueFailure::Invalid);
        }
        Ok(self)
    }

    fn version(self) -> (i32, Uuid, i32) {
        (self.terms_revision, self.policy_id, self.policy_revision)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Origin {
    pub intent: Intent,
    #[serde(with = "canonical_id")]
    pub actor_id: Uuid,
    pub issued_at: DateTime,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Batch {
    #[serde(with = "canonical_id")]
    batch_id: Uuid,
    origin: Origin,
    #[serde(with = "canonical_id")]
    proposal_id: Uuid,
    #[serde(with = "canonical_id")]
    plan_id: Uuid,
    #[serde(with = "canonical_id")]
    source_order_id: Uuid,
    #[serde(with = "canonical_id")]
    source_line_id: Uuid,
    currency: Currency,
    total: Eur,
    orders: Vec<Order>,
    /// The issuer's display name from the token at the time, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issued_by_name: Option<String>,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Order {
    #[serde(with = "canonical_id")]
    order_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    purchase_order_number: Option<String>,
    supplier: Supplier,
    total: Eur,
    lines: Vec<Line>,
    /// The letterhead and supplier address taken at issue; batches issued before printing
    /// existed have none.
    #[serde(default, skip_serializing_if = "Printed::is_empty")]
    printed: Printed,
}

/// What a batch's orders print with, read before issue: the current letterhead and each
/// supplier's postal address (none if the supplier has no profile).
#[derive(Default)]
pub(super) struct Printing {
    pub letterhead_revision: Option<u32>,
    pub addresses: BTreeMap<Uuid, Option<PostalAddress>>,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Line {
    #[serde(with = "canonical_id")]
    line_id: Uuid,
    #[serde(flatten)]
    row: BuyRow,
    unit_price: Eur,
    line_total: Eur,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requested_delivery: Option<RequestedDelivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    configured_quote: Option<crate::supplier_quotes::Draft>,
}

struct Group<'a> {
    supplier: &'a Supplier,
    total: Eur,
    lines: Vec<&'a StoredLine>,
}

/// A new attempt bound to the latest terms and configured policy. Checking
/// the stored approval prefix is still required before forming a batch.
pub(super) struct Issuance<'a> {
    review: Review<'a>,
    intent: Intent,
    actor_id: Uuid,
}

impl<'a> Issuance<'a> {
    pub(super) fn new(
        scope: Scope,
        saved: &'a Saved,
        policy: Option<&'a Policy>,
        intent: Intent,
        actor_id: Uuid,
    ) -> Result<Self, IssueFailure> {
        let intent = intent.validate()?;
        if actor_id.is_nil() || actor_id == saved.actor_id {
            return Err(IssueFailure::Forbidden);
        }
        let review = Review::new(scope, saved, policy)?;
        if review.version() != intent.version() {
            return Err(IssueFailure::Conflict);
        }
        Ok(Self {
            review,
            intent,
            actor_id,
        })
    }

    pub(super) fn version(&self) -> (i32, Uuid, i32) {
        self.review.version()
    }

    pub(super) fn form(self, draft: &Draft, decisions: &[Record]) -> Result<Batch, IssueFailure> {
        let (saved, approved_total) = self.review.approved_terms(decisions)?;
        Batch::form(
            draft,
            saved,
            Origin {
                intent: self.intent,
                actor_id: self.actor_id,
                issued_at: DateTime::now(),
            },
            approved_total,
            Uuid::new_v4,
        )
        .map_err(|_| IssueFailure::Unavailable)
    }
}

// The wire result is a separate allowlist, never a serialization of the
// internal issuance receipt or its audit data.
#[derive(Debug, Serialize)]
pub(super) struct IssuedBatch {
    pub(super) batch_id: Uuid,
    pub(super) plan_id: Uuid,
    proposal_id: Uuid,
    order_id: Uuid,
    line_id: Uuid,
    terms_revision: i32,
    policy_id: Uuid,
    policy_revision: i32,
    pub(super) state: IssuedState,
    pub(super) currency: Currency,
    total: Eur,
    pub(super) issued_at: String,
    /// Who issued the batch, and their display name when the token had one.
    pub(super) issued_by: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) issued_by_name: Option<String>,
    pub(super) purchase_orders: Vec<IssuedOrder>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
#[derive(Clone, Copy)]
pub(super) enum IssuedState {
    Issued,
}

#[derive(Debug, Serialize)]
pub(super) struct IssuedOrder {
    pub(super) purchase_order_id: Uuid,
    #[serde(skip)]
    pub(super) purchase_order_number: Option<String>,
    #[serde(skip)]
    pub(super) printed: Printed,
    /// The latest delivery date the lines ask for, if they ask for one.
    #[serde(skip)]
    pub(super) requested_delivery: Option<String>,
    pub(super) supplier: Supplier,
    pub(super) total: Eur,
    pub(super) lines: Vec<IssuedLine>,
}

#[derive(Debug, Serialize)]
pub(super) struct IssuedLine {
    pub(super) purchase_line_id: Uuid,
    #[serde(flatten)]
    pub(super) row: BuyRow,
    pub(super) unit_price: Eur,
    pub(super) line_total: Eur,
}

impl IssuedOrder {
    /// The order as a letter. Batches keep the SKU, not the article name; the delivery date
    /// is the latest one the lines ask for. `None` for a line without whole pieces.
    pub(super) fn printable<'a>(
        &'a self,
        number: &'a str,
        issued_at: &'a str,
    ) -> Option<Printable<'a>> {
        let lines = self
            .lines
            .iter()
            .map(|line| {
                let (sku, revision) = line.row.key();
                Some(PrintLine {
                    name: sku.to_owned(),
                    references: revision
                        .map(|revision| vec![format!("{sku} rev. {revision}")])
                        .unwrap_or_default(),
                    supplier_number: None,
                    quantity: format!(
                        "{} {}",
                        line.row.whole_pieces()?,
                        procurement::values::count_unit()
                    ),
                    unit_price: line.unit_price.money().amount(),
                    basis: None,
                    net: line.line_total.money(),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Printable {
            number,
            issued_at,
            supplier: &self.supplier,
            supplier_address: self.printed.supplier_address.as_ref(),
            delivery_date: self.requested_delivery.as_deref(),
            supplier_reference: None,
            cancellation: None,
            currency: "EUR".to_owned(),
            total: self.total.money(),
            lines,
        })
    }
}

// The receipt source is deliberately not the commercial batch or private audit.
#[derive(Debug, Serialize)]
pub(super) struct ReceiptSource {
    plan_id: Uuid,
    pub(super) lines: Vec<ReceiptSourceLine>,
}

#[derive(Debug, Serialize)]
pub(super) struct ReceiptSourceLine {
    pub(super) purchase_order_id: Uuid,
    pub(super) purchase_line_id: Uuid,
    pub(super) sku: String,
    revision: Option<String>,
    unit: &'static str,
    pub(super) ordered_pieces: String,
}

#[derive(Serialize)]
pub(super) struct ConfirmationLine {
    pub(super) purchase_order_id: Uuid,
    pub(super) purchase_line_id: Uuid,
    pub(super) supplier: Supplier,
    pub(super) sku: String,
    pub(super) revision: Option<String>,
    pub(super) unit: &'static str,
    pub(super) ordered_pieces: String,
}

impl Batch {
    /// Call only for a new issuance after verifying scope, issuer separation and all
    /// stages against the same policy, saved terms, and whole EUR total. The caller
    /// owns that check and replay; it must not use a client total or re-form a stored batch.
    fn form(
        draft: &Draft,
        saved: &Saved,
        origin: Origin,
        approved_total_cents: u64,
        mut allocate_id: impl FnMut() -> Uuid,
    ) -> Result<Self, Failure> {
        let terms = &saved.terms;
        let plan = &draft.plan;
        if origin.intent.validate().is_err() || origin.actor_id.is_nil() {
            return Err(Failure::InvalidIntent);
        }
        if origin.intent.terms_revision != terms.revision {
            return Err(Failure::TermsMismatch);
        }
        if !saved.has_valid_revision()
            || saved.actor_id.is_nil()
            || terms.plan_id != plan.plan_id
            || terms.proposal_id != draft.proposal_id
            || [plan.plan_id, plan.order_id, plan.line_id, draft.proposal_id]
                .iter()
                .any(Uuid::is_nil)
        {
            return Err(Failure::InvalidSnapshot);
        }
        let groups = approved_groups(saved, approved_total_cents, Some(&plan.buy_rows))?;

        // Allocate only after verifying the whole snapshot. Refuse rather than reuse an ID.
        let mut ids = HashSet::new();
        let mut fresh_id = || {
            let id = allocate_id();
            if id.is_nil() || !ids.insert(id) {
                return Err(Failure::InvalidAllocatedId);
            }
            Ok(id)
        };
        let batch_id = fresh_id()?;
        let mut orders = Vec::with_capacity(groups.len());
        for group in groups.into_values() {
            let order_id = fresh_id()?;
            let lines = group
                .lines
                .into_iter()
                .map(|stored| {
                    Ok(Line {
                        line_id: fresh_id()?,
                        row: stored.line.original.clone(),
                        unit_price: stored.line.unit_price.0,
                        line_total: stored.line.line_total,
                        requested_delivery: stored.requested_delivery.clone(),
                        configured_quote: stored.configured_quote.clone(),
                    })
                })
                .collect::<Result<_, _>>()?;
            orders.push(Order {
                order_id,
                purchase_order_number: None,
                supplier: group.supplier.clone(),
                total: group.total,
                lines,
                printed: Printed::default(),
            });
        }
        Ok(Self {
            batch_id,
            origin,
            proposal_id: terms.proposal_id,
            plan_id: terms.plan_id,
            source_order_id: plan.order_id,
            source_line_id: plan.line_id,
            currency: Currency::Eur,
            total: terms.total(),
            orders,
            issued_by_name: None,
        })
    }

    /// Records the issuer's display name with a newly formed batch.
    pub(super) fn name_issuer(&mut self, name: Option<String>) {
        self.issued_by_name = name;
    }

    #[cfg(test)]
    fn origin(&self) -> Origin {
        self.origin
    }

    pub(super) fn batch_id(&self) -> Uuid {
        self.batch_id
    }

    pub(super) fn issued_at(&self) -> DateTime {
        self.origin.issued_at
    }

    pub(super) fn plan_id(&self) -> Uuid {
        self.plan_id
    }

    pub(super) fn order_count(&self) -> i64 {
        // A batch is bounded to 32 buy lines and at most one order per line.
        self.orders.len() as i64
    }

    /// Records what each order prints with. A supplier that was not read before issue (the
    /// terms changed meanwhile) is a conflict; the caller tries again.
    pub(super) fn print_with(&mut self, printing: &Printing) -> Result<(), IssueFailure> {
        for order in &mut self.orders {
            let address = printing
                .addresses
                .get(&order.supplier.id)
                .ok_or(IssueFailure::Conflict)?;
            order.printed = Printed {
                letterhead_revision: printing.letterhead_revision,
                supplier_address: address.clone(),
            };
        }
        Ok(())
    }

    pub(super) fn assign_numbers_through(&mut self, last: i64) {
        let first = last - self.order_count() + 1;
        for (order, number) in self.orders.iter_mut().zip(first..=last) {
            order.purchase_order_number = Some(format!("PO-{number:08}"));
        }
    }

    pub(super) fn confirmation_line(
        &self,
        supplier_code: &str,
        order_id: Uuid,
        line_id: Uuid,
    ) -> Result<Option<ConfirmationLine>, IssueFailure> {
        Ok(self
            .issued_line(order_id, line_id)?
            .filter(|line| line.supplier.code == supplier_code))
    }

    pub(super) fn issued_line(
        &self,
        order_id: Uuid,
        line_id: Uuid,
    ) -> Result<Option<ConfirmationLine>, IssueFailure> {
        let Some((order, line)) = self.find_line(order_id, line_id)? else {
            return Ok(None);
        };
        let (item, pin) = line.row.key();
        if !valid_supplier(&order.supplier)
            || !sku(item)
            || pin.is_some_and(|value| !revision(value))
        {
            return Err(IssueFailure::Unavailable);
        }
        Ok(Some(ConfirmationLine {
            purchase_order_id: order_id,
            purchase_line_id: line_id,
            supplier: order.supplier.clone(),
            sku: item.into(),
            revision: pin.map(str::to_owned),
            unit: procurement::values::count_unit(),
            ordered_pieces: line
                .row
                .whole_pieces()
                .ok_or(IssueFailure::Unavailable)?
                .to_string(),
        }))
    }

    fn find_line(
        &self,
        order_id: Uuid,
        line_id: Uuid,
    ) -> Result<Option<(&Order, &Line)>, IssueFailure> {
        let mut matches = self
            .orders
            .iter()
            .filter(|order| order.order_id == order_id)
            .flat_map(|order| order.lines.iter().map(move |line| (order, line)))
            .filter(|(_, line)| line.line_id == line_id);
        let found = matches.next();
        if matches.next().is_some() {
            return Err(IssueFailure::Unavailable);
        }
        Ok(found)
    }

    pub(super) fn replay(self, intent: Intent, actor_id: Uuid) -> Result<Self, IssueFailure> {
        if self.origin.intent != intent || self.origin.actor_id != actor_id {
            return Err(IssueFailure::Conflict);
        }
        Ok(self)
    }

    pub(super) fn receipt_source_for(
        &self,
        scope: Scope,
        saved: &Saved,
        decisions: &[Record],
        receiver: Uuid,
    ) -> Result<ReceiptSource, IssueFailure> {
        self.check_historical_issuance(scope, saved, decisions)?;
        let source = self.receipt_source()?;
        if receiver.is_nil()
            || receiver == saved.actor_id
            || receiver == self.origin.actor_id
            || decisions.iter().any(|record| receiver == record.actor_id())
        {
            return Err(IssueFailure::Forbidden);
        }
        Ok(source)
    }

    pub(super) fn verified_requested_delivery(
        &self,
        scope: Scope,
        saved: &Saved,
        decisions: &[Record],
        order_id: Uuid,
        line_id: Uuid,
    ) -> Result<Option<RequestedDelivery>, IssueFailure> {
        let (_, line) = self
            .find_line(order_id, line_id)?
            .ok_or(IssueFailure::NotFound)?;
        self.check_historical_issuance(scope, saved, decisions)?;
        self.receipt_source()?;
        Ok(line.requested_delivery.clone())
    }

    fn check_historical_issuance(
        &self,
        scope: Scope,
        saved: &Saved,
        decisions: &[Record],
    ) -> Result<(), IssueFailure> {
        if !saved.has_valid_revision()
            || saved.terms.plan_id != self.plan_id
            || saved.terms.proposal_id != self.proposal_id
            || saved.terms.total() != self.total
        {
            return Err(IssueFailure::Unavailable);
        }

        // The first decision supplies the historical policy. The same review
        // used for issuance checks the full prefix, including every snapshot,
        // version, result, stage and actor. No current policy is consulted.
        let policy = decisions
            .first()
            .ok_or(IssueFailure::Unavailable)?
            .historical_policy(scope)?;
        let issued = Issuance::new(
            scope,
            saved,
            Some(&policy),
            self.origin.intent,
            self.origin.actor_id,
        )
        .map_err(|_| IssueFailure::Unavailable)?;
        let (_, approved_total) = issued
            .review
            .approved_terms(decisions)
            .map_err(|_| IssueFailure::Unavailable)?;
        let mut groups =
            approved_groups(saved, approved_total, None).map_err(|_| IssueFailure::Unavailable)?;
        if groups.len() != self.orders.len()
            || !self.orders.iter().all(|order| {
                let Some(group) = groups.remove(&order.supplier.id) else {
                    return false;
                };
                if order.supplier != *group.supplier
                    || order.total != group.total
                    || order.lines.len() != group.lines.len()
                {
                    return false;
                }
                let mut lines: Vec<_> = order.lines.iter().collect();
                lines.sort_unstable_by_key(|line| line.row.key());
                lines.iter().zip(group.lines).all(|(line, expected)| {
                    line.row == expected.line.original
                        && line.unit_price == expected.line.unit_price.0
                        && line.line_total == expected.line.line_total
                        && line.requested_delivery == expected.requested_delivery
                        && line.configured_quote == expected.configured_quote
                })
            })
        {
            return Err(IssueFailure::Unavailable);
        }

        Ok(())
    }

    // Structural validation shared by separately authorized owner reads.
    pub(super) fn receipt_source(&self) -> Result<ReceiptSource, IssueFailure> {
        if self.plan_id.is_nil() || self.batch_id.is_nil() {
            return Err(IssueFailure::Unavailable);
        }

        let mut lines = Vec::new();
        let mut ids = HashSet::from([self.batch_id]);
        let mut items = HashSet::new();
        for order in &self.orders {
            if order.order_id.is_nil() || !ids.insert(order.order_id) || order.lines.is_empty() {
                return Err(IssueFailure::Unavailable);
            }
            for line in &order.lines {
                let (item, pin) = line.row.key();
                if lines.len() == MAX_LINES
                    || line.line_id.is_nil()
                    || !ids.insert(line.line_id)
                    || !sku(item)
                    || pin.is_some_and(|value| !revision(value))
                    || !items.insert((item, pin))
                {
                    return Err(IssueFailure::Unavailable);
                }
                let pieces = line.row.whole_pieces().ok_or(IssueFailure::Unavailable)?;
                lines.push(ReceiptSourceLine {
                    purchase_order_id: order.order_id,
                    purchase_line_id: line.line_id,
                    sku: item.into(),
                    revision: pin.map(str::to_owned),
                    unit: procurement::values::count_unit(),
                    ordered_pieces: pieces.to_string(),
                });
            }
        }
        if lines.is_empty() {
            return Err(IssueFailure::Unavailable);
        }
        lines.sort_unstable_by_key(|line| (line.purchase_order_id, line.purchase_line_id));
        Ok(ReceiptSource {
            plan_id: self.plan_id,
            lines,
        })
    }
}

fn approved_groups<'a>(
    saved: &'a Saved,
    approved_total_cents: u64,
    expected_rows: Option<&[BuyRow]>,
) -> Result<BTreeMap<Uuid, Group<'a>>, Failure> {
    let terms = &saved.terms;
    if terms.total().as_u64() != approved_total_cents {
        return Err(Failure::InconsistentTotal);
    }
    let lines = terms.issuance_lines();
    if !(1..=MAX_LINES).contains(&lines.len())
        || expected_rows.is_some_and(|rows| rows.len() != lines.len())
    {
        return Err(Failure::InvalidSnapshot);
    }
    // The saved snapshot is normally sorted. Canonicalize independently of storage order.
    let mut lines: Vec<_> = lines.iter().collect();
    lines.sort_unstable_by_key(|stored| stored.line.original.key());
    if !lines.iter().all(|stored| {
        let (item, rev) = stored.line.original.key();
        sku(item) && rev.is_none_or(revision)
    }) {
        return Err(Failure::InvalidLineKey);
    }
    if lines
        .windows(2)
        .any(|pair| pair[0].line.original.key() == pair[1].line.original.key())
    {
        return Err(Failure::DuplicateLineKey);
    }
    if let Some(rows) = expected_rows {
        let mut planned: Vec<_> = rows.iter().collect();
        planned.sort_unstable_by_key(|row| row.key());
        if !lines.iter().map(|stored| &stored.line.original).eq(planned) {
            return Err(Failure::InvalidSnapshot);
        }
    }
    let zero = Eur::zero().map_err(|_| Failure::Overflow)?;
    let mut groups = BTreeMap::new();
    for stored in lines {
        let line = &stored.line;
        let supplier = &line.supplier;
        let pieces = line
            .original
            .whole_pieces()
            .ok_or(Failure::InvalidSnapshot)?;
        if line
            .unit_price
            .0
            .checked_mul(pieces)
            .map_err(|_| Failure::Overflow)?
            != line.line_total
        {
            return Err(Failure::InconsistentTotal);
        }
        if !valid_supplier(supplier) {
            return Err(Failure::InconsistentSupplier);
        }
        let group = groups.entry(supplier.id).or_insert_with(|| Group {
            supplier,
            total: zero,
            lines: Vec::new(),
        });
        if group.supplier != supplier {
            return Err(Failure::InconsistentSupplier);
        }
        group.total = group
            .total
            .checked_add(line.line_total)
            .map_err(|_| Failure::Overflow)?;
        group.lines.push(stored);
    }
    let total = groups.values().try_fold(zero, |total, group| {
        total
            .checked_add(group.total)
            .map_err(|_| Failure::Overflow)
    })?;
    if total != terms.total() {
        return Err(Failure::InconsistentTotal);
    }
    Ok(groups)
}

impl TryFrom<Batch> for IssuedBatch {
    type Error = IssueFailure;

    fn try_from(batch: Batch) -> Result<Self, Self::Error> {
        Ok(Self {
            batch_id: batch.batch_id,
            plan_id: batch.plan_id,
            proposal_id: batch.proposal_id,
            order_id: batch.source_order_id,
            line_id: batch.source_line_id,
            terms_revision: batch.origin.intent.terms_revision,
            policy_id: batch.origin.intent.policy_id,
            policy_revision: batch.origin.intent.policy_revision,
            state: IssuedState::Issued,
            currency: batch.currency,
            total: batch.total,
            issued_at: batch
                .origin
                .issued_at
                .try_to_rfc3339_string()
                .map_err(|_| IssueFailure::Unavailable)?,
            issued_by: batch.origin.actor_id,
            issued_by_name: batch.issued_by_name,
            purchase_orders: batch
                .orders
                .into_iter()
                .map(|order| IssuedOrder {
                    purchase_order_id: order.order_id,
                    purchase_order_number: order.purchase_order_number,
                    printed: order.printed,
                    requested_delivery: order
                        .lines
                        .iter()
                        .filter_map(|line| line.requested_delivery.as_ref())
                        .map(|requested| requested.date.clone().into_string())
                        .max(),
                    supplier: order.supplier,
                    total: order.total,
                    lines: order
                        .lines
                        .into_iter()
                        .map(|line| IssuedLine {
                            purchase_line_id: line.line_id,
                            row: line.row,
                            unit_price: line.unit_price,
                            line_total: line.line_total,
                        })
                        .collect(),
                })
                .collect(),
        })
    }
}

// Check the historical snapshot shape, not whether the supplier is still active.
fn valid_supplier(supplier: &Supplier) -> bool {
    !supplier.id.is_nil()
        && Supplier::valid_code(&supplier.code)
        && (1..=120).contains(&supplier.name.chars().count())
        && !supplier.name.trim().is_empty()
        && !supplier.name.chars().any(char::is_control)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{
        budget_approvals::tests::{APPROVER, policy, stage},
        budget_policy::JsonObject,
        material_plan::tests::read,
        terms::tests::command,
    };
    use serde_json::{Value, json};
    use std::collections::HashMap;

    const APPROVED: u64 = 188_240;
    pub(crate) const ISSUER: Uuid = Uuid::from_u128(6);
    const FIXTURE: &str =
        include_str!("../../../contracts/examples/nats/inventory-material-plan-netted-v1.json");
    const ORIGIN: Origin = Origin {
        intent: Intent {
            command_id: Uuid::from_u128(1),
            terms_revision: 1,
            policy_id: Uuid::from_u128(2),
            policy_revision: 1,
        },
        actor_id: Uuid::from_u128(3),
        issued_at: DateTime::from_millis(1_774_000_000_000),
    };

    fn fixture(split: bool) -> (Draft, Saved, [Supplier; 2]) {
        fixture_for_plan(split, None)
    }

    fn fixture_for_plan(split: bool, plan: Option<Uuid>) -> (Draft, Saved, [Supplier; 2]) {
        let mut draft = Draft::new(&read(&serde_json::from_str(FIXTURE).unwrap()).unwrap());
        if let Some(plan_id) = plan {
            draft.plan.plan_id = plan_id;
        }
        let suppliers = [9, 8].map(|n| Supplier {
            id: Uuid::from_u128(n),
            code: format!("SUP-{n}"),
            name: "Historic supplier name".into(),
        });
        let prices = ["30.10", "149.95", "12.00", "7.35", "45.20"];
        let lines: Vec<_> = draft
            .plan
            .buy_rows
            .iter()
            .zip(prices)
            .enumerate()
            .map(|(index, (row, price))| {
                let (sku, revision) = row.key();
                json!({
                    "sku": sku, "revision": revision, "unit_price": price,
                    "supplier_id": suppliers[usize::from(split && index % 2 == 1)].id,
                })
            })
            .collect();
        let verified = suppliers
            .iter()
            .cloned()
            .map(|s| (s.id, s))
            .collect::<HashMap<_, _>>();
        let terms = command(&json!({
            "command_id": Uuid::from_u128(4), "expected_revision": 0, "lines": lines,
        }))
        .unwrap()
        .bind(&draft)
        .unwrap()
        .snapshot(1, &verified, Uuid::from_u128(5))
        .unwrap();
        (draft, terms, suppliers)
    }

    fn ids() -> impl Iterator<Item = Uuid> {
        (100..).map(Uuid::from_u128)
    }

    #[test]
    fn issuance_round_trips_the_request_only_on_its_line_across_supplier_groups() {
        let (draft, saved, _) = fixture(true);
        let mut stored = serde_json::to_value(&saved).unwrap();
        let request = json!({
            "date": "2027-03-12",
            "terms_revision": 1,
            "actor_id": saved.actor_id,
        });
        stored["terms"]["lines"][0]["requested_delivery"] = request.clone();
        let dated: Saved = serde_json::from_value(stored).unwrap();
        let issued = Batch::form(&draft, &dated, ORIGIN, APPROVED, Uuid::new_v4).unwrap();
        let bson = mongodb::bson::to_document(&issued).unwrap();
        let restarted: Batch = mongodb::bson::from_document(bson).unwrap();
        assert_eq!(restarted, issued);
        let target = draft.plan.buy_rows[0].key();
        for line in restarted.orders.iter().flat_map(|order| &order.lines) {
            let actual = serde_json::to_value(&line.requested_delivery).unwrap();
            let expected = if line.row.key() == target {
                &request
            } else {
                &Value::Null
            };
            assert_eq!(&actual, expected);
        }
        let original = Batch::form(&draft, &saved, ORIGIN, APPROVED, Uuid::new_v4).unwrap();
        let legacy: Batch =
            mongodb::bson::from_document(mongodb::bson::to_document(&original).unwrap()).unwrap();
        assert!(
            legacy
                .orders
                .iter()
                .flat_map(|order| &order.lines)
                .all(|line| line.requested_delivery.is_none())
        );
    }

    #[test]
    fn issued_orders_print_with_the_letterhead_and_supplier_address_taken_at_issue() {
        let (draft, saved, _) = fixture(true);
        let mut batch = Batch::form(&draft, &saved, ORIGIN, APPROVED, Uuid::new_v4).unwrap();
        let address = PostalAddress {
            contact: Some("Synthetic Buyer".into()),
            street: "Example Street 1".into(),
            postal_code: "12345".into(),
            city: "Example City".into(),
            country: "DE".into(),
            language: None,
        };
        let mut printing = Printing {
            letterhead_revision: Some(3),
            addresses: BTreeMap::new(),
        };
        // A supplier read before issue is missing: the terms changed meanwhile.
        assert_eq!(batch.print_with(&printing), Err(IssueFailure::Conflict));
        for order in &batch.orders {
            printing
                .addresses
                .insert(order.supplier.id, Some(address.clone()));
        }
        batch.print_with(&printing).unwrap();
        let stored: Batch =
            mongodb::bson::from_document(mongodb::bson::to_document(&batch).unwrap()).unwrap();
        assert_eq!(stored, batch);
        let issued = IssuedBatch::try_from(stored).unwrap();
        assert!(issued.purchase_orders.iter().all(|order| order.printed
            == Printed {
                letterhead_revision: Some(3),
                supplier_address: Some(address.clone()),
            }));
        let order = &issued.purchase_orders[0];
        let printable = order.printable("PO-00000001", &issued.issued_at).unwrap();
        let pdf = crate::order_purchasing::document::print(&printable, None);
        assert!(pdf.starts_with(b"%PDF"));
        assert_eq!(
            pdf,
            crate::order_purchasing::document::print(&printable, None)
        );
        // Batches issued before printing keep reading without it.
        let original = Batch::form(&draft, &saved, ORIGIN, APPROVED, Uuid::new_v4).unwrap();
        let legacy = mongodb::bson::to_document(&original).unwrap();
        assert!(!legacy.to_string().contains("printed"));
    }

    #[test]
    fn confirmation_matches_only_a_line_of_the_exact_issued_order_and_supplier() {
        let (draft, terms, _) = fixture(true);
        let mut ids = ids();
        let batch = Batch::form(&draft, &terms, ORIGIN, APPROVED, || ids.next().unwrap()).unwrap();
        let [first, second] = batch.orders.as_slice() else {
            panic!("expected two issued orders");
        };
        let find = |supplier, line| {
            batch
                .confirmation_line(supplier, first.order_id, line)
                .unwrap()
        };
        let matched = find(&first.supplier.code, first.lines[0].line_id).unwrap();
        assert_eq!(matched.purchase_order_id, first.order_id);
        assert_eq!(matched.purchase_line_id, first.lines[0].line_id);
        assert_eq!(matched.supplier, first.supplier);
        assert!(find(&first.supplier.code, second.lines[0].line_id).is_none());
        assert!(find(&second.supplier.code, first.lines[0].line_id).is_none());
    }

    pub(crate) fn approval_fixture() -> (Scope, Draft, Saved, Policy, Intent, [Record; 2]) {
        let (draft, saved, _) = fixture(true);
        approve_fixture(draft, saved)
    }

    pub(crate) fn approval_fixture_for_plan(
        plan: Uuid,
    ) -> (Scope, Draft, Saved, Policy, Intent, [Record; 2]) {
        let (draft, saved, _) = fixture_for_plan(true, Some(plan));
        approve_fixture(draft, saved)
    }

    fn approve_fixture(
        draft: Draft,
        saved: Saved,
    ) -> (Scope, Draft, Saved, Policy, Intent, [Record; 2]) {
        let scope = read(&serde_json::from_str(FIXTURE).unwrap()).unwrap().scope;
        let policy = policy();
        let review = Review::new(scope, &saved, Some(&policy)).unwrap();
        let (terms_revision, policy_id, policy_revision) = review.version();
        let intent = Intent {
            command_id: Uuid::from_u128(7),
            terms_revision,
            policy_id,
            policy_revision,
        };
        let first = review
            .decide(&[], &stage(&review, "department"), APPROVER)
            .unwrap();
        let second = review
            .decide(
                std::slice::from_ref(&first),
                &stage(&review, "budget"),
                Uuid::from_u128(10),
            )
            .unwrap();
        (scope, draft, saved, policy, intent, [first, second])
    }

    #[test]
    fn configured_quote_selection_freezes_only_a_compatible_projection() {
        let (scope, draft, saved, policy, old_intent, _) = approval_fixture();
        let original = saved.terms.issuance_lines()[0].line.clone();
        let (sku, pin) = original.original.key();
        let mut quote: Value = serde_json::from_str(include_str!(
            "../../../contracts/examples/procurement/supplier-quote-configured-units.json"
        ))
        .unwrap();
        let calculation = &mut quote["calculation"];
        calculation["supplier"] = json!(original.supplier);
        calculation["terms"]["supplier_id"] = json!(original.supplier.id);
        calculation["unit_roles"]["tenant_id"] = json!(scope.tenant_id);
        calculation["unit_roles"]["organization_id"] = json!(scope.organization_id);
        calculation["unit_roles"]["purchase"]["stock_per_unit"] = json!("6");
        calculation["stock_quantity"]["value"] = json!("12");
        calculation["terms"]["unit_price"] = json!({
            "amount": "30.1", "currency": "EUR", "per": {"value": "1", "unit": "EA"},
        });
        calculation["unrounded_net"] =
            json!({"numerator":"1806", "denominator":"5", "decimal":"361.2"});
        calculation["rounded_net"]["amount"] = json!("361.20");
        let choose: crate::terms::configured_quote::Command = serde_json::from_value(json!({
            "command_id": Uuid::new_v4(), "expected_revision": 1,
            "sku": sku, "revision": pin, "quote_draft_id": quote["draft_id"],
        }))
        .unwrap();
        let actor = saved.actor_id;
        let choose_quote = |scope, quote| {
            saved.clone().select_quote(
                &draft,
                scope,
                actor,
                &choose,
                serde_json::from_value(quote).unwrap(),
            )
        };
        for stock in [
            json!({"value":"12","unit":"KG"}),
            json!({"value":"12.5","unit":"EA"}),
        ] {
            let mut mismatch = quote.clone();
            mismatch["calculation"]["stock_quantity"] = stock;
            assert!(matches!(
                choose_quote(scope, mismatch),
                Err(crate::terms::Failure::Conflict)
            ));
        }
        assert!(matches!(
            choose_quote(
                Scope {
                    organization_id: Uuid::new_v4(),
                    ..scope
                },
                quote.clone()
            ),
            Err(crate::terms::Failure::Unavailable)
        ));
        let mut per_case = quote.clone();
        per_case["calculation"]["terms"]["unit_price"] = json!({
            "amount": "180.6", "currency": "EUR", "per": {"value": "1", "unit": "CASE"},
        });
        let (review_only, evidence) = choose_quote(scope, per_case).unwrap();
        assert_eq!(json!(evidence)["compatible_with_issuance"], false);
        assert_eq!(
            mongodb::bson::to_document(&review_only)
                .unwrap()
                .get_i32("schemaVersion"),
            Ok(2)
        );
        assert!(matches!(
            Review::new(scope, &review_only, Some(&policy)),
            Err(budget_approvals::Failure::Conflict)
        ));

        let (selected, evidence) = choose_quote(scope, quote.clone()).unwrap();
        assert_eq!(json!(evidence)["compatible_with_issuance"], true);
        let selected: Saved =
            mongodb::bson::from_document(mongodb::bson::to_document(&selected).unwrap()).unwrap();
        assert_eq!(
            json!(
                selected
                    .quote_selection_replay(&choose, actor, scope)
                    .unwrap()
            ),
            json!(evidence)
        );
        assert!(matches!(
            selected.quote_selection_replay(&choose, ISSUER, scope),
            Err(crate::terms::Failure::Conflict)
        ));
        assert!(matches!(
            Issuance::new(scope, &selected, Some(&policy), old_intent, ISSUER),
            Err(IssueFailure::Conflict)
        ));
        let legacy = Batch::form(&draft, &saved, ORIGIN, APPROVED, {
            let mut ids = ids();
            move || ids.next().unwrap()
        })
        .unwrap();
        let (_, draft, selected, _, intent, approved) = approve_fixture(draft, selected);
        let batch = Batch::form(
            &draft,
            &selected,
            Origin {
                intent,
                actor_id: ISSUER,
                ..ORIGIN
            },
            APPROVED,
            {
                let mut ids = ids();
                move || ids.next().unwrap()
            },
        )
        .unwrap();
        let document = mongodb::bson::to_document(&batch).unwrap();
        let mut restored: Batch = mongodb::bson::from_document(document).unwrap();
        let receiver = Uuid::from_u128(11);
        assert_eq!(
            json!(
                restored
                    .receipt_source_for(scope, &selected, &approved, receiver)
                    .unwrap()
            ),
            json!(legacy.receipt_source().unwrap())
        );
        let issued_line = restored
            .orders
            .iter_mut()
            .flat_map(|order| &mut order.lines)
            .find(|line| line.row == original.original)
            .unwrap();
        assert_eq!(json!(issued_line.configured_quote), quote);
        issued_line.configured_quote = None;
        assert!(matches!(
            restored.receipt_source_for(scope, &selected, &approved, receiver),
            Err(IssueFailure::Unavailable)
        ));
        let replay = batch.replay(intent, ISSUER).unwrap();
        assert_eq!(
            json!(IssuedBatch::try_from(replay).unwrap())["total"],
            "1882.40"
        );
    }

    #[test]
    fn receipt_source_exposes_sorted_pinned_quantities_without_commercial_or_actor_data() {
        let (draft, terms, _) = fixture(true);
        let mut ids = (100..110).rev().map(Uuid::from_u128);
        let issued = Batch::form(&draft, &terms, ORIGIN, APPROVED, || ids.next().unwrap()).unwrap();
        let source = issued.receipt_source().unwrap();
        assert_eq!(source.lines.len(), 5);
        assert!(source.lines.windows(2).all(|pair| {
            (pair[0].purchase_order_id, pair[0].purchase_line_id)
                < (pair[1].purchase_order_id, pair[1].purchase_line_id)
        }));
        let expected: Vec<_> = source
            .lines
            .iter()
            .map(|line| {
                let order = issued
                    .orders
                    .iter()
                    .find(|order| order.order_id == line.purchase_order_id)
                    .unwrap();
                let original = order
                    .lines
                    .iter()
                    .find(|row| row.line_id == line.purchase_line_id)
                    .unwrap();
                let (item, revision) = original.row.key();
                json!({
                    "purchase_order_id": order.order_id, "purchase_line_id": original.line_id,
                    "sku": item, "revision": revision, "unit": "EA",
                    "ordered_pieces": original.row.whole_pieces().unwrap().to_string(),
                })
            })
            .collect();
        assert_eq!(
            serde_json::to_value(&source).unwrap(),
            json!({"plan_id": draft.plan.plan_id, "lines": expected})
        );
        assert_eq!(
            source
                .lines
                .iter()
                .find(|line| line.sku == "NM-ENDPLATE")
                .map(|line| line.ordered_pieces.as_str()),
            Some("12")
        );
    }

    #[test]
    fn receipt_source_fails_closed_on_missing_or_ambiguous_issued_lines() {
        let (draft, terms, _) = fixture(true);
        let mut ids = ids();
        let mut issued =
            Batch::form(&draft, &terms, ORIGIN, APPROVED, || ids.next().unwrap()).unwrap();
        issued.orders[1].lines[0].line_id = issued.orders[0].lines[0].line_id;
        assert_eq!(
            issued.receipt_source().unwrap_err(),
            IssueFailure::Unavailable
        );
        issued.orders.clear();
        assert_eq!(
            issued.receipt_source().unwrap_err(),
            IssueFailure::Unavailable
        );
    }

    #[test]
    fn receipt_source_uses_only_stages_required_by_the_saved_policy_and_total() {
        let (scope, draft, saved, _, intent, _) = approval_fixture();
        let mut config: Value = serde_json::from_slice(include_bytes!(
            "../../../contracts/examples/procurement/budget-policy-v1.json"
        ))
        .unwrap();
        config["stages"][1]["minimum_amount"] = json!("2000.00");
        let historical = Policy::parse(Some(&serde_json::to_vec(&config).unwrap())).unwrap();
        let review = Review::new(scope, &saved, Some(&historical)).unwrap();
        // Issuance allows an approver to issue, but never to receive that batch.
        let decisions = [review
            .decide(&[], &stage(&review, "department"), ISSUER)
            .unwrap()];
        let batch = Issuance::new(scope, &saved, Some(&historical), intent, ISSUER)
            .unwrap()
            .form(&draft, &decisions)
            .unwrap();
        assert!(
            batch
                .receipt_source_for(scope, &saved, &decisions, APPROVER)
                .is_ok()
        );
        assert_eq!(
            batch
                .receipt_source_for(scope, &saved, &decisions, ISSUER)
                .unwrap_err(),
            IssueFailure::Forbidden,
        );
    }

    #[test]
    fn receipt_source_requires_the_original_requested_delivery_snapshot() {
        let (scope, draft, saved, policy, intent, decisions) = approval_fixture();
        let receiver = Uuid::from_u128(11);
        let legacy = Issuance::new(scope, &saved, Some(&policy), intent, ISSUER)
            .unwrap()
            .form(&draft, &decisions)
            .unwrap();
        let legacy: Batch =
            mongodb::bson::from_document(mongodb::bson::to_document(&legacy).unwrap()).unwrap();
        assert!(
            legacy
                .receipt_source_for(scope, &saved, &decisions, receiver)
                .is_ok()
        );
        let legacy_order = &legacy.orders[0];
        assert_eq!(
            legacy.verified_requested_delivery(
                scope,
                &saved,
                &decisions,
                legacy_order.order_id,
                legacy_order.lines[0].line_id,
            ),
            Ok(None)
        );

        let mut stored = serde_json::to_value(&saved).unwrap();
        let request = json!({
            "date": "2027-03-12",
            "terms_revision": saved.terms.revision,
            "actor_id": saved.actor_id,
        });
        stored["terms"]["lines"][0]["requested_delivery"] = request.clone();
        let (scope, draft, saved, policy, intent, decisions) =
            approve_fixture(draft, serde_json::from_value(stored).unwrap());
        let mut batch = Issuance::new(scope, &saved, Some(&policy), intent, ISSUER)
            .unwrap()
            .form(&draft, &decisions)
            .unwrap();
        let receipt_source =
            |batch: &Batch| batch.receipt_source_for(scope, &saved, &decisions, receiver);
        assert!(receipt_source(&batch).is_ok());

        let target = saved.terms.issuance_lines()[0].line.original.key();
        let (order, line) = batch
            .orders
            .iter()
            .flat_map(|order| order.lines.iter().map(move |line| (order, line)))
            .find(|(_, line)| line.row.key() == target)
            .unwrap();
        let (order_id, line_id) = (order.order_id, line.line_id);
        let verified = |batch: &Batch| {
            batch.verified_requested_delivery(scope, &saved, &decisions, order_id, line_id)
        };
        assert_eq!(json!(verified(&batch).unwrap()), request);

        let changed_requests = [
            ("date", json!("2027-03-13")),
            ("terms_revision", json!(saved.terms.revision + 1)),
            ("actor_id", json!(receiver)),
        ]
        .map(|(field, value)| {
            let mut changed = request.clone();
            changed[field] = value;
            (field, Some(serde_json::from_value(changed).unwrap()))
        });
        for (case, requested_delivery) in changed_requests.into_iter().chain([("missing", None)]) {
            batch
                .orders
                .iter_mut()
                .flat_map(|order| &mut order.lines)
                .find(|line| line.row.key() == target)
                .unwrap()
                .requested_delivery = requested_delivery;
            assert_eq!(
                receipt_source(&batch).unwrap_err(),
                IssueFailure::Unavailable,
                "{case}"
            );
            assert_eq!(verified(&batch), Err(IssueFailure::Unavailable), "{case}");
        }
    }

    #[test]
    fn issue_command_accepts_only_exact_canonical_intent() {
        let original = serde_json::to_value(ORIGIN.intent).unwrap();
        let parse = |value: Value| {
            let JsonObject(intent) = serde_json::from_value::<JsonObject<Intent>>(value)
                .map_err(|_| IssueFailure::Invalid)?;
            intent.validate()
        };
        assert_eq!(parse(original.clone()), Ok(ORIGIN.intent));
        for field in original.as_object().unwrap().keys() {
            let mut missing = original.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert_eq!(parse(missing), Err(IssueFailure::Invalid));
        }
        for (field, invalid) in [
            ("command_id", json!(Uuid::nil())),
            ("policy_id", json!("00000000-0000-0000-0000-00000000000A")),
            ("policy_revision", json!("1")),
            ("terms_revision", json!(0)),
            ("actor_id", json!(ISSUER)),
            ("supplier_id", json!(Uuid::new_v4())),
            ("lines", json!([])),
            ("total", json!("1.00")),
        ] {
            let mut changed = original.clone();
            changed[field] = invalid;
            assert_eq!(parse(changed), Err(IssueFailure::Invalid), "{field}");
        }
        assert_eq!(parse(json!([])), Err(IssueFailure::Invalid));
        assert!(
            serde_json::from_str::<JsonObject<Intent>>(&original.to_string().replacen(
                '{',
                r#"{"policy_revision":2,"#,
                1
            ))
            .is_err()
        );
    }

    #[test]
    fn issuance_requires_complete_untampered_approval_for_the_whole_split_draft() {
        let (scope, draft, saved, policy, intent, mut approvals) = approval_fixture();
        let attempt = || Issuance::new(scope, &saved, Some(&policy), intent, ISSUER).unwrap();
        // Each supplier is below the second threshold. That does not exempt
        // either from the full-draft second approval.
        assert_eq!(
            attempt().form(&draft, &approvals[..1]),
            Err(IssueFailure::Conflict)
        );
        let batch = attempt().form(&draft, &approvals).unwrap();
        assert_eq!(batch.total.to_string(), "1882.40");
        assert_eq!(batch.orders.len(), 2);
        approvals.swap(0, 1);
        assert_eq!(
            attempt().form(&draft, &approvals),
            Err(IssueFailure::Unavailable)
        );
        approvals.swap(0, 1);
        let mut altered = serde_json::to_value(&approvals[1]).unwrap();
        altered["originalResult"]["total"] = json!("1882.39");
        approvals[1] = serde_json::from_value(altered).unwrap();
        assert_eq!(
            attempt().form(&draft, &approvals),
            Err(IssueFailure::Unavailable)
        );
    }

    #[test]
    fn issuance_rejects_preparer_missing_policy_foreign_scope_and_stale_versions() {
        let (scope, draft, saved, policy, intent, approvals) = approval_fixture();
        for actor in [saved.actor_id, Uuid::nil()] {
            assert!(matches!(
                Issuance::new(scope, &saved, Some(&policy), intent, actor),
                Err(IssueFailure::Forbidden)
            ));
        }
        assert!(matches!(
            Issuance::new(scope, &saved, None, intent, ISSUER),
            Err(IssueFailure::Unavailable)
        ));
        let foreign = Scope {
            organization_id: Uuid::new_v4(),
            ..scope
        };
        assert!(matches!(
            Issuance::new(foreign, &saved, Some(&policy), intent, ISSUER),
            Err(IssueFailure::Unavailable)
        ));
        for stale in [
            Intent {
                terms_revision: 2,
                ..intent
            },
            Intent {
                policy_revision: 2,
                ..intent
            },
            Intent {
                policy_id: Uuid::new_v4(),
                ..intent
            },
        ] {
            assert!(matches!(
                Issuance::new(scope, &saved, Some(&policy), stale, ISSUER),
                Err(IssueFailure::Conflict)
            ));
        }
        let mut config: Value = serde_json::from_slice(include_bytes!(
            "../../../contracts/examples/procurement/budget-policy-v1.json"
        ))
        .unwrap();
        config["stages"][1]["minimum_amount"] = json!("1999.00");
        let edited = Policy::parse(Some(&serde_json::to_vec(&config).unwrap())).unwrap();
        let attempt = Issuance::new(scope, &saved, Some(&edited), intent, ISSUER).unwrap();
        // A policy edited in place cannot borrow even the first-stage approval.
        assert_eq!(
            attempt.form(&draft, &approvals[..1]),
            Err(IssueFailure::Unavailable)
        );
    }

    #[test]
    fn public_batch_returns_only_contract_fields_and_historical_source_references() {
        let (draft, saved, suppliers) = fixture(false);
        let mut ids = ids();
        let mut batch =
            Batch::form(&draft, &saved, ORIGIN, APPROVED, || ids.next().unwrap()).unwrap();
        batch.name_issuer(Some("Alex Example".into()));
        let expected_lines = [
            ("NM-ENDPLATE", "12", "30.10", "361.20"),
            ("NM-MOTOR", "6", "149.95", "899.70"),
            ("NM-RAIL", "8", "12.00", "96.00"),
            ("NM-SENSOR", "10", "7.35", "73.50"),
            ("NM-SPINDLE", "10", "45.20", "452.00"),
        ]
        .into_iter()
        .zip(102..)
        .map(|((sku, pieces, price, total), id)| {
            json!({
                "purchase_line_id": Uuid::from_u128(id), "sku": sku, "revision": null,
                "unit": "EA", "pieces": pieces, "unit_price": price, "line_total": total,
            })
        })
        .collect::<Vec<_>>();
        assert_eq!(
            serde_json::to_value(IssuedBatch::try_from(batch).unwrap()).unwrap(),
            json!({
                "batch_id": Uuid::from_u128(100), "proposal_id": draft.proposal_id,
                "plan_id": draft.plan.plan_id, "order_id": draft.plan.order_id,
                "line_id": draft.plan.line_id, "state": "issued", "currency": "EUR",
                "terms_revision": 1, "policy_id": ORIGIN.intent.policy_id, "policy_revision": 1,
                "total": "1882.40", "issued_at": "2026-03-20T09:46:40Z",
                "issued_by": ORIGIN.actor_id, "issued_by_name": "Alex Example",
                "purchase_orders": [{
                    "purchase_order_id": Uuid::from_u128(101), "supplier": suppliers[0],
                    "total": "1882.40", "lines": expected_lines,
                }],
            })
        );
    }

    #[test]
    fn one_supplier_retains_five_exact_eur_lines_and_source_references() {
        let (draft, saved, suppliers) = fixture(false);
        let mut ids = ids();
        let batch = Batch::form(&draft, &saved, ORIGIN, APPROVED, || ids.next().unwrap()).unwrap();
        assert_eq!(batch.origin(), ORIGIN);
        assert_eq!(batch.batch_id(), Uuid::from_u128(100));
        assert_eq!(batch.plan_id(), draft.plan.plan_id);
        assert_eq!(batch.proposal_id, draft.proposal_id);
        assert_eq!(batch.source_order_id, draft.plan.order_id);
        assert_eq!(batch.source_line_id, draft.plan.line_id);
        assert_eq!(batch.currency, Currency::Eur);
        assert_eq!(batch.total.to_string(), "1882.40");
        let [order] = batch.orders.as_slice() else {
            panic!("expected one purchase order");
        };
        assert_eq!(order.order_id, Uuid::from_u128(101));
        assert_eq!(order.supplier, suppliers[0]);
        assert_eq!(order.total, batch.total);
        let actual = order.lines.iter().map(|line| {
            (
                line.row.key().0,
                line.row.whole_pieces().unwrap(),
                line.unit_price.to_string(),
                line.line_total.to_string(),
            )
        });
        let expected = [
            ("NM-ENDPLATE", 12, "30.10", "361.20"),
            ("NM-MOTOR", 6, "149.95", "899.70"),
            ("NM-RAIL", 8, "12.00", "96.00"),
            ("NM-SENSOR", 10, "7.35", "73.50"),
            ("NM-SPINDLE", 10, "45.20", "452.00"),
        ];
        assert!(actual.eq(
            expected.map(|(sku, pieces, unit, line)| {
                (sku, pieces, unit.to_owned(), line.to_owned())
            })
        ));
        assert!(
            order
                .lines
                .iter()
                .map(|line| line.line_id)
                .eq((102..107).map(Uuid::from_u128))
        );
        assert_eq!(ids.next(), Some(Uuid::from_u128(107)));
    }

    #[test]
    fn split_groups_use_supplier_id_order_and_reconcile_the_whole_approved_total() {
        let (mut draft, saved, suppliers) = fixture(true);
        let mut shuffled = serde_json::to_value(&saved).unwrap();
        shuffled["terms"]["lines"].as_array_mut().unwrap().reverse();
        let shuffled = serde_json::from_value(shuffled).unwrap();
        let form = |draft: &Draft, terms: &Saved| {
            let mut ids = ids();
            Batch::form(draft, terms, ORIGIN, APPROVED, || ids.next().unwrap()).unwrap()
        };
        let canonical = form(&draft, &saved);
        draft.plan.buy_rows.reverse();
        let batch = form(&draft, &shuffled);
        assert_eq!(batch, canonical);
        assert_eq!(batch.total.to_string(), "1882.40");
        let [first, second] = batch.orders.as_slice() else {
            panic!("expected two purchase orders");
        };
        for (order, supplier, total, rows) in [
            (
                first,
                &suppliers[1],
                "973.20",
                &["NM-MOTOR", "NM-SENSOR"][..],
            ),
            (
                second,
                &suppliers[0],
                "909.20",
                &["NM-ENDPLATE", "NM-RAIL", "NM-SPINDLE"][..],
            ),
        ] {
            assert_eq!(&order.supplier, supplier);
            assert_eq!(order.total.to_string(), total);
            assert!(
                order
                    .lines
                    .iter()
                    .map(|line| line.row.key().0)
                    .eq(rows.iter().copied())
            );
        }
        assert_eq!(first.total.checked_add(second.total), Ok(batch.total));
        assert_eq!(
            Batch::form(&draft, &saved, ORIGIN, first.total.as_u64(), || panic!(
                "allocated ID"
            )),
            Err(Failure::InconsistentTotal)
        );
    }

    #[test]
    fn inconsistent_snapshots_fail_before_allocating_ids() {
        let (draft, saved, _) = fixture(false);
        let original = serde_json::to_value(saved).unwrap();
        let check = |snapshot: Value, expected| {
            let terms = serde_json::from_value(snapshot).unwrap();
            assert_eq!(
                Batch::form(&draft, &terms, ORIGIN, APPROVED, || panic!("allocated ID")),
                Err(expected)
            );
        };

        let mut duplicate = original.clone();
        duplicate["terms"]["lines"][1]["sku"] = duplicate["terms"]["lines"][0]["sku"].clone();
        check(duplicate, Failure::DuplicateLineKey);
        for (field, value, failure) in [
            ("sku", json!(""), Failure::InvalidLineKey),
            ("revision", json!("?"), Failure::InvalidLineKey),
            ("pieces", json!("13"), Failure::InvalidSnapshot),
            ("pieces", json!("12.0"), Failure::InvalidSnapshot),
            ("line_total", json!("361.19"), Failure::InconsistentTotal),
            ("unit_price", json!("30.11"), Failure::InconsistentTotal),
        ] {
            let mut changed = original.clone();
            changed["terms"]["lines"][0][field] = value;
            check(changed, failure);
        }
        let mut supplier = original.clone();
        supplier["terms"]["lines"][0]["supplier"]["name"] = json!("A different historic name");
        check(supplier, Failure::InconsistentSupplier);
        let mut malformed = original.clone();
        malformed["terms"]["lines"][0]["supplier"]["code"] = json!("");
        check(malformed, Failure::InconsistentSupplier);
        let mut missing = original.clone();
        missing["terms"]["lines"].as_array_mut().unwrap().pop();
        check(missing, Failure::InvalidSnapshot);
        let mut wrong_proposal = original.clone();
        wrong_proposal["terms"]["proposal_id"] = json!(Uuid::new_v4());
        check(wrong_proposal, Failure::InvalidSnapshot);
        let mut wrong_revision = original.clone();
        wrong_revision["schemaVersion"] = json!(2);
        check(wrong_revision, Failure::InvalidSnapshot);
        let mut wrong_total = original.clone();
        wrong_total["terms"]["total"] = json!("1882.41");
        check(wrong_total, Failure::InconsistentTotal);
        // Agreement with the saved/approved total is not enough: all lines must add up to it.
        let mut misadded = original.clone();
        misadded["terms"]["lines"][0]["unit_price"] = json!("30.11");
        misadded["terms"]["lines"][0]["line_total"] = json!("361.32");
        check(misadded, Failure::InconsistentTotal);

        for (field, value) in [
            ("unit_price", json!("184467440737095516.16")),
            ("unit_price", json!("10000000.00")),
            ("unit", json!("KG")),
        ] {
            let mut invalid = original.clone();
            invalid["terms"]["lines"][0][field] = value;
            assert!(serde_json::from_value::<Saved>(invalid).is_err());
        }
    }

    #[test]
    fn rejects_invalid_quantities_even_if_the_stored_plan_row_also_contains_them() {
        let (mut draft, saved, _) = fixture(false);
        let original = serde_json::to_value(saved).unwrap();
        for pieces in ["0", "012", "12.5", "1000001", "18446744073709551616"] {
            let mut corrupted = original.clone();
            corrupted["terms"]["lines"][0]["pieces"] = json!(pieces);
            draft.plan.buy_rows[0] =
                serde_json::from_value(corrupted["terms"]["lines"][0].clone()).unwrap();
            assert_eq!(
                Batch::form(
                    &draft,
                    &serde_json::from_value(corrupted).unwrap(),
                    ORIGIN,
                    APPROVED,
                    || panic!("allocated ID"),
                ),
                Err(Failure::InvalidSnapshot)
            );
        }
    }

    #[test]
    fn rejects_stale_terms_and_nil_or_colliding_ids() {
        let (draft, saved, _) = fixture(false);
        let mut stale = ORIGIN;
        stale.intent.terms_revision = 2;
        assert_eq!(
            Batch::form(&draft, &saved, stale, APPROVED, || panic!("allocated ID")),
            Err(Failure::TermsMismatch)
        );
        let mut nil = ORIGIN;
        nil.intent.command_id = Uuid::nil();
        assert_eq!(
            Batch::form(&draft, &saved, nil, APPROVED, || panic!("allocated ID")),
            Err(Failure::InvalidIntent)
        );
        for bad in [Uuid::nil(), Uuid::from_u128(100)] {
            let mut ids = [Uuid::from_u128(100), bad].into_iter();
            assert_eq!(
                Batch::form(&draft, &saved, ORIGIN, APPROVED, || ids.next().unwrap()),
                Err(Failure::InvalidAllocatedId)
            );
        }
    }
}
