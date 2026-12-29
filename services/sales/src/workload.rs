//! What Manufacturing plans with: the open orders and the quotations a customer may still accept,
//! each with its delivery date and the hours its calculation has. It carries no price, cost or
//! margin, so the shop floor may read it without seeing a calculation.
use crate::{
    Sales, calculation,
    domain::{Prospect, ServiceStatus, calculation::HoursLine, fulfillment},
    letterhead, scope, storage,
    store::SavedOrder,
};
use axum::{
    Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use nabs_values::{Decimal, Quantity};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

/// Manufacturing asks with the credentials of the person who looks at the workload.
const READ: &str = "manufacturing.workload.read";
/// It asks for the dates with the credentials of the person who looks at the assembly orders.
const ASSEMBLY_READ: &str = "manufacturing.assembly-order.read";

pub(crate) fn router() -> Router<Sales> {
    Router::new()
        .route("/v1/sales/workload", get(workload))
        .route("/v1/sales/orders:delivery-dates", get(delivery_dates))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asked {
    /// A quotation that is still written, to see where it would fit.
    quotation: Option<Uuid>,
}

#[derive(Serialize)]
struct Workload {
    /// The company's day.
    today: String,
    orders: Vec<Job>,
    quotations: Vec<Job>,
    /// There are more open orders or quotations than are listed.
    truncated: bool,
}

#[derive(Serialize)]
struct Job {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    customer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delivery_date: Option<String>,
    work: Vec<Work>,
    /// The goods of an order that are counted in pieces.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    goods: Vec<Goods>,
    /// The articles of the services of an order that are not done.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    services: Vec<String>,
}

#[derive(Serialize)]
struct Goods {
    #[serde(with = "uuid::serde::hyphenated")]
    line_id: Uuid,
    sku: String,
    ordered: u32,
    shipped: u32,
}

/// Hours of the calculation, in its order.
#[derive(Serialize)]
struct Work {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    name: String,
    /// The package it belongs to; absent for work of the whole project.
    #[serde(skip_serializing_if = "Option::is_none")]
    package: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sku: Option<String>,
    hours: Decimal,
}

/// What an order has to deliver, and its services nobody marked as done.
fn open_lines(order: &SavedOrder) -> Option<(Vec<Goods>, Vec<String>)> {
    let current = order.current();
    let state = fulfillment(&current, &order.shipments, &order.services_done)?;
    let sku = |id: Uuid| {
        (current.offer().lines().iter())
            .find(|line| line.id == id)
            .and_then(|line| line.article())
            .map(str::to_owned)
    };
    let pieces = |quantity: &Quantity| {
        (quantity.unit.as_str() == "EA")
            .then(|| quantity.value.to_string().parse().ok())
            .flatten()
    };
    let goods = (state.lines.iter())
        .filter_map(|line| {
            Some(Goods {
                line_id: line.line_id,
                sku: sku(line.line_id)?,
                ordered: pieces(&line.ordered)?,
                shipped: pieces(&line.shipped)?,
            })
        })
        .collect();
    let services = (state.services.iter())
        .filter(|service| service.status == ServiceStatus::Open)
        .filter_map(|service| sku(service.line_id))
        .collect();
    Some((goods, services))
}

fn work(lines: &[HoursLine]) -> Option<Vec<Work>> {
    lines
        .iter()
        .map(|line| {
            Some(Work {
                id: line.id,
                name: line.name.clone(),
                package: line.package.clone(),
                sku: line.sku.clone(),
                hours: Decimal::new(line.hours, 2).ok()?,
            })
        })
        .collect()
}

#[derive(Serialize)]
struct Due {
    #[serde(with = "uuid::serde::hyphenated")]
    order_id: Uuid,
    delivery_date: String,
}

/// The delivery dates of the open orders, so the shop floor sees what is urgent.
async fn delivery_dates(
    State(app): State<Sales>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let verified = scope(&app.auth, &headers, ASSEMBLY_READ)?;
    let (orders, truncated) = app.orders.open_orders(verified).await.map_err(storage)?;
    let items: Vec<Due> = (orders.iter())
        .filter_map(|order| {
            let current = order.current();
            Some(Due {
                order_id: current.id,
                delivery_date: current.delivery_date()?.to_owned(),
            })
        })
        .collect();
    Ok(Json(
        serde_json::json!({"items": items, "truncated": truncated}),
    ))
}

async fn workload(
    State(app): State<Sales>,
    headers: HeaderMap,
    asked: Result<Query<Asked>, QueryRejection>,
) -> Result<Json<Workload>, StatusCode> {
    let verified = scope(&app.auth, &headers, READ)?;
    let Query(asked) = asked.map_err(|_| StatusCode::BAD_REQUEST)?;
    if asked.quotation.is_some() {
        scope(&app.auth, &headers, calculation::READ)?;
    }
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let now = OffsetDateTime::now_utc();
    let (orders, more_orders) = app.orders.open_orders(verified).await.map_err(storage)?;
    let (quotations, more_quotations) = app
        .orders
        .quotations_to_fit(verified, asked.quotation, now)
        .await
        .map_err(storage)?;
    let accepted: Vec<Uuid> = orders
        .iter()
        .filter_map(|order| Some(order.current().source_quotation()?.id))
        .collect();
    let versions = app
        .orders
        .quotation_versions(verified, &accepted)
        .await
        .map_err(storage)?;
    let wanted: Vec<(Uuid, u32)> = versions
        .into_iter()
        .chain(quotations.iter().map(|(version, own)| (own.id(), *version)))
        .collect();
    let hours = app
        .orders
        .calculated_hours(verified, &wanted)
        .await
        .map_err(storage)?;
    let none = Vec::new();
    let orders = orders
        .iter()
        .map(|order| {
            let current = order.current();
            let source = current.source_quotation().map(|source| source.id);
            let lines = source.and_then(|id| hours.get(&id)).unwrap_or(&none);
            let (goods, services) = open_lines(order)?;
            Some(Job {
                id: current.id,
                number: order.document_number(),
                customer: Some(current.offer().customer().name().to_owned()),
                subject: current.offer().subject().map(str::to_owned),
                delivery_date: current.delivery_date().map(str::to_owned),
                work: work(lines)?,
                goods,
                services,
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(unavailable)?;
    let quotations = quotations
        .iter()
        .filter_map(|(_, quotation)| Some((quotation, hours.get(&quotation.id())?)))
        .map(|(quotation, lines)| {
            let offer = quotation
                .working()
                .map_or(quotation.offer(), |(_, offer)| offer);
            Some(Job {
                id: quotation.id(),
                number: quotation.number().map(str::to_owned),
                customer: offer.customer().map(Prospect::name).map(str::to_owned),
                subject: offer.subject().map(str::to_owned),
                delivery_date: offer.delivery_date().map(str::to_owned),
                work: work(lines)?,
                goods: Vec::new(),
                services: Vec::new(),
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(unavailable)?;
    // Without the company profile the day is UTC's.
    let country = letterhead::country(&headers, verified).await.ok().flatten();
    Ok(Json(Workload {
        today: crate::domain::local(now, country.as_deref())
            .date()
            .to_string(),
        orders,
        quotations: quotations
            .into_iter()
            .filter(|job| !job.work.is_empty() || Some(job.id) == asked.quotation)
            .collect(),
        truncated: more_orders || more_quotations,
    }))
}
