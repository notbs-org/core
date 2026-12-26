//! An invoice without an order written by hand: the order behind it, its confirmation, the
//! services done and the invoice are saved in one transaction. So there is either all of it or
//! nothing, and a repeated command finds the invoice.
use super::{
    SavedOrder, Store, after_timestamp, duplicate_key,
    invoice::{INVOICE_NUMBERS, Issuing, ResultOfIssue},
    issued::Paper,
};
use crate::domain::{
    Draft, ServiceDone,
    invoice::Issue,
    recurring::{LastInvoice, Period, Recurring},
};
use mongodb::{
    ClientSession,
    error::Error,
    options::{ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use nabs_values::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

/// What the order made for a direct invoice keeps of its command.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Origin {
    /// The command as received, for exact replays.
    pub request: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_period: Option<Period>,
}

/// A direct invoice, ready to be issued.
pub(crate) struct Direct {
    pub draft: Draft,
    pub origin: Origin,
    pub input: Issue,
    pub traceparent: Option<String>,
    pub article_vat: HashMap<String, Decimal>,
    pub small_business: bool,
    /// The recurring invoice whose next period it bills, as it was read.
    pub recurring: Option<Recurring>,
}

impl Direct {
    /// The confirmed order with every service done.
    pub(crate) fn order(
        &self,
        (scope, name): (Scope, Option<&str>),
        (letterhead_revision, now): Issuing,
        number: String,
    ) -> Result<SavedOrder, Error> {
        let mut order = SavedOrder::converted(scope, self.draft.clone());
        let by = (self.input.command_id, letterhead_revision);
        order.confirm_new(scope, by, self.traceparent.clone(), number)?;
        let done_at = after_timestamp(now)?;
        let lines = self.draft.offer().lines().iter();
        order.services_done = lines
            .map(|line| ServiceDone {
                line_id: line.id,
                done_at: done_at.clone(),
                done_by: scope.actor,
                done_by_name: name.map(str::to_owned),
            })
            .collect();
        order.direct = Some(self.origin.clone());
        Ok(order)
    }
}

impl Store {
    /// What this command issued before; `None` when it is new.
    pub(crate) async fn issued_directly(
        &self,
        scope: Scope,
        command: Uuid,
        request: &str,
    ) -> Result<Option<ResultOfIssue>, Error> {
        let Some(saved) = self.invoice(scope, command).await? else {
            return Ok(None);
        };
        let order = self.get(scope, command).await?;
        let origin = order.and_then(|order| order.direct);
        let same = saved.invoice.issued_by == scope.actor
            && saved.invoice.order_id == command
            && origin.is_some_and(|origin| origin.request == request);
        Ok(Some(if same {
            ResultOfIssue::Replay(Box::new(saved.invoice))
        } else {
            ResultOfIssue::Conflict
        }))
    }

    /// Issues the invoice, or answers what the command did before. A conflict means that the ID
    /// is taken or that the recurring invoice was billed or changed meanwhile.
    pub(crate) async fn issue_direct(
        &self,
        by: (Scope, Option<&str>),
        direct: &Direct,
        issuing: Issuing,
    ) -> Result<ResultOfIssue, Error> {
        let scope = by.0;
        self.initialize_order_sequence(scope).await?;
        self.sequence(scope, INVOICE_NUMBERS).await?;
        let result = self
            .database()
            .client()
            .start_session()
            .await?
            .start_transaction()
            .read_concern(ReadConcern::snapshot())
            .write_concern(WriteConcern::majority())
            .and_run((self, direct), |session, context| {
                let (store, direct) = *context;
                Box::pin(store.issue_direct_once(session, by, direct, issuing))
            })
            .await;
        match result {
            Ok(ResultOfIssue::Conflict) => {}
            Err(error) if duplicate_key(&error) => {}
            other => return other,
        }
        // The same command may have run at the same time.
        let command = direct.input.command_id;
        let request = &direct.origin.request;
        let earlier = self.issued_directly(scope, command, request).await?;
        Ok(earlier.unwrap_or(ResultOfIssue::Conflict))
    }

    async fn issue_direct_once(
        &self,
        session: &mut ClientSession,
        by: (Scope, Option<&str>),
        direct: &Direct,
        issuing: Issuing,
    ) -> Result<ResultOfIssue, Error> {
        let scope = by.0;
        if let Some(own) = &direct.recurring
            && !self.is_current(session, scope, own).await?
        {
            return Ok(ResultOfIssue::Conflict);
        }
        let number = self.next_order_number(session, scope).await?;
        let order = direct.order(by, issuing, number)?;
        self.orders
            .insert_one(&order)
            .session(&mut *session)
            .await?;
        self.issue_paper(session, scope, Paper::Order(&order))
            .await?;
        let numbers = self.database().collection(INVOICE_NUMBERS);
        let result = self
            .issue_once(
                session,
                by,
                (direct.input.command_id, &direct.input),
                issuing,
                (&direct.article_vat, None, direct.small_business),
                &numbers,
            )
            .await?;
        let ResultOfIssue::Created(invoice) = result else {
            // Checked before the first write; an error takes the order back.
            return Err(Error::custom("Direct invoice not issuable"));
        };
        if let Some(own) = &direct.recurring {
            let mut billed = own.clone();
            billed.advance(LastInvoice {
                id: invoice.id,
                invoice_number: invoice.invoice_number.clone(),
                order_id: Some(invoice.order_id.to_string()),
            });
            let saved = self
                .replace_recurring(Some(session), scope, own.revision, &billed)
                .await?;
            if !saved {
                return Err(Error::custom("Recurring invoice changed meanwhile"));
            }
        }
        Ok(ResultOfIssue::Created(invoice))
    }
}

#[cfg(test)]
mod tests {
    use super::super::invoice::preview;
    use super::*;
    use crate::domain::{
        Customer, Offer, Status, einvoice, letterhead_fixture, recurring::tests::terms,
        render_invoice, tax_case::TaxCase,
    };
    use serde_json::json;
    use time::macros::datetime;

    const NOW: time::OffsetDateTime = datetime!(2027-01-04 09:00 UTC);

    fn scope() -> Scope {
        Scope {
            tenant: Uuid::from_u128(1),
            organization: Uuid::from_u128(2),
            actor: Uuid::from_u128(3),
        }
    }

    fn direct(language: &str, service_period: Option<Period>) -> Direct {
        let address = json!({
            "street": "Example 1", "postal_code": "12345", "city": "Example", "country": "DE"
        });
        let customer = serde_json::from_value(json!({
            "id": Uuid::from_u128(6), "revision": 1, "code": "CUS-1", "name": "Synthetic",
            "profile": {
                "contact": "Buyer", "address": address, "delivery_address": address,
                "payment_days": 30, "currency": "EUR", "language": language
            }
        }));
        let own = terms("month", "2027-01-01", None).offer;
        let offer = Offer::priced(&own.input(), customer.unwrap(), &[], false).unwrap();
        let command_id = Uuid::from_u128(7);
        let created_at = "2027-01-04T08:00:00Z".into();
        Direct {
            draft: Draft::direct(command_id, offer, created_at, Some("4500012345".into())),
            origin: Origin {
                request: "{}".into(),
                service_period,
            },
            input: crate::direct::Bill::issue(command_id, (None, None, Vec::new()), None),
            traceparent: None,
            article_vat: HashMap::new(),
            small_business: false,
            recurring: None,
        }
    }

    fn made(direct: &Direct) -> SavedOrder {
        let by = (scope(), Some("Synthetic Person"));
        let order = direct.order(by, (None, NOW), "SO-00000012".into());
        order.unwrap()
    }

    fn billed(direct: &Direct, order: &SavedOrder) -> crate::domain::invoice::Invoice {
        let master_data = (&direct.article_vat, None, direct.small_business);
        match preview(order, scope(), &direct.input, master_data, NOW).unwrap() {
            ResultOfIssue::Created(mut invoice) => {
                invoice.invoice_number = "INV-00000004".into();
                *invoice
            }
            _ => panic!("not billable"),
        }
    }

    #[test]
    fn the_order_behind_it_is_confirmed_and_done_and_a_repeat_names_the_same_lines() {
        let direct = direct("de", None);
        let order = made(&direct);
        assert_eq!(order.draft.id, direct.input.command_id);
        assert!(order.current().status() == Status::Confirmed);
        assert_eq!(order.current().revision(), direct.input.expected_revision);
        assert_eq!(order.services_done.len(), 1);
        let again = super::tests::direct("de", None);
        assert_eq!(
            again.draft.offer().lines()[0].id,
            order.services_done[0].line_id
        );
        let saved: SavedOrder =
            serde_json::from_value(serde_json::to_value(&order).unwrap()).unwrap();
        assert_eq!(saved.direct.unwrap().request, "{}");
    }

    #[test]
    fn the_service_period_is_on_the_invoice_its_pdf_and_its_xml() {
        let period = Period {
            from: "2027-01-01".into(),
            to: "2027-01-31".into(),
        };
        let direct = direct("de", Some(period.clone()));
        let mut order = made(&direct);
        let invoice = billed(&direct, &order);
        assert_eq!(invoice.service_period.as_ref(), Some(&period));
        assert_eq!(invoice.total.to_string(), "58.31 EUR");
        let seller = letterhead_fixture();
        let xml = einvoice::render(&invoice, None, &seller).unwrap();
        let (_, dates) = xml.split_once("<ram:BillingSpecifiedPeriod>").unwrap();
        let dates = dates.split_once("</ram:BillingSpecifiedPeriod>").unwrap().0;
        assert!(dates.contains("20270101") && dates.contains("20270131"));
        assert!(!xml.contains("ActualDeliverySupplyChainEvent"));
        let mut plain = letterhead_fixture();
        plain.logo = None;
        let printed = |invoice| {
            let pdf = render_invoice(invoice, None, Some(&plain));
            String::from_utf8_lossy(&pdf).into_owned()
        };
        let german = printed(&invoice);
        assert!(german.contains("Leistungszeitraum: 01.01.2027 - 31.01.2027"));
        for hidden in ["Erbracht am", "SO-00000012", "Schlussrechnung"] {
            assert!(!german.contains(hidden), "{hidden}");
        }
        // Billed anew after a cancellation, the order still says which period it was.
        order.billed_services.clear();
        assert_eq!(billed(&direct, &order).service_period, Some(period.clone()));
        let english = super::tests::direct("en", Some(period));
        let invoice = billed(&english, &made(&english));
        assert!(printed(&invoice).contains("Service period: 2027-01-01 - 2027-01-31"));
    }

    #[test]
    fn a_small_business_bills_without_vat_and_says_why() {
        let mut direct = direct("de", None);
        direct.small_business = true;
        let line_id = direct.draft.offer().lines()[0].id;
        // A rate kept from before does not matter.
        direct.input.vat_rates = serde_json::from_value(json!([
            {"line_id": line_id, "percent": "19"}
        ]))
        .unwrap();
        let invoice = billed(&direct, &made(&direct));
        assert_eq!((invoice.vat.minor_units(), invoice.total), (0, invoice.net));
        let mut seller = letterhead_fixture();
        seller.small_business = true;
        seller.logo = None;
        seller.vat_id = None;
        seller.tax_number = Some("99/000/00001".into());
        let xml = einvoice::render(&invoice, None, &seller).unwrap();
        assert!(xml.contains("<ram:CategoryCode>E</ram:CategoryCode>"));
        assert!(xml.contains("<ram:ExemptionReason>") && !xml.contains("ExemptionReasonCode"));
        let text = |pdf: Vec<u8>| -> String { pdf.iter().map(|byte| *byte as char).collect() };
        let printed = text(render_invoice(&invoice, None, Some(&seller)));
        // A text with a sign outside ASCII is written as hexadecimal numbers.
        let exempt: String = b"19 UStG (Kleinunternehmer)"
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect();
        assert!(printed.to_uppercase().contains(&exempt));
        assert!(!printed.contains("USt.") && !printed.contains("netto"));
        // The confirmation of its order does not promise a tax on top either.
        let confirmed = made(&direct);
        let paper = Paper::Order(&confirmed).render(Some(&seller)).unwrap();
        let paper = text(paper);
        assert!(paper.to_uppercase().contains(&exempt) && !paper.contains("Steuern."));
        direct.small_business = false;
        direct.input.vat_rates[0].percent = Decimal::ZERO;
        direct.input.vat_rates[0].tax_case = TaxCase::SmallBusiness;
        let order = made(&direct);
        let master_data = (&direct.article_vat, None, false);
        let claimed = preview(&order, scope(), &direct.input, master_data, NOW).unwrap();
        assert!(matches!(claimed, ResultOfIssue::Invalid));
    }

    #[test]
    fn an_order_of_the_company_for_itself_has_no_price_and_no_invoice() {
        let company = serde_json::from_value(json!({
            "street": "Example 1", "postal_code": "12345", "city": "Example", "country": "DE"
        }));
        let company = Customer::itself(scope().organization, "Synthetic".into(), company.unwrap());
        let own = |title: &str| {
            Draft::for_itself(
                Uuid::from_u128(8),
                title.into(),
                company.clone(),
                "t".into(),
            )
        };
        assert!(own("").is_err());
        let mut direct = direct("de", None);
        direct.draft = own("New gripper").ok().unwrap();
        assert_eq!(direct.draft.offer().total_amount().minor_units(), 0);
        let order = made(&direct);
        let master_data = (&direct.article_vat, None, false);
        let bill = preview(&order, scope(), &direct.input, master_data, NOW).unwrap();
        assert!(matches!(bill, ResultOfIssue::Invalid));
        let card = crate::stage::derive(&order, &[], None, NOW.date()).unwrap();
        assert_eq!(card.stage, "done");
    }

    #[test]
    fn without_a_period_the_day_of_the_invoice_is_the_day_of_the_service() {
        let direct = direct("de", None);
        let invoice = billed(&direct, &made(&direct));
        assert!(invoice.direct && invoice.service_period.is_none());
        let xml = einvoice::render(&invoice, None, &letterhead_fixture()).unwrap();
        assert!(xml.contains("ActualDeliverySupplyChainEvent"));
        assert!(xml.contains("20270104"));
    }
}
