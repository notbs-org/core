//! Where it gets tight: machine groups with their hours, the work of the open orders and the
//! quotations a customer may still accept, week by week.
//!
//! The steps of an order are the hours its calculation has, so nobody keeps work plans. They
//! are saved here only once a person changes them or reports one as done. The dates are worked
//! out on every read; delivery dates stay with Sales.
mod schedule;

use crate::{
    App,
    assembly::duplicate,
    bom::article::owner_scope,
    structure::{self, Api, Reply},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri},
    routing::{get, put},
};
use futures_util::TryStreamExt;
use mongodb::{
    Collection, Database,
    bson::{DateTime, doc},
};
use nabs_identity::Scope;
use nabs_owner_http::{
    Method, Request as OwnerRequest,
    hyper_transport::{JsonResponseError, Peer, check_no_store_json_response},
};
use nabs_values::Decimal;
use schedule::{Capacity, Placed, Step as Planned, Work, monday, place};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};
use time::{Date, format_description::well_known::Iso8601};
use uuid::Uuid;

pub(crate) const READ: &str = "manufacturing.workload.read";
/// Change the steps of an order and report them as done.
const WRITE: &str = "manufacturing.workload.write";
/// Set up the machine groups.
const SETTINGS: &str = "manufacturing.settings.write";

const SALES: (&str, &str) = ("sales:8092", "sales");
const SALES_BYTES: usize = 4 * 1024 * 1024;
const BODY: usize = 256 * 1024;
const MAX_GROUPS: usize = 50;
const MAX_EXCEPTIONS: usize = 100;
const MAX_SERVICES: usize = 20;
/// As many as a calculation has lines.
const MAX_STEPS: usize = 400;
const WEEKS: u32 = 12;
const MAX_WEEKS: u32 = 52;
/// Hours of one step, in hundredths.
const MAX_HOURS: i64 = 1_000_000;
const DAY: i64 = 2400;

pub(crate) fn routes() -> Router<App> {
    const STEPS: &str = "/v1/manufacturing/workload/orders/{id}/steps";
    Router::new()
        .route(
            "/v1/manufacturing/machine-groups",
            get(groups).put(save_groups),
        )
        .route("/v1/manufacturing/workload", get(workload))
        .route(STEPS, put(save_steps))
        .route(&format!("{STEPS}/{{step}}/done"), put(report))
        .layer(DefaultBodyLimit::max(BODY))
}

#[derive(Clone)]
pub(crate) struct Records {
    groups: Collection<SavedGroups>,
    steps: Collection<SavedSteps>,
}

impl Records {
    pub(crate) fn new(database: &Database) -> Self {
        Self {
            groups: database.collection("machine_groups"),
            steps: database.collection("order_steps"),
        }
    }
}

// -- machine groups ------------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Company {
    tenant_id: String,
    organization_id: String,
}

impl Company {
    fn new(scope: Scope) -> Self {
        Self {
            tenant_id: scope.tenant.to_string(),
            organization_id: scope.organization.to_string(),
        }
    }
}

/// Machines or workplaces that can stand in for each other.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct Group {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    name: String,
    machines: u32,
    /// Usable hours of one machine from Monday to Sunday.
    hours: [Decimal; 7],
    /// The services of the calculation whose hours belong here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    services: Vec<String>,
    /// Other hours for a while: 0 for maintenance or holidays, more for overtime.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    exceptions: Vec<Exception>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct Exception {
    from: String,
    /// The last day it counts.
    through: String,
    /// Of one machine per day.
    hours: Decimal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Plant {
    #[serde(default)]
    groups: Vec<Group>,
    /// Working days between two steps: moving, waiting, checking.
    gap_days: u32,
}

