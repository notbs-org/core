//! Recurring invoices: subscriptions, licences and maintenance contracts. When a period has
//! started, it is due; a person checks and issues its invoice.
use crate::{
    PageQuery, Sales, command_rejection,
    direct::{Bill, answer, issuer},
    domain::{
        cash_discount::Terms as CashDiscount,
        invoice::{Invoice, Preview, Rate, present},
        recurring::{
            Billed, Interval, LastInvoice, Period, Recurring, ServiceOffer, State, Step, Terms,
        },
    },
    invoice::VIEW,
    quotation::price,
    refusal::Refusal,
    scope, storage,
    store::Insert,
};
use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State as App,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use nabs_identity::{NamedScope, Scope};
use nabs_values::Money;
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route("/v1/sales/recurring-invoices", get(list).post(create))
        .route("/v1/sales/recurring-invoices/{id}", get(detail).put(change))
        .route("/v1/sales/recurring-invoices/{id}/invoices", post(issue))
        .route(
            "/v1/sales/recurring-invoices/{id}/invoices:preview",
            post(preview),
        )
        .layer(DefaultBodyLimit::max(crate::LINES_BODY_LIMIT))
}

#[derive(Serialize)]
struct View {
    id: Uuid,
    revision: u32,
    state: State,
    title: String,
    customer: Billed,
    interval: Interval,
    starts_on: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ends_on: Option<String>,
    prices_include_vat: bool,
    total: Money,
    billed_periods: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    billed_until: Option<String>,
    due_periods: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_period: Option<Period>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_invoice: Option<LastInvoice>,
    /// Left out in lists.
    #[serde(skip_serializing_if = "Option::is_none")]
    offer: Option<ServiceOffer>,
    created: Step,
    #[serde(skip_serializing_if = "Option::is_none")]
    changed: Option<Step>,
}

impl View {
    fn of(own: Recurring, today: &str) -> Self {
        Self {
            state: own.state(today),
            billed_until: own.billed_until(),
            due_periods: own.due_periods(today),
            id: own.id,
            revision: own.revision,
            title: own.terms.title,
            customer: own.customer,
            interval: own.terms.interval,
            starts_on: own.terms.starts_on,
            ends_on: own.terms.ends_on,
            prices_include_vat: own.prices_include_vat,
            total: own.total,
            billed_periods: own.billed_periods,
            next_period: own.next_period,
            last_invoice: own.last_invoice,
            offer: Some(own.terms.offer),
            created: own.created,
            changed: own.changed,
        }
    }
}

