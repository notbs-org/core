//! Where it gets tight: machine groups with their hours, the work of the open orders and the
//! quotations a customer may still accept, week by week.
//!
//! The steps of an order are the hours its calculation has, so nobody keeps work plans. They
//! are saved here only once a person changes them or reports one as done. What the assembly
//! orders finished needs no report: its hours are not open any more. The dates are worked out on
//! every read; delivery dates stay with Sales.
mod assembled;
mod holidays;
mod machines;
pub(crate) mod promise;
mod relief;
mod schedule;
mod shifts;
mod standstill;
mod trial;

use crate::{
    App,
    assembly::{self, Built, duplicate},
    bom::article::owner_scope,
    settings,
    structure::{self, Api, Reply, explosion},
};
use assembled::Progress;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri},
    routing::{get, post, put},
};
use futures_util::TryStreamExt;
use holidays::{Calendar, Holidays};
use mongodb::{
    Collection, Database,
    bson::{DateTime, doc},
};
use nabs_identity::{NamedScope, Scope};
use nabs_owner_http::{
    Method, Request as OwnerRequest,
    hyper_transport::{JsonResponseError, Peer, check_no_store_json_response},
};
use nabs_values::Decimal;
use schedule::{Capacity, Placed, Plan, Queued, Step as Planned, Waiting, Work, monday, place};
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use shifts::Shift;
use standstill::Standstill;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    time::Duration,
};
use time::{Date, format_description::well_known::Iso8601};
use trial::{Changes, Starts};
use uuid::Uuid;

pub(crate) const READ: &str = "manufacturing.workload.read";
/// Change the steps of an order, and report on them.
const WRITE: &str = "manufacturing.workload.write";
/// Only report: a step began or is done, a machine stands still.
const REPORT: &str = "manufacturing.workload.report";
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
/// Minutes to set a machine up, or for one piece, in hundredths: 1,000 hours.
const MAX_MINUTES: i64 = 6_000_000;
/// The least that is left of a step that began and is not reported as done.
const REST: i64 = 100;
const DAY: i64 = 2400;

pub(crate) fn routes() -> Router<App> {
    const STEPS: &str = "/v1/manufacturing/workload/orders/{id}/steps";
    Router::new()
        .route(
            "/v1/manufacturing/machine-groups",
            get(groups).put(save_groups),
        )
        .route(
            "/v1/manufacturing/machine-groups/{group}/standstills/{id}",
            put(standstill::put),
        )
        .route("/v1/manufacturing/holiday-calendars", get(holidays::list))
        .route("/v1/manufacturing/machine-reports", get(machines::list))
        .route("/v1/manufacturing/machine-reports/{id}", put(machines::put))
        .route("/v1/manufacturing/workload", get(workload))
        .route("/v1/manufacturing/workload:try", post(trial::post))
        .route(
            "/v1/manufacturing/workload/quotations/{id}",
            get(promise::get),
        )
        .route(STEPS, get(steps).put(save_steps))
        .route(&format!("{STEPS}/{{step}}/begun"), put(begin))
        .route(&format!("{STEPS}/{{step}}/done"), put(report))
        .layer(DefaultBodyLimit::max(BODY))
}

#[derive(Clone)]
pub(crate) struct Records {
    groups: Collection<SavedGroups>,
    steps: Collection<SavedSteps>,
    standstills: Collection<standstill::Saved>,
    reports: Collection<machines::Saved>,
}

impl Records {
    pub(crate) fn new(database: &Database) -> Self {
        Self {
            groups: database.collection("machine_groups"),
            steps: database.collection("order_steps"),
            standstills: database.collection("machine_standstills"),
            reports: database.collection("machine_reports"),
        }
    }

    pub(crate) async fn ensure_indexes(&self) -> mongodb::error::Result<()> {
        machines::ensure_indexes(&self.reports).await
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
#[serde(try_from = "GroupInput")]
struct Group {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    name: String,
    machines: u32,
    /// The machines by name, for a company whose machines report themselves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    units: Vec<machines::Unit>,
    /// Usable hours of one machine from Monday to Sunday; with shifts they follow from them.
    hours: [Decimal; 7],
    /// The shifts it works in, from Monday to Sunday.
    #[serde(skip_serializing_if = "Option::is_none")]
    shifts: Option<shifts::Week>,
    /// The services of the calculation whose hours belong here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    services: Vec<String>,
    /// Other hours for a while: 0 for maintenance or holidays, more for overtime.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    exceptions: Vec<Exception>,
}

/// A machine group as it is written: with its hours or its shifts. The shifts count.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupInput {
    id: Uuid,
    name: String,
    machines: u32,
    #[serde(default)]
    units: Vec<machines::Unit>,
    #[serde(default, deserialize_with = "some_week")]
    hours: Option<[Decimal; 7]>,
    #[serde(default)]
    shifts: Option<shifts::Week>,
    #[serde(default)]
    services: Vec<String>,
    #[serde(default)]
    exceptions: Vec<Exception>,
}

impl TryFrom<GroupInput> for Group {
    type Error = &'static str;

    fn try_from(own: GroupInput) -> Result<Self, Self::Error> {
        if own.hours.is_none() && own.shifts.is_none() {
            return Err("a machine group needs hours or shifts");
        }
        Ok(Self {
            id: own.id,
            name: own.name,
            machines: own.machines,
            units: own.units,
            hours: own.hours.unwrap_or([Decimal::ZERO; 7]),
            shifts: own.shifts,
            services: own.services,
            exceptions: own.exceptions,
        })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(try_from = "ExceptionInput")]
struct Exception {
    from: String,
    /// The last day it counts.
    through: String,
    /// Of one machine per day; with shifts they follow from them.
    hours: Decimal,
    /// The shifts on each of these days.
    #[serde(skip_serializing_if = "Option::is_none")]
    shifts: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExceptionInput {
    from: String,
    through: String,
    #[serde(default, deserialize_with = "some_number")]
    hours: Option<Decimal>,
    #[serde(default)]
    shifts: Option<Vec<String>>,
    #[serde(default)]
    reason: Option<String>,
}

impl TryFrom<ExceptionInput> for Exception {
    type Error = &'static str;

