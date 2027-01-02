//! The timelines of Sales records, read from what each record already keeps: its creation, the
//! confirmation, changes and cancellations, shipments, service lines done, invoices and
//! payments. Nothing is written twice; a fact the record never kept is not in its timeline.
use super::{
    CommandKind, SavedOrder,
    invoice::{SavedInvoice, outbox::utc},
};
use nabs_record_file::{Attachment, Entry, Link, RecordRef, Severity, Source, Timeline};
use uuid::Uuid;

pub(crate) const ORDER: &str = "sales-order";
pub(crate) const QUOTATION: &str = "sales-quotation";
pub(crate) const INVOICE: &str = "sales-invoice";
/// Procurement's purchase orders for customer orders.
pub(crate) const PURCHASE_ORDER: &str = "order-purchase-order";
const PDF: &str = "application/pdf";

/// Where a Sales record's own timeline is served.
pub(crate) fn path(kind: &str, id: Uuid) -> String {
    format!("/v1/sales/timeline/{kind}/{id}")
}

fn pdf(name: &str, href: String) -> Attachment {
    Attachment {
        name: format!("{name}.pdf"),
        media_type: PDF.to_owned(),
        href: Some(href),
        document_id: None,
    }
}

impl SavedOrder {
    pub(crate) fn record(&self) -> RecordRef {
        RecordRef {
            kind: ORDER.to_owned(),
            id: self.draft.id,
            number: self.document_number(),
        }
    }

    /// The order's own timeline, without its invoices. `kept` are the revisions whose order
    /// confirmation is stored; each step links the one it was issued with.
    pub(crate) fn timeline(&self, kept: &[u32]) -> Timeline {
        let order = self.record();
        let number = self.document_number().unwrap_or_default();
        let printed = |revision: u32| {
            pdf(
                &format!("{number}-r{revision}"),
                format!(
                    "/v1/sales/orders/{}/revisions/{revision}/pdf",
                    self.draft.id
                ),
            )
        };
        let id = self.draft.id;
        let first = self.created.as_ref().unwrap_or(&self.draft);
        let mut entries = Vec::new();
        let created = match first.source_quotation() {
            Some(source) => Entry::new(
                &order,
                "created",
                first.created_at(),
                Source::User,
                "sales-order.converted",
                format!("Order created from quotation {}", source.quotation_number),
            )
            .param("quotation", &source.quotation_number)
            .refer(RecordRef::new(
                QUOTATION,
                source.id,
                Some(&source.quotation_number),
            )),
            None => Entry::new(
                &order,
                "created",
                first.created_at(),
                Source::User,
                "sales-order.created",
                "Order drafted",
            ),
        };
        entries.push(created.by(Some(&self.created_by), None));
        if let Some(confirmation) = &self.confirmation {
            let first = confirmation.expected_revision + 1;
            entries.push(
                Entry::new(
                    &order,
                    "confirmed",
                    &confirmation.confirmed_at,
                    Source::User,
                    "sales-order.confirmed",
                    format!("Order {number} confirmed"),
                )
                .by(Some(&confirmation.confirmed_by), None)
                .param("number", &number)
                .attach(if kept.contains(&first) {
                    printed(first)
                } else {
                    pdf(&number, format!("/v1/sales/orders/{id}/pdf"))
                }),
            );
        }
        for command in self
            .commands
            .iter()
            .filter(|command| matches!(command.kind, CommandKind::Change | CommandKind::Amend))
        {
            let (key, text) = match &command.delivery_date {
                Some((old, new)) => (
                    "sales-order.date-changed",
                    format!("Delivery date moved from {old} to {new}"),
                ),
                None => (
                    "sales-order.changed",
                    format!("Order changed (revision {})", command.revision),
                ),
            };
            let mut entry = Entry::new(
                &order,
                &format!("changed:{}", command.revision),
                &command.recorded_at,
                Source::User,
                key,
                text,
            )
            .by(Some(&command.actor), command.actor_name.as_deref())
            .param("revision", command.revision.to_string());
            if let Some((old, new)) = &command.delivery_date {
                entry = entry.param("from", old).param("to", new);
            }
            if kept.contains(&command.revision) {
                entry = entry.attach(printed(command.revision));
            }
            entries.push(entry);
        }
        let current = &self.draft;
        for reduction in current.reductions() {
            entries.push(
                Entry::new(
                    &order,
                    &format!("remainder-cancelled:{}", reduction.revision),
                    &reduction.reduced_at,
                    Source::User,
                    "sales-order.remainder-cancelled",
                    format!("Open rest cancelled: {}", reduction.reason),
                )
                .by(
                    Some(&reduction.reduced_by),
                    reduction.reduced_by_name.as_deref(),
                )
                .param("reason", &reduction.reason)
                .severity(Severity::Warning),
            );
        }
        if let Some(cancellation) = current.cancellation() {
            entries.push(
                Entry::new(
                    &order,
                    "cancelled",
                    &cancellation.cancelled_at,
                    Source::User,
                    "sales-order.cancelled",
                    format!("Order cancelled: {}", cancellation.reason),
                )
                .by(
                    Some(&cancellation.cancelled_by),
                    cancellation.cancelled_by_name.as_deref(),
                )
                .param("reason", &cancellation.reason)
                .severity(Severity::Problem),
            );
        }
        for shipment in &self.shipments {
            let note = &shipment.delivery_note_number;
            let serials: Vec<&str> = shipment
                .lines
                .iter()
                .flat_map(|line| &line.serials)
                .map(|serial| serial.serial_number.as_str())
                .collect();
            let mut entry = Entry::new(
                &order,
                &format!("shipped:{}", shipment.shipment_id),
                &shipment.shipped_at,
                Source::System,
                "sales-order.shipped",
                format!("Shipped with delivery note {note}"),
            )
            .param("delivery_note", note)
            .attach(pdf(
                note,
                format!(
                    "/v1/sales/orders/{id}/shipments/{}/delivery-note",
                    shipment.shipment_id
                ),
            ));
            if !serials.is_empty() {
                entry = entry.param("serials", serials.join(", "));
            }
            entries.push(entry);
        }
        let lines = current.offer().lines();
        for done in &self.services_done {
            let name = lines
                .iter()
                .find(|line| line.id == done.line_id)
                .map(|line| line.name().to_owned())
                .unwrap_or_default();
            entries.push(
                Entry::new(
                    &order,
                    &format!("service-done:{}", done.line_id),
                    &done.done_at,
                    Source::User,
                    "sales-order.service-done",
                    format!("Service done: {name}"),
                )
                .by(
                    Some(&done.done_by.to_string()),
                    done.done_by_name.as_deref(),
                )
                .param("line", name),
            );
        }
        let mut timeline = Timeline::new(order);
        timeline.entries = entries;
        if let Some(source) = first.source_quotation() {
            timeline.links.push(Link {
                record: RecordRef::new(QUOTATION, source.id, Some(&source.quotation_number)),
                state: Some("accepted".to_owned()),
                timeline: path(QUOTATION, source.id),
            });
        }
        timeline
    }
}