impl Default for Plant {
    fn default() -> Self {
        Self {
            groups: Vec::new(),
            gap_days: 2,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SavedGroups {
    #[serde(rename = "_id")]
    key: Company,
    revision: u32,
    #[serde(flatten)]
    plant: Plant,
    updated_at: String,
    updated_by: String,
}

#[derive(Serialize)]
struct PlantView {
    revision: u32,
    #[serde(flatten)]
    plant: Plant,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_by: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutGroups {
    expected_revision: u32,
    groups: Vec<Group>,
    gap_days: u32,
}

fn date(text: &str) -> Option<Date> {
    Date::parse(text, &Iso8601::DATE)
        .ok()
        .filter(|_| text.len() == 10)
}

/// Hours in hundredths, up to `most`.
fn hundredths(hours: &Decimal, most: i64) -> Option<i64> {
    if hours.scale() > 2 {
        return None;
    }
    let units = hours.units() * 10i128.pow(2 - u32::from(hours.scale()));
    i64::try_from(units)
        .ok()
        .filter(|units| (0..=most).contains(units))
}

fn decimal(hours: i64) -> Reply<Decimal> {
    Decimal::new(i128::from(hours), 2).map_err(|_| Api::from(StatusCode::SERVICE_UNAVAILABLE))
}

fn text(value: &str, most: usize) -> bool {
    value.trim() == value
        && (1..=most).contains(&value.chars().count())
        && !value.chars().any(char::is_control)
}

impl Group {
    fn problem(&self) -> Option<&'static str> {
        if self.id.is_nil() || !text(&self.name, 60) {
            return Some("A machine group needs a name of up to 60 characters");
        }
        if !(1..=99).contains(&self.machines) {
            return Some("A machine group has 1 to 99 machines");
        }
        if self
            .hours
            .iter()
            .any(|hours| hundredths(hours, DAY).is_none())
        {
            return Some("A day has 0 to 24 hours");
        }
        if self.services.len() > MAX_SERVICES
            || !self.services.iter().all(|sku| crate::bom::valid_sku(sku))
        {
            return Some("A machine group takes the hours of up to 20 services by article number");
        }
        let exception = |own: &Exception| {
            let days = date(&own.from).zip(date(&own.through));
            days.is_some_and(|(from, through)| from <= through)
                && hundredths(&own.hours, DAY).is_some()
                && own.reason.as_deref().is_none_or(|reason| text(reason, 80))
        };
        if self.exceptions.len() > MAX_EXCEPTIONS || !self.exceptions.iter().all(exception) {
            return Some("Other hours need a first and a last day and 0 to 24 hours");
        }
        None
    }

    fn capacity(&self) -> Option<Capacity> {
        let mut week = [0; 7];
        for (hours, day) in self.hours.iter().zip(&mut week) {
            *day = hundredths(hours, DAY)?;
        }
        let exceptions = self.exceptions.iter().map(|own| {
            Some((
                date(&own.from)?,
                date(&own.through)?,
                hundredths(&own.hours, DAY)?,
            ))
        });
        Some(Capacity {
            machines: i64::from(self.machines),
            week,
            exceptions: exceptions.collect::<Option<_>>()?,
        })
    }
}

impl PutGroups {
    fn problem(&self) -> Option<&'static str> {
        if self.groups.len() > MAX_GROUPS {
            return Some("There are at most 50 machine groups");
        }
        if self.gap_days > 20 {
            return Some("At most 20 working days pass between two steps");
        }
        if let Some(problem) = self.groups.iter().find_map(Group::problem) {
            return Some(problem);
        }
        let (mut ids, mut names, mut services) = (HashSet::new(), HashSet::new(), HashSet::new());
        for group in &self.groups {
            if !ids.insert(group.id) || !names.insert(group.name.to_lowercase()) {
                return Some("Two machine groups have the same name");
            }
            if !group.services.iter().all(|sku| services.insert(sku)) {
                return Some("The hours of a service belong to one machine group");
            }
        }
        None
    }
}

fn invalid(detail: &'static str) -> Api {
    Api::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_workload", detail)
}

fn changed() -> Api {
    Api::conflict("workload_changed", "Somebody else changed it meanwhile")
}

fn now() -> Reply<String> {
    DateTime::now()
        .try_to_rfc3339_string()
        .map_err(|_| Api::from(StatusCode::SERVICE_UNAVAILABLE))
}

async fn saved_groups(app: &App, scope: Scope) -> Reply<Option<SavedGroups>> {
    let key = company_key(scope)?;
    Ok(app.workload.groups.find_one(doc! {"_id": key}).await?)
}

fn company_key(scope: Scope) -> Reply<mongodb::bson::Bson> {
    mongodb::bson::to_bson(&Company::new(scope))
        .map_err(|_| Api::from(StatusCode::SERVICE_UNAVAILABLE))
}

/// Whether the company set up machine groups; without any there is no workload to speak of.
pub(crate) async fn used(app: &App, scope: Scope) -> Reply<bool> {
    Ok(saved_groups(app, scope)
        .await?
        .is_some_and(|saved| !saved.plant.groups.is_empty()))
}

fn plant_view(saved: Option<SavedGroups>) -> Json<PlantView> {
    Json(match saved {
        Some(saved) => PlantView {
            revision: saved.revision,
            plant: saved.plant,
            updated_at: Some(saved.updated_at),
            updated_by: Some(saved.updated_by),
        },
        None => PlantView {
            revision: 0,
            plant: Plant::default(),
            updated_at: None,
            updated_by: None,
        },
    })
}

async fn groups(State(app): State<App>, headers: HeaderMap) -> Reply<Json<PlantView>> {
    let scope = structure::require(&app, &headers, READ)
        .or_else(|_| structure::require(&app, &headers, SETTINGS))?;
    structure::within(async { Ok(plant_view(saved_groups(&app, scope).await?)) }).await
}

async fn save_groups(State(app): State<App>, request: Request) -> Reply<Json<PlantView>> {
    let scope = structure::require(&app, request.headers(), SETTINGS)?;
    let put: PutGroups = structure::body(request).await?;
    if let Some(problem) = put.problem() {
        return Err(invalid(problem));
    }
    structure::within(async {
        let saved = SavedGroups {
            key: Company::new(scope),
            revision: put.expected_revision + 1,
            plant: Plant {
                groups: put.groups,
                gap_days: put.gap_days,
            },
            updated_at: now()?,
            updated_by: scope.actor.to_string(),
        };
        let key = company_key(scope)?;
        write(&app.workload.groups, key, put.expected_revision, &saved).await?;
        Ok(plant_view(Some(saved)))
    })
    .await
}

/// Saves a record over the revision it was made from, 0 for the first one.
async fn write<T: Serialize + Send + Sync>(
    records: &Collection<T>,
    key: mongodb::bson::Bson,
    expected: u32,
    saved: &T,
) -> Reply<()> {
    if expected == 0 {
        return match records.insert_one(saved).await {
            Ok(_) => Ok(()),
            Err(error) if duplicate(&error) => Err(changed()),
            Err(error) => Err(error.into()),
        };
    }
    let known = doc! {"_id": key, "revision": i64::from(expected)};
    match records.replace_one(known, saved).await?.matched_count {
        1 => Ok(()),
        _ => Err(changed()),
    }
}

// -- the steps of an order -----------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, Serialize)]
struct OrderKey {
    tenant_id: String,
    organization_id: String,
    order_id: String,
}

fn order_key(scope: Scope, order: Uuid) -> OrderKey {
    OrderKey {
        tenant_id: scope.tenant.to_string(),
        organization_id: scope.organization.to_string(),
        order_id: order.to_string(),
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct StepInput {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    title: String,
    /// The machine group; absent for work outside and as long as nobody knows it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "uuid::serde::hyphenated::option"
    )]
    group_id: Option<Uuid>,
    /// Hours of work; absent for work outside.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hours: Option<Decimal>,
    /// Somebody else does it and it takes this many working days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    external_days: Option<u32>,
    /// A person set the day it starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Done {
    at: String,
    by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    by_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Step {
    #[serde(flatten)]
    input: StepInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    done: Option<Done>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SavedSteps {
    #[serde(rename = "_id")]
    key: OrderKey,
    revision: u32,
    steps: Vec<Step>,
    updated_at: String,
    updated_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_by_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutSteps {
    /// 0 as long as the steps come from the calculation.
    expected_revision: u32,
    steps: Vec<StepInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutDone {
    done: bool,
}

#[derive(Serialize)]
struct StepsView {
    #[serde(with = "uuid::serde::hyphenated")]
    order_id: Uuid,
    revision: u32,
    steps: Vec<Step>,
}

impl StepInput {
    fn problem(&self) -> Option<&'static str> {
        if self.id.is_nil() || !text(&self.title, 120) {
            return Some("A step needs a name of up to 120 characters");
        }
        let hours = self
            .hours
            .as_ref()
            .map(|hours| hundredths(hours, MAX_HOURS).is_some_and(|hours| hours > 0));
        let work = match (hours, self.external_days) {
            (Some(valid), None) => valid,
            (None, Some(days)) => (1..=250).contains(&days) && self.group_id.is_none(),
            _ => false,
        };
        if !work {
            return Some("A step has more than 0 hours, or 1 to 250 working days outside");
        }
        (self.start.as_deref().is_some_and(|day| date(day).is_none()))
            .then_some("The day a step starts must be a date")
    }

    fn planned(&self, done: bool, groups: &BTreeMap<Uuid, Capacity>) -> Planned {
        let hours = self.hours.as_ref();
        let work = match (self.external_days, self.group_id) {
            (Some(days), _) => Work::External {
                days: i64::from(days),
            },
            (None, Some(group)) if groups.contains_key(&group) => hours
                .and_then(|hours| hundredths(hours, MAX_HOURS))
                .map_or(Work::Open, |hours| Work::Machine { group, hours }),
            (None, _) => Work::Open,
        };
        Planned {
            work,
            start: self.start.as_deref().and_then(date),
            done,
        }
    }
}

/// One order as Sales has it: the hours of its calculation.
#[derive(Deserialize)]
struct Job {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    number: Option<String>,
    customer: Option<String>,
    subject: Option<String>,
    delivery_date: Option<String>,
    work: Vec<Hours>,
}

#[derive(Deserialize)]
struct Hours {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    name: String,
    package: Option<String>,
    sku: Option<String>,
    hours: Decimal,
}

#[derive(Deserialize)]
struct Sold {
    today: String,
    orders: Vec<Job>,
    quotations: Vec<Job>,
    truncated: bool,
}

impl Job {
    /// The steps as the calculation has them. A line belongs to the group that takes its
    /// service, else to the one it is named after. The lines of one group are one step.
    fn calculated(&self, plant: &Plant) -> Vec<Step> {
        let group = |hours: &Hours| {
            let serves = |group: &&Group| {
                (hours.sku.as_ref()).is_some_and(|sku| group.services.contains(sku))
            };
            let named = |group: &&Group| group.name.to_lowercase() == hours.name.to_lowercase();
            let mut groups = plant.groups.iter();
            groups
                .find(serves)
                .or_else(|| plant.groups.iter().find(named))
        };
        let mut steps: Vec<Step> = Vec::new();
        for hours in &self.work {
            let own = group(hours);
            let known = (steps.iter_mut())
                .find(|step| own.is_some() && step.input.group_id == own.map(|own| own.id));
            // The packages of a project are worked on side by side, not one after the other.
            if let (Some(step), Some(own)) = (known, own) {
                let sum = (step.input.hours.as_ref())
                    .and_then(|own| hundredths(own, MAX_HOURS))
                    .zip(hundredths(&hours.hours, MAX_HOURS))
                    .map(|(own, more)| (own + more).min(MAX_HOURS));
                if let Some(sum) = sum.and_then(|sum| decimal(sum).ok()) {
                    step.input.hours = Some(sum);
                    step.input.title.clone_from(&own.name);
                    continue;
                }
            }
            steps.push(Step {
                input: StepInput {
                    id: hours.id,
                    title: match &hours.package {
                        Some(package) => clipped(&format!("{} · {package}", hours.name)),
                        None => hours.name.clone(),
                    },
                    group_id: own.map(|own| own.id),
                    hours: Some(hours.hours),
                    external_days: None,
                    start: None,
                },
                done: None,
            });
        }
        steps
    }
}

fn clipped(title: &str) -> String {
    let short: String = title.chars().take(120).collect();
    short.trim_end().to_owned()
}

async fn sold(bearer: &HeaderValue, scope: Scope, quotation: Option<Uuid>) -> Reply<Sold> {
    let (address, host) = SALES;
    let reply = Peer::new(address, host, Duration::from_secs(8))
        .map_err(|_| Api::from(StatusCode::SERVICE_UNAVAILABLE))?
        .send(
            bearer,
            owner_scope(scope),
            OwnerRequest {
                method: Method::Get,
                path: "/v1/sales/workload".into(),
                query: quotation.map(|id| serde_json::json!({"quotation": id})),
                body: None,
            },
            SALES_BYTES,
            &[200, 403],
        )
        .await;
    check_no_store_json_response(reply, SALES_BYTES, &[200]).map_err(|error| match error {
        JsonResponseError::Status(403) => StatusCode::FORBIDDEN.into(),
        _ => Api::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "sales_unavailable",
            "The open orders could not be read",
        ),
    })
}

async fn saved_steps(app: &App, scope: Scope, order: Uuid) -> Reply<Option<SavedSteps>> {
    let key = step_key(scope, order)?;
    Ok(app.workload.steps.find_one(doc! {"_id": key}).await?)
}

fn step_key(scope: Scope, order: Uuid) -> Reply<mongodb::bson::Bson> {
    mongodb::bson::to_bson(&order_key(scope, order))
        .map_err(|_| Api::from(StatusCode::SERVICE_UNAVAILABLE))
}

/// The open order in Sales; work is planned for nothing else.
async fn open_order(headers: &HeaderMap, scope: Scope, order: Uuid) -> Reply<Job> {
    let sold = sold(&structure::bearer(headers)?, scope, None).await?;
    (sold.orders.into_iter())
        .find(|job| job.id == order)
        .ok_or_else(|| Api::not_found("There is no such open order"))
}

async fn save_steps(
    State(app): State<App>,
    Path(order): Path<Uuid>,
    request: Request,
) -> Reply<Json<StepsView>> {
    let by = structure::require_named(&app, request.headers(), WRITE)?;
    let headers = request.headers().clone();
    let put: PutSteps = structure::body(request).await?;
    let mut ids = HashSet::new();
    if put.steps.len() > MAX_STEPS || !put.steps.iter().all(|step| ids.insert(step.id)) {
        return Err(invalid(
            "An order has at most 400 steps, each with its own id",
        ));
    }
    if let Some(problem) = put.steps.iter().find_map(StepInput::problem) {
        return Err(invalid(problem));
    }
    structure::within(async {
        let known = saved_steps(&app, by.scope, order).await?;
        if known.as_ref().map_or(0, |saved| saved.revision) != put.expected_revision {
            return Err(changed());
        }
        if known.is_none() {
            open_order(&headers, by.scope, order).await?;
        }
        // A step stays done when its text or hours change.
        let mut done: HashMap<Uuid, Done> = (known.into_iter())
            .flat_map(|saved| saved.steps)
            .filter_map(|step| Some((step.input.id, step.done?)))
            .collect();
        let steps = put.steps.into_iter().map(|input| Step {
            done: done.remove(&input.id),
            input,
        });
        let steps = steps.collect();
        store_steps(&app, &by, order, put.expected_revision, steps).await
    })
    .await
}

async fn store_steps(
    app: &App,
    by: &nabs_identity::NamedScope,
    order: Uuid,
    expected: u32,
    steps: Vec<Step>,
) -> Reply<Json<StepsView>> {
    let saved = SavedSteps {
        key: order_key(by.scope, order),
        revision: expected + 1,
        steps,
        updated_at: now()?,
        updated_by: by.scope.actor.to_string(),
        updated_by_name: by.actor_name.clone(),
    };
    let key = step_key(by.scope, order)?;
    write(&app.workload.steps, key, expected, &saved).await?;
    Ok(Json(StepsView {
        order_id: order,
        revision: saved.revision,
        steps: saved.steps,
    }))
}

/// Reports a step as done, or takes that back. The first report saves the steps the
/// calculation has.
async fn report(
    State(app): State<App>,
    Path((order, step)): Path<(Uuid, Uuid)>,
    request: Request,
) -> Reply<Json<StepsView>> {
    let by = structure::require_named(&app, request.headers(), WRITE)?;
    let headers = request.headers().clone();
    let put: PutDone = structure::body(request).await?;
    structure::within(async {
        let (revision, mut steps) = match saved_steps(&app, by.scope, order).await? {
            Some(saved) => (saved.revision, saved.steps),
            None => {
                let job = open_order(&headers, by.scope, order).await?;
                let plant = saved_groups(&app, by.scope).await?;
                (
                    0,
                    job.calculated(&plant.map_or_else(Plant::default, |own| own.plant)),
                )
            }
        };
        let found = (steps.iter_mut())
            .find(|own| own.input.id == step)
            .ok_or_else(|| Api::not_found("The order has no such step"))?;
        if found.done.is_some() == put.done {
            return Ok(Json(StepsView {
                order_id: order,
                revision,
                steps,
            }));
        }
        found.done = if put.done {
            Some(Done {
                at: now()?,
                by: by.scope.actor.to_string(),
                by_name: by.actor_name.clone(),
            })
        } else {
            None
        };
        store_steps(&app, &by, order, revision, steps).await
    })
    .await
}

// -- the weeks -----------------------------------------------------------------------------------

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Asked {
    pub(crate) weeks: Option<u32>,
    /// A quotation that is still written, to see where it would fit.
    pub(crate) quotation: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Order,
    Quotation,
}

/// Where the steps come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Origin {
    Calculation,
    Person,
    /// There are none yet.
    Missing,
}

#[derive(Serialize)]
pub(crate) struct Workload {
    pub(crate) today: String,
    pub(crate) weeks: Vec<Week>,
    pub(crate) groups: Vec<GroupLoad>,
    pub(crate) jobs: Vec<JobView>,
    /// There are more open orders or quotations than were counted.
    pub(crate) truncated: bool,
}

#[derive(Serialize)]
pub(crate) struct Week {
    /// Its Monday.
    pub(crate) start: String,
    pub(crate) number: u8,
}

#[derive(Serialize)]
pub(crate) struct GroupLoad {
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) id: Uuid,
    pub(crate) name: String,
    pub(crate) machines: u32,
    /// One per week; the first counts from today on.
    pub(crate) weeks: Vec<Load>,
}

#[derive(Serialize)]
pub(crate) struct Load {
    /// The hours the group has.
    pub(crate) capacity: Decimal,
    /// The hours the orders need.
    pub(crate) orders: Decimal,
    /// The hours the quotations would need on top.
    pub(crate) quotations: Decimal,
    /// The orders in percent of the capacity; absent without capacity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) percent: Option<i64>,
    /// The same with the quotations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) percent_with_quotations: Option<i64>,
}

#[derive(Serialize)]
pub(crate) struct JobView {
    pub(crate) kind: Kind,
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) customer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) delivery_date: Option<String>,
    /// The day the last step ends, if nothing else is in the way.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ready: Option<String>,
    /// It is ready on the delivery date or later.
    pub(crate) late: bool,
    pub(crate) steps_from: Origin,
    /// Of the saved steps; 0 while they come from the calculation.
    pub(crate) revision: u32,
    pub(crate) steps: Vec<StepView>,
}