    fn try_from(own: ExceptionInput) -> Result<Self, Self::Error> {
        if own.hours.is_none() && own.shifts.is_none() {
            return Err("other hours need hours or shifts");
        }
        Ok(Self {
            from: own.from,
            through: own.through,
            hours: own.hours.unwrap_or(Decimal::ZERO),
            shifts: own.shifts,
            reason: own.reason,
        })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Plant {
    /// When people work, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    shifts: Vec<Shift>,
    #[serde(default)]
    groups: Vec<Group>,
    /// Working days between two steps: moving, waiting, checking.
    gap_days: u32,
    /// The days the whole company is closed.
    #[serde(default, skip_serializing_if = "Holidays::none")]
    holidays: Holidays,
}

impl Default for Plant {
    fn default() -> Self {
        Self {
            shifts: Vec::new(),
            groups: Vec::new(),
            gap_days: 2,
            holidays: Holidays::default(),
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
    /// Left out, they stay as they are: a program may not know them.
    shifts: Option<Vec<Shift>>,
    groups: Vec<Group>,
    gap_days: u32,
    /// The same for the days the company is closed.
    holidays: Option<Holidays>,
}

/// A number as people and programs write it: "2.50" is "2.5".
fn number<'de, D: Deserializer<'de>>(input: D) -> Result<Decimal, D::Error> {
    let text = String::deserialize(input)?;
    let short = match text.split_once('.') {
        Some((_, fraction)) if !fraction.is_empty() => {
            text.trim_end_matches('0').trim_end_matches('.')
        }
        _ => &text,
    };
    short.parse().map_err(D::Error::custom)
}

fn some_number<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Decimal>, D::Error> {
    number(input).map(Some)
}

fn some_week<'de, D: Deserializer<'de>>(input: D) -> Result<Option<[Decimal; 7]>, D::Error> {
    #[derive(Deserialize)]
    struct Number(#[serde(deserialize_with = "number")] Decimal);
    <[Number; 7]>::deserialize(input).map(|days| Some(days.map(|Number(hours)| hours)))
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

impl Exception {
    fn valid(&self) -> bool {
        let days = date(&self.from).zip(date(&self.through));
        days.is_some_and(|(from, through)| from <= through)
            && hundredths(&self.hours, DAY).is_some()
            && (self.reason.as_deref()).is_none_or(|reason| text(reason, 80))
    }
}

impl Group {
    fn problem(&self) -> Option<&'static str> {
        if self.id.is_nil() || !text(&self.name, 60) {
            return Some("A machine group needs a name of up to 60 characters");
        }
        if !(1..=99).contains(&self.machines) {
            return Some("A machine group has 1 to 99 machines");
        }
        if self.units.len() > self.machines as usize
            || !(self.units.iter()).all(|unit| !unit.id.is_nil() && text(&unit.name, 60))
        {
            return Some(
                "Up to as many machines as the group has have a name of up to 60 characters",
            );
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
        if self.exceptions.len() > MAX_EXCEPTIONS || !self.exceptions.iter().all(Exception::valid) {
            return Some("Other hours need a first and a last day and 0 to 24 hours");
        }
        None
    }

    fn capacity(
        &self,
        shifts: &[Shift],
        calendar: &Calendar,
        standing: &[Standstill],
        seen: &machines::Seen,
        today: Date,
    ) -> Option<Capacity> {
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
            standing: (standing.iter())
                .filter_map(|own| own.span(today))
                .collect(),
            stopped: seen.stopped(self, shifts, calendar, today),
            calendar: calendar.clone(),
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
        if let Some(problem) = self.holidays.as_ref().and_then(Holidays::problem) {
            return Some(problem);
        }
        if let Some(problem) = self.groups.iter().find_map(Group::problem) {
            return Some(problem);
        }
        let units: Vec<_> = self.groups.iter().flat_map(|group| &group.units).collect();
        let ids: HashSet<_> = units.iter().map(|unit| unit.id).collect();
        let names: HashSet<_> = units.iter().map(|unit| unit.name.to_lowercase()).collect();
        if ids.len() < units.len() || names.len() < units.len() {
            return Some("Two machines have the same name");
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
        let (shifts, holidays) = match (put.shifts, put.holidays) {
            (Some(shifts), Some(holidays)) => (shifts, holidays),
            (shifts, holidays) => {
                let known = match saved_groups(&app, scope).await? {
                    Some(saved) if saved.revision != put.expected_revision => {
                        return Err(changed());
                    }
                    saved => saved.map_or_else(Plant::default, |own| own.plant),
                };
                (
                    shifts.unwrap_or(known.shifts),
                    holidays.unwrap_or(known.holidays),
                )
            }
        };
        let mut plant = Plant {
            shifts,
            groups: put.groups,
            gap_days: put.gap_days,
            holidays,
        };
        plant.settle().map_err(invalid)?;
        let saved = SavedGroups {
            key: Company::new(scope),
            revision: put.expected_revision + 1,
            plant,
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
    /// Hours of work; absent for work outside and with a time per piece.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "some_number"
    )]
    hours: Option<Decimal>,
    /// Instead of the hours: minutes for one piece. The hours follow the quantity.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "some_number"
    )]
    piece_minutes: Option<Decimal>,
    /// Minutes to set the machine up, once for all pieces.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "some_number"
    )]
    setup_minutes: Option<Decimal>,
    /// Somebody else does it and it takes this many working days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    external_days: Option<u32>,
    /// A person set the day it starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start: Option<String>,
    /// It is finished with this assembly order; else with all that the order has.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "uuid::serde::hyphenated::option"
    )]
    assembly_order_id: Option<Uuid>,
    /// No assembly order finishes it, a person reports it: putting into service, say.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    by_hand: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Done {
    at: String,
    by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    by_name: Option<String>,
}

/// Somebody works on it, or it was sent away.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Begun {
    /// The day it began.
    day: String,
    by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    by_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Step {
    #[serde(flatten)]
    input: StepInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    begun: Option<Begun>,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutBegun {
    begun: bool,
    /// Today when absent.
    #[serde(default)]
    day: Option<String>,
}

#[derive(Serialize)]
struct StepsView {
    #[serde(with = "uuid::serde::hyphenated")]
    order_id: Uuid,
    revision: u32,
    steps: Vec<machines::SeenStep>,
}

impl StepInput {
    fn problem(&self) -> Option<&'static str> {
        if self.id.is_nil() || !text(&self.title, 120) {
            return Some("A step needs a name of up to 120 characters");
        }
        let valid = |amount: &Decimal, most| hundredths(amount, most).is_some_and(|own| own > 0);
        let work = match (&self.hours, &self.piece_minutes, self.external_days) {
            (Some(hours), None, None) => valid(hours, MAX_HOURS),
            (None, Some(minutes), None) => valid(minutes, MAX_MINUTES),
            (None, None, Some(days)) => (1..=250).contains(&days) && self.group_id.is_none(),
            _ => false,
        };
        if !work {
            return Some(
                "A step has more than 0 hours, more than 0 minutes per piece, or 1 to 250 working \
                 days outside",
            );
        }
        if (self.setup_minutes.as_ref()).is_some_and(|own| {
            self.piece_minutes.is_none() || hundredths(own, MAX_MINUTES).is_none()
        }) {
            return Some("Minutes to set up go with minutes per piece");
        }
        if self.by_hand && self.assembly_order_id.is_some() {
            return Some("A step is reported by a person or follows an assembly order, not both");
        }
        (self.start.as_deref().is_some_and(|day| date(day).is_none()))
            .then_some("The day a step starts must be a date")
    }

    /// How far the assembly is that finishes this step.
    fn progress(&self, whole: Option<Progress>, built: &[Built]) -> Option<Progress> {
        match self.assembly_order_id {
            _ if self.by_hand => None,
            None => whole,
            Some(id) => (built.iter().find(|own| own.id == id)).map(|own| Progress {
                finished: own.completed,
                total: own.quantity,
            }),
        }
    }

    /// The pieces it makes: those of its assembly order, else all of the order.
    fn pieces(&self, whole: u32, built: &[Built]) -> u32 {
        (built
            .iter()
            .find(|own| Some(own.id) == self.assembly_order_id))
        .map_or(whole, |own| own.quantity)
    }

    /// Setting up and all pieces, in hundredths of an hour, rounded up.
    fn effort(&self, pieces: u32) -> Option<i64> {
        let Some(minutes) = &self.piece_minutes else {
            return hundredths(self.hours.as_ref()?, MAX_HOURS);
        };
        let setup = self.setup_minutes.as_ref();
        let setup = setup.map_or(Some(0), |own| hundredths(own, MAX_MINUTES))?;
        let run = hundredths(minutes, MAX_MINUTES)? * i64::from(pieces);
        Some(((setup + run + 59) / 60).min(MAX_HOURS))
    }

    /// The part of it that open pieces need; the machine is set up once the first is finished.
    fn left(&self, effort: i64, built: Option<Progress>) -> i64 {
        match built {
            Some(built) if built.finished > 0 => {
                let run = Self {
                    setup_minutes: None,
                    ..self.clone()
                };
                let run = run.effort(built.total).unwrap_or(effort);
                built.left(if self.piece_minutes.is_some() {
                    run
                } else {
                    effort
                })
            }
            _ => effort,
        }
    }
}

impl Step {
    /// How it goes on, with the hours still to do. What began counts from that day: a machine
    /// has worked on it since, and work outside is away since.
    fn planned(
        &self,
        effort: Option<i64>,
        built: Option<Progress>,
        groups: &BTreeMap<Uuid, Capacity>,
        today: Date,
    ) -> Planned {
        let input = &self.input;
        let begun = self.begun.as_ref().and_then(|own| date(&own.day));
        let work = match (input.external_days, input.group_id) {
            (Some(days), _) => Work::External {
                days: i64::from(days),
            },
            (None, Some(group)) => match (groups.get(&group), effort) {
                (Some(capacity), Some(effort)) if effort > 0 => {
                    let hours = match (built, begun) {
                        // Finished pieces are a fact, the calendar is only a guess.
                        (Some(pieces), _) if pieces.finished > 0 => input.left(effort, built),
                        (_, Some(day)) => {
                            (effort - capacity.worked(day, today)).max(REST.min(effort))
                        }
                        _ => effort,
                    };
                    Work::Machine { group, hours }
                }
                _ => Work::Open,
            },
            (None, None) => Work::Open,
        };
        Planned {
            work,
            start: input.start.as_deref().and_then(date),
            begun,
            done: self.done.is_some() || built.is_some_and(Progress::complete),
        }
    }
}

/// One order as Sales has it: the hours of its calculation.
#[derive(Clone, Deserialize)]
struct Job {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    number: Option<String>,
    customer: Option<String>,
    subject: Option<String>,
    delivery_date: Option<String>,
    work: Vec<Hours>,
    #[serde(default)]
    goods: Vec<Goods>,
    /// The services of the order that are not done yet.
    #[serde(default)]
    services: Vec<String>,
}

/// A line of the order in whole pieces.
#[derive(Clone, Deserialize)]
struct Goods {
    #[serde(with = "uuid::serde::hyphenated")]
    line_id: Uuid,
    sku: String,
    ordered: u32,
    shipped: u32,
}

#[derive(Clone, Deserialize)]
struct Hours {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    name: String,
    package: Option<String>,
    sku: Option<String>,
    hours: Decimal,
}

#[derive(Clone, Deserialize)]
struct Sold {
    today: String,
    orders: Vec<Job>,
    quotations: Vec<Job>,
    truncated: bool,
}

impl Job {
    /// The steps as the calculation has them. A line belongs to the group that takes its
    /// service, else to the one it is named after. The lines of one group are one step. A service
    /// the customer ordered as such is not finished with the assembly.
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
            let by_hand = (hours.sku.as_ref()).is_some_and(|sku| self.services.contains(sku));
            let known = (steps.iter_mut()).find(|step| {
                own.is_some()
                    && step.input.group_id == own.map(|own| own.id)
                    && step.input.by_hand == by_hand
            });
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
                    piece_minutes: None,
                    setup_minutes: None,
                    external_days: None,
                    start: None,
                    assembly_order_id: None,
                    by_hand,
                },
                begun: None,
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

/// Who changes the steps may report on them, too.
fn reporter(app: &App, headers: &HeaderMap) -> Reply<NamedScope> {
    structure::require_named(app, headers, REPORT)
        .or_else(|_| structure::require_named(app, headers, WRITE))
}

/// The steps of an order with their revision: the saved ones, else those of the calculation.
async fn steps_of(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    order: Uuid,
) -> Reply<(u32, Vec<Step>)> {
    if let Some(saved) = saved_steps(app, scope, order).await? {
        return Ok((saved.revision, saved.steps));
    }
    let job = open_order(headers, scope, order).await?;
    let plant = (saved_groups(app, scope).await?).map_or_else(Plant::default, |own| own.plant);
    Ok((0, job.calculated(&plant)))
}

async fn steps(
    State(app): State<App>,
    Path(order): Path<Uuid>,
    headers: HeaderMap,
) -> Reply<Json<StepsView>> {
    let scope = structure::require(&app, &headers, READ)?;
    structure::within(async {
        let (revision, steps) = steps_of(&app, &headers, scope, order).await?;
        steps_view(&app, scope, order, revision, steps).await
    })
    .await
}

async fn steps_view(
    app: &App,
    scope: Scope,
    order: Uuid,
    revision: u32,
    steps: Vec<Step>,
) -> Reply<Json<StepsView>> {
    let seen = machines::read(app, scope, &[order.to_string()]).await?;
    let steps = steps.into_iter().map(|step| machines::SeenStep {
        machine: seen.spent(order, step.input.id),
        step,
    });
    Ok(Json(StepsView {
        order_id: order,
        revision,
        steps: steps.collect(),
    }))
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
        let named: HashSet<Uuid> = (put.steps.iter())
            .filter_map(|step| step.assembly_order_id)
            .collect();
        if !named.is_empty() {
            let built = assembly::built(&app, by.scope, &[order.to_string()]).await?;
            if !named.iter().all(|id| built.iter().any(|own| own.id == *id)) {
                return Err(invalid("The order has no such assembly order"));
            }
        }
        // A step stays begun or done when its text or hours change.
        let mut known: HashMap<Uuid, Step> = (known.into_iter())
            .flat_map(|saved| saved.steps)
            .map(|step| (step.input.id, step))
            .collect();
        let steps = put.steps.into_iter().map(|input| {
            let (begun, done) =
                (known.remove(&input.id)).map_or((None, None), |step| (step.begun, step.done));
            Step { input, begun, done }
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
    steps_view(app, by.scope, order, saved.revision, saved.steps).await
}

/// Changes a step that is reported. The first report saves the steps the calculation has;
/// `change` says whether there is anything to save.
async fn change_step(
    app: &App,
    headers: &HeaderMap,
    by: &nabs_identity::NamedScope,
    (order, step): (Uuid, Uuid),
    change: impl FnOnce(&mut Step) -> Reply<bool>,
) -> Reply<Json<StepsView>> {
    let (revision, mut steps) = steps_of(app, headers, by.scope, order).await?;
    let found = (steps.iter_mut())
        .find(|own| own.input.id == step)
        .ok_or_else(|| Api::not_found("The order has no such step"))?;
    if change(found)? {
        return store_steps(app, by, order, revision, steps).await;
    }
    steps_view(app, by.scope, order, revision, steps).await
}

/// Reports a step as done, or takes that back.
async fn report(
    State(app): State<App>,
    Path(step): Path<(Uuid, Uuid)>,
    request: Request,
) -> Reply<Json<StepsView>> {
    let by = reporter(&app, request.headers())?;
    let headers = request.headers().clone();
    let put: PutDone = structure::body(request).await?;
    structure::within(change_step(&app, &headers, &by, step, |step| {
        if step.done.is_some() == put.done {
            return Ok(false);
        }
        step.done = if put.done {
            Some(Done {
                at: now()?,
                by: by.scope.actor.to_string(),
                by_name: by.actor_name.clone(),
            })
        } else {
            None
        };
        Ok(true)
    }))
    .await
}

/// Reports that a step began or was sent away, today or on an earlier day, or takes that back.
async fn begin(
    State(app): State<App>,
    Path(step): Path<(Uuid, Uuid)>,
    request: Request,
) -> Reply<Json<StepsView>> {
    let by = reporter(&app, request.headers())?;
    let headers = request.headers().clone();
    let put: PutBegun = structure::body(request).await?;
    let today = nabs_company_day::today();
    if (put.day.as_deref()).is_some_and(|day| !put.begun || date(day).is_none_or(|day| day > today))
    {
        return Err(invalid("A step began today or on an earlier day"));
    }
    structure::within(change_step(&app, &headers, &by, step, |step| {
        let known = step.begun.as_ref();
        let same = match &put.day {
            Some(day) => known.is_some_and(|own| own.day == *day),
            None => known.is_some() == put.begun,
        };
        if same {
            return Ok(false);
        }
        step.begun = put.begun.then(|| Begun {
            day: put.day.clone().unwrap_or_else(|| today.to_string()),
            by: by.scope.actor.to_string(),
            by_name: by.actor_name.clone(),
        });
        Ok(true)
    }))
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
    /// There are none yet, but there is something to assemble.
    Missing,
    /// There are none, and nothing says that any are needed.
    None,
}

#[derive(Serialize)]
pub(crate) struct Workload {
    pub(crate) today: String,
    pub(crate) weeks: Vec<Week>,
    /// The shifts of the company.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    shifts: Vec<Shift>,
    pub(crate) groups: Vec<GroupLoad>,
    pub(crate) jobs: Vec<JobView>,
    /// There are more open orders or quotations than were counted.
    pub(crate) truncated: bool,
    /// What would help the orders that wait too long, the best first; not in a trial.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) relief: Vec<relief::Relief>,
}

#[derive(Serialize)]
pub(crate) struct Week {
    /// Its Monday.
    pub(crate) start: String,
    pub(crate) number: u8,
    /// The days of it on which the company is closed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) holidays: Vec<holidays::Free>,
}

impl Week {
    /// "2027-01-06 Heilige Drei Könige", for the assistant.
    pub(crate) fn closed(&self) -> Option<String> {
        let days: Vec<_> = (self.holidays.iter())
            .map(|own| format!("{} {}", own.day, own.name))
            .collect();
        (!days.is_empty()).then(|| days.join(", "))
    }
}

#[derive(Serialize)]
pub(crate) struct GroupLoad {
    #[serde(with = "uuid::serde::hyphenated")]
    pub(crate) id: Uuid,
    pub(crate) name: String,
    pub(crate) machines: u32,
    /// The shifts it works in, from Monday to Sunday.
    #[serde(skip_serializing_if = "Option::is_none")]
    shifts: Option<shifts::Week>,
    /// The same in words.
    #[serde(skip)]
    pub(crate) works: Option<String>,
    /// Machines that stand still now; their hours are missing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    standstills: Vec<Standstill>,
    /// The machines by name, and what they do now.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    units: Vec<machines::UnitView>,
    /// The machines that report that they stand still, in words.
    #[serde(skip)]
    stopped: Vec<String>,
    /// One per week; the first counts from today on.
    pub(crate) weeks: Vec<Load>,
}

impl GroupLoad {
    /// "1 of 2 since 2027-01-04, probably until 2027-01-06: Spindle"
    pub(crate) fn standing(&self) -> Option<String> {
        let told: Vec<_> = (self.standstills.iter())
            .map(|own| own.told(self.machines))
            .chain(self.stopped.iter().cloned())
            .collect();
        (!told.is_empty()).then(|| told.join("; "))
    }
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
    /// The day the last step ends, behind the orders that are due earlier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ready: Option<String>,
    /// It is ready on the delivery date or later.
    pub(crate) late: bool,
    /// The working days it may still slip before it is too late. Known for what stands in the
    /// queue and has a delivery date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) spare_days: Option<u32>,
    /// The machine group where it waits so long for the orders in front that it is too late.
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "uuid::serde::hyphenated::option"
    )]
    pub(crate) waits_at: Option<Uuid>,
    /// Some of its work falls in a week over 100 percent, partly with orders whose steps nobody
    /// saved, so `ready` is the earliest day.
    pub(crate) full_week: bool,
    pub(crate) steps_from: Origin,
    /// Of the saved steps; 0 while they come from the calculation.
    pub(crate) revision: u32,
    pub(crate) steps: Vec<StepView>,
    /// The pieces a step makes that names no assembly order.
    #[serde(skip_serializing_if = "no_pieces")]
    pub(crate) pieces: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    assembly_orders: Vec<AssemblyView>,
}

/// An assembly order that a step can follow.
#[derive(Serialize)]
struct AssemblyView {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    number: String,
    article: String,
    quantity: u32,
    completed: u32,
}

impl From<Built> for AssemblyView {
    fn from(built: Built) -> Self {
        Self {
            id: built.id,
            number: built.number,
            article: built.article_name,
            quantity: built.quantity,
            completed: built.completed,
        }
    }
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
    /// The pieces that say how much of it is finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    built: Option<Progress>,
    /// Setting up and all pieces, for a step with a time per piece.
    #[serde(skip_serializing_if = "Option::is_none")]
    total_hours: Option<Decimal>,
    /// The hours still to do, once it began or some pieces are finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    open_hours: Option<Decimal>,
    /// The time of the machines on it, once one reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    machine: Option<machines::Spent>,
}

impl StepView {
    pub(crate) fn title(&self) -> &str {
        &self.step.input.title
    }