impl SavedInvoice {
    pub(crate) fn record(&self) -> RecordRef {
        RecordRef::new(INVOICE, self.invoice.id, Some(&self.invoice.invoice_number))
    }

    /// The invoice's own timeline: issued, each payment, and its order.
    pub(crate) fn timeline(&self) -> Timeline {
        let invoice = &self.invoice;
        let record = self.record();
        let order = RecordRef::new(ORDER, invoice.order_id, Some(&invoice.order_number));
        let number = &invoice.invoice_number;
        // Timelines sort by time as text, which only works in one time zone.
        let at = |local: &str| utc(local).unwrap_or_else(|_| local.to_owned());
        let mut timeline = Timeline::new(record.clone());
        timeline.entries.push(
            Entry::new(
                &record,
                "issued",
                &at(&invoice.issued_at),
                Source::User,
                "sales-invoice.issued",
                match &invoice.progress {
                    Some(_) => format!("Progress invoice {number} issued over {}", invoice.total),
                    None => format!("Invoice {number} issued over {}", invoice.total),
                },
            )
            .by(
                Some(&invoice.issued_by.to_string()),
                invoice.issued_by_name.as_deref(),
            )
            .param("number", number)
            .param("total", invoice.total.to_string())
            .param("due_date", &invoice.due_date)
            .refer(order.clone())
            .attach(pdf(
                number,
                format!("/v1/sales/invoices/{}/pdf", invoice.id),
            )),
        );
        for own in &self.reversed_payments {
            let amount = own.entry.payment.amount.to_string();
            timeline.entries.push(
                Entry::new(
                    &record,
                    &format!("payment-reversed:{}", own.id),
                    &at(&own.reversed_at),
                    Source::User,
                    "sales-invoice.payment-reversed",
                    format!("Payment of {amount} taken back: {}", own.reason),
                )
                .by(
                    Some(&own.reversed_by.to_string()),
                    own.reversed_by_name.as_deref(),
                )
                .param("amount", amount)
                .param("reason", &own.reason)
                .severity(Severity::Warning),
            );
        }
        let taken_back = self
            .reversed_payments
            .iter()
            .map(|own| (own.id, &own.entry));
        let recorded = self
            .payments
            .iter()
            .map(|saved| (saved.entry.payment.command_id, &saved.entry));
        for (id, payment) in recorded.chain(taken_back) {
            let mut entry = Entry::new(
                &record,
                &format!("payment:{id}"),
                &at(&payment.recorded_at),
                Source::User,
                if payment.payment.refund {
                    "sales-invoice.refund-recorded"
                } else {
                    "sales-invoice.payment-recorded"
                },
                format!(
                    "{} of {} recorded for {number}",
                    if payment.payment.refund {
                        "Refund"
                    } else {
                        "Payment"
                    },
                    payment.payment.amount
                ),
            )
            .by(
                Some(&payment.recorded_by.to_string()),
                payment.recorded_by_name.as_deref(),
            )
            .param("amount", payment.payment.amount.to_string())
            .param("payment_date", &payment.payment.payment_date)
            .param("remaining", payment.remaining.to_string());
            if let Some(own) = &payment.cash_discount {
                entry = entry.param("cash_discount", own.amount.to_string());
            }
            timeline.entries.push(entry);
        }
        for own in self.credits.iter().map(|own| &own.entry) {
            let (credit, total) = (&own.credit_number, own.amounts.total.to_string());
            timeline.entries.push(
                Entry::new(
                    &record,
                    &format!("credit:{}", own.id),
                    &at(&own.issued_at),
                    Source::User,
                    "sales-invoice.credited",
                    format!(
                        "{total} of invoice {number} credited with {credit}: {}",
                        own.reason
                    ),
                )
                .by(
                    Some(&own.issued_by.to_string()),
                    own.issued_by_name.as_deref(),
                )
                .param("invoice", number)
                .param("number", credit)
                .param("total", total)
                .param("reason", &own.reason)
                .attach(pdf(
                    credit,
                    format!("/v1/sales/invoices/{}/credits/{}/pdf", invoice.id, own.id),
                )),
            );
        }
        if let Some(own) = &self.cancellation {
            let number = &own.cancellation_number;
            timeline.entries.push(
                Entry::new(
                    &record,
                    "cancelled",
                    &at(&own.cancelled_at),
                    Source::User,
                    "sales-invoice.cancelled",
                    format!(
                        "Invoice {} cancelled with {number}: {}",
                        invoice.invoice_number, own.reason
                    ),
                )
                .by(
                    Some(&own.cancelled_by.to_string()),
                    own.cancelled_by_name.as_deref(),
                )
                .param("invoice", &invoice.invoice_number)
                .param("number", number)
                .param("reason", &own.reason)
                .attach(pdf(
                    number,
                    format!("/v1/sales/invoices/{}/cancellation/pdf", invoice.id),
                ))
                .severity(Severity::Warning),
            );
        }
        timeline.links.push(Link {
            record: order,
            state: None,
            timeline: path(ORDER, invoice.order_id),
        });
        timeline
    }

