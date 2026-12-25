use super::{SavedInvoice, Store, filter};
use crate::delivery::{BillingEvent, InvoiceIssued, PaymentRecorded, dated_envelope};
use mongodb::{
    bson::{Document, doc},
    error::Error,
};
use nabs_identity::Scope;
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

pub(crate) struct Pending {
    pub event: BillingEvent,
    guard: Document,
    update: Document,
}

/// Documents carry the company's local time, events UTC.
pub(in crate::store) fn utc(at: &str) -> Result<String, Error> {
    let at = OffsetDateTime::parse(at, &Rfc3339).map_err(Error::custom)?;
    at.to_offset(UtcOffset::UTC)
        .format(&Rfc3339)
        .map_err(Error::custom)
}

impl SavedInvoice {
    // The immutable business facts supply the actor and time, including on relay retries.
    fn pending_event(self) -> Result<Pending, Error> {
        let invoice_id = self.invoice.id;
        let scope = Scope {
            tenant: self.tenant_id.parse().map_err(Error::custom)?,
            organization: self.organization_id.parse().map_err(Error::custom)?,
            actor: self.invoice.issued_by,
        };
        let mut guard = filter(scope, invoice_id);
        if self.pending {
            let payload = InvoiceIssued {
                invoice_id,
                order_id: self.invoice.order_id,
            };
            let event = dated_envelope(
                scope,
                payload,
                None,
                self.message_id,
                utc(&self.invoice.issued_at)?,
            )
            .map_err(Error::custom)?;
            guard.insert("message_id", self.message_id.to_string());
            guard.insert("pending", true);
            return Ok(Pending {
                event: BillingEvent::Issued(event),
                guard,
                update: doc! {"$set":{"pending":false}},
            });
        }
        let saved = self
            .payments
            .into_iter()
            .find(|p| p.pending)
            .ok_or_else(|| Error::custom("Missing pending payment"))?;
        let payload = PaymentRecorded {
            invoice_id,
            payment_id: saved.entry.payment.command_id,
        };
        let event = dated_envelope(
            Scope {
                actor: saved.entry.recorded_by,
                ..scope
            },
            payload,
            None,
            saved.message_id,
            utc(&saved.entry.recorded_at)?,
        )
        .map_err(Error::custom)?;
        guard.insert(
            "payments",
            doc! {"$elemMatch":{"message_id":saved.message_id.to_string(),"pending":true}},
        );
        Ok(Pending {
            event: BillingEvent::Recorded(event),
            guard,
            update: doc! {"$set":{"payments.$.pending":false}},
        })
    }
}

impl Store {
    pub(crate) async fn pending_billing(&self) -> Result<Option<Pending>, Error> {
        self.invoices()
            .find_one(doc! {"$or":[{"pending":true},{"payments.pending":true}]})
            .await?
            .map(SavedInvoice::pending_event)
            .transpose()
    }

    pub(crate) async fn mark_billing_sent(&self, pending: &Pending) -> Result<(), Error> {
        self.invoices()
            .update_one(pending.guard.clone(), pending.update.clone())
            .await?;
        Ok(())
    }
}