    pub(crate) fn group(&self) -> Option<Uuid> {
        self.step.input.group_id
    }

    pub(crate) fn hours(&self) -> Option<&Decimal> {
        let whole = (self.step.input.hours.as_ref()).or(self.total_hours.as_ref());
        self.open_hours.as_ref().or(whole)
    }

    pub(crate) fn external_days(&self) -> Option<u32> {
        self.step.input.external_days
    }

    /// The day it began or was sent away.
    pub(crate) fn begun(&self) -> Option<&str> {
        self.step.begun.as_ref().map(|own| own.day.as_str())
    }

    pub(crate) fn done(&self) -> bool {
        self.step.done.is_some() || self.built.is_some_and(Progress::complete)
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
    read_with(app, headers, scope, asked, Changes::default()).await
}

/// The workload as it would be with these changes.
async fn read_with(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    asked: Asked,
    changes: Changes,
) -> Reply<Workload> {
    let weeks = asked.weeks.unwrap_or(WEEKS);
    if !(1..=MAX_WEEKS).contains(&weeks) {
        return Err(Api::new(
            StatusCode::BAD_REQUEST,
            "invalid_query",
            "Between 1 and 52 weeks",
        ));
    }
    let trial = !changes.starts.is_empty() || !changes.hours.is_empty();
    let known = known(app, headers, scope, asked.quotation, changes).await?;
    let weigh = |plant: &Plant| known.weigh(plant, weeks);
    let mut load = weigh(&known.plant).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    if !trial {
        load.relief = relief::find(&known.plant, &load, weigh);
    }
    Ok(load)
}

/// All that the workload is worked out from.
struct Known {
    plant: Plant,
    sold: Sold,
    saved: HashMap<String, SavedSteps>,
    facts: Facts,
}

impl Known {
    fn weigh(&self, plant: &Plant, weeks: u32) -> Option<Workload> {
        let (sold, saved) = (self.sold.clone(), self.saved.clone());
        weigh(plant, sold, saved, self.facts.clone(), weeks)
    }
}

async fn known(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    quotation: Option<Uuid>,
    changes: Changes,
) -> Reply<Known> {
    let bearer = structure::bearer(headers)?;
    structure::within(async {
        let plant = (saved_groups(app, scope).await?).map_or_else(Plant::default, |own| own.plant);
        let plant = changes.plant(plant)?;
        let sold = sold(&bearer, scope, quotation).await?;
        let ids: Vec<String> = sold.orders.iter().map(|job| job.id.to_string()).collect();
        let company = Company::new(scope);
        let saved: Vec<SavedSteps> = app
            .workload
            .steps
            .find(doc! {"_id.tenant_id": company.tenant_id, "_id.organization_id": company.organization_id,
                "_id.order_id": {"$in": &ids}})
            .await?
            .try_collect()
            .await?;
        let saved: HashMap<_, _> = (saved.into_iter())
            .map(|own| (own.key.order_id.clone(), own))
            .collect();
        let today = date(&sold.today).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        // What stood still counts from the day the first step began that is still open.
        let since = (saved.values().flat_map(|own: &SavedSteps| &own.steps))
            .filter(|step| step.done.is_none())
            .filter_map(|step| date(&step.begun.as_ref()?.day))
            .min();
        let mut facts = Facts {
            standstills: standstill::read(app, scope, today).await?,
            starts: changes.starts,
            seen: machines::read(app, scope, &ids).await?,
            ..Facts::default()
        };
        facts.seen.stood = machines::stood(app, scope, since.unwrap_or(today)).await?;
        for own in assembly::built(app, scope, &ids).await? {
            facts
                .built
                .entry(own.sales_order_id.clone())
                .or_default()
                .push(own);
        }
        let skus: BTreeSet<&String> = (sold.orders.iter().flat_map(|job| &job.goods))
            .map(|goods| &goods.sku)
            .collect();
        if !skus.is_empty() && settings::assembly(app, scope).await? {
            let skus: Vec<String> = skus.into_iter().cloned().collect();
            facts.buildable = explosion::assemblable(app, scope, &skus, &sold.today)
                .await?
                .into_iter()
                .filter(|(_, revisions)| !revisions.is_empty())
                .map(|(sku, _)| sku)
                .collect();
        }
        Ok(Known {
            plant,
            sold,
            saved,
            facts,
        })
    })
    .await
}

/// What Manufacturing knows about the assembly of the open orders.
#[derive(Clone, Default)]
struct Facts {
    /// By Sales order.
    built: HashMap<String, Vec<Built>>,
    /// The articles with a released bill of materials.
    buildable: HashSet<String>,
    /// By machine group.
    standstills: HashMap<String, Vec<Standstill>>,
    /// The steps that somebody tries on another day.
    starts: Starts,
    /// What the machines reported.
    seen: machines::Seen,
}

/// Places every job and adds its hours to the weeks.
fn weigh(
    plant: &Plant,
    sold: Sold,
    mut saved: HashMap<String, SavedSteps>,
    mut facts: Facts,
    weeks: u32,
) -> Option<Workload> {
    let today = date(&sold.today)?;
    let mondays: Vec<Date> = (0..weeks)
        .map(|week| monday(today) + time::Duration::weeks(i64::from(week)))
        .collect();
    let calendar = plant.holidays.calendar(today);
    let groups = (plant.groups.iter())
        .map(|group| {
            let standing = facts.standstills.get(&group.id.to_string());
            let standing = standing.map_or(&[][..], Vec::as_slice);
            Some((
                group.id,
                group.capacity(&plant.shifts, &calendar, standing, &facts.seen, today)?,
            ))
        })
        .collect::<Option<BTreeMap<_, _>>>()?;
    let plan = Plan { groups, calendar };
    let mut loads: HashMap<(Kind, Uuid, Date), i64> = HashMap::new();
    let mut jobs = Vec::new();
    // The hours of each job by machine group and week.
    let mut taken = Vec::new();
    // What each job still has to do, for the queue.
    let mut plans = Vec::new();
    // The hours of the orders whose steps nobody saved; they are not in the queue.
    let mut unsure: HashMap<(Uuid, Date), i64> = HashMap::new();
    let sold_jobs = (sold.orders.into_iter().map(|job| (Kind::Order, job))).chain(
        sold.quotations
            .into_iter()
            .map(|job| (Kind::Quotation, job)),
    );
    for (kind, job) in sold_jobs {
        let own = (kind == Kind::Order)
            .then(|| saved.remove(&job.id.to_string()))
            .flatten();
        let (revision, mut origin, mut steps) = match own {
            Some(own) => (own.revision, Origin::Person, own.steps),
            None => (0, Origin::Calculation, job.calculated(plant)),
        };
        for step in &mut steps {
            if let Some(start) = facts.starts.get(&(job.id, step.input.id)) {
                step.input.start.clone_from(start);
                // Taking it over saves the steps; a quotation counts as if it was won.
                origin = Origin::Person;
            }
        }
        let counts = if origin == Origin::Person {
            Kind::Order
        } else {
            kind
        };
        let built = facts.built.remove(&job.id.to_string()).unwrap_or_default();
        let lines = assembled::lines(&job, &built, &facts.buildable);
        let whole = assembled::whole(&lines);
        let pieces = assembled::pieces(&lines, &job.goods);
        let efforts: Vec<Option<i64>> = (steps.iter())
            .map(|step| step.input.effort(step.input.pieces(pieces, &built)))
            .collect();
        let progress: Vec<Option<Progress>> = (steps.iter())
            .map(|step| step.input.progress(whole, &built))
            .collect();
        let planned: Vec<Planned> = (steps.iter().zip(&efforts).zip(&progress))
            .map(|((step, effort), built)| step.planned(*effort, *built, &plan.groups, today))
            .collect();
        let due = job.delivery_date.as_deref().and_then(date);
        let placement = place(&plan, &planned, due, today, i64::from(plant.gap_days));
        let mut views = Vec::with_capacity(steps.len());
        let mut own = HashMap::new();
        let steps = steps.into_iter().zip(progress).zip(efforts);
        for ((step, planned), placed) in steps.zip(&planned).zip(placement.steps) {
            let ((step, built), effort) = step;
            if let (Work::Machine { group, .. }, Some(placed)) = (&planned.work, &placed) {
                for (week, hours) in &placed.hours {
                    if kind == Kind::Order && origin == Origin::Calculation {
                        *unsure.entry((*group, *week)).or_insert(0) += hours;
                    }
                    *loads.entry((counts, *group, *week)).or_insert(0) += hours;
                    *own.entry((*group, *week)).or_insert(0) += hours;
                }
            }
            let impossible = placed.is_none() && !planned.done && planned.work != Work::Open;
            let open = match planned.work {
                Work::Machine { hours, .. } if !planned.done => Some(hours),
                _ => None,
            };
            let machine = facts.seen.spent(job.id, step.input.id);
            let view = step_view(step, built, (effort, open), placed);
            views.push(StepView {
                impossible,
                machine,
                ..view?
            });
        }
        taken.push(own);
        plans.push((planned, due));
        jobs.push(JobView {
            kind,
            id: job.id,
            number: job.number,
            customer: job.customer,
            subject: job.subject,
            delivery_date: job.delivery_date,
            ready: placement.ready.map(|day| day.to_string()),
            late: placement.late,
            spare_days: None,
            waits_at: None,
            full_week: false,
            steps_from: if !views.is_empty() {
                origin
            } else if kind == Kind::Order && lines.iter().all(|line| line.complete()) {
                Origin::None
            } else {
                Origin::Missing
            },
            revision,
            steps: views,
            pieces,
            assembly_orders: built.into_iter().map(AssemblyView::from).collect(),
        });
    }
    let queued = line_up(&plan, &jobs, &plans, today);
    for ((job, own), (_, due)) in jobs.iter_mut().zip(&queued).zip(&plans) {
        let Some(own) = own else { continue };
        let ready = own.ready.to_string();
        if (job.ready.as_ref()).is_some_and(|alone| *alone < ready) {
            job.waits_at = own.waits_at;
            job.late = due.is_some_and(|due| own.ready >= due);
            job.ready = Some(ready);
        }
        if job.kind == Kind::Order && !job.late {
            job.spare_days = due.map(|due| plan.calendar.working_days_between(own.ready, due));
        }
    }
    let capacity = |group: &Uuid, week: Date| {
        (plan.groups.get(group))
            .map(|own| own.between(week.max(today), week + time::Duration::days(6)))
    };
    let hours = |kind, group, week| loads.get(&(kind, group, week)).copied().unwrap_or(0);
    let load = |group: &Group, week: Date| {
        let capacity = capacity(&group.id, week)?;
        let orders = hours(Kind::Order, group.id, week);
        let quotations = hours(Kind::Quotation, group.id, week);
        Some(Load {
            capacity: decimal(capacity).ok()?,
            orders: decimal(orders).ok()?,
            quotations: decimal(quotations).ok()?,
            percent: percent(orders, capacity),
            percent_with_quotations: percent(orders + quotations, capacity),
        })
    };
    for ((job, own), queued) in jobs.iter_mut().zip(taken).zip(queued) {
        // A quotation counts by itself on top of the orders; the others may never come.
        job.full_week = own.into_iter().any(|((group, week), own)| {
            // The queue knows whom a full week delays, as far as the steps are known.
            if queued.is_some() && !unsure.contains_key(&(group, week)) {
                return false;
            }
            let more = if in_queue(job) || job.kind == Kind::Order {
                0
            } else {
                own
            };
            capacity(&group, week)
                .and_then(|most| percent(hours(Kind::Order, group, week) + more, most))
                .is_some_and(|percent| percent > 100)
        });
    }
    // What is due first comes first; without a delivery date last.
    jobs.sort_by(|a, b| {
        let key = |job: &JobView| (job.delivery_date.is_none(), job.delivery_date.clone());
        key(a).cmp(&key(b)).then_with(|| a.number.cmp(&b.number))
    });
    let groups = (plant.groups.iter())
        .map(|group| {
            Some(GroupLoad {
                id: group.id,
                name: group.name.clone(),
                machines: group.machines,
                shifts: group.shifts.clone(),
                works: (group.shifts.as_ref()).map(|week| shifts::told(&plant.shifts, week)),
                units: facts.seen.units(group),
                stopped: facts.seen.standing(group),
                standstills: (facts.standstills.remove(&group.id.to_string()))
                    .unwrap_or_default()
                    .into_iter()
                    .filter(Standstill::open)
                    .collect(),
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
                holidays: (plan.calendar).between(*week, *week + time::Duration::days(6)),
            })
            .collect(),
        shifts: plant.shifts.clone(),
        groups,
        jobs,
        truncated: sold.truncated,
        relief: Vec::new(),
    })
}

/// A person saved the steps, or tries them out.
fn in_queue(job: &JobView) -> bool {
    job.steps_from == Origin::Person
}

/// The day each job is ready behind the others: the orders whose steps a person saved, and the
/// quotations after them. The calculation of any other order is only a guess at its steps.
fn line_up(
    plan: &Plan,
    jobs: &[JobView],
    plans: &[(Vec<Planned>, Option<Date>)],
    today: Date,
) -> Vec<Option<Queued>> {
    let pick = |wanted: &dyn Fn(&JobView) -> bool| -> (Vec<usize>, Vec<Waiting<'_>>) {
        (jobs.iter().zip(plans).enumerate())
            .filter(|(_, (job, _))| wanted(job))
            .map(|(index, (_, (steps, due)))| (index, Waiting { steps, due: *due }))
            .unzip()
    };
    let (orders, waiting) = pick(&in_queue);
    let (quotations, offered) = pick(&|job| job.kind == Kind::Quotation && !in_queue(job));
    let (waiting, offered) = schedule::queue(plan, &waiting, &offered, today);
    let mut queued = vec![None; jobs.len()];
    let found = (orders.into_iter().zip(waiting)).chain(quotations.into_iter().zip(offered));
    for (index, own) in found {
        queued[index] = own;
    }
    queued
}

#[allow(clippy::trivially_copy_pass_by_ref)] // Serde asks this way.
fn no_pieces(pieces: &u32) -> bool {
    *pieces == 0
}

/// Rounded; absent without capacity.
fn percent(hours: i64, capacity: i64) -> Option<i64> {
    (capacity > 0).then(|| (hours * 100 + capacity / 2) / capacity)
}

fn step_view(
    step: Step,
    built: Option<Progress>,
    (effort, open): (Option<i64>, Option<i64>),
    placed: Option<Placed>,
) -> Option<StepView> {
    let per_piece = step.input.piece_minutes.is_some();
    let total = effort.filter(|_| per_piece);
    // Without a machine group nobody counts the days, but finished pieces still count.
    let open = open.or_else(|| {
        let built = built.filter(|built| !built.complete())?;
        Some(step.input.left(effort?, Some(built)))
    });
    let open = open.filter(|open| effort.is_some_and(|effort| *open < effort));
    let hours = |own: Option<i64>| own.and_then(|own| decimal(own).ok());
    let mut view = StepView {
        step,
        from: None,
        to: None,
        weeks: BTreeMap::new(),
        impossible: false,
        built,
        total_hours: hours(total),
        open_hours: hours(open),
        machine: None,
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
             "hours": ["7.50", "7.5", "7.5", "7.5", "0", "0.0", "0"]}]}))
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
        let load = weigh(&plant(), sold(), HashMap::new(), Facts::default(), 4).unwrap();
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
        assert_eq!(load.jobs[1].steps_from, Origin::None);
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
            Facts::default(),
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

