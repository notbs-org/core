//! Invoices over services without an order written by hand. The order behind one is made with
//! it, so payments, credit notes, the export and the revenue know only invoices of orders.
use crate::{
    CONFIRM, CREATE, READ, Sales, catalog, command_rejection,
    domain::{
        Draft,
        cash_discount::Terms,
        invoice::{Invoice, Issue, Preview, Rate, present, seller_missing},
        recurring::{Period, Recurring, ServiceOffer},
        small_business,
    },
    invoice::{ISSUE, issuing},
    named_scope,
    order::SERVICE_DONE,
    quotation::price,
    refusal::Refusal,
    scope, storage,
    store::{
        direct::{Direct, Origin},
        invoice::{self as saved_invoice, ResultOfIssue},
    },
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use nabs_identity::NamedScope;
use nabs_values::Money;
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route("/v1/sales/invoices", post(issue))
        .route("/v1/sales/invoices:preview", post(preview))
        .layer(DefaultBodyLimit::max(crate::LINES_BODY_LIMIT))
}

/// Whoever issues these invoices also creates, confirms and completes the order behind them.
pub(crate) fn issuer(app: &Sales, headers: &HeaderMap) -> Result<NamedScope, StatusCode> {
    for permission in [READ, CREATE, CONFIRM, SERVICE_DONE] {
        scope(&app.auth, headers, permission)?;
    }
    named_scope(&app.auth, headers, ISSUE)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DirectInvoice {
    #[serde(with = "uuid::serde::hyphenated")]
    command_id: Uuid,
    offer: ServiceOffer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    service_period: Option<Period>,
    #[serde(default)]
    payment_days: Option<u16>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    cash_discount: Option<Option<Terms>>,
    #[serde(default)]
    vat_rates: Vec<Rate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_total: Option<Money>,
}

impl DirectInvoice {
    fn bill(self) -> Result<Bill, Refusal> {
        let request = serde_json::to_string(&self).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let terms = (self.payment_days, self.cash_discount, self.vat_rates);
        Ok(Bill {
            input: Bill::issue(self.command_id, terms, self.expected_total),
            request,
            offer: self.offer,
            service_period: self.service_period,
            recurring: None,
        })
    }
}

/// Payment days, cash discount and VAT rates, as every invoice takes them.
pub(crate) type Conditions = (Option<u16>, Option<Option<Terms>>, Vec<Rate>);

/// What is to be billed, directly or for the next period of a recurring invoice.
pub(crate) struct Bill {
    pub input: Issue,
    /// The command as received, for exact replays.
    pub request: String,
    pub offer: ServiceOffer,
    pub service_period: Option<Period>,
    pub recurring: Option<Recurring>,
}

impl Bill {
    pub(crate) fn issue(
        command_id: Uuid,
        (payment_days, cash_discount, vat_rates): Conditions,
        expected_total: Option<Money>,
    ) -> Issue {
        Issue {
            command_id,
            // The order is new and confirmed, which is its second revision.
            expected_revision: 2,
            shipment_ids: Vec::new(),
            service_line_ids: Vec::new(),
            vat_rates,
            payment_days,
            cash_discount,
            progress: None,
            expected_total,
        }
    }

    pub(crate) fn check(&self) -> Result<(), Refusal> {
        if let Some(line) = self.offer.goods() {
            return Err(Refusal::direct_goods(&line.sku));
        }
        let period = self.service_period.as_ref().is_none_or(Period::valid);
        if !period || !self.input.valid() || !self.offer.valid() {
            return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
        }
        Ok(())
    }

    /// Everything the invoice needs, and what it will be. Nothing is written.
    async fn ready(
        self,
        app: &Sales,
        headers: &HeaderMap,
        by: (nabs_identity::Scope, Option<&str>),
    ) -> Result<Ready, Refusal> {
        let caller = by.0;
        let gross = self.recurring.as_ref().map(|own| own.prices_include_vat);
        let offer = price(&self.offer.input(), headers, caller, gross).await?;
        let offer = offer
            .sold()
            .ok_or_else(|| Refusal::address_missing(offer.customer()))?;
        let created_at = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let reference = self.offer.customer_reference;
        let mut direct = Direct {
            draft: Draft::direct(self.input.command_id, offer, created_at, reference),
            origin: Origin {
                request: self.request,
                service_period: self.service_period,
            },
            input: self.input,
            traceparent: crate::traceparent(headers).map(str::to_owned),
            article_vat: Default::default(),
            small_business: false,
            recurring: self.recurring,
        };
        let issuing = issuing(app, headers, caller).await?;
        direct.small_business = small_business(issuing.seller.as_ref());
        let order = direct
            .order(by, (issuing.revision, issuing.now), "SO-00000000".into())
            .map_err(storage)?;
        let billed = order.billed_articles(&order.billable(&direct.input), |_| true);
        direct.article_vat = catalog::vat_rates(headers, caller, &billed).await?;
        // The customer was read for the lines a moment ago.
        let master_data = (&direct.article_vat, None, direct.small_business);
        match saved_invoice::preview(&order, caller, &direct.input, master_data, issuing.now)
            .map_err(storage)?
        {
            ResultOfIssue::Created(invoice) => Ok(Ready {
                direct,
                issuing,
                invoice: *invoice,
            }),
            _ => Err(StatusCode::UNPROCESSABLE_ENTITY.into()),
        }
    }

    pub(crate) async fn previewed(
        self,
        app: &Sales,
        headers: &HeaderMap,
        by: &NamedScope,
    ) -> Result<Json<Preview>, Refusal> {
        self.check()?;
        let by = (by.scope, by.actor_name.as_deref());
        let ready = self.ready(app, headers, by).await?;
        let seller = ready.issuing.seller.as_ref();
        let article_vat = &ready.direct.article_vat;
        Ok(Json(Preview::new(ready.invoice, seller, article_vat, None)))
    }

    /// Issues it; `taken` words the refusal when the command ID or the period is used already.
    pub(crate) async fn issued(
        self,
        app: &Sales,
        headers: &HeaderMap,
        by: &NamedScope,
        taken: fn() -> Refusal,
    ) -> Result<(StatusCode, Json<Invoice>), Refusal> {
        self.check()?;
        let by = (by.scope, by.actor_name.as_deref());
        let ready = self.ready(app, headers, by).await?;
        let needs_vat_id = ready.invoice.needs_vat_id();
        if !seller_missing(ready.issuing.seller.as_ref(), needs_vat_id).is_empty() {
            return Err(Refusal::seller_incomplete());
        }
        if needs_vat_id && ready.invoice.customer.vat_id().is_none() {
            return Err(Refusal::customer_vat_id_missing());
        }
        if !ready.direct.input.confirms(&ready.invoice) {
            return Err(Refusal::invoice_total_changed(&ready.invoice.total));
        }
        let issuing = (ready.issuing.revision, ready.issuing.now);
        let result = app.orders.issue_direct(by, &ready.direct, issuing).await;
        answer(result.map_err(storage)?, taken)
    }
}

struct Ready {
    direct: Direct,
    issuing: crate::invoice::Issuing,
    invoice: Invoice,
}

pub(crate) fn answer(
    result: ResultOfIssue,
    taken: fn() -> Refusal,
) -> Result<(StatusCode, Json<Invoice>), Refusal> {
    match result {
        ResultOfIssue::Created(value) => Ok((StatusCode::CREATED, Json(*value))),
        ResultOfIssue::Replay(value) => Ok((StatusCode::OK, Json(*value))),
        _ => Err(taken()),
    }
}

async fn issue(
    State(app): State<Sales>,
    headers: HeaderMap,
    body: Result<Json<DirectInvoice>, JsonRejection>,
) -> Result<(StatusCode, Json<Invoice>), Refusal> {
    let by = issuer(&app, &headers)?;
    let bill = body.map_err(command_rejection)?.0.bill()?;
    let taken = || StatusCode::CONFLICT.into();
    // A repeated command gets its invoice even while another service is down.
    let earlier = app
        .orders
        .issued_directly(by.scope, bill.input.command_id, &bill.request)
        .await
        .map_err(storage)?;
    match earlier {
        Some(earlier) => answer(earlier, taken),
        None => bill.issued(&app, &headers, &by, taken).await,
    }
}

/// What issuing the same body now would invoice. Nothing is written.
async fn preview(
    State(app): State<Sales>,
    headers: HeaderMap,
    body: Result<Json<DirectInvoice>, JsonRejection>,
) -> Result<Json<Preview>, Refusal> {
    let by = issuer(&app, &headers)?;
    let bill = body.map_err(command_rejection)?.0.bill()?;
    bill.previewed(&app, &headers, &by).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn command(lines: serde_json::Value) -> DirectInvoice {
        let customer = Uuid::from_u128(6);
        serde_json::from_value(json!({
            "command_id": Uuid::from_u128(7),
            "offer": {"customer_id": customer, "lines": lines},
            "service_period": {"from": "2027-01-01", "to": "2027-01-31"},
        }))
        .unwrap()
    }

    #[test]
    fn goods_are_refused_and_the_same_body_is_the_same_command() {
        let service = json!([{"sku": "SRV-1", "quantity": {"value": "2", "unit": "H"}}]);
        let bill = command(service.clone()).bill().ok().unwrap();
        assert!(bill.check().is_ok());
        assert_eq!(bill.request, command(service).bill().ok().unwrap().request);
        let goods = json!([{"sku": "NM-1000", "quantity": {"value": "2", "unit": "EA"}}]);
        assert!(command(goods).bill().ok().unwrap().check().is_err());
        assert!(command(json!([])).bill().ok().unwrap().check().is_err());
    }

    #[test]
    fn the_routes_live_beside_those_of_the_invoices() {
        let _: Router<Sales> = crate::invoice::router()
            .merge(router())
            .merge(crate::recurring::router());
    }
}