/// The date on the company's clocks.
async fn today(app: &Sales, caller: Scope) -> Result<String, StatusCode> {
    let now = app.orders.company_now(caller).await.map_err(storage)?;
    Ok(now.date().to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    after: Option<Uuid>,
    limit: Option<u8>,
    #[serde(default)]
    due: bool,
}

#[derive(Serialize)]
struct Page {
    items: Vec<View>,
    next_after: Option<Uuid>,
    total: u64,
}

async fn list(
    App(app): App<Sales>,
    headers: HeaderMap,
    query: Result<Query<List>, QueryRejection>,
) -> Result<Json<Page>, StatusCode> {
    let caller = scope(&app.auth, &headers, VIEW)?;
    let Query(List { after, limit, due }) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let (after, limit) = PageQuery { after, limit }.bounds()?;
    let today = today(&app, caller).await?;
    let (items, next_after, total) = app
        .orders
        .recurring_page(caller, after, limit, due.then_some(today.as_str()))
        .await
        .map_err(storage)?;
    let items = items.into_iter().map(|own| View {
        offer: None,
        ..View::of(own, &today)
    });
    Ok(Json(Page {
        items: items.collect(),
        next_after,
        total,
    }))
}

async fn detail(
    App(app): App<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<View>, StatusCode> {
    let caller = scope(&app.auth, &headers, VIEW)?;
    let own = read(&app, caller, id).await?;
    Ok(Json(View::of(own, &today(&app, caller).await?)))
}

async fn read(app: &Sales, caller: Scope, id: Uuid) -> Result<Recurring, StatusCode> {
    let own = app.orders.recurring(caller, id).await.map_err(storage)?;
    own.ok_or(StatusCode::NOT_FOUND)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    id: Uuid,
    title: String,
    offer: ServiceOffer,
    interval: Interval,
    starts_on: String,
    #[serde(default)]
    ends_on: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    expected_revision: u32,
    title: String,
    offer: ServiceOffer,
    interval: Interval,
    starts_on: String,
    #[serde(default)]
    ends_on: Option<String>,
}

fn check(terms: &Terms) -> Result<(), Refusal> {
    if let Some(line) = terms.offer.goods() {
        return Err(Refusal::direct_goods(&line.sku));
    }
    if !terms.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    Ok(())
}

/// The customer and the total of the lines at today's prices, which also proves that they can
/// be billed.
async fn priced(
    headers: &HeaderMap,
    caller: Scope,
    offer: &ServiceOffer,
    gross: Option<bool>,
) -> Result<(Billed, Money, bool), Refusal> {
    let offer = price(&offer.input(), headers, caller, gross).await?;
    let sold = offer
        .sold()
        .ok_or_else(|| Refusal::address_missing(offer.customer()))?;
    let customer = Billed::from(sold.customer());
    Ok((customer, *sold.total_amount(), sold.prices_include_vat()))
}

fn step(by: NamedScope) -> Result<Step, StatusCode> {
    let at = OffsetDateTime::now_utc().format(&Rfc3339);
    Ok(Step {
        at: at.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        by: by.scope.actor.to_string(),
        by_name: by.actor_name,
    })
}

async fn create(
    App(app): App<Sales>,
    headers: HeaderMap,
    body: Result<Json<Create>, JsonRejection>,
) -> Result<(StatusCode, Json<View>), Refusal> {
    let by = issuer(&app, &headers)?;
    let caller = by.scope;
    let Json(input) = body.map_err(command_rejection)?;
    let id = input.id;
    let terms = Terms {
        title: input.title,
        offer: input.offer,
        interval: input.interval,
        starts_on: input.starts_on,
        ends_on: input.ends_on,
    };
    if id.is_nil() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.into());
    }
    check(&terms)?;
    let today = today(&app, caller).await?;
    let repeated = |old: Recurring| {
        if old.terms == terms && old.created.by == caller.actor.to_string() {
            Ok((StatusCode::OK, Json(View::of(old, &today))))
        } else {
            Err(StatusCode::CONFLICT.into())
        }
    };
    if let Some(old) = app.orders.recurring(caller, id).await.map_err(storage)? {
        return repeated(old);
    }
    let (customer, total, prices_include_vat) =
        priced(&headers, caller, &terms.offer, None).await?;
    let own = Recurring {
        id,
        revision: 1,
        customer,
        prices_include_vat,
        total,
        billed_periods: 0,
        next_period: terms.next_period(0),
        last_invoice: None,
        created: step(by)?,
        changed: None,
        terms: terms.clone(),
    };
    match app
        .orders
        .insert_recurring(caller, &own)
        .await
        .map_err(storage)?
    {
        Insert::Created => Ok((StatusCode::CREATED, Json(View::of(own, &today)))),
        Insert::AlreadyExists => repeated(read(&app, caller, id).await?),
    }
}

/// Replaces what was agreed. What was billed stays as it is.
async fn change(
    App(app): App<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Result<Json<Change>, JsonRejection>,
) -> Result<Json<View>, Refusal> {
    let by = issuer(&app, &headers)?;
    let caller = by.scope;
    let Json(input) = body.map_err(command_rejection)?;
    let expected = input.expected_revision;
    let terms = Terms {
        title: input.title,
        offer: input.offer,
        interval: input.interval,
        starts_on: input.starts_on,
        ends_on: input.ends_on,
    };
    check(&terms)?;
    let mut own = read(&app, caller, id).await?;
    let today = today(&app, caller).await?;
    if own.terms == terms {
        // A repeated command, or nothing to change.
        return Ok(Json(View::of(own, &today)));
    }
    if own.revision != expected {
        return Err(StatusCode::CONFLICT.into());
    }
    if !own.keeps_periods(&terms) {
        return Err(Refusal::recurring_schedule_fixed());
    }
    // Ending it works even when the customer or an article is no longer active.
    if own.terms.offer != terms.offer {
        let gross = Some(own.prices_include_vat);
        (own.customer, own.total, _) = priced(&headers, caller, &terms.offer, gross).await?;
    }
    own.next_period = terms.next_period(own.billed_periods);
    own.terms = terms;
    own.revision += 1;
    own.changed = Some(step(by)?);
    let saved = app
        .orders
        .replace_recurring(None, caller, expected, &own)
        .await
        .map_err(storage)?;
    if !saved {
        return Err(StatusCode::CONFLICT.into());
    }
    Ok(Json(View::of(own, &today)))
}

/// Bills the period that starts on `period_from`, so that an old page never bills the next one.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct IssuePeriod {
    #[serde(with = "uuid::serde::hyphenated")]
    command_id: Uuid,
    period_from: String,
    /// The recurring invoice as the person saw it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_revision: Option<u32>,
    #[serde(default)]
    payment_days: Option<u16>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    cash_discount: Option<Option<CashDiscount>>,
    #[serde(default)]
    vat_rates: Vec<Rate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_total: Option<Money>,
}

impl IssuePeriod {
    /// The command with the recurring invoice it is about, for exact replays.
    fn request(&self, id: Uuid) -> Result<String, StatusCode> {
        serde_json::to_string(&(id, self)).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    }