    /// The order of 60 turning hours for four machines, and what is known about them.
    fn assembling(completed: u32, second: Option<u32>) -> Workload {
        let line = |id: u128, ordered: u32| {
            json!({"line_id": Uuid::from_u128(id), "sku": format!("M-{id}"),
                   "ordered": ordered, "shipped": 0})
        };
        let turn = json!({"id": Uuid::from_u128(22), "name": "Turning", "package": null,
                          "sku": null, "hours": "60"});
        let start = json!({"id": Uuid::from_u128(23), "name": "Milling", "package": null,
                           "sku": "SRV-MILL", "hours": "8"});
        let mut order = job(ORDER, Some("2027-01-11"), json!([turn, start]));
        let mut goods = vec![line(40, 4)];
        goods.extend(second.map(|_| line(41, 1)));
        order["goods"] = json!(goods);
        order["services"] = json!(["SRV-MILL"]);
        let mut waiting = job(Uuid::from_u128(11), None, json!([]));
        waiting["goods"] = json!([line(42, 1)]);
        let other = json!({"id": Uuid::from_u128(24), "name": "Turning", "package": null,
                           "sku": null, "hours": "20"});
        let other = job(Uuid::from_u128(12), None, json!([other]));
        let sold = json!({"today": "2027-01-04", "truncated": false, "quotations": [],
                          "orders": [order, waiting, other]});
        let own = |line: u128, quantity, completed| Built {
            id: Uuid::from_u128(line + 100),
            number: format!("AO-{line}"),
            sales_order_id: ORDER.to_string(),
            line_id: Uuid::from_u128(line),
            article_name: "Machine".into(),
            quantity,
            completed,
        };
        let mut built = vec![own(40, 4, completed)];
        built.extend(second.map(|completed| own(41, 1, completed)));
        let facts = Facts {
            built: HashMap::from([(ORDER.to_string(), built)]),
            buildable: HashSet::from(["M-42".into()]),
            ..Facts::default()
        };
        let sold = serde_json::from_value(sold).unwrap();
        weigh(&plant(), sold, HashMap::new(), facts, 4).unwrap()
    }