#[derive(Serialize)]
pub(crate) struct StepView {
    #[serde(flatten)]
    step: Step,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) to: Option<String>,
    /// Its hours by the Monday of the week.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) weeks: BTreeMap<String, Decimal>,
    /// The machine group has no hours for it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) impossible: bool,
}

impl StepView {
    pub(crate) fn title(&self) -> &str {
        &self.step.input.title
    }

    pub(crate) fn group(&self) -> Option<Uuid> {
        self.step.input.group_id
    }

    pub(crate) fn hours(&self) -> Option<&Decimal> {
        self.step.input.hours.as_ref()
    }

    pub(crate) fn external_days(&self) -> Option<u32> {
        self.step.input.external_days
    }

    pub(crate) fn done(&self) -> bool {
        self.step.done.is_some()
    }
}

async fn workload(State(app): State<App>, headers: HeaderMap, uri: Uri) -> Reply<Json<Workload>> {
    let scope = structure::require(&app, &headers, READ)?;
    let asked: Asked = structure::query(&uri)?;
    read(&app, &headers, scope, asked).await.map(Json)
}

/// The workload as the caller may see it.
pub(crate) async fn read(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    asked: Asked,
) -> Reply<Workload> {
    let weeks = asked.weeks.unwrap_or(WEEKS);
    if !(1..=MAX_WEEKS).contains(&weeks) {
        return Err(Api::new(
            StatusCode::BAD_REQUEST,
            "invalid_query",
            "Between 1 and 52 weeks",
        ));
    }
    let bearer = structure::bearer(headers)?;
    structure::within(async {
        let plant = (saved_groups(app, scope).await?).map_or_else(Plant::default, |own| own.plant);
        let sold = sold(&bearer, scope, asked.quotation).await?;
        let ids: Vec<String> = sold.orders.iter().map(|job| job.id.to_string()).collect();
        let company = Company::new(scope);
        let saved: Vec<SavedSteps> = app
            .workload
            .steps
            .find(doc! {"_id.tenant_id": company.tenant_id, "_id.organization_id": company.organization_id,
                "_id.order_id": {"$in": ids}})
            .await?
            .try_collect()
            .await?;
        let saved = (saved.into_iter())
            .map(|own| (own.key.order_id.clone(), own))
            .collect();
        weigh(&plant, sold, saved, weeks)
            .ok_or_else(|| Api::from(StatusCode::SERVICE_UNAVAILABLE))
    })
    .await
}

