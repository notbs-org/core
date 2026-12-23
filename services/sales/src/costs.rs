//! What an order was to cost and what it has cost so far. The plan is the calculation of the
//! quotation the customer accepted; the material and bought services come from Procurement at the
//! prices paid, the work from the working time Registry has for the order and its assembly
//! orders. What is not known is named instead of counted as zero. Only who may read calculations
//! sees it.
use crate::{
    READ, Sales, calculation,
    domain::{
        HOURS, Line, QuotationSource, ServiceStatus,
        calculation::{Calculation, Cost, CostKind, margin_percent},
        fulfillment,
    },
    scope,
    stage::{PROCUREMENT, REGISTRY, fetch_from, owner},
    storage,
    store::SavedOrder,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    routing::get,
};
use nabs_values::{Currency, Decimal, Money, Quantity};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) fn router() -> Router<Sales> {
    Router::new().route("/v1/sales/orders/{id}/costs", get(costs))
}

/// Amounts in cents and hours in hundredths; `None` where a cost is not known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Costs {
    material: Option<i128>,
    /// `None` when no working time could be read.
    hours: Option<i128>,
    labour: Option<i128>,
    other: Option<i128>,
}

/// The calculated costs, and what an hour of work was calculated with.
struct Plan {
    costs: Costs,
    /// The cost of the calculated hours; labour at a flat rate is not part of it.
    by_the_hour: Option<i128>,
}

impl Plan {
    fn of(calculation: &Calculation) -> Self {
        let sum = |wanted: &dyn Fn(&Cost) -> bool| {
            calculation
                .costs()
                .filter(|line| wanted(line))
                .map(|line| line.cost.map(|cost| cost.minor_units()))
                .sum::<Option<i128>>()
        };
        Self {
            costs: Costs {
                material: sum(&|line| line.input.kind == CostKind::Material),
                hours: Some(calculation.costs().map(|line| line.input.hours()).sum()),
                labour: sum(&|line| line.input.kind == CostKind::Labour),
                other: sum(&|line| line.input.kind == CostKind::Other),
            },
            by_the_hour: sum(&|line| line.input.hours() > 0),
        }
    }

    /// The recorded hours at the calculated cost of an hour. Nobody records labour at a flat
    /// rate, so it counts as calculated.
    fn labour(&self, hours: Option<i128>) -> Option<i128> {
        let all = self.costs.hours.unwrap_or(0);
        let worked = match (hours?, all) {
            (0, _) => 0,
            (_, 0) => return None,
            (hours, all) => (2 * self.by_the_hour? * hours + all) / (2 * all),
        };
        Some(worked + self.costs.labour? - self.by_the_hour?)
    }
}

/// Why a cost so far is left out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Missing {
    /// A part has no purchase price.
    PartPrice,
    /// The purchases could not be read, or the person may not see purchase prices.
    Material,
    WorkingTime,
    /// Hours are recorded, but the calculation has no cost of an hour.
    HourlyCost,
    /// The calculation has a line without a cost.
    PlannedCost,
    /// The order is complete, but the calculated material or work was never booked.
    NothingUsed,
    NoHours,
}