    #[test]
    fn the_open_hours_follow_the_finished_pieces() {
        let load = assembling(0, None);
        // Two weeks of 30 hours do not fit before the delivery.
        assert!(load.jobs[0].late);
        let load = assembling(3, None);
        let order = &load.jobs[0];
        let turning = &order.steps[0];
        assert_eq!(turning.hours().unwrap().to_string(), "15");
        assert!(!order.late && !turning.done());
        // With the 20 hours of the other order the week is over 100 percent, for both.
        assert_eq!(load.groups[1].weeks[0].percent, Some(117));
        assert!(order.full_week && load.jobs[2].full_week && !load.jobs[1].full_week);
        // All pieces are finished; only the service the customer ordered is left.
        let load = assembling(4, None);
        let order = &load.jobs[0];
        assert!(order.steps[0].done() && order.steps[0].from.is_none());
        assert!(!order.steps[1].done() && order.steps[1].step.input.by_hand);
        assert_eq!(load.groups[1].weeks[0].percent, Some(67));
        assert!(!load.jobs[2].full_week);
        // Two articles: the hours stay open until both are finished.
        let open = |second| assembling(4, Some(second)).jobs[0].steps[0].done();
        assert!(!open(0) && open(1));
        // Something with a bill of materials waits for its hours.
        assert_eq!(load.jobs[1].steps_from, Origin::Missing);
    }

