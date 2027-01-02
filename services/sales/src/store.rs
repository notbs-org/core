use crate::{
    delivery::{self, OrderCancelled, OrderChanged, OrderConfirmed, Outgoing},
    domain::{
        Actor, AmendOrder, CancelOrder, ChangeOrder, CreateDraft, Draft, Line, OrderView, Product,
        ReduceOrder, Rejected, ServiceDone, Shipment, Status, progress::OpenProgress,
    },
};
use issued::Paper;
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, DateTime, Document, doc, oid::ObjectId},
    error::{Error, ErrorKind, WriteFailure},
    options::{CollectionOptions, IndexOptions, ReadConcern, ReturnDocument, WriteConcern},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

pub(crate) mod calculation;
pub(crate) mod direct;
pub(crate) mod directory;
mod internal;
pub(crate) mod invoice;
pub(crate) mod invoice_export;
pub(crate) mod issued;
mod letterhead;
mod quotation;
pub(crate) mod recurring;
pub(crate) use quotation::{NumberFilter, Pending, SavedQuotation, Validity};
pub(crate) mod timeline;
mod workload;

/// Orders written since multi-line orders keep their state in `draft`.
const SCHEMA_VERSION: u32 = 2;

#[derive(Deserialize, Serialize)]
pub(crate) struct SavedOrder {
    schema_version: u32,
    tenant_id: String,
    organization_id: String,
    created_by: String,
    /// The create command of an order made through `POST /v1/sales/orders`; absent for orders
    /// converted from a quotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input: Option<CreateDraft>,
    pub draft: Draft,
    /// The order as first saved, kept when `draft` first changes: create and conversion
    /// replays return it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created: Option<Draft>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmation: Option<Confirmation>,
    /// Change and cancel commands, for exact replays.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    commands: Vec<OrderCommand>,
    /// Outbox for change and cancellation events, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    events: Vec<OutboxEvent>,
    /// Shipments Inventory reported, in the order they arrived. An order with one cannot
    /// change any more.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shipments: Vec<Shipment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    billed_shipments: Vec<String>,
    /// Service lines already billed on an invoice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    billed_services: Vec<String>,
    /// The progress invoices that are not cancelled, with what is left to deduct.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub progress_invoices: Vec<OpenProgress>,
    /// Service lines someone marked done, in the order it happened.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services_done: Vec<ServiceDone>,
    /// Only on an order made for a direct invoice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    direct: Option<direct::Origin>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfirmOrder {
    pub command_id: Uuid,
    pub expected_revision: u32,
    /// The company profile revision Sales kept for printing; not part of the request.
    #[serde(skip)]
    pub letterhead_revision: Option<u32>,
}

#[derive(Deserialize, Serialize)]
struct Confirmation {
    #[serde(with = "uuid::serde::hyphenated")]
    command_id: Uuid,
    expected_revision: u32,
    confirmed_by: String,
    confirmed_at: String,
    #[serde(with = "uuid::serde::hyphenated")]
    message_id: Uuid,
    /// The confirmation event, `order.confirmed.v2`.
    envelope_json: String,
    pending: bool,
    order_number: String,
    /// The company profile revision the order confirmation and delivery notes print.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    letterhead_revision: Option<u32>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CommandKind {
    Change,
    /// Correct the order number of the customer, the place of delivery or prices.
    Amend,
    Cancel,
    /// Cancel the open rest of a partly shipped order.
    Reduce,
}

#[derive(Deserialize, Serialize)]
struct OrderCommand {
    #[serde(with = "uuid::serde::hyphenated")]
    command_id: Uuid,
    kind: CommandKind,
    actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor_name: Option<String>,
    /// The command body as received, for exact replays.
    request: String,
    revision: u32,
    recorded_at: String,
    /// The delivery date before and after, when the command moved it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_date: Option<(String, String)>,
}

#[derive(Deserialize, Serialize)]
struct OutboxEvent {
    #[serde(with = "uuid::serde::hyphenated")]
    message_id: Uuid,
    envelope_json: String,
    pending: bool,
}

impl Confirmation {
    /// The confirmation record and the confirmed order.
    fn new(
        order: &SavedOrder,
        scope: Scope,
        input: &ConfirmOrder,
        traceparent: Option<String>,
        order_number: String,
    ) -> Result<(Self, Draft), Error> {
        let at_revision = order.draft.clone().confirmed(String::new(), Uuid::nil());
        let event = delivery::envelope(scope, OrderConfirmed(at_revision.fact()), traceparent)
            .map_err(Error::custom)?;
        let confirmed = order
            .draft
            .clone()
            .confirmed(event.timestamp.clone(), event.message_id);
        Ok((
            Self {
                command_id: input.command_id,
                expected_revision: input.expected_revision,
                confirmed_by: scope.actor.to_string(),
                confirmed_at: event.timestamp.clone(),
                message_id: event.message_id,
                envelope_json: serde_json::to_string(&event).map_err(Error::custom)?,
                pending: true,
                order_number,
                letterhead_revision: input.letterhead_revision,
            },
            confirmed,
        ))
    }
}

#[derive(Deserialize)]
pub(crate) struct PendingEvent {
    #[serde(rename = "_id")]
    storage_id: ObjectId,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    draft: OrderId,
    confirmation: Confirmation,
}

#[derive(Deserialize)]
pub(crate) struct PendingChange {
    #[serde(rename = "_id")]
    storage_id: ObjectId,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    draft: OrderId,
    events: Vec<OutboxEvent>,
}

#[derive(Deserialize)]
struct OrderId {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
}

fn outgoing(
    json: &str,
    message_id: Uuid,
    tenant: Uuid,
    organization: Uuid,
    order: Uuid,
) -> Result<Outgoing, nabs_messaging::Error> {
    let event = Outgoing::decode(json)?;
    if event.identity() != (message_id, Some(tenant), Some(organization), order) {
        return Err(nabs_messaging::Error::InvalidEnvelope(
            "sales outbox identity",
        ));
    }
    Ok(event)
}

impl PendingEvent {
    pub(crate) fn envelope(&self) -> Result<Outgoing, nabs_messaging::Error> {
        outgoing(
            &self.confirmation.envelope_json,
            self.confirmation.message_id,
            self.tenant_id,
            self.organization_id,
            self.draft.id,
        )
    }
}

impl PendingChange {
    fn next(&self) -> Option<&OutboxEvent> {
        self.events.iter().find(|event| event.pending)
    }