    /// The invoice as a link from its order, with its payment state.
    pub(crate) fn link(&self, today: time::Date) -> Link {
        let state = serde_json::to_value(self.item(today).status)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| "open".to_owned());
        Link {
            record: self.record(),
            state: Some(state),
            timeline: path(INVOICE, self.invoice.id),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::{Confirmation, Delivery};
    use super::*;
    use crate::domain::{CreateDraft, Draft, Product, shipment_fixture};
    use nabs_identity::Scope;
    use serde_json::json;

    pub(crate) fn order() -> SavedOrder {
        let scope = Scope {
            tenant: Uuid::from_u128(1),
            organization: Uuid::from_u128(2),
            actor: Uuid::from_u128(3),
        };
        let input = CreateDraft::Product(crate::domain::CreateFromProduct {
            id: Uuid::from_u128(5),
            customer_id: Uuid::from_u128(6),
            sku: "NM-1000".into(),
            product_revision: "A".into(),
            quantity: nabs_values::Quantity::parse("2", "EA").unwrap(),
        });
        let address = json!({
            "street": "Example 1", "postal_code": "12345", "city": "Example", "country": "DE"
        });
        let customer = serde_json::from_value(json!({
            "id": Uuid::from_u128(6), "revision": 1, "code": "CUS-1", "name": "Synthetic",
            "profile": {
                "contact": "Buyer", "address": address, "delivery_address": address,
                "payment_days": 30, "currency": "EUR", "language": "en"
            }
        }))
        .unwrap();
        let product =
            Product::revision_of("NM-1000".into(), "A".into(), "Module".into(), "100.00").unwrap();
        let offer = crate::domain::Offer::new(&input.offer(), customer, &[product]).unwrap();
        let draft = Draft::new(input.id(), &offer, "2026-12-01T09:00:00Z".into());
        SavedOrder::new(scope, input, draft)
    }

    /// The fixture order confirmed as SO-00000012, due on `delivery_date`.
    pub(crate) fn confirmed(delivery_date: &str) -> SavedOrder {
        let mut order = order();
        order.confirmation = Some(Confirmation {
            command_id: Uuid::from_u128(7),
            expected_revision: 1,
            confirmed_by: Uuid::from_u128(3).to_string(),
            confirmed_at: "2026-12-02T10:00:00Z".into(),
            message_id: Uuid::from_u128(8),
            envelope_json: String::new(),
            pending: false,
            order_number: "SO-00000012".into(),
            letterhead_revision: None,
        });
        let mut value = serde_json::to_value(&order).unwrap();
        value["draft"]["delivery_date"] = json!(delivery_date);
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_delivery_counts_on_the_days_asked_for() {
        let mut order = confirmed("2026-12-20");
        let line = order.draft.offer().lines()[0].id;
        for (id, note) in [(9, "DN-00000004"), (10, "DN-00000005")] {
            (order.shipments).push(shipment_fixture(id, note, &[(line, "1", "2")]));
        }
        order.shipments[0].shipped_at = "2026-12-10T23:59:00Z".into();
        order.shipments[1].shipped_at = "2026-12-11T08:00:00Z".into();
        let found = Delivery::of(&order, "2026-12-09", "2026-12-10");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].delivery_note, "DN-00000004");
        assert_eq!(found[0].shipped_on, "2026-12-10");
        assert_eq!(found[0].items, "1 EA NM-1000 Module");
        assert_eq!(found[0].order_number.as_deref(), Some("SO-00000012"));
        assert_eq!(Delivery::of(&order, "2026-12-10", "2026-12-11").len(), 2);
    }