/// Places every job and adds its hours to the weeks.
fn weigh(
    plant: &Plant,
    sold: Sold,
    mut saved: HashMap<String, SavedSteps>,
    weeks: u32,
) -> Option<Workload> {
    let today = date(&sold.today)?;
    let mondays: Vec<Date> = (0..weeks)
        .map(|week| monday(today) + time::Duration::weeks(i64::from(week)))
        .collect();
    let groups = (plant.groups.iter())
        .map(|group| Some((group.id, group.capacity()?)))
        .collect::<Option<BTreeMap<_, _>>>()?;
    let mut loads: HashMap<(Kind, Uuid, Date), i64> = HashMap::new();
    let mut jobs = Vec::new();
    let sold_jobs = (sold.orders.into_iter().map(|job| (Kind::Order, job))).chain(
        sold.quotations
            .into_iter()
            .map(|job| (Kind::Quotation, job)),
    );
    for (kind, job) in sold_jobs {
        let own = (kind == Kind::Order)
            .then(|| saved.remove(&job.id.to_string()))
            .flatten();
        let (revision, origin, steps) = match own {
            Some(own) => (own.revision, Origin::Person, own.steps),
            None => (0, Origin::Calculation, job.calculated(plant)),
        };
        let planned: Vec<Planned> = (steps.iter())
            .map(|step| step.input.planned(step.done.is_some(), &groups))
            .collect();
        let due = job.delivery_date.as_deref().and_then(date);
        let placement = place(&groups, &planned, due, today, i64::from(plant.gap_days));
        let mut views = Vec::with_capacity(steps.len());
        for ((step, planned), placed) in steps.into_iter().zip(planned).zip(placement.steps) {
            if let (Work::Machine { group, .. }, Some(placed)) = (&planned.work, &placed) {
                for (week, hours) in &placed.hours {
                    *loads.entry((kind, *group, *week)).or_insert(0) += hours;
                }
            }
            let impossible = placed.is_none() && !planned.done && planned.work != Work::Open;
            views.push(step_view(step, placed, impossible)?);
        }
        jobs.push(JobView {
            kind,
            id: job.id,
            number: job.number,
            customer: job.customer,
            subject: job.subject,
            delivery_date: job.delivery_date,
            ready: placement.ready.map(|day| day.to_string()),
            late: placement.late,
            steps_from: if views.is_empty() {
                Origin::Missing
            } else {
                origin
            },
            revision,
            steps: views,
        });
    }
    // What is due first comes first; without a delivery date last.
    jobs.sort_by(|a, b| {
        let key = |job: &JobView| (job.delivery_date.is_none(), job.delivery_date.clone());
        key(a).cmp(&key(b)).then_with(|| a.number.cmp(&b.number))
    });
    let load = |group: &Group, week: Date| {
        let capacity = groups
            .get(&group.id)?
            .between(week.max(today), week + time::Duration::days(6));
        let hours = |kind| loads.get(&(kind, group.id, week)).copied().unwrap_or(0);
        let (orders, quotations) = (hours(Kind::Order), hours(Kind::Quotation));
        let percent = |hours: i64| (capacity > 0).then(|| (hours * 100 + capacity / 2) / capacity);
        Some(Load {
            capacity: decimal(capacity).ok()?,
            orders: decimal(orders).ok()?,
            quotations: decimal(quotations).ok()?,
            percent: percent(orders),
            percent_with_quotations: percent(orders + quotations),
        })
    };
    let groups = (plant.groups.iter())
        .map(|group| {
            Some(GroupLoad {
                id: group.id,
                name: group.name.clone(),
                machines: group.machines,
                weeks: (mondays.iter())
                    .map(|week| load(group, *week))
                    .collect::<Option<_>>()?,
            })
        })
        .collect::<Option<_>>()?;
    Some(Workload {
        today: sold.today,
        weeks: (mondays.iter())
            .map(|week| Week {
                start: week.to_string(),
                number: week.iso_week(),
            })
            .collect(),
        groups,
        jobs,
        truncated: sold.truncated,
    })
}