    fn bill(self, own: Recurring, today: &str) -> Result<Bill, Refusal> {
        let request = self.request(own.id)?;
        if own.has_billed(&self.period_from) {
            return Err(Refusal::recurring_period_billed());
        }
        let changed = |expected| expected != own.revision;
        if self.expected_revision.is_some_and(changed) {
            return Err(Refusal::recurring_changed());
        }
        let next = own.next_period.clone();
        // Periods are billed one after the other, none before it starts.
        if own.state(today) != State::Due
            || next.as_ref().map(|next| &next.from) != Some(&self.period_from)
        {
            return Err(Refusal::recurring_not_due());
        }
        let terms = (self.payment_days, self.cash_discount, self.vat_rates);
        Ok(Bill {
            input: Bill::issue(self.command_id, terms, self.expected_total),
            request,
            offer: own.terms.offer.clone(),
            service_period: next,
            recurring: Some(own),
        })
    }
}

async fn issue(
    App(app): App<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Result<Json<IssuePeriod>, JsonRejection>,
) -> Result<(StatusCode, Json<Invoice>), Refusal> {
    let by = issuer(&app, &headers)?;
    let Json(input) = body.map_err(command_rejection)?;
    let earlier = app
        .orders
        .issued_directly(by.scope, input.command_id, &input.request(id)?)
        .await
        .map_err(storage)?;
    if let Some(earlier) = earlier {
        return answer(earlier, Refusal::recurring_period_billed);
    }
    let own = read(&app, by.scope, id).await?;
    let bill = input.bill(own, &today(&app, by.scope).await?)?;
    bill.issued(&app, &headers, &by, Refusal::recurring_period_billed)
        .await
}

/// What issuing the same body now would invoice. Nothing is written.
async fn preview(
    App(app): App<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Result<Json<IssuePeriod>, JsonRejection>,
) -> Result<Json<Preview>, Refusal> {
    let by = issuer(&app, &headers)?;
    let Json(input) = body.map_err(command_rejection)?;
    let own = read(&app, by.scope, id).await?;
    let bill = input.bill(own, &today(&app, by.scope).await?)?;
    bill.previewed(&app, &headers, &by).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, from_value};

    #[test]
    fn a_period_is_billed_once_when_it_has_started() {
        let example: Value = serde_json::from_str(include_str!(
            "../../../contracts/examples/sales/recurring-invoice-v1.json"
        ))
        .unwrap();
        let Create {
            id,
            title,
            offer,
            interval,
            starts_on,
            ends_on,
        } = from_value(example["create"].clone()).unwrap();
        let terms = Terms {
            title,
            offer,
            interval,
            starts_on,
            ends_on,
        };
        assert!(check(&terms).is_ok());
        let mut own = Recurring {
            id,
            revision: 1,
            customer: from_value(example["recurring"]["customer"].clone()).unwrap(),
            prices_include_vat: false,
            total: from_value(example["recurring"]["total"].clone()).unwrap(),
            billed_periods: 0,
            next_period: terms.next_period(0),
            last_invoice: None,
            created: from_value(example["recurring"]["created"].clone()).unwrap(),
            changed: None,
            terms,
        };
        let bill = |own: &Recurring, from: &str, today: &str| {
            let mut input: IssuePeriod = from_value(example["issue"].clone()).unwrap();
            input.period_from = from.into();
            input.bill(own.clone(), today).ok()
        };
        assert!(bill(&own, "2027-01-01", "2026-12-31").is_none());
        let first = bill(&own, "2027-01-01", "2027-03-01").unwrap();
        assert!(first.check().is_ok() && first.recurring.is_some());
        assert_eq!(first.service_period.unwrap().to, "2027-01-31");
        // Overdue periods one after the other.
        assert!(bill(&own, "2027-02-01", "2027-03-01").is_none());
        let mut input: IssuePeriod = from_value(example["issue"].clone()).unwrap();
        input.expected_revision = Some(own.revision + 1);
        assert!(input.bill(own.clone(), "2027-03-01").is_err());
        own.advance(from_value(example["recurring"]["last_invoice"].clone()).unwrap());
        assert!(bill(&own, "2027-01-01", "2027-03-01").is_none());
        assert!(bill(&own, "2027-02-01", "2027-03-01").is_some());
        let stored = mongodb::bson::to_document(&own).unwrap();
        assert!(!stored.contains_key("changed"));
        let read: Recurring = mongodb::bson::from_document(stored).unwrap();
        assert!(read.terms == own.terms && read.next_period == own.next_period);
        let mut shown = serde_json::to_value(View::of(own, "2027-01-15")).unwrap();
        shown.as_object_mut().unwrap().remove("offer");
        assert_eq!(shown, example["recurring"]);
    }
}