    #[test]
    fn a_confirmed_order_reads_with_its_number_and_bills_unbilled_notes_by_default() {
        let mut order = confirmed("2026-12-20");
        let line = order.draft.offer().lines()[0].id;
        order
            .shipments
            .push(shipment_fixture(9, "DN-00000004", &[(line, "1", "1")]));
        order
            .shipments
            .push(shipment_fixture(10, "DN-00000005", &[(line, "1", "2")]));
        order.billed_shipments.push(Uuid::from_u128(9).to_string());
        let unnamed: crate::domain::invoice::Issue = serde_json::from_value(json!({
            "command_id": Uuid::from_u128(11), "expected_revision": 2
        }))
        .unwrap();
        assert!(unnamed.valid());
        assert_eq!(order.billable(&unnamed).shipment_ids, [Uuid::from_u128(10)]);
        let mut named = unnamed.clone();
        named.shipment_ids = vec![Uuid::from_u128(9)];
        assert_eq!(order.billable(&named).shipment_ids, [Uuid::from_u128(9)]);
        let view = serde_json::to_value(order.view()).unwrap();
        assert_eq!(view["order_number"], "SO-00000012");
        assert!(
            serde_json::to_value(super::tests::order().view()).unwrap()["order_number"].is_null()
        );
    }

    #[test]
    fn an_order_timeline_reads_the_facts_the_order_keeps_newest_first() {
        let mut order = order();
        order.confirmation = Some(Confirmation {
            command_id: Uuid::from_u128(7),
            expected_revision: 1,
            confirmed_by: Uuid::from_u128(3).to_string(),
            confirmed_at: "2026-12-02T10:00:00Z".into(),
            message_id: Uuid::from_u128(8),
            envelope_json: String::new(),
            pending: false,
            order_number: "SO-00000012".into(),
            letterhead_revision: None,
        });
        let line = order.draft.offer().lines()[0].id;
        order
            .shipments
            .push(shipment_fixture(9, "DN-00000004", &[(line, "2", "2")]));
        let timeline = order.timeline(&[2]).finish();
        let keys: Vec<&str> = timeline
            .entries
            .iter()
            .map(|entry| entry.title.key.as_str())
            .collect();
        assert_eq!(
            keys,
            [
                "sales-order.shipped",
                "sales-order.confirmed",
                "sales-order.created"
            ]
        );
        assert_eq!(timeline.record.number.as_deref(), Some("SO-00000012"));
        let shipped = &timeline.entries[0];
        assert_eq!(shipped.source, Source::System);
        assert_eq!(shipped.title.params["delivery_note"], "DN-00000004");
        assert_eq!(
            shipped.attachments[0].href.as_deref(),
            Some(
                "/v1/sales/orders/00000000-0000-0000-0000-000000000005/shipments/\
                 00000000-0000-0000-0000-000000000009/delivery-note"
            )
        );
        let confirmed = &timeline.entries[1];
        assert_eq!(confirmed.source, Source::User);
        assert_eq!(
            confirmed.attachments[0].href.as_deref(),
            Some("/v1/sales/orders/00000000-0000-0000-0000-000000000005/revisions/2/pdf"),
            "the confirmation as it was issued"
        );
        assert_eq!(
            confirmed
                .actor
                .as_ref()
                .and_then(|actor| actor.id.as_deref()),
            Some("00000000-0000-0000-0000-000000000003")
        );
        assert!(timeline.links.is_empty(), "no quotation, no links");
    }
}