/// The costs so far and why some of them are not known.
fn so_far(
    plan: Option<&Plan>,
    purchases: Option<&Purchases>,
    hours: Option<i128>,
    (complete, services): (bool, bool),
) -> (Costs, Vec<Missing>) {
    let mut missing = Vec::new();
    let planned = plan.map(|plan| plan.costs);
    let mut material = match purchases {
        None => Err(Missing::Material),
        Some(purchases) => purchases.material(complete).ok_or(Missing::PartPrice),
    };
    if complete && material == Ok(0) && planned.is_some_and(|plan| plan.material != Some(0)) {
        material = Err(Missing::NothingUsed);
    }
    let work_expected = planned.map_or(services, |plan| plan.hours != Some(0));
    let labour = match (hours, plan) {
        (None, _) if work_expected => Err(Missing::WorkingTime),
        (Some(0), _) if complete && work_expected => Err(Missing::NoHours),
        (hours, Some(plan)) => plan.labour(Some(hours.unwrap_or(0))).ok_or({
            if plan.costs.labour.is_none() {
                Missing::PlannedCost
            } else {
                Missing::HourlyCost
            }
        }),
        (None | Some(0), None) => Ok(0),
        (Some(_), None) => Err(Missing::HourlyCost),
    };
    let other = match (purchases.filter(|own| !own.services.is_empty()), planned) {
        (Some(purchases), _) => purchases.services().ok_or(Missing::PartPrice),
        (None, Some(plan)) => plan.other.ok_or(Missing::PlannedCost),
        (None, None) => Ok(0),
    };
    let mut known = |cost: Result<i128, Missing>| {
        cost.map_err(|reason| {
            if !missing.contains(&reason) {
                missing.push(reason);
            }
        })
        .ok()
    };
    let costs = Costs {
        material: known(material),
        hours,
        labour: known(labour),
        other: known(other),
    };
    (costs, missing)
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Figures {
    #[serde(skip_serializing_if = "Option::is_none")]
    material: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hours: Option<Quantity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    labour: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    other: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    margin: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    margin_percent: Option<Decimal>,
}

impl Figures {
    /// `net` is what the customer pays, absent as long as there is no margin to speak of.
    fn new(costs: Costs, net: Option<i128>) -> Option<Self> {
        let eur = |cents: Option<i128>| {
            cents
                .map(|cents| Money::from_minor(cents, Currency::EUR))
                .transpose()
                .ok()
        };
        let cost = [costs.material, costs.labour, costs.other]
            .into_iter()
            .sum::<Option<i128>>();
        let margin = net.zip(cost).map(|(net, cost)| net - cost);
        Some(Self {
            material: eur(costs.material)?,
            hours: match costs.hours {
                Some(hours) => Some(Quantity::new(
                    Decimal::new(hours, 2).ok()?,
                    HOURS.parse().ok()?,
                )),
                None => None,
            },
            labour: eur(costs.labour)?,
            other: eur(costs.other)?,
            cost: eur(cost)?,
            margin: eur(margin)?,
            margin_percent: net
                .zip(margin)
                .and_then(|(net, margin)| margin_percent(margin, net)),
        })
    }
}

#[derive(Serialize)]
struct OrderCosts {
    net: Money,
    /// Everything is shipped and every service done, so the costs so far are all there are.
    complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    quotation: Option<QuotationSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    planned: Option<Figures>,
    so_far: Figures,
    other_as_planned: bool,
    missing: Vec<Missing>,
    bought: Vec<serde_json::Value>,
}

/// Procurement's answer.
#[derive(Default, Deserialize)]
struct Purchases {
    parts: Vec<serde_json::Value>,
    services: Vec<serde_json::Value>,
    used_total: Option<Money>,
    total: Option<Money>,
    services_total: Option<Money>,
}

impl Purchases {
    /// What is ordered counts until the order is complete; what is left over then is stock.
    fn material(&self, complete: bool) -> Option<i128> {
        let counts = |part: &&serde_json::Value| !complete || part["state"] == "used";
        if self.parts.iter().find(counts).is_none() {
            return Some(0);
        }
        cents(if complete {
            self.used_total
        } else {
            self.total
        })
    }

    fn services(&self) -> Option<i128> {
        cents(self.services_total)
    }
}

fn cents(amount: Option<Money>) -> Option<i128> {
    amount
        .filter(|amount| amount.currency() == Currency::EUR)
        .map(|amount| amount.minor_units())
}

#[derive(Deserialize)]
struct Worked {
    minutes: i64,
}

fn complete(order: &SavedOrder) -> bool {
    fulfillment(&order.current(), &order.shipments, &order.services_done).is_some_and(|state| {
        state.lines.iter().all(|line| line.open.value.is_zero())
            && state
                .services
                .iter()
                .all(|service| service.status == ServiceStatus::Done)
    })
}

async fn costs(
    State(app): State<Sales>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<OrderCosts>, StatusCode> {
    let verified = scope(&app.auth, &headers, READ)?;
    scope(&app.auth, &headers, calculation::READ)?;
    if id.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let order = app
        .orders
        .get(verified, id)
        .await
        .map_err(storage)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let current = order.current();
    let source = current.source_quotation().cloned();
    let plan = match &source {
        Some(source) => calculation::accepted(&app, verified, source.id)
            .await?
            .map(|calculation| Plan::of(&calculation)),
        None => None,
    };
    let bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let (purchases, worked) = tokio::join!(
        fetch_from::<Purchases>(
            PROCUREMENT,
            format!("/v1/procurement/sales-orders/{id}/material-cost"),
            None,
            bearer,
            owner(verified),
        ),
        fetch_from::<Worked>(
            REGISTRY,
            format!("/v1/workspace/working-time/records/sales_order/{id}"),
            None,
            bearer,
            owner(verified),
        ),
    );
    // Hours have two decimals here, rounded half up.
    let hours = worked.map(|worked| (i128::from(worked.minutes) * 10 + 3) / 6);
    let net = *current.offer().net_total();
    let complete = complete(&order);
    let services = current.offer().lines().iter().any(Line::is_service);
    let (costs, missing) = so_far(
        plan.as_ref(),
        purchases.as_ref(),
        hours,
        (complete, services),
    );
    let figures = |costs, net| Figures::new(costs, net).ok_or(StatusCode::SERVICE_UNAVAILABLE);
    let purchases = purchases.unwrap_or_default();
    Ok(Json(OrderCosts {
        net,
        complete,
        quotation: source.filter(|_| plan.is_some()),
        other_as_planned: purchases.services.is_empty()
            && plan
                .as_ref()
                .is_some_and(|plan| plan.costs.other != Some(0)),
        planned: plan
            .map(|plan| figures(plan.costs, Some(net.minor_units())))
            .transpose()?,
        so_far: figures(costs, complete.then(|| net.minor_units()))?,
        missing,
        bought: [purchases.parts, purchases.services].concat(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    fn plan(costs: serde_json::Value) -> Plan {
        let input = serde_json::from_value(json!({
            "settings": {"material_markup_percent": "10", "reserve_percent": "0",
                         "rounding_step": {"amount": "0.00", "currency": "EUR"}, "allocation": "hours"},
            "packages": [{"id": Uuid::from_u128(1), "title": "Conveyor", "costs": costs}],
        }))
        .unwrap();
        Plan::of(&Calculation::new(&input, &HashMap::new()).unwrap())
    }

    fn labour(id: u128, quantity: &str, unit: &str, cost: Option<&str>) -> serde_json::Value {
        let rate = |amount: &str| json!({"amount": amount, "currency": "EUR", "per": {"value": "1", "unit": unit}});
        let mut line = json!({"id": Uuid::from_u128(id), "kind": "labour", "title": "Assembly",
            "quantity": {"value": quantity, "unit": unit}, "charge_rate": rate("90")});
        if let Some(cost) = cost {
            line["cost_rate"] = rate(cost);
        }
        line
    }

    fn material() -> serde_json::Value {
        json!({"id": Uuid::from_u128(20), "kind": "material", "title": "Belt",
            "quantity": {"value": "2", "unit": "EA"},
            "cost_rate": {"amount": "150", "currency": "EUR", "per": {"value": "1", "unit": "EA"}}})
    }

    fn travel() -> serde_json::Value {
        json!({"id": Uuid::from_u128(21), "kind": "other", "title": "Travel",
            "amount": {"amount": "80.00", "currency": "EUR"}})
    }

    #[test]
    fn hours_count_at_the_calculated_cost_of_an_hour() {
        let plan = plan(json!([
            material(),
            labour(10, "8", "H", Some("45")),
            labour(11, "2", "H", Some("60")),
            labour(12, "1", "LS", Some("100")),
            travel(),
        ]));
        assert_eq!(
            plan.costs,
            Costs {
                material: Some(30_000),
                hours: Some(1_000),
                labour: Some(58_000),
                other: Some(8_000),
            }
        );
        // 480.00 for ten hours: 48.00 each, and the flat rate stays.
        let purchases = purchases(Some("320.00"), None);
        let (costs, missing) = so_far(Some(&plan), Some(&purchases), Some(1_250), (true, true));
        assert!(missing.is_empty());
        let figures = Figures::new(costs, Some(200_000)).unwrap();
        assert_eq!(
            serde_json::to_value(figures).unwrap(),
            json!({
                "material": {"amount": "320.00", "currency": "EUR"},
                "hours": {"value": "12.5", "unit": "H"},
                "labour": {"amount": "700.00", "currency": "EUR"},
                "other": {"amount": "80.00", "currency": "EUR"},
                "cost": {"amount": "1100.00", "currency": "EUR"},
                "margin": {"amount": "900.00", "currency": "EUR"},
                "margin_percent": "45",
            })
        );
        // A service bought for the order takes the place of the calculated other costs.
        let freight = self::purchases(Some("320.00"), Some("95.00"));
        let (costs, _) = so_far(Some(&plan), Some(&freight), Some(0), (false, true));
        assert_eq!((costs.labour, costs.other), (Some(10_000), Some(9_500)));
    }

    fn purchases(material: Option<&str>, services: Option<&str>) -> Purchases {
        let eur = |amount: Option<&str>| amount.map(|amount| Money::parse(amount, "EUR").unwrap());
        Purchases {
            parts: vec![json!({"state": "used"})],
            services: services
                .iter()
                .map(|_| json!({"state": "service"}))
                .collect(),
            used_total: eur(material),
            total: eur(material),
            services_total: eur(services),
        }
    }

    #[test]
    fn what_is_not_known_is_named_instead_of_counted() {
        let none = Purchases::default();
        let gaps = |plan: Option<&Plan>, purchases: Option<&Purchases>, hours, complete| {
            let (costs, missing) = so_far(plan, purchases, hours, (complete, false));
            let figures = Figures::new(costs, Some(100_000)).unwrap();
            assert_eq!(figures.margin.is_none(), !missing.is_empty());
            missing
        };
        let full = plan(json!([material(), labour(10, "8", "H", Some("45"))]));
        assert_eq!(gaps(Some(&full), Some(&none), Some(0), false), []);
        assert_eq!(
            gaps(Some(&full), Some(&none), Some(0), true),
            [Missing::NothingUsed, Missing::NoHours]
        );
        assert_eq!(
            gaps(Some(&full), None, None, false),
            [Missing::Material, Missing::WorkingTime]
        );
        assert_eq!(
            gaps(Some(&full), Some(&purchases(None, None)), Some(0), false),
            [Missing::PartPrice]
        );
        let free = plan(json!([material(), labour(10, "8", "H", None)]));
        assert_eq!(
            gaps(Some(&free), Some(&none), Some(100), false),
            [Missing::PlannedCost]
        );
        // Hours nobody calculated, and an order without a calculation.
        let goods = plan(json!([material()]));
        assert_eq!(gaps(Some(&goods), Some(&none), None, false), []);
        assert_eq!(
            gaps(Some(&goods), Some(&none), Some(100), false),
            [Missing::HourlyCost]
        );
        assert_eq!(
            gaps(None, Some(&none), Some(100), true),
            [Missing::HourlyCost]
        );
        assert_eq!(gaps(None, Some(&none), None, true), []);
    }
}