    #[test]
    fn an_order_waits_for_those_that_are_due_first() {
        // Three orders of 15 hours for the one lathe, which has 30 a week.
        let turning = |id: u128| {
            json!({"id": Uuid::from_u128(id), "title": "Turning", "group_id": Uuid::from_u128(2),
                   "hours": "15"})
        };
        let orders: Vec<_> = [(1, "2027-01-08"), (2, "2027-01-07"), (3, "2027-01-11")]
            .map(|(id, due)| job(Uuid::from_u128(id), Some(due), json!([])))
            .into();
        let mut offered = job(Uuid::from_u128(4), Some("2027-01-08"), json!([]));
        offered["work"] = json!([{"id": Uuid::from_u128(40), "name": "Turning", "package": null,
                                  "sku": null, "hours": "7.5"}]);
        let weigh = |standing: Vec<Standstill>, plant: &Plant| {
            let saved = (1..=3).map(|id| {
                let order = Uuid::from_u128(id).to_string();
                let saved = json!({"_id": {"tenant_id": "t", "organization_id": "o",
                    "order_id": order}, "revision": 1, "steps": [turning(id)],
                    "updated_at": "", "updated_by": ""});
                (order, serde_json::from_value(saved).unwrap())
            });
            let sold = json!({"today": "2027-01-04", "truncated": false, "orders": orders,
                              "quotations": [offered]});
            let facts = Facts {
                standstills: HashMap::from([(Uuid::from_u128(2).to_string(), standing)]),
                ..Facts::default()
            };
            let sold = serde_json::from_value(sold).unwrap();
            let mut load = weigh(plant, sold, saved.collect(), facts, 4).unwrap();
            load.jobs.sort_by_key(|job| job.id);
            load
        };
        let told = |load: &Workload| -> Vec<_> {
            (load.jobs.iter())
                .map(|job| (job.ready.clone().unwrap(), job.late, job.waits_at.is_some()))
                .collect()
        };
        let load = weigh(Vec::new(), &plant());
        assert_eq!(
            told(&load),
            [
                ("2027-01-07".into(), false, false),
                ("2027-01-06".into(), false, false),
                // The lathe is taken until Thursday and closed from Friday on.
                ("2027-01-12".into(), true, true),
                // The quotation moves nobody.
                ("2027-01-13".into(), true, true),
            ]
        );
        // The queue says whom the full week delays.
        assert!(load.groups[1].weeks[0].percent > Some(100));
        assert!(load.jobs.iter().all(|job| !job.full_week));
        // A Saturday is not enough for the third order; one week with a second shift is.
        let ways = |plant: &Plant| {
            let now = weigh(Vec::new(), plant);
            serde_json::to_value(relief::find(plant, &now, |own| {
                Some(weigh(Vec::new(), own))
            }))
            .unwrap()
        };
        assert_eq!(
            ways(&plant()),
            json!([{"group_id": Uuid::from_u128(2), "way": "second_shift", "fewer_late": 1,
                    "hours": [{"from": "2027-01-04", "through": "2027-01-08", "hours": "15"}]}])
        );
        let mut now = weigh(Vec::new(), &plant());
        now.relief = relief::find(&plant(), &now, |own| Some(weigh(Vec::new(), own)));
        assert!(now.relief[0].told(&now).unwrap().starts_with(
            "A second shift at Turning from 2027-01-04 through 2027-01-08 (15 hours a day per \
             machine) would leave 1 fewer orders too late."
        ));
        // A company with shifts is offered its own one.
        let mut shifts = plant();
        let [early, late] = [21, 22].map(|own| Uuid::from_u128(own).to_string());
        shifts.shifts = serde_json::from_value(json!([
            {"id": early, "name": "Early", "from": "06:00", "to": "13:30"},
            {"id": late, "name": "Late", "from": "13:30", "to": "21:00"},
        ]))
        .unwrap();
        let week = std::array::from_fn(|day| {
            let works = shifts.groups[1].hours[day].units() > 0;
            works.then(|| early.clone()).into_iter().collect()
        });
        shifts.groups[1].shifts = Some(week);
        shifts.settle().unwrap();
        assert_eq!(
            ways(&shifts),
            json!([{"group_id": Uuid::from_u128(2), "way": "second_shift", "shift": "Late",
                    "fewer_late": 1, "hours": [{"from": "2027-01-04", "through": "2027-01-08",
                                                "hours": "15", "shifts": [early, late]}]}])
        );
        // Hours that a person set for the week stay, and then nothing helps.
        let mut closed = plant();
        closed.groups[1].exceptions = serde_json::from_value(
            json!([{"from": "2027-01-08", "through": "2027-01-09", "hours": "0"}]),
        )
        .unwrap();
        assert_eq!(ways(&closed), json!([]));
        // The lathe stands until Wednesday: nobody in the first week is done in time.
        let standing = json!({"id": Uuid::from_u128(9), "machines": 1, "since": "2027-01-04",
                              "until": "2027-01-06", "updated_at": "", "by": ""});
        let load = weigh(vec![serde_json::from_value(standing).unwrap()], &plant());
        assert_eq!(load.groups[1].weeks[0].capacity.to_string(), "15");
        assert_eq!(load.groups[1].standstills.len(), 1);
        assert!(load.jobs.iter().take(3).all(|job| job.late));
    }

