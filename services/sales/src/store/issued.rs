//! The papers Sales issues: quotation versions, order confirmations, delivery notes and
//! invoices with their e-invoice. The bytes are stored in the transaction that issues them and
//! served from there, so nothing issued changes when the program, the texts or the company
//! profile do. Papers issued before they were stored are rendered once more and kept from then on.
use super::{SavedOrder, Store, quotation::ArchivedVersion, scoped_ids};
use crate::{
    domain::{
        Heading, Letterhead, QuotedOffer, Status,
        credit::Credit,
        delivery_note, einvoice,
        invoice::{Cancellation, Invoice},
        render_delivery_note, render_document, render_invoice,
    },
    quotation::Issuance,
    store::{SavedQuotation, invoice::SavedInvoice},
};
use mongodb::{ClientSession, bson::doc, error::Error};
use nabs_identity::Scope;
use uuid::Uuid;

/// One issued paper and the saved record it is made from.
#[derive(Clone, Copy)]
pub(crate) enum Paper<'a> {
    Quotation {
        id: Uuid,
        version: u32,
        issuance: &'a Issuance,
        offer: &'a QuotedOffer,
    },
    /// The order confirmation at the current revision of a confirmed or cancelled order.
    Order(&'a SavedOrder),
    /// The delivery note of this shipment of the order.
    DeliveryNote(&'a SavedOrder, Uuid),
    Invoice(&'a Invoice),
    /// The invoice's EN 16931 XML; an invoice without a company profile has none.
    EInvoice(&'a Invoice),
    Cancellation(&'a Invoice, &'a Cancellation),
    /// The EN 16931 XML of the cancellation, like the invoice's own.
    ECancellation(&'a Invoice, &'a Cancellation),
    /// The credit note over a part of the invoice.
    Credit(&'a Invoice, &'a Credit),
    ECredit(&'a Invoice, &'a Credit),
}

impl Paper<'_> {
    fn key(&self) -> String {
        match self {
            Self::Quotation { id, version, .. } => format!("quotation/{id}/v{version}"),
            Self::Order(order) => {
                format!("order/{}/r{}", order.draft.id, order.current().revision())
            }
            Self::DeliveryNote(_, shipment) => format!("delivery-note/{shipment}"),
            Self::Invoice(invoice) => format!("invoice/{}.pdf", invoice.id),
            Self::EInvoice(invoice) => format!("invoice/{}.xml", invoice.id),
            Self::Cancellation(_, own) => format!("invoice-cancellation/{}.pdf", own.id),
            Self::ECancellation(_, own) => format!("invoice-cancellation/{}.xml", own.id),
            Self::Credit(_, own) => format!("invoice-credit/{}.pdf", own.id),
            Self::ECredit(_, own) => format!("invoice-credit/{}.xml", own.id),
        }
    }

    fn letterhead_revision(&self) -> Option<u32> {
        match self {
            Self::Quotation { issuance, .. } => issuance.letterhead_revision,
            // A delivery note prints the letterhead its order was confirmed with.
            Self::Order(order) | Self::DeliveryNote(order, _) => order.letterhead_revision(),
            Self::Invoice(invoice) | Self::EInvoice(invoice) => invoice.letterhead_revision,
            Self::Cancellation(_, own) | Self::ECancellation(_, own) => own.letterhead_revision,
            Self::Credit(_, own) | Self::ECredit(_, own) => own.letterhead_revision,
        }
    }

    /// The bytes; `None` when the record has no such paper, such as a draft.
    pub(super) fn render(&self, letterhead: Option<&Letterhead>) -> Option<Vec<u8>> {
        match self {
            Self::Quotation {
                version,
                issuance,
                offer,
                ..
            } => {
                // Every issued version has its customer; without one there is nothing to print.
                let offer = offer.sold()?;
                let heading = Heading::quotation(
                    &issuance.quotation_number,
                    &issuance.issued_at,
                    &issuance.valid_through,
                    &offer,
                    (*version, issuance.replaces.as_ref()),
                );
                Some(render_document(&heading, &offer, letterhead))
            }
            Self::Order(saved) => {
                let order = saved.current();
                let number = saved.document_number()?;
                (order.status() != Status::Draft).then(|| {
                    render_document(
                        &Heading::order_confirmation(&number, &order),
                        order.offer(),
                        letterhead,
                    )
                })
            }
            Self::DeliveryNote(saved, id) => {
                let index = saved
                    .shipments
                    .iter()
                    .position(|shipment| shipment.shipment_id == *id)?;
                let number = saved.document_number()?;
                let order = saved.current();
                let note = delivery_note(&number, &order, &saved.shipments, index)?;
                Some(render_delivery_note(&note, letterhead))
            }
            Self::Invoice(invoice) => Some(render_invoice(invoice, None, letterhead)),
            Self::EInvoice(invoice) => {
                einvoice::render(invoice, None, letterhead?).map(String::into_bytes)
            }
            Self::Cancellation(invoice, own) => {
                Some(render_invoice(invoice, Some((*own).into()), letterhead))
            }
            Self::ECancellation(invoice, own) => {
                einvoice::render(invoice, Some((*own).into()), letterhead?).map(String::into_bytes)
            }
            Self::Credit(invoice, own) => Some(render_invoice(
                &invoice.as_credited(own),
                Some((*own).into()),
                letterhead,
            )),
            Self::ECredit(invoice, own) => {
                let credited = invoice.as_credited(own);
                einvoice::render(&credited, Some((*own).into()), letterhead?)
                    .map(String::into_bytes)
            }
        }
    }
}

impl Store {
    /// The paper as it was issued.
    pub(crate) async fn paper(
        &self,
        scope: Scope,
        paper: Paper<'_>,
    ) -> Result<Option<Vec<u8>>, Error> {
        let (owner, key) = ((scope.tenant, scope.organization), paper.key());
        if let Some(content) = self.issued.get(owner, &key).await? {
            return Ok(Some(content));
        }
        let letterhead = self
            .printed_letterhead(scope, paper.letterhead_revision())
            .await?;
        match paper.render(letterhead.as_ref()) {
            Some(content) => self.issued.keep(owner, &key, content).await.map(Some),
            None => Ok(None),
        }
    }

    /// The order confirmation as it was issued at an earlier revision, if it was kept.
    pub(crate) async fn order_confirmation(
        &self,
        scope: Scope,
        order: Uuid,
        revision: u32,
    ) -> Result<Option<Vec<u8>>, Error> {
        let key = format!("order/{order}/r{revision}");
        self.issued
            .get((scope.tenant, scope.organization), &key)
            .await
    }

    /// The revisions of an order whose confirmation is kept.
    pub(crate) async fn confirmed_revisions(
        &self,
        scope: Scope,
        order: Uuid,
    ) -> Result<Vec<u32>, Error> {
        Ok(self
            .issued
            .under(
                (scope.tenant, scope.organization),
                &format!("order/{order}/r"),
            )
            .await?
            .iter()
            .filter_map(|revision| revision.parse().ok())
            .collect())
    }

    /// Stores a paper in the transaction that issues it.
    pub(super) async fn issue_paper(
        &self,
        session: &mut ClientSession,
        scope: Scope,
        paper: Paper<'_>,
    ) -> Result<(), Error> {
        let letterhead = self
            .printed_letterhead(scope, paper.letterhead_revision())
            .await?;
        match paper.render(letterhead.as_ref()) {
            Some(content) => {
                let owner = (scope.tenant, scope.organization);
                self.issued
                    .issue(session, owner, &paper.key(), content)
                    .await
            }
            None if matches!(
                paper,
                Paper::EInvoice(_) | Paper::ECancellation(..) | Paper::ECredit(..)
            ) =>
            {
                Ok(())
            }
            None => Err(Error::custom("Sales cannot print what it issues")),
        }
    }

    /// Keeps the papers issued before Sales stored them, once after the update.
    pub(crate) async fn keep_earlier_papers(&self) -> Result<(), Error> {
        if self.issued.complete().await? {
            return Ok(());
        }
        let (mut kept, mut failed) = (0_u64, 0_u64);
        let mut count = |result: Result<Option<Vec<u8>>, Error>| match result {
            Ok(_) => kept += 1,
            Err(_) => failed += 1,
        };
        let mut quotations = self
            .quotations
            .find(doc! { "issuance": { "$exists": true } })
            .await?;
        while quotations.advance().await? {
            let saved: SavedQuotation = quotations.deserialize_current()?;
            if let (Some(scope), Some(paper)) = (saved.owner(), saved.paper()) {
                count(self.paper(scope, paper).await);
            }
        }
        let mut versions = self.archive().find(doc! {}).await?;
        while versions.advance().await? {
            let saved: ArchivedVersion = versions.deserialize_current()?;
            if let Some(scope) = saved.owner() {
                count(self.paper(scope, saved.paper()).await);
            }
        }
        let mut orders = self
            .orders
            .find(doc! { "confirmation": { "$exists": true } })
            .await?;
        while orders.advance().await? {
            let saved: SavedOrder = orders.deserialize_current()?;
            let Some(scope) = scoped_ids(&saved.tenant_id, &saved.organization_id) else {
                continue;
            };
            count(self.paper(scope, Paper::Order(&saved)).await);
            for shipment in &saved.shipments {
                let note = Paper::DeliveryNote(&saved, shipment.shipment_id);
                count(self.paper(scope, note).await);
            }
        }
        let mut invoices = self.invoices().find(doc! {}).await?;
        while invoices.advance().await? {
            let saved: SavedInvoice = invoices.deserialize_current()?;
            if let Some(scope) = saved.owner() {
                count(self.paper(scope, Paper::Invoice(&saved.invoice)).await);
                count(self.paper(scope, Paper::EInvoice(&saved.invoice)).await);
            }
        }
        tracing::info!(kept, failed, "Sales keeps the documents issued before");
        // What failed is tried again at the next start, or when somebody opens it.
        if failed == 0 {
            self.issued.mark_complete().await?;
        }
        Ok(())
    }
}