    pub(crate) fn envelope(&self) -> Result<Outgoing, nabs_messaging::Error> {
        let event = self
            .next()
            .ok_or(nabs_messaging::Error::InvalidEnvelope("sales outbox"))?;
        outgoing(
            &event.envelope_json,
            event.message_id,
            self.tenant_id,
            self.organization_id,
            self.draft.id,
        )
    }
}

impl SavedOrder {
    pub(crate) fn new(scope: Scope, input: CreateDraft, draft: Draft) -> Self {
        let mut order = Self::converted(scope, draft);
        order.input = Some(input);
        order
    }

    /// An order converted from an accepted quotation.
    pub(crate) fn converted(scope: Scope, draft: Draft) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            tenant_id: scope.tenant.to_string(),
            organization_id: scope.organization.to_string(),
            created_by: scope.actor.to_string(),
            input: None,
            draft,
            created: None,
            confirmation: None,
            commands: Vec::new(),
            events: Vec::new(),
            shipments: Vec::new(),
            billed_shipments: Vec::new(),
            billed_services: Vec::new(),
            progress_invoices: Vec::new(),
            services_done: Vec::new(),
            direct: None,
        }
    }

    /// Confirms an order before it is first saved: one converted from a quotation or made for
    /// a direct invoice, under the command that does it.
    fn confirm_new(
        &mut self,
        scope: Scope,
        (command_id, letterhead_revision): (Uuid, Option<u32>),
        traceparent: Option<String>,
        number: String,
    ) -> Result<(), Error> {
        let input = ConfirmOrder {
            command_id,
            expected_revision: self.draft.revision(),
            letterhead_revision,
        };
        let (confirmation, confirmed) =
            Confirmation::new(self, scope, &input, traceparent, number)?;
        self.draft = confirmed;
        self.confirmation = Some(confirmation);
        Ok(())
    }

    pub(crate) fn is_retry(&self, scope: Scope, input: &CreateDraft) -> bool {
        let Some(saved) = &self.input else {
            return false;
        };
        if self.draft.has_quotation_source() || self.created_by != scope.actor.to_string() {
            return false;
        }
        saved == input
    }

    pub(crate) fn is_same_command_as(&self, other: &Self) -> bool {
        !other.draft.has_quotation_source()
            && self.input.is_some()
            && self.created_by == other.created_by
            && self.input == other.input
    }

    /// The order's current state. Orders confirmed before multi-line orders kept the draft
    /// unchanged and recorded only the confirmation.
    pub(crate) fn current(&self) -> Draft {
        match &self.confirmation {
            Some(confirmation) if self.draft.status() == Status::Draft => self
                .draft
                .clone()
                .confirmed(confirmation.confirmed_at.clone(), confirmation.message_id),
            _ => self.draft.clone(),
        }
    }

    pub(crate) fn view(self) -> OrderView {
        self.current_view()
    }

    pub(crate) fn draft_view(self) -> OrderView {
        self.created.unwrap_or(self.draft).into_view()
    }

    /// The `$set` fields that save `draft` and keep the first saved order.
    fn replace_draft(&self, draft: &Draft) -> Result<Document, Error> {
        let mut set = doc! {
            "draft": bson::to_document(draft).map_err(Error::custom)?,
            "schema_version": i64::from(SCHEMA_VERSION),
        };
        if self.created.is_none() {
            set.insert(
                "created",
                bson::to_document(&self.draft).map_err(Error::custom)?,
            );
        }
        Ok(set)
    }

    /// The delivery notes already billed on an invoice.
    pub(crate) fn billed_shipments(&self) -> &[String] {
        &self.billed_shipments
    }

    /// The service lines already billed on an invoice.
    pub(crate) fn billed_services(&self) -> &[String] {
        &self.billed_services
    }

    /// Whether a valid invoice bills something of this line; a cancelled one no longer does.
    fn is_line_billed(&self, id: Uuid) -> bool {
        self.billed_services.contains(&id.to_string())
            || self.shipments.iter().any(|shipment| {
                self.billed_shipments
                    .contains(&shipment.shipment_id.to_string())
                    && shipment.lines.iter().any(|line| line.line_id == id)
            })
    }

    /// The command with the delivery notes and services it bills: those it names, or else
    /// every delivery note (at most 50, oldest first) and every service done of the order that
    /// is not billed yet.
    pub(crate) fn billable(
        &self,
        input: &crate::domain::invoice::Issue,
    ) -> crate::domain::invoice::Issue {
        let mut billable = input.clone();
        if billable.progress.is_none()
            && billable.shipment_ids.is_empty()
            && billable.service_line_ids.is_empty()
        {
            let current = self.current();
            billable.service_line_ids = current
                .offer()
                .lines()
                .iter()
                .map(|line| line.id)
                .filter(|id| {
                    self.services_done.iter().any(|done| done.line_id == *id)
                        && !self.billed_services.contains(&id.to_string())
                })
                .collect();
            billable.shipment_ids = self
                .shipments
                .iter()
                .map(|shipment| shipment.shipment_id)
                .filter(|id| !self.billed_shipments.contains(&id.to_string()))
                .take(50)
                .collect();
        }
        billable
    }

    /// The Master Data articles the command bills and leaves unrated.
    pub(crate) fn unrated_articles(&self, input: &crate::domain::invoice::Issue) -> Vec<String> {
        self.billed_articles(input, |line| input.rate(line).is_none())
    }

    /// The Master Data articles of the lines the command bills that are `wanted`.
    pub(crate) fn billed_articles(
        &self,
        input: &crate::domain::invoice::Issue,
        wanted: impl Fn(Uuid) -> bool,
    ) -> Vec<String> {
        let all = input.progress.is_some();
        let mut skus: Vec<String> = self
            .shipments
            .iter()
            .filter(|shipment| input.shipment_ids.contains(&shipment.shipment_id))
            .flat_map(|shipment| &shipment.lines)
            .filter(|line| line.product_revision.is_none() && wanted(line.line_id))
            .map(|line| line.sku.clone())
            .collect();
        let current = self.current();
        skus.extend(
            current
                .offer()
                .lines()
                .iter()
                .filter(|line| all || input.service_line_ids.contains(&line.id))
                .filter(|line| wanted(line.id))
                .filter_map(|line| line.article())
                .map(str::to_owned),
        );
        skus.sort_unstable();
        skus.dedup();
        skus
    }

    /// Whether `after` changes or drops a line of a service already done.
    fn touches_done_service(&self, before: &Draft, after: &Draft) -> bool {
        let line = |order: &Draft, id| {
            let lines = order.offer().lines();
            lines
                .iter()
                .find(|line| line.id == id)
                .map(|line| line.quantity().clone())
        };
        self.services_done
            .iter()
            .any(|done| line(before, done.line_id) != line(after, done.line_id))
    }

    /// The order number once the order is confirmed.
    pub(crate) fn document_number(&self) -> Option<String> {
        Some(self.confirmation.as_ref()?.order_number.clone())
    }

    /// The company profile revision the order's documents print their letterhead from.
    pub(crate) fn letterhead_revision(&self) -> Option<u32> {
        self.confirmation.as_ref()?.letterhead_revision
    }

    fn confirm_retry(self, scope: Scope, input: &ConfirmOrder) -> Confirm {
        if self.confirmation.as_ref().is_some_and(|saved| {
            saved.command_id == input.command_id
                && saved.expected_revision == input.expected_revision
                && saved.confirmed_by == scope.actor.to_string()
        }) {
            Confirm::Saved(Box::new(self.directory_entry()))
        } else {
            Confirm::Conflict
        }
    }

    /// The outcome of a replayed change or cancel command, if `command_id` was used before.
    fn command_replay(
        &self,
        scope: Scope,
        command_id: Uuid,
        kind: CommandKind,
        request: &str,
    ) -> Option<Mutation> {
        let saved = self
            .commands
            .iter()
            .find(|saved| saved.command_id == command_id)?;
        Some(
            if saved.kind == kind
                && saved.actor == scope.actor.to_string()
                && saved.request == request
            {
                Mutation::Saved(Box::new(self.current_view()))
            } else {
                Mutation::Conflict
            },
        )
    }

    fn current_view(&self) -> OrderView {
        self.current()
            .into_view()
            .with_number(
                self.confirmation
                    .as_ref()
                    .map(|confirmation| confirmation.order_number.clone()),
            )
            .with_shipments(&self.shipments, &self.services_done)
    }
}