    #[test]
    fn the_best_way_out_does_not_depend_on_the_order_of_the_groups() {
        let ways = |helped: u128| {
            // At every group two orders wait that nothing can save; at one a third that a
            // second shift brings in time.
            let mut plant = plant();
            let lathe = plant.groups[1].clone();
            plant.groups = (1..=5)
                .map(|id| {
                    let mut own = lathe.clone();
                    own.id = Uuid::from_u128(id);
                    own.name = format!("Group {id}");
                    own
                })
                .collect();
            let mut orders = Vec::new();
            let mut saved = HashMap::new();
            let mut add = |id: u128, group: u128, hours: &str, due: &str| {
                let order = Uuid::from_u128(id);
                orders.push(job(order, Some(due), json!([])));
                let own = json!({"_id": {"tenant_id": "t", "organization_id": "o",
                    "order_id": order.to_string()}, "revision": 1, "updated_at": "",
                    "updated_by": "", "steps": [{"id": order, "title": "Work",
                    "group_id": Uuid::from_u128(group), "hours": hours}]});
                saved.insert(order.to_string(), serde_json::from_value(own).unwrap());
            };
            for group in 1..=5 {
                if group == helped {
                    add(100 + group, group, "15", "2027-01-07");
                    add(200 + group, group, "15", "2027-01-08");
                    add(300 + group, group, "15", "2027-01-11");
                } else {
                    add(100 + group, group, "300", "2027-01-08");
                    add(200 + group, group, "300", "2027-01-11");
                }
            }
            let sold = json!({"today": "2027-01-04", "truncated": false, "orders": orders,
                              "quotations": []});
            let weigh = |plant: &Plant| {
                let sold = serde_json::from_value(sold.clone()).unwrap();
                weigh(plant, sold, saved.clone(), Facts::default(), 4)
            };
            let now = weigh(&plant).unwrap();
            serde_json::to_value(relief::find(&plant, &now, weigh)).unwrap()
        };
        for helped in 1..=5 {
            assert_eq!(
                ways(helped),
                json!([{"group_id": Uuid::from_u128(helped), "way": "second_shift",
                        "fewer_late": 1, "hours": [{"from": "2027-01-04",
                        "through": "2027-01-08", "hours": "15"}]}])
            );
        }
    }

