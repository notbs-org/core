//! Tells while a quotation or order is written that the customer is supplied abroad, and how
//! it will be billed, so nobody finds out at the invoice.
use crate::{
    READ, Sales, catalog,
    domain::{
        Customer,
        tax_case::{HOME, TaxCase, in_eu},
    },
    letterhead, quotation,
    refusal::Refusal,
    scope,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use serde::Serialize;
use uuid::Uuid;

pub(crate) fn router() -> Router<Sales> {
    Router::new().route(
        "/v1/sales/customers/{id}/delivery-abroad",
        get(delivery_abroad),
    )
}

#[derive(Serialize)]
struct DeliveryAbroad {
    abroad: bool,
    /// Where the customer's goods go.
    #[serde(skip_serializing_if = "Option::is_none")]
    country: Option<String>,
    /// The country is in the EU, as the company is.
    within_eu: bool,
    /// Without it an invoice within the EU carries VAT.
    vat_id_missing: bool,
    /// How goods and services to this customer are billed.
    goods: TaxCase,
    services: TaxCase,
}

impl DeliveryAbroad {
    fn new(customer: Option<&Customer>, home: &str) -> Self {
        let country = customer.map(Customer::delivery_country);
        let abroad = country.is_some_and(|country| country != home);
        let within_eu = abroad && in_eu(home) && country.is_some_and(in_eu);
        let case = |service| {
            customer
                .and_then(|customer| TaxCase::suggested(customer, service, home))
                .unwrap_or_default()
        };
        Self {
            abroad,
            country: country.map(str::to_owned),
            within_eu,
            vat_id_missing: within_eu && customer.is_some_and(|c| c.vat_id().is_none()),
            goods: case(false),
            services: case(true),
        }
    }
}

async fn delivery_abroad(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<DeliveryAbroad>, Refusal> {
    let caller = scope(&app.auth, &headers, quotation::READ)
        .or_else(|_| scope(&app.auth, &headers, READ))?;
    if id.is_nil() {
        return Err(StatusCode::NOT_FOUND.into());
    }
    let (customer, home) = tokio::try_join!(catalog::customer(&headers, caller, id), async {
        Ok(letterhead::country(&headers, caller).await?)
    })?;
    // A new customer may have no address yet and then no country either.
    let customer = customer.sold();
    Ok(Json(DeliveryAbroad::new(
        customer.as_ref(),
        home.as_deref().unwrap_or(HOME),
    )))
}