/// An order with something delivered or done that is not billed yet.
pub(crate) struct ToBill {
    pub id: Uuid,
    pub number: String,
    pub customer: String,
    /// The day the oldest of it was delivered or done.
    pub since: String,
    /// What the lines come to as the order prices them; with VAT where its prices include it.
    pub amount: nabs_values::Money,
    /// More of the order is still to deliver.
    pub partly: bool,
}

impl ToBill {
    fn of(order: &SavedOrder, scope: Scope) -> Result<Option<Self>, Error> {
        use crate::domain::invoice::Issue;
        let input = order.billable(&Issue {
            expected_total: None,
            command_id: Uuid::nil(),
            expected_revision: order.current().revision(),
            shipment_ids: Vec::new(),
            service_line_ids: Vec::new(),
            vat_rates: Vec::new(),
            payment_days: None,
            cash_discount: None,
            progress: None,
        });
        let delivered = order
            .shipments
            .iter()
            .filter(|shipment| input.shipment_ids.contains(&shipment.shipment_id))
            .map(|shipment| shipment.shipped_at.as_str());
        let done = order
            .services_done
            .iter()
            .filter(|done| input.service_line_ids.contains(&done.line_id))
            .map(|done| done.done_at.as_str());
        let Some(since) = delivered.chain(done).min().map(str::to_owned) else {
            return Ok(None);
        };
        let rates = std::collections::HashMap::new();
        let invoice::ResultOfIssue::Created(bill) = invoice::preview(
            order,
            scope,
            &input,
            (&rates, None, false),
            OffsetDateTime::now_utc(),
        )?
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            id: order.draft.id,
            number: bill.order_number.clone(),
            customer: bill.customer.name().to_owned(),
            since: since.chars().take(10).collect(),
            amount: if bill.prices_include_vat {
                bill.total
            } else {
                bill.net
            },
            partly: !bill.final_invoice,
        }))
    }
}

/// A confirmed order past its delivery date with goods still to ship.
pub(crate) struct OverdueOrder {
    pub id: Uuid,
    pub number: String,
    pub customer: String,
    pub delivery_date: String,
    /// `not_shipped` or `partly_shipped`.
    pub status: crate::domain::ShipmentStatus,
}

impl SavedOrder {
    /// The current order and how far it shipped, if goods are still to ship.
    fn open_goods(&self) -> Option<(crate::domain::Draft, crate::domain::Fulfillment)> {
        let order = self.current();
        let fulfillment = crate::domain::fulfillment(&order, &self.shipments, &[])?;
        if fulfillment.status == crate::domain::ShipmentStatus::Shipped
            || fulfillment
                .lines
                .iter()
                .all(|line| line.open.value.is_zero())
        {
            return None;
        }
        Some((order, fulfillment))
    }

    /// Confirmed, its delivery date (`YYYY-MM-DD`) before `today` and goods still to ship.
    pub(crate) fn is_late(&self, today: &str) -> bool {
        self.open_goods().is_some_and(|(order, _)| {
            order.status() == Status::Confirmed
                && order.delivery_date().is_some_and(|date| date < today)
        })
    }
}

impl OverdueOrder {
    fn of(saved: &SavedOrder) -> Option<Self> {
        let (order, fulfillment) = saved.open_goods()?;
        Some(Self {
            id: order.id,
            number: saved.document_number()?,
            customer: order.offer().customer().name().to_owned(),
            delivery_date: order.delivery_date()?.to_owned(),
            status: fulfillment.status,
        })
    }
}

/// Goods that left for a customer with one delivery note.
pub(crate) struct Delivery {
    pub order_id: Uuid,
    pub order_number: Option<String>,
    pub customer: String,
    pub delivery_note: String,
    /// `YYYY-MM-DD`.
    pub shipped_on: String,
    /// "2 EA NM-1000 Module, …".
    pub items: String,
}

impl Delivery {
    /// The deliveries of one order in `from..=until` (`YYYY-MM-DD`).
    fn of(saved: &SavedOrder, from: &str, until: &str) -> Vec<Self> {
        let order = saved.current();
        let lines = order.offer().lines();
        let item = |line: &crate::domain::ShippedLine| {
            let name = lines.iter().find(|own| own.id == line.line_id);
            let name = name.map_or("", |own| own.name());
            let (value, unit) = (&line.quantity.value, &line.quantity.unit);
            format!("{value} {unit} {} {name}", line.sku)
        };
        (saved.shipments.iter())
            .filter_map(|shipment| {
                let shipped_on = shipment.shipped_at.get(..10)?;
                (from..=until).contains(&shipped_on).then(|| Self {
                    order_id: order.id,
                    order_number: saved.document_number(),
                    customer: order.offer().customer().name().to_owned(),
                    delivery_note: shipment.delivery_note_number.clone(),
                    shipped_on: shipped_on.to_owned(),
                    items: shipment
                        .lines
                        .iter()
                        .map(item)
                        .collect::<Vec<_>>()
                        .join(", "),
                })
            })
            .collect()
    }
}