    #[test]
    fn a_suggestion_tells_what_the_weeks_bring_that_are_kept() {
        // All weeks together save one order, the first alone saves two.
        let load = |saved: usize| {
            let orders: Vec<_> = (1..=3)
                .map(|id| job(Uuid::from_u128(id), Some("2027-01-29"), json!([])))
                .collect();
            let sold = json!({"today": "2027-01-04", "truncated": false, "orders": orders,
                              "quotations": []});
            let sold = serde_json::from_value(sold).unwrap();
            let mut load = weigh(&plant(), sold, HashMap::new(), Facts::default(), 4)?;
            for (index, job) in load.jobs.iter_mut().enumerate() {
                job.steps_from = Origin::Person;
                job.late = index >= saved;
                job.waits_at = Some(Uuid::from_u128(2));
            }
            Some(load)
        };
        let found = relief::find(&plant(), &load(0).unwrap(), |own| {
            load(if own.groups[1].exceptions.len() == 1 {
                2
            } else {
                1
            })
        });
        let found = serde_json::to_value(found).unwrap();
        assert_eq!(found[0]["fewer_late"], json!(2));
        assert_eq!(found[0]["hours"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_trial_moves_orders_takes_a_quotation_and_adds_hours() {
        let turning = |id: u128| {
            json!({"id": Uuid::from_u128(100 + id), "title": "Turning",
                   "group_id": Uuid::from_u128(2), "hours": "15"})
        };
        let load = |starts: &[(u128, Option<&str>)], plant: Plant| {
            let orders: Vec<_> = [(1, "2027-01-07"), (2, "2027-01-08"), (3, "2027-01-12")]
                .map(|(id, due)| job(Uuid::from_u128(id), Some(due), json!([])))
                .into();
            let mut offered = job(Uuid::from_u128(4), Some("2027-01-29"), json!([]));
            offered["work"] = json!([{"id": Uuid::from_u128(104), "name": "Turning",
                                      "package": null, "sku": null, "hours": "30"}]);
            let saved = (1..=3).map(|id| {
                let order = Uuid::from_u128(id).to_string();
                let saved = json!({"_id": {"tenant_id": "t", "organization_id": "o",
                    "order_id": order}, "revision": 1, "steps": [turning(id)],
                    "updated_at": "", "updated_by": ""});
                (order, serde_json::from_value(saved).unwrap())
            });
            let sold = json!({"today": "2027-01-04", "truncated": false, "orders": orders,
                              "quotations": [offered]});
            let facts = Facts {
                starts: (starts.iter())
                    .map(|(id, start)| {
                        let own = (Uuid::from_u128(*id), Uuid::from_u128(100 + id));
                        (own, start.map(str::to_owned))
                    })
                    .collect(),
                ..Facts::default()
            };
            let sold = serde_json::from_value(sold).unwrap();
            let mut load = weigh(&plant, sold, saved.collect(), facts, 4).unwrap();
            load.jobs.sort_by_key(|job| job.id);
            load
        };
        let ready = |load: &Workload| -> Vec<String> {
            (load.jobs.iter())
                .map(|job| job.ready.clone().unwrap())
                .collect()
        };
        // The third waits for the two in front, the lathe is closed on Friday.
        let now = load(&[], plant());
        assert_eq!(ready(&now)[..3], ["2027-01-06", "2027-01-07", "2027-01-12"]);
        assert!(now.jobs[2].late);
        // A step that a person puts on a day goes first there.
        let first = load(&[(3, Some("2027-01-04"))], plant());
        assert_eq!(
            ready(&first)[..3],
            ["2027-01-07", "2027-01-12", "2027-01-05"]
        );
        // The quotation counts as an order, and takes its hours away from the others.
        let won = load(&[(4, Some("2027-01-04"))], plant());
        assert!(won.jobs[..3].iter().all(|job| job.late));
        assert_eq!(won.jobs[3].kind, Kind::Quotation);
        assert_eq!(won.jobs[3].steps_from, Origin::Person);
        assert_eq!(won.groups[1].weeks[3].percent_with_quotations, Some(0));
        assert!(load(&[(4, None)], plant()).jobs[0].ready == now.jobs[0].ready);
        // Two turns on Friday, and everybody is on time.
        let own: Exception = serde_json::from_value(
            json!({"from": "2027-01-08", "through": "2027-01-08", "hours": "15"}),
        )
        .unwrap();
        let changes = Changes {
            hours: vec![(Uuid::from_u128(2), own)],
            ..Changes::default()
        };
        let more = load(&[], changes.plant(plant()).ok().unwrap());
        assert_eq!(more.groups[1].weeks[0].capacity.to_string(), "45");
        assert!(more.jobs[..3].iter().all(|job| !job.late));
    }

    #[test]
    fn a_step_names_its_assembly_order() {
        let step = |fields: serde_json::Value| {
            let mut step = json!({"id": Uuid::from_u128(1), "title": "Turning", "hours": "10"});
            step.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            serde_json::from_value::<StepInput>(step).unwrap()
        };
        let built = [Built {
            id: Uuid::from_u128(140),
            number: "AO-1".into(),
            sales_order_id: ORDER.to_string(),
            line_id: Uuid::from_u128(40),
            article_name: "Machine".into(),
            quantity: 3,
            completed: 1,
        }];
        let own = step(json!({"assembly_order_id": Uuid::from_u128(140)}));
        let progress = own.progress(None, &built).unwrap();
        assert_eq!(progress.left(1000), 667);
        let by_hand = step(json!({"by_hand": true}));
        assert_eq!(by_hand.progress(Some(progress), &built), None);
        let both = json!({"by_hand": true, "assembly_order_id": Uuid::from_u128(140)});
        assert!(step(both).problem().is_some());
    }

    /// The first job of an order for 100 pieces of one part, 80 of them finished if there is an
    /// assembly order.
    fn pieces(ordered: u32, finished: Option<u32>, steps: &serde_json::Value) -> JobView {
        let mut order = job(ORDER, Some("2027-01-29"), json!([]));
        order["goods"] = json!([{"line_id": Uuid::from_u128(40), "sku": "PART", "shipped": 0,
                                 "ordered": ordered}]);
        let sold = json!({"today": "2027-01-06", "truncated": false, "quotations": [],
                          "orders": [order]});
        let saved: SavedSteps = serde_json::from_value(json!({
            "_id": {"tenant_id": "t", "organization_id": "o", "order_id": ORDER}, "revision": 1,
            "steps": steps, "updated_at": "2027-01-04T08:00:00Z", "updated_by": "someone"}))
        .unwrap();
        let built = finished.map(|completed| Built {
            id: Uuid::from_u128(140),
            number: "AO-1".into(),
            sales_order_id: ORDER.to_string(),
            line_id: Uuid::from_u128(40),
            article_name: "Part".into(),
            quantity: ordered,
            completed,
        });
        let facts = Facts {
            built: HashMap::from([(ORDER.to_string(), built.into_iter().collect())]),
            ..Facts::default()
        };
        let saved = HashMap::from([(ORDER.to_string(), saved)]);
        let sold = serde_json::from_value(sold).unwrap();
        let load = weigh(&plant(), sold, saved, facts, 4).unwrap();
        load.jobs.into_iter().next().unwrap()
    }

    #[test]
    fn the_hours_follow_the_quantity_but_setting_up_does_not() {
        let turning = json!([{"id": Uuid::from_u128(1), "title": "Turning", "setup_minutes": "90",
                              "group_id": Uuid::from_u128(2), "piece_minutes": "6.00"}]);
        let hours = |ordered, finished| {
            let job = pieces(ordered, finished, &turning);
            assert_eq!(job.pieces, ordered);
            job.steps[0].hours().unwrap().to_string()
        };
        assert_eq!(hours(100, None), "11.5");
        assert_eq!(hours(200, None), "21.5");
        assert_eq!(hours(100, Some(0)), "11.5");
        // The machine is set up; 20 pieces are left.
        assert_eq!(hours(100, Some(80)), "2");
        assert!(pieces(100, Some(100), &turning).steps[0].done());
    }

    #[test]
    fn a_machine_that_began_needs_only_the_hours_left() {
        let steps = |hours: &str| {
            json!([{"id": Uuid::from_u128(1), "title": "Turning", "group_id": Uuid::from_u128(2),
                    "hours": hours, "begun": {"day": "2027-01-04", "by": "someone"}}])
        };
        // Two days of 7.5 hours are behind it.
        let own = &pieces(100, None, &steps("20")).steps[0];
        assert_eq!(own.hours().unwrap().to_string(), "5");
        assert_eq!(
            (own.from.as_deref(), own.to.as_deref()),
            (Some("2027-01-04"), Some("2027-01-06"))
        );
        // It takes longer than planned: an hour stays until somebody reports it.
        let own = &pieces(100, None, &steps("10")).steps[0];
        assert_eq!(own.hours().unwrap().to_string(), "1");
        // The finished pieces count instead of the days, also when they say that more is left.
        let own = &pieces(100, Some(50), &steps("20")).steps[0];
        assert_eq!(own.hours().unwrap().to_string(), "10");
        let own = &pieces(100, Some(90), &steps("20")).steps[0];
        assert_eq!(own.hours().unwrap().to_string(), "2");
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
        assert_eq!(step(json!({"hours": "2.50"})), None);
        assert_eq!(step(json!({"hours": "10"})), None);
        assert_eq!(
            step(json!({"piece_minutes": "1.2", "setup_minutes": "0"})),
            None
        );
        for wrong in [
            json!({"hours": "0.00"}),
            json!({"piece_minutes": "0"}),
            json!({"hours": "1", "piece_minutes": "1"}),
            json!({"hours": "1", "setup_minutes": "30"}),
            json!({"external_days": 5, "piece_minutes": "1"}),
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