fn step_view(step: Step, placed: Option<Placed>, impossible: bool) -> Option<StepView> {
    let mut view = StepView {
        step,
        from: None,
        to: None,
        weeks: BTreeMap::new(),
        impossible,
    };
    if let Some(placed) = placed {
        view.from = Some(placed.from.to_string());
        view.to = Some(placed.to.to_string());
        for (week, hours) in placed.hours {
            view.weeks.insert(week.to_string(), decimal(hours).ok()?);
        }
    }
    Some(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ORDER: Uuid = Uuid::from_u128(10);

    fn plant() -> Plant {
        serde_json::from_value(json!({"gap_days": 0, "groups": [
            {"id": Uuid::from_u128(1), "name": "Milling", "machines": 2, "services": ["SRV-MILL"],
             "hours": ["8", "8", "8", "8", "6", "0", "0"]},
            {"id": Uuid::from_u128(2), "name": "Turning", "machines": 1,
             "hours": ["7.5", "7.5", "7.5", "7.5", "0", "0", "0"]}]}))
        .unwrap()
    }

    fn job(id: Uuid, due: Option<&str>, work: serde_json::Value) -> serde_json::Value {
        json!({"id": id, "number": "SO-1", "customer": "Synthetic", "subject": null,
               "delivery_date": due, "work": work})
    }

    fn sold() -> Sold {
        let mill = json!({"id": Uuid::from_u128(21), "name": "Service A", "package": "Housing",
                          "sku": "SRV-MILL", "hours": "76"});
        let turn = json!({"id": Uuid::from_u128(22), "name": "turning", "package": null,
                          "sku": null, "hours": "15"});
        let draw = json!({"id": Uuid::from_u128(23), "name": "Drawing", "package": null,
                          "sku": null, "hours": "4"});
        serde_json::from_value(json!({
            "today": "2027-01-04", "truncated": false,
            "orders": [job(ORDER, Some("2027-01-29"), json!([draw, turn])),
                       job(Uuid::from_u128(11), None, json!([]))],
            "quotations": [job(Uuid::from_u128(12), None, json!([mill]))]}))
        .unwrap()
    }

    #[test]
    fn hours_of_the_calculation_fill_the_weeks_of_their_group() {
        let load = weigh(&plant(), sold(), HashMap::new(), 4).unwrap();
        assert_eq!((load.weeks[0].number, load.weeks.len()), (1, 4));
        let [milling, turning] = &load.groups[..] else {
            panic!("two groups")
        };
        // The quotation has no date, so its 76 hours start today on one machine: 38 a week.
        assert_eq!(milling.weeks[0].percent, Some(0));
        assert_eq!(milling.weeks[0].percent_with_quotations, Some(50));
        assert_eq!(milling.weeks[1].percent_with_quotations, Some(50));
        assert_eq!(milling.weeks[2].percent_with_quotations, Some(0));
        // Ready on Thursday the 28th, the last day the lathe works before delivery.
        assert_eq!(turning.weeks[3].percent, Some(50));
        let order = &load.jobs[0];
        assert_eq!(
            (order.ready.as_deref(), order.late),
            (Some("2027-01-28"), false)
        );
        assert_eq!(order.steps[0].group(), None);
        assert_eq!(order.steps[1].from.as_deref(), Some("2027-01-27"));
        assert_eq!(load.jobs[1].steps_from, Origin::Missing);
        assert_eq!(load.jobs[2].steps_from, Origin::Calculation);
        assert_eq!(load.jobs[2].steps[0].title(), "Service A · Housing");
    }

    #[test]
    fn the_packages_of_a_project_share_the_step_of_a_group() {
        let line = |id: u128, sku: &str, package: &str, hours: &str| {
            json!({"id": Uuid::from_u128(id), "name": sku, "package": package, "sku": sku,
                   "hours": hours})
        };
        let work = json!([
            line(1, "SRV-MILL", "Gripper", "32"),
            line(2, "Turning", "Gripper", "12"),
            line(3, "SRV-MILL", "Fence", "24.5"),
            line(4, "SRV-DRAW", "Gripper", "1"),
            line(5, "SRV-DRAW", "Fence", "1")
        ]);
        let job: Job = serde_json::from_value(job(ORDER, None, work)).unwrap();
        let steps = job.calculated(&plant());
        let told: Vec<_> = (steps.iter())
            .map(|step| {
                (
                    step.input.title.as_str(),
                    step.input.hours.unwrap().to_string(),
                )
            })
            .collect();
        let hours = |text: &str| text.to_owned();
        assert_eq!(
            told,
            [
                ("Milling", hours("56.5")),
                ("Turning · Gripper", hours("12")),
                ("SRV-DRAW · Gripper", hours("1")),
                ("SRV-DRAW · Fence", hours("1")),
            ]
        );
    }

    #[test]
    fn saved_steps_win_and_a_done_one_frees_its_hours() {
        let steps = json!([
            {"id": Uuid::from_u128(22), "title": "Turning", "group_id": Uuid::from_u128(2),
             "hours": "15", "done": {"at": "2027-01-04T08:00:00Z", "by": "someone"}},
            {"id": Uuid::from_u128(30), "title": "Hardening", "external_days": 5}]);
        let saved: SavedSteps = serde_json::from_value(json!({
            "_id": {"tenant_id": "t", "organization_id": "o", "order_id": ORDER}, "revision": 3,
            "steps": steps, "updated_at": "2027-01-04T08:00:00Z", "updated_by": "someone"}))
        .unwrap();
        let load = weigh(
            &plant(),
            sold(),
            HashMap::from([(ORDER.to_string(), saved)]),
            4,
        )
        .unwrap();
        assert_eq!(load.groups[1].weeks[3].percent, Some(0));
        let order = &load.jobs[0];
        assert_eq!((order.steps_from, order.revision), (Origin::Person, 3));
        assert!(order.steps[0].done() && order.steps[0].from.is_none());
        assert_eq!(order.steps[1].from.as_deref(), Some("2027-01-22"));
        assert_eq!(order.steps[1].to.as_deref(), Some("2027-01-28"));
    }

    #[test]
    fn groups_and_steps_are_checked() {
        let put = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut input = serde_json::to_value(plant()).unwrap();
            input["expected_revision"] = json!(0);
            change(&mut input);
            serde_json::from_value::<PutGroups>(input)
                .unwrap()
                .problem()
        };
        assert_eq!(put(&|_| ()), None);
        let changes: [&dyn Fn(&mut serde_json::Value); 7] = [
            &|own| own["groups"][0]["name"] = json!("turning"),
            &|own| own["groups"][0]["hours"][0] = json!("25"),
            &|own| own["groups"][0]["hours"][0] = json!("7.125"),
            &|own| own["groups"][0]["machines"] = json!(0),
            &|own| own["groups"][1]["services"] = json!(["SRV-MILL"]),
            &|own| {
                own["groups"][0]["exceptions"] =
                    json!([{"from": "2027-01-05", "through": "2027-01-04", "hours": "0"}]);
            },
            &|own| own["gap_days"] = json!(21),
        ];
        for change in changes {
            assert!(put(change).is_some());
        }
        let step = |fields: serde_json::Value| {
            let mut step = json!({"id": Uuid::from_u128(1), "title": "Milling"});
            step.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            serde_json::from_value::<StepInput>(step).unwrap().problem()
        };
        assert_eq!(step(json!({"hours": "0.25", "start": "2027-01-04"})), None);
        assert_eq!(step(json!({"external_days": 5})), None);
        for wrong in [
            json!({}),
            json!({"hours": "0"}),
            json!({"hours": "1", "external_days": 5}),
            json!({"external_days": 5, "group_id": Uuid::from_u128(1)}),
            json!({"hours": "1", "start": "4.1.2027"}),
        ] {
            assert!(step(wrong).is_some());
        }
    }
}