/// What marking a service line done did.
pub(crate) enum MarkedDone {
    /// The order with the line done, now or before.
    Saved(Box<OrderView>),
    /// No such order or line in the caller's scope.
    Missing,
    /// The order is not confirmed, or the line is goods, not a service.
    Rejected,
}

/// What recording a shipment from Inventory did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Shipped {
    Recorded,
    /// Recorded before with the same content.
    Unchanged,
    /// No such order, or a draft: Inventory ships confirmed orders only.
    Missing,
    /// The shipment ID was recorded with another content.
    Conflict,
}

/// A change, cancel or open-rest cancellation command for [`Store::mutate`].
pub(crate) enum OrderMutation<'a> {
    Change {
        input: &'a ChangeOrder,
        priced: &'a [Line],
        /// The catalog articles of kept lines whose quantity changes.
        current: &'a [Product],
    },
    Amend(&'a AmendOrder),
    Cancel(&'a CancelOrder),
    Reduce(&'a ReduceOrder),
}

impl OrderMutation<'_> {
    fn kind(&self) -> CommandKind {
        match self {
            Self::Change { .. } => CommandKind::Change,
            Self::Amend(_) => CommandKind::Amend,
            Self::Cancel(_) => CommandKind::Cancel,
            Self::Reduce(_) => CommandKind::Reduce,
        }
    }

    /// Once something shipped, the open rest may be cancelled and what the order says corrected.
    fn after_shipment(&self) -> bool {
        matches!(self, Self::Reduce(_) | Self::Amend(_))
    }

    fn command_id(&self) -> Uuid {
        match self {
            Self::Change { input, .. } => input.command_id,
            Self::Amend(input) => input.command_id,
            Self::Cancel(input) => input.command_id,
            Self::Reduce(input) => input.command_id,
        }
    }

    fn expected_revision(&self) -> u32 {
        match self {
            Self::Change { input, .. } => input.expected_revision,
            Self::Amend(input) => input.expected_revision,
            Self::Cancel(input) => input.expected_revision,
            Self::Reduce(input) => input.expected_revision,
        }
    }

    fn request(&self) -> Result<String, Error> {
        match self {
            Self::Change { input, .. } => serde_json::to_string(input),
            Self::Amend(input) => serde_json::to_string(input),
            Self::Cancel(input) => serde_json::to_string(input),
            Self::Reduce(input) => serde_json::to_string(input),
        }
        .map_err(Error::custom)
    }

    fn apply(
        &self,
        order: &Draft,
        saved: &SavedOrder,
        (scope, actor_name): (Scope, Option<&str>),
        at: OffsetDateTime,
    ) -> Result<Draft, Rejected> {
        let timestamp = at
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|_| Rejected::Invalid)?;
        let actor = Actor {
            id: scope.actor.to_string(),
            name: actor_name.map(str::to_owned),
        };
        match self {
            Self::Change {
                input,
                priced,
                current,
            } => order.changed_at(input, priced, current, at.date(), timestamp),
            Self::Cancel(input) => order.cancel(input, actor, timestamp),
            Self::Amend(input) => {
                order.amended(input, |line| saved.is_line_billed(line), timestamp)
            }
            Self::Reduce(input) => order.reduced(
                input,
                &saved.shipments,
                &saved.services_done,
                actor,
                timestamp,
            ),
        }
    }

    /// The event for a confirmed order: its new line set, or the cancellation.
    fn event(
        &self,
        before: &Draft,
        after: &Draft,
        scope: Scope,
        traceparent: Option<String>,
    ) -> Result<OutboxEvent, Error> {
        let (message_id, json) = match self {
            Self::Change { .. } | Self::Amend(_) | Self::Reduce(_) => {
                let event = delivery::envelope(scope, OrderChanged(after.fact()), traceparent)
                    .map_err(Error::custom)?;
                (event.message_id, serde_json::to_string(&event))
            }
            Self::Cancel(input) => {
                // Cancellation releases every reservation and uses the original line shape.
                let mut lines = before.fact().lines;
                for line in &mut lines {
                    line.article_version = None;
                }
                let payload = OrderCancelled {
                    order_id: after.id,
                    revision: after.revision(),
                    reason: input.reason.clone(),
                    lines,
                };
                let event =
                    delivery::envelope(scope, payload, traceparent).map_err(Error::custom)?;
                (event.message_id, serde_json::to_string(&event))
            }
        };
        Ok(OutboxEvent {
            message_id,
            envelope_json: json.map_err(Error::custom)?,
            pending: true,
        })
    }
}

pub(crate) enum Mutation {
    Saved(Box<OrderView>),
    Missing,
    /// Stale revision, or a command ID used for another command.
    Conflict,
    /// The order is cancelled, or the change breaks a Sales rule.
    Rejected,
}

#[derive(Clone)]
pub(crate) struct Store {
    db: Database,
    orders: Collection<SavedOrder>,
    sequences: Collection<Sequence>,
    quotations: Collection<quotation::SavedQuotation>,
    quotation_sequences: Collection<Sequence>,
    letterheads: Collection<letterhead::SavedLetterhead>,
    issued: nabs_issued_documents::IssuedDocuments,
    order_tags: nabs_record_tags::RecordTags,
    quotation_tags: nabs_record_tags::RecordTags,
}

#[derive(Deserialize)]
struct Sequence {
    last: i64,
}

pub(crate) enum Insert {
    Created,
    AlreadyExists,
}

pub(crate) enum Confirm {
    Saved(Box<directory::Entry>),
    Missing,
    Conflict,
}

fn scoped(scope: Scope) -> Document {
    doc! { "tenant_id": scope.tenant.to_string(), "organization_id": scope.organization.to_string() }
}

/// The company a record is saved for, for work no person asked for.
fn scoped_ids(tenant: &str, organization: &str) -> Option<Scope> {
    Some(Scope {
        tenant: Uuid::parse_str(tenant).ok()?,
        organization: Uuid::parse_str(organization).ok()?,
        actor: Uuid::nil(),
    })
}

/// The records after this one in a list sorted newest first, each part as (field, value). For
/// records created at the same moment `same` (`$lt` or `$lte`) compares the ID.
fn older((created_at, moment): (&str, &str), (id_field, id): (&str, Uuid)) -> Document {
    doc! { "$or": [
        { created_at: { "$lt": moment } },
        { created_at: moment, id_field: { "$lt": id.to_string() } },
    ] }
}

/// The index of a list sorted newest first.
fn newest_first(created_at: &str, id: &str) -> IndexModel {
    IndexModel::builder()
        .keys(doc! { "tenant_id": 1, "organization_id": 1, created_at: -1, id: -1 })
        .build()
}

