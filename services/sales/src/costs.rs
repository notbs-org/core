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
use nabs_assistant_tools::{money, quantity};
use nabs_values::{Currency, Decimal, Money, Quantity};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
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

impl Missing {
    fn words(self) -> &'static str {
        match self {
            Self::PartPrice => "a part has no purchase price",
            Self::Material => "the purchases could not be read or the person may not see them",
            Self::WorkingTime => "the booked hours could not be read",
            Self::HourlyCost => "hours are booked, but no cost of an hour is known",
            Self::PlannedCost => "a line of the calculation has no cost",
            Self::NothingUsed => "the material used was never booked",
            Self::NoHours => "no hours are booked although work was planned",
        }
    }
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

pub(crate) fn complete(order: &SavedOrder) -> bool {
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

/// The same figures for the assistant: a row each for material, work, other costs and all of
/// them, with why one is not known.
pub(crate) async fn rows(
    app: &Sales,
    headers: &HeaderMap,
    id: Uuid,
) -> Result<Vec<Map<String, Value>>, StatusCode> {
    let Json(costs) = costs(State(app.clone()), headers.clone(), Path(id)).await?;
    Ok(table(&costs, id))
}

type Figure = fn(&Figures) -> Option<Money>;

fn table(costs: &OrderCosts, id: Uuid) -> Vec<Map<String, Value>> {
    let (planned, so_far) = (costs.planned.as_ref(), &costs.so_far);
    let eur = |amount: Money| money(&amount.amount(), &amount.currency().to_string());
    let hours = |hours: &Quantity| quantity(&hours.value.to_string(), hours.unit.as_str());
    let mut notes: Vec<&str> = costs.missing.iter().map(|reason| reason.words()).collect();
    if planned.is_none() {
        notes.push("no calculation belongs to this order, so there is no plan");
    }
    if !costs.complete {
        notes.push("the order is not complete, more costs may follow");
    }
    let figures: [(&str, Figure); 4] = [
        ("Material", |own| own.material),
        ("Work", |own| own.labour),
        ("Other costs", |own| own.other),
        ("All costs", |own| own.cost),
    ];
    figures
        .into_iter()
        .map(|(item, figure)| {
            let (plan, actual) = (planned.and_then(figure), figure(so_far));
            let difference = plan.zip(actual).and_then(|(plan, actual)| {
                Money::from_minor(actual.minor_units() - plan.minor_units(), Currency::EUR).ok()
            });
            let mut row = Map::from_iter([
                ("item".to_owned(), Value::from(item)),
                ("order_id".to_owned(), id.to_string().into()),
            ]);
            let mut cell = |key: &str, value: Option<Value>| {
                if let Some(value) = value {
                    row.insert(key.to_owned(), value);
                }
            };
            if item == "Work" {
                let plan = planned.and_then(|own| own.hours.as_ref());
                cell("planned_hours", plan.map(hours));
                cell("actual_hours", so_far.hours.as_ref().map(hours));
            }
            cell("planned", plan.map(eur));
            cell("actual", actual.map(eur));
            cell("difference", difference.map(eur));
            if item == "All costs" && !notes.is_empty() {
                cell("note", Some(notes.join("; ").into()));
            }
            row
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn the_assistant_reads_booked_hours_against_the_plan() {
        let eur = |cents| Money::from_minor(cents, Currency::EUR).unwrap();
        let hours = |text: &str| Some(Quantity::new(text.parse().unwrap(), HOURS.parse().unwrap()));
        let figures = |worked, cents| Figures {
            material: Some(eur(0)),
            hours: hours(worked),
            labour: Some(eur(cents)),
            other: Some(eur(0)),
            cost: Some(eur(cents)),
            margin: None,
            margin_percent: None,
        };
        let rows = table(
            &OrderCosts {
                net: eur(150_000),
                complete: false,
                quotation: None,
                planned: Some(figures("16", 84_000)),
                so_far: figures("18.5", 97_125),
                other_as_planned: false,
                missing: Vec::new(),
                bought: Vec::new(),
            },
            Uuid::from_u128(1),
        );
        assert_eq!(
            rows[1]["planned_hours"],
            json!({"value": "16", "unit": "H"})
        );
        assert_eq!(
            rows[1]["actual_hours"],
            json!({"value": "18.5", "unit": "H"})
        );
        assert_eq!(rows[3]["difference"]["amount"], "131.25");
        assert!(rows[3]["note"].as_str().unwrap().contains("not complete"));
    }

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