impl Store {
    pub(crate) async fn open(db: Database) -> Result<Self, Error> {
        let orders = db.collection_with_options(
            "orders",
            CollectionOptions::builder()
                .read_concern(ReadConcern::majority())
                .build(),
        );
        orders
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "tenant_id": 1, "organization_id": 1, "draft.id": 1 })
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
            )
            .await?;
        // The relay reads the outbox of every tenant.
        orders
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "confirmation.pending": 1, "_id": 1 })
                    .options(
                        IndexOptions::builder()
                            .partial_filter_expression(doc! {"confirmation.pending": true})
                            .build(),
                    )
                    .build(),
            )
            .await?;
        orders
            .create_index(
                IndexModel::builder()
                    .keys(doc! { "events.pending": 1, "_id": 1 })
                    .options(
                        IndexOptions::builder()
                            .partial_filter_expression(doc! {"events.pending": true})
                            .build(),
                    )
                    .build(),
            )
            .await?;
        directory::create_indexes(&orders).await?;
        invoice::indexes(&db).await?;
        invoice_export::indexes(&db).await?;
        recurring::indexes(&db).await?;
        let sequences = db.collection_with_options(
            "order_sequences",
            CollectionOptions::builder()
                .write_concern(WriteConcern::majority())
                .build(),
        );
        let (quotations, quotation_sequences) = quotation::open(&db).await?;
        let letterheads = letterhead::open(&db).await?;
        let order_tags = nabs_record_tags::RecordTags::open(&db, "order").await?;
        let quotation_tags = nabs_record_tags::RecordTags::open(&db, "quotation").await?;
        let issued = nabs_issued_documents::IssuedDocuments::open(&db).await?;
        let store = Self {
            db,
            orders,
            sequences,
            quotations,
            quotation_sequences,
            letterheads,
            issued,
            order_tags,
            quotation_tags,
        };
        store.extend_deadlines().await?;
        Ok(store)
    }

    pub(crate) fn order_tags(&self) -> &nabs_record_tags::RecordTags {
        &self.order_tags
    }

    pub(crate) fn quotation_tags(&self) -> &nabs_record_tags::RecordTags {
        &self.quotation_tags
    }

    /// The ids among `ids` of orders in the scope.
    pub(crate) async fn existing_orders(
        &self,
        scope: Scope,
        ids: Vec<String>,
    ) -> Result<Vec<String>, Error> {
        let mut found = Vec::new();
        let mut filter = scoped(scope);
        filter.insert("draft.id", doc! { "$in": &ids });
        let mut cursor = self
            .orders
            .clone_with_type::<Document>()
            .find(filter)
            .projection(doc! { "_id": 0, "draft.id": 1 })
            .await?;
        while cursor.advance().await? {
            if let Ok(id) = cursor
                .deserialize_current()?
                .get_document("draft")
                .and_then(|draft| draft.get_str("id"))
            {
                found.push(id.to_owned());
            }
        }
        Ok(found)
    }

    /// The ids among `ids` of quotations in the scope.
    pub(crate) async fn existing_quotations(
        &self,
        scope: Scope,
        ids: Vec<String>,
    ) -> Result<Vec<String>, Error> {
        let mut filter = scoped(scope);
        filter.insert("id", doc! { "$in": ids });
        let mut cursor = self
            .quotations
            .clone_with_type::<Document>()
            .find(filter)
            .projection(doc! { "_id": 0, "id": 1 })
            .await?;
        let mut found = Vec::new();
        while cursor.advance().await? {
            if let Ok(id) = cursor.deserialize_current()?.get_str("id") {
                found.push(id.to_owned());
            }
        }
        Ok(found)
    }

    pub(crate) fn database(&self) -> &Database {
        &self.db
    }

    pub(crate) async fn insert(&self, order: &SavedOrder) -> Result<Insert, Error> {
        match self.orders.insert_one(order).await {
            Ok(_) => Ok(Insert::Created),
            Err(error) if duplicate_key(&error) => Ok(Insert::AlreadyExists),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn get(&self, scope: Scope, id: Uuid) -> Result<Option<SavedOrder>, Error> {
        self.orders.find_one(order_filter(scope, id)).await
    }

    /// The confirmed order with this business number.
    pub(crate) async fn order_by_number(
        &self,
        scope: Scope,
        number: &str,
    ) -> Result<Option<SavedOrder>, Error> {
        let mut filter = scoped(scope);
        filter.insert("confirmation.order_number", number);
        self.orders.find_one(filter).await
    }

    pub(crate) async fn page(
        &self,
        scope: Scope,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<(Vec<OrderView>, Option<Uuid>), Error> {
        let (items, next) = self.page_orders(scope, scoped(scope), after, limit).await?;
        Ok((items.into_iter().map(SavedOrder::view).collect(), next))
    }

    /// Orders that are not cancelled: the ones with something left to ship or do, by delivery
    /// date, and at most `cap` of the newest others; and how many there are in all. Considers at
    /// most 5000 orders.
    pub(crate) async fn board_orders(
        &self,
        scope: Scope,
        customer: Option<Uuid>,
        cap: usize,
    ) -> Result<(Vec<SavedOrder>, Vec<SavedOrder>, usize), Error> {
        let mut filter = scoped(scope);
        filter.insert("draft.status", doc! {"$ne": "cancelled"});
        if let Some(customer) = customer {
            filter.insert("draft.customer.id", customer.to_string());
        }
        let mut cursor = self
            .orders
            .find(filter)
            .sort(doc! {"draft.created_at": -1, "draft.id": 1})
            .limit(5000)
            .max_time(Duration::from_secs(4))
            .await?;
        let (mut open, mut others, mut read) = (Vec::new(), Vec::new(), 0);
        while cursor.advance().await? {
            read += 1;
            let order: SavedOrder = cursor.deserialize_current()?;
            if !crate::costs::complete(&order) {
                open.push(order);
            } else if others.len() < cap {
                others.push(order);
            }
        }
        open.sort_by_cached_key(|order| {
            let due = order.current().delivery_date().map(str::to_owned);
            (due.is_none(), due)
        });
        Ok((open, others, read))
    }

    /// Confirmed orders whose confirmation time starts with a date in `from..=until`
    /// (`YYYY-MM-DD`), at most `cap` of them.
    pub(crate) async fn confirmed_between(
        &self,
        scope: Scope,
        from: &str,
        until: &str,
        cap: i64,
    ) -> Result<Vec<Draft>, Error> {
        let mut filter = scoped(scope);
        filter.insert("draft.status", "confirmed");
        // RFC 3339 times compare as text; "~" sorts after every time on the last day.
        filter.insert(
            "draft.confirmed_at",
            doc! {"$gte": from, "$lt": format!("{until}~")},
        );
        let mut cursor = self
            .orders
            .find(filter)
            .sort(doc! {"draft.id": 1})
            .limit(cap)
            .max_time(Duration::from_secs(4))
            .await?;
        let mut orders = Vec::new();
        while cursor.advance().await? {
            orders.push(cursor.deserialize_current()?.draft);
        }
        Ok(orders)
    }

    /// Confirmed orders past their delivery date (before `today`, `YYYY-MM-DD`) with goods
    /// still to ship, most overdue first: at most 50, and how many there are. Considers at most
    /// 5000 orders.
    pub(crate) async fn overdue_orders(
        &self,
        scope: Scope,
        today: &str,
    ) -> Result<(Vec<OverdueOrder>, u64), Error> {
        let mut filter = scoped(scope);
        filter.insert("draft.status", "confirmed");
        filter.insert("draft.delivery_date", doc! {"$lt": today});
        let mut cursor = self
            .orders
            .find(filter)
            .sort(doc! {"draft.delivery_date": 1, "draft.id": 1})
            .limit(5000)
            .max_time(Duration::from_secs(4))
            .await?;
        let (mut items, mut total) = (Vec::new(), 0);
        while cursor.advance().await? {
            let saved: SavedOrder = cursor.deserialize_current()?;
            let Some(overdue) = OverdueOrder::of(&saved) else {
                continue;
            };
            total += 1;
            if items.len() < 50 {
                items.push(overdue);
            }
        }
        Ok((items, total))
    }

    /// What left for customers in `from..=until` (`YYYY-MM-DD`), newest first, of one customer
    /// if `customer` names one: at most 50, and how many there are.
    pub(crate) async fn deliveries(
        &self,
        scope: Scope,
        (from, until): (&str, &str),
        customer: Option<&str>,
    ) -> Result<(Vec<Delivery>, u64), Error> {
        let mut filter = scoped(scope);
        // RFC 3339 times compare as text; "~" sorts after every time on the last day.
        filter.insert(
            "shipments",
            doc! {"$elemMatch": {"shipped_at": {"$gte": from, "$lt": format!("{until}~")}}},
        );
        let mut cursor = self
            .orders
            .find(filter)
            .limit(5000)
            .max_time(Duration::from_secs(4))
            .await?;
        let wanted = customer.unwrap_or_default().to_lowercase();
        let mut items = Vec::new();
        while cursor.advance().await? {
            let saved: SavedOrder = cursor.deserialize_current()?;
            let buyer = saved.draft.offer().customer();
            let known = format!("{} {}", buyer.name(), buyer.code()).to_lowercase();
            if wanted.split_whitespace().all(|word| known.contains(word)) {
                items.extend(Delivery::of(&saved, from, until));
            }
        }
        let total = items.len() as u64;
        items.sort_by(|a, b| {
            (&b.shipped_on, &b.delivery_note).cmp(&(&a.shipped_on, &a.delivery_note))
        });
        items.truncate(50);
        Ok((items, total))
    }

    /// Orders with something delivered or done that is not billed yet, longest waiting first:
    /// at most 50, and how many there are.
    pub(crate) async fn orders_to_bill(&self, scope: Scope) -> Result<(Vec<ToBill>, u64), Error> {
        let mut cursor = self
            .orders
            .find(directory::to_bill(scoped(scope)))
            .limit(5000)
            .max_time(Duration::from_secs(4))
            .await?;
        let mut items = Vec::new();
        while cursor.advance().await? {
            let saved: SavedOrder = cursor.deserialize_current()?;
            items.extend(ToBill::of(&saved, scope)?);
        }
        let total = items.len() as u64;
        items.sort_by(|a, b| (&a.since, &a.number).cmp(&(&b.since, &b.number)));
        items.truncate(50);
        Ok((items, total))
    }

    /// A page of orders, newest first.
    async fn page_orders(
        &self,
        scope: Scope,
        mut filter: Document,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<(Vec<SavedOrder>, Option<Uuid>), Error> {
        if let Some(after) = after {
            let Some(last) = self.get(scope, after).await? else {
                return Ok((Vec::new(), None));
            };
            filter.insert(
                "$and",
                vec![older(
                    ("draft.created_at", last.draft.created_at()),
                    ("draft.id", after),
                )],
            );
        }
        let mut items: Vec<SavedOrder> = Vec::with_capacity(limit);
        let mut cursor = self
            .orders
            .find(filter)
            .sort(doc! {"draft.created_at": -1, "draft.id": -1})
            .limit(limit as i64 + 1)
            .max_time(Duration::from_secs(2))
            .await?;
        while cursor.advance().await? {
            if items.len() == limit {
                let next = items.last().map(|order| order.draft.id);
                return Ok((items, next));
            }
            items.push(cursor.deserialize_current()?);
        }
        Ok((items, None))
    }

    pub(crate) async fn confirm(
        &self,
        scope: Scope,
        id: Uuid,
        input: ConfirmOrder,
        traceparent: Option<String>,
    ) -> Result<Confirm, Error> {
        let Some(order) = self.get(scope, id).await? else {
            return Ok(Confirm::Missing);
        };
        if order.confirmation.is_some() {
            return Ok(order.confirm_retry(scope, &input));
        }
        if order.draft.status() != Status::Draft
            || input.expected_revision != order.draft.revision()
        {
            return Ok(Confirm::Conflict);
        }
        self.initialize_order_sequence(scope).await?;
        self.db
            .client()
            .start_session()
            .await?
            .start_transaction()
            .read_concern(ReadConcern::snapshot())
            .write_concern(WriteConcern::majority())
            .and_run(
                (self, &input, traceparent.as_deref()),
                |session, context| {
                    let (store, input, traceparent) = *context;
                    Box::pin(store.confirm_in_session(session, scope, id, input, traceparent))
                },
            )
            .await
    }

    async fn initialize_order_sequence(&self, scope: Scope) -> Result<(), Error> {
        // Initialize outside the transaction so concurrent first confirmations use
        // the same counter. Equality on _id and an unchanged key make the upsert safe.
        self.sequences
            .update_one(
                doc! {"_id": scoped(scope)},
                doc! {"$setOnInsert": {"last": 0_i64}},
            )
            .upsert(true)
            .await?;
        Ok(())
    }

    async fn next_order_number(
        &self,
        session: &mut ClientSession,
        scope: Scope,
    ) -> Result<String, Error> {
        let sequence = self
            .sequences
            .find_one_and_update(
                doc! { "_id": scoped(scope), "last": { "$gte": 0_i64, "$lt": i64::MAX } },
                doc! { "$inc": { "last": 1_i64 } },
            )
            .return_document(ReturnDocument::After)
            .session(session)
            .await?
            .ok_or_else(|| Error::custom("Sales order sequence missing or exhausted"))?;
        Ok(format!("SO-{:08}", sequence.last))
    }

    async fn confirm_in_session(
        &self,
        session: &mut ClientSession,
        scope: Scope,
        id: Uuid,
        input: &ConfirmOrder,
        traceparent: Option<&str>,
    ) -> Result<Confirm, Error> {
        let mut filter = order_filter(scope, id);
        let Some(order) = self
            .orders
            .find_one(filter.clone())
            .session(&mut *session)
            .await?
        else {
            return Ok(Confirm::Missing);
        };
        if order.confirmation.is_some() {
            return Ok(order.confirm_retry(scope, input));
        }
        if order.draft.status() != Status::Draft
            || input.expected_revision != order.draft.revision()
        {
            return Ok(Confirm::Conflict);
        }

        let number = self.next_order_number(session, scope).await?;
        let (confirmation, confirmed) =
            Confirmation::new(&order, scope, input, traceparent.map(str::to_owned), number)?;
        // A competing confirmation or change modifies this document, causing MongoDB to
        // retry the transaction or let the next attempt see the saved result.
        filter.extend(doc! {
            "draft.revision": i64::from(input.expected_revision),
            "draft.status": "draft",
            "confirmation": { "$exists": false },
        });
        let mut set = order.replace_draft(&confirmed)?;
        set.insert(
            "confirmation",
            bson::to_document(&confirmation).map_err(Error::custom)?,
        );
        let saved = self
            .orders
            .find_one_and_update(filter, doc! { "$set": set })
            .return_document(ReturnDocument::After)
            .session(&mut *session)
            .await?
            .ok_or_else(|| Error::custom("Sales order disappeared during confirmation"))?;
        self.issue_paper(session, scope, Paper::Order(&saved))
            .await?;
        Ok(Confirm::Saved(Box::new(saved.directory_entry())))
    }

    pub(crate) async fn next_event(&self) -> Result<Option<PendingEvent>, Error> {
        self.orders
            .clone_with_type()
            .find_one(doc! {"confirmation.pending": true})
            .projection(
                doc! { "draft.id": 1, "tenant_id": 1, "organization_id": 1, "confirmation": 1 },
            )
            .sort(doc! {"_id": 1})
            .await
    }

    pub(crate) async fn mark_sent(&self, pending: &PendingEvent) -> Result<(), Error> {
        self.orders.update_one(
            doc! {
                "_id": pending.storage_id,
                "tenant_id": pending.tenant_id.to_string(),
                "organization_id": pending.organization_id.to_string(),
                "confirmation.message_id": pending.confirmation.message_id.to_string(),
                "confirmation.pending": true,
            },
            doc! {"$set": {"confirmation.pending": false, "confirmation.published_at": DateTime::now()}},
        ).await?;
        Ok(())
    }
}

impl Store {
    /// Applies a change or cancel command to the current order in one transaction, with the
    /// event for a confirmed order in the same write.
    pub(crate) async fn mutate(
        &self,
        (scope, actor_name): (Scope, Option<&str>),
        id: Uuid,
        command: OrderMutation<'_>,
        traceparent: Option<String>,
    ) -> Result<Mutation, Error> {
        let request = command.request()?;
        self.db
            .client()
            .start_session()
            .await?
            .start_transaction()
            .read_concern(ReadConcern::snapshot())
            .write_concern(WriteConcern::majority())
            .and_run(
                (self, &command, request.as_str(), traceparent.as_deref()),
                |session, context| {
                    let (store, command, request, traceparent) = *context;
                    Box::pin(store.mutate_in_session(
                        session,
                        (scope, actor_name),
                        id,
                        command,
                        request,
                        traceparent,
                    ))
                },
            )
            .await
    }

    async fn mutate_in_session(
        &self,
        session: &mut ClientSession,
        (scope, actor_name): (Scope, Option<&str>),
        id: Uuid,
        command: &OrderMutation<'_>,
        request: &str,
        traceparent: Option<&str>,
    ) -> Result<Mutation, Error> {
        let filter = order_filter(scope, id);
        let Some(order) = self
            .orders
            .find_one(filter.clone())
            .session(&mut *session)
            .await?
        else {
            return Ok(Mutation::Missing);
        };
        if let Some(replay) =
            order.command_replay(scope, command.command_id(), command.kind(), request)
        {
            return Ok(replay);
        }
        let before = order.current();
        if before.revision() != command.expected_revision() {
            return Ok(Mutation::Conflict);
        }
        let started = !order.shipments.is_empty() || !order.billed_services.is_empty();
        if started && !command.after_shipment() {
            return Ok(Mutation::Rejected);
        }
        // The customer keeps no invoice over an order that is gone.
        let billed = order
            .progress_invoices
            .iter()
            .any(|own| own.left().is_some());
        if billed && matches!(command, OrderMutation::Cancel(_)) {
            return Ok(Mutation::Rejected);
        }
        let now = OffsetDateTime::now_utc();
        let Ok(after) = command.apply(&before, &order, (scope, actor_name), now) else {
            return Ok(Mutation::Rejected);
        };
        // What was done is billed as it was ordered.
        if order.touches_done_service(&before, &after) {
            return Ok(Mutation::Rejected);
        }
        let record = OrderCommand {
            command_id: command.command_id(),
            kind: command.kind(),
            actor: scope.actor.to_string(),
            actor_name: actor_name.map(str::to_owned),
            request: request.to_owned(),
            revision: after.revision(),
            recorded_at: after_timestamp(now)?,
            delivery_date: before
                .delivery_date()
                .zip(after.delivery_date())
                .filter(|(old, new)| old != new)
                .map(|(old, new)| (old.to_owned(), new.to_owned())),
        };
        let mut push = doc! { "commands": bson::to_document(&record).map_err(Error::custom)? };
        if before.status() == Status::Confirmed {
            let event = command.event(&before, &after, scope, traceparent.map(str::to_owned))?;
            push.insert("events", bson::to_document(&event).map_err(Error::custom)?);
        }
        let mut guarded = filter;
        guarded.insert("draft.revision", i64::from(order.draft.revision()));
        let saved = self
            .orders
            .find_one_and_update(
                guarded,
                doc! {"$set": order.replace_draft(&after)?, "$push": push},
            )
            .return_document(ReturnDocument::After)
            .session(&mut *session)
            .await?
            .ok_or_else(|| Error::custom("Sales order changed during the command"))?;
        // The changed or cancelled order goes to the customer as a new confirmation.
        if saved.confirmation.is_some() {
            self.issue_paper(session, scope, Paper::Order(&saved))
                .await?;
        }
        Ok(Mutation::Saved(Box::new(saved.view())))
    }

    /// Records a shipment Inventory reported for an order, once per shipment ID, together with
    /// its delivery note.
    pub(crate) async fn record_shipment(
        &self,
        scope: Scope,
        id: Uuid,
        shipment: &Shipment,
    ) -> Result<Shipped, Error> {
        self.db
            .client()
            .start_session()
            .await?
            .start_transaction()
            .read_concern(ReadConcern::snapshot())
            .write_concern(WriteConcern::majority())
            .and_run((self, shipment), |session, context| {
                let (store, shipment) = *context;
                Box::pin(store.record_shipment_in_session(session, scope, id, shipment))
            })
            .await
    }

    async fn record_shipment_in_session(
        &self,
        session: &mut ClientSession,
        scope: Scope,
        id: Uuid,
        shipment: &Shipment,
    ) -> Result<Shipped, Error> {
        let filter = order_filter(scope, id);
        let Some(order) = self
            .orders
            .find_one(filter.clone())
            .session(&mut *session)
            .await?
        else {
            return Ok(Shipped::Missing);
        };
        if let Some(known) = order
            .shipments
            .iter()
            .find(|known| known.shipment_id == shipment.shipment_id)
        {
            return Ok(if known == shipment {
                Shipped::Unchanged
            } else {
                Shipped::Conflict
            });
        }
        if order.current().status() == Status::Draft {
            return Ok(Shipped::Missing);
        }
        let saved = self
            .orders
            .find_one_and_update(
                filter,
                doc! {"$push": {"shipments": bson::to_document(shipment).map_err(Error::custom)?}},
            )
            .return_document(ReturnDocument::After)
            .session(&mut *session)
            .await?
            .ok_or_else(|| Error::custom("Sales order changed while recording a shipment"))?;
        let note = Paper::DeliveryNote(&saved, shipment.shipment_id);
        self.issue_paper(session, scope, note).await?;
        Ok(Shipped::Recorded)
    }

    /// Marks a service line of a confirmed order done, once: marking it again returns the
    /// order as it is. Neither the order revision nor Inventory is involved.
    pub(crate) async fn mark_service_done(
        &self,
        (scope, actor_name): (Scope, Option<&str>),
        id: Uuid,
        line_id: Uuid,
    ) -> Result<MarkedDone, Error> {
        let filter = order_filter(scope, id);
        let Some(order) = self.orders.find_one(filter.clone()).await? else {
            return Ok(MarkedDone::Missing);
        };
        let current = order.current();
        let Some(line) = current
            .offer()
            .lines()
            .iter()
            .find(|line| line.id == line_id)
        else {
            return Ok(MarkedDone::Missing);
        };
        if current.status() != Status::Confirmed || !line.is_service() {
            return Ok(MarkedDone::Rejected);
        }
        if order
            .services_done
            .iter()
            .any(|done| done.line_id == line_id)
        {
            return Ok(MarkedDone::Saved(Box::new(order.view())));
        }
        let done = ServiceDone {
            line_id,
            done_at: after_timestamp(OffsetDateTime::now_utc())?,
            done_by: scope.actor,
            done_by_name: actor_name.map(str::to_owned),
        };
        let mut guarded = filter.clone();
        guarded.insert("draft.status", doc! {"$ne": "cancelled"});
        guarded.insert("services_done.line_id", doc! {"$ne": line_id.to_string()});
        let saved = self
            .orders
            .find_one_and_update(
                guarded,
                doc! {"$push": {"services_done": bson::to_document(&done).map_err(Error::custom)?}},
            )
            .return_document(ReturnDocument::After)
            .await?;
        if let Some(saved) = saved {
            return Ok(MarkedDone::Saved(Box::new(saved.view())));
        }
        // Someone marked it at the same time, or the order was cancelled meanwhile.
        match self.orders.find_one(filter).await? {
            Some(order)
                if order
                    .services_done
                    .iter()
                    .any(|done| done.line_id == line_id) =>
            {
                Ok(MarkedDone::Saved(Box::new(order.view())))
            }
            Some(_) => Ok(MarkedDone::Rejected),
            None => Ok(MarkedDone::Missing),
        }
    }

    /// The oldest order with a pending change or cancellation event whose confirmation event
    /// is already published.
    pub(crate) async fn next_change_event(&self) -> Result<Option<PendingChange>, Error> {
        self.orders
            .clone_with_type()
            .find_one(doc! {
                "events.pending": true,
                "confirmation.pending": { "$ne": true },
            })
            .projection(doc! { "draft.id": 1, "tenant_id": 1, "organization_id": 1, "events": 1 })
            .sort(doc! {"_id": 1})
            .await
    }

    pub(crate) async fn mark_change_sent(&self, pending: &PendingChange) -> Result<(), Error> {
        let Some(event) = pending.next() else {
            return Ok(());
        };
        self.orders
            .update_one(
                doc! {
                    "_id": pending.storage_id,
                    "tenant_id": pending.tenant_id.to_string(),
                    "organization_id": pending.organization_id.to_string(),
                    "events": { "$elemMatch": {
                        "message_id": event.message_id.to_string(), "pending": true,
                    } },
                },
                doc! {"$set": {"events.$.pending": false, "events.$.published_at": DateTime::now()}},
            )
            .await?;
        Ok(())
    }
}

pub(crate) fn after_timestamp(at: OffsetDateTime) -> Result<String, Error> {
    at.format(&time::format_description::well_known::Rfc3339)
        .map_err(Error::custom)
}

fn order_filter(scope: Scope, id: Uuid) -> Document {
    let mut filter = scoped(scope);
    filter.insert("draft.id", id.to_string());
    filter
}

fn duplicate_key(error: &Error) -> bool {
    matches!(error.kind.as_ref(), ErrorKind::Write(WriteFailure::WriteError(error)) if error.code == 11000)
}

/// Case does not matter and every sign counts as itself, not as a pattern.
fn contains(text: &str) -> mongodb::bson::Document {
    let mut pattern = String::new();
    for sign in text.chars() {
        if sign.is_ascii_punctuation() {
            pattern.push('\\');
        }
        pattern.push(sign);
    }
    mongodb::bson::doc! { "$regex": pattern, "$options": "i" }
}
