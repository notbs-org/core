//! "Please check": reports from the workshop that do not fit together. Nothing is blocked and
//! nobody has to approve anything; a person looks at it and corrects what is wrong.
use super::{
    Workspace,
    owner::Owner,
    working_time::{Entry, READ_ALL},
};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::get,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, hash_map},
    sync::Arc,
};

/// A smaller difference is not worth a look.
const LEAST_MINUTES: i64 = 30;
const MOST: usize = 200;

/// The orders of the workload, as far as they are compared.
#[derive(Deserialize)]
struct Workload {
    jobs: Vec<Job>,
    truncated: bool,
}

#[derive(Deserialize)]
struct Job {
    kind: String,
    id: String,
    number: Option<String>,
    customer: Option<String>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    id: String,
    title: String,
    /// A decimal number as text.
    hours: Option<String>,
    total_hours: Option<String>,
    begun: Option<serde::de::IgnoredAny>,
    done: Option<serde::de::IgnoredAny>,
    built: Option<Pieces>,
}

#[derive(Clone, Copy, Deserialize)]
struct Pieces {
    finished: u32,
    total: u32,
}

impl Step {
    fn reported(&self) -> bool {
        self.begun.is_some() || self.done.is_some()
    }

    fn pieces_finished(&self) -> bool {
        self.built.is_some_and(|own| own.finished >= own.total)
    }

    fn open(&self) -> bool {
        self.done.is_none() && !self.pieces_finished()
    }

    fn planned(&self) -> Option<i64> {
        let hours: f64 = (self.total_hours.as_ref())
            .or(self.hours.as_ref())?
            .parse()
            .ok()?;
        // At most 100,000 hours.
        Some((hours * 60.0).round() as i64)
    }

    fn named(&self) -> Named {
        Named {
            id: self.id.clone(),
            title: self.title.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    /// A later step is done, this one is not.
    StepSkipped,
    /// All pieces are finished, these steps are not.
    StepsOpen,
    /// All steps are done, the pieces are not finished.
    PiecesOpen,
    SameTimeTwice,
    /// Less than half the planned time on what is done.
    TooLittleTime,
    /// More than one and a half times the planned time.
    TooMuchTime,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
struct Named {
    id: String,
    title: String,
}

#[derive(Debug, Serialize, PartialEq)]
struct Finding {
    kind: Kind,
    order_id: String,
    order_number: Option<String>,
    customer: Option<String>,
    /// The steps to look at; none when it is about the whole order.
    steps: Vec<Named>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minutes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    planned_minutes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    day: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    person: Option<String>,
}

#[derive(Serialize)]
struct Checks {
    items: Vec<Finding>,
    /// Whether everybody's working time was compared, not only the caller's own.
    times: bool,
    truncated: bool,
}

/// What does not fit together, order by order as they are due. One person's own time says nothing
/// about too little: somebody else may have done the rest.
fn compare(jobs: &[Job], entries: &[Entry], everybody: bool) -> Vec<Finding> {
    // A company that finishes pieces without reporting steps has nothing to check there.
    let steps_used = (jobs.iter().flat_map(|job| &job.steps)).any(Step::reported);
    let mut times: HashMap<&str, Vec<&Entry>> = HashMap::new();
    for entry in entries {
        let subject = &entry.subject;
        let order = subject.order.as_ref().map(|order| order.id.as_str());
        if let Some(order) = order.or(subject.id.as_deref()) {
            times.entry(order).or_default().push(entry);
        }
    }
    let mut found = Vec::new();
    for job in jobs.iter().filter(|job| job.kind == "order") {
        if steps_used {
            found.extend(reports(job));
        }
        if let Some(entries) = times.get(job.id.as_str()) {
            found.extend(twice(job, entries));
            found.extend(
                (hours(job, entries).into_iter())
                    .filter(|own| everybody || own.kind != Kind::TooLittleTime),
            );
        }
    }
    found
}

fn finding(job: &Job, kind: Kind, steps: Vec<Named>) -> Finding {
    Finding {
        kind,
        order_id: job.id.clone(),
        order_number: job.number.clone(),
        customer: job.customer.clone(),
        steps,
        minutes: None,
        planned_minutes: None,
        day: None,
        person: None,
    }
}

/// Steps and pieces against each other.
fn reports(job: &Job) -> Vec<Finding> {
    let named = |wanted: &dyn Fn(usize, &Step) -> bool| -> Vec<Named> {
        (job.steps.iter().enumerate())
            .filter(|(index, step)| wanted(*index, step))
            .map(|(_, step)| step.named())
            .collect()
    };
    let last_done = job.steps.iter().rposition(|step| step.done.is_some());
    let skipped = named(&|index, step| last_done.is_some_and(|last| index < last) && step.open());
    let open = named(&|_, step| step.done.is_none() && step.pieces_finished());
    let unfinished = !job.steps.is_empty()
        && job.steps.iter().all(|step| step.done.is_some())
        && (job.steps.iter()).any(|step| step.built.is_some() && !step.pieces_finished());
    let mut found = Vec::new();
    if !skipped.is_empty() {
        found.push(finding(job, Kind::StepSkipped, skipped));
    }
    if !open.is_empty() {
        found.push(finding(job, Kind::StepsOpen, open));
    }
    if unfinished {
        found.push(finding(job, Kind::PiecesOpen, Vec::new()));
    }
    found
}

/// The same person, day, work, duration and note more than once. Two starts of the clock are
/// two pieces of work.
fn twice(job: &Job, entries: &[&Entry]) -> Vec<Finding> {
    let mut seen = HashMap::new();
    let mut found = Vec::new();
    for entry in entries {
        let Some(minutes) = entry.minutes.filter(|minutes| *minutes > 0) else {
            continue;
        };
        let subject = &entry.subject;
        let step = subject.step.as_ref();
        let key = (
            &entry.person,
            &entry.day,
            (&subject.id, step.map(|step| &step.id)),
            (minutes, &entry.note, &entry.started_at),
        );
        match seen.entry(key) {
            hash_map::Entry::Vacant(first) => {
                first.insert(false);
            }
            hash_map::Entry::Occupied(mut told) => {
                if told.insert(true) {
                    continue;
                }
                let steps = step.map(|step| Named {
                    id: step.id.clone(),
                    title: step.title.clone(),
                });
                found.push(Finding {
                    minutes: Some(minutes.into()),
                    day: Some(entry.day.clone()),
                    person: entry.person_name.clone(),
                    ..finding(job, Kind::SameTimeTwice, steps.into_iter().collect())
                });
            }
        }
    }
    found
}

/// The working time against the planned hours. Time that names no step may belong to any.
fn hours(job: &Job, entries: &[&Entry]) -> Vec<Finding> {
    let sum = |step: Option<&str>| -> i64 {
        (entries.iter())
            .filter(|entry| entry.subject.step.as_ref().map(|own| own.id.as_str()) == step)
            .filter_map(|entry| entry.minutes)
            .map(i64::from)
            .sum()
    };
    let little =
        |minutes: i64, planned: i64| minutes * 2 < planned && planned - minutes >= LEAST_MINUTES;
    let about = |kind, steps, minutes, planned| Finding {
        minutes: Some(minutes),
        planned_minutes: Some(planned),
        ..finding(job, kind, steps)
    };
    let unnamed = sum(None);
    let mut found = Vec::new();
    let mut done = 0;
    for step in &job.steps {
        let Some(planned) = step.planned() else {
            continue;
        };
        let minutes = sum(Some(&step.id));
        if minutes * 2 > planned * 3 && minutes - planned >= LEAST_MINUTES {
            found.push(about(
                Kind::TooMuchTime,
                vec![step.named()],
                minutes,
                planned,
            ));
        }
        if step.done.is_some() {
            done += planned;
            if little(minutes + unnamed, planned) {
                found.push(about(
                    Kind::TooLittleTime,
                    vec![step.named()],
                    minutes + unnamed,
                    planned,
                ));
            }
        }
    }
    let all = (entries.iter().filter_map(|entry| entry.minutes))
        .map(i64::from)
        .sum();
    if little(all, done) && !found.iter().any(|own| own.kind == Kind::TooLittleTime) {
        found.push(about(Kind::TooLittleTime, Vec::new(), all, done));
    }
    found
}

/// `GET /v1/workspace/order-checks`: read with the person's own rights. Without the right to see
/// everybody's working time only one's own is compared.
async fn checks(
    State(workspace): State<Arc<Workspace>>,
    headers: HeaderMap,
) -> Result<Json<Checks>, StatusCode> {
    let scope = (workspace.auth)
        .authorize(&headers, "manufacturing.workload.read")
        .map_err(crate::denial_status)?;
    let bearer = super::tasks::bearer(&headers)?;
    let path = "/v1/manufacturing/workload?weeks=1";
    let workload = (workspace.owners)
        .get(Owner::Manufacturing, path, scope, &bearer)
        .await?
        .and_then(|found| serde_json::from_value::<Workload>(found).ok())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let everybody = workspace.auth.authorize(&headers, READ_ALL).is_ok();
    let mut entries = None;
    if let Some(store) = workspace.owners.time()
        && store.used(scope).await?
    {
        let orders: Vec<&str> = workload.jobs.iter().map(|job| job.id.as_str()).collect();
        entries = store.on_orders(scope, &orders, everybody).await?;
    }
    let mut items = compare(
        &workload.jobs,
        entries.as_deref().unwrap_or_default(),
        everybody,
    );
    let truncated = workload.truncated || items.len() > MOST;
    items.truncate(MOST);
    Ok(Json(Checks {
        items,
        times: everybody && entries.is_some(),
        truncated,
    }))
}

pub(super) fn routes() -> Router<Arc<Workspace>> {
    Router::new().route("/v1/workspace/order-checks", get(checks))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn job(steps: Value) -> Job {
        serde_json::from_value(json!({
            "kind": "order", "id": "o1", "number": "SO-1", "customer": "Nordlicht", "steps": steps,
        }))
        .unwrap()
    }

    fn entry(step: Option<&str>, minutes: i32, started_at: Option<&str>) -> Entry {
        let mut subject = json!({"kind": "sales_order", "id": "o1", "number": "SO-1", "label": ""});
        if let Some(step) = step {
            subject["step"] = json!({"id": step, "title": step});
        }
        serde_json::from_value(json!({
            "_id": "e", "tenant": "t", "organization": "o", "person": "p", "person_name": "Ada",
            "subject": subject, "day": "2026-12-30", "minutes": minutes, "started_at": started_at,
            "ended_at": null, "note": null, "recorded_at": "2026-12-30T10:00:00Z",
        }))
        .unwrap()
    }

    fn kinds(steps: Value, entries: &[Entry]) -> Vec<(Kind, Vec<String>)> {
        (compare(&[job(steps)], entries, true).into_iter())
            .map(|own| {
                let steps = own.steps.into_iter().map(|step| step.id).collect();
                (own.kind, steps)
            })
            .collect()
    }

    const DONE: &str = "2026-12-29";

    #[test]
    fn steps_and_pieces_have_to_fit_together() {
        let half = json!({"finished": 1, "total": 2});
        let all = json!({"finished": 2, "total": 2});
        let saw = json!({"id": "saw", "title": "Saw", "hours": "2"});
        let with = |step: &Value, more: Value| {
            let mut step = step.clone();
            for (key, value) in more.as_object().unwrap() {
                step[key] = value.clone();
            }
            step
        };
        let mill = json!({"id": "mill", "title": "Mill", "hours": "2", "done": {"day": DONE}});
        assert_eq!(
            kinds(json!([saw, mill]), &[]),
            [(Kind::StepSkipped, vec!["saw".to_owned()])]
        );
        // The pieces say that sawing is over, only nobody reported it.
        let built = with(&saw, json!({"built": all}));
        assert_eq!(
            kinds(json!([built, mill]), &[]),
            [(Kind::StepsOpen, vec!["saw".to_owned()])]
        );
        let sawn = with(&saw, json!({"done": {"day": DONE}, "built": half}));
        assert_eq!(
            kinds(json!([sawn, mill]), &[]),
            [(Kind::PiecesOpen, vec![])]
        );
        // Nobody here reports steps, so finished pieces are enough.
        assert_eq!(kinds(json!([built]), &[]), []);
    }

    #[test]
    fn time_is_compared_with_the_plan_and_with_itself() {
        let steps = json!([
            {"id": "saw", "title": "Saw", "hours": "2", "done": {"day": DONE}},
            {"id": "mill", "title": "Mill", "hours": "1", "total_hours": "4"},
        ]);
        let check = |entries: &[Entry]| kinds(steps.clone(), entries);
        assert_eq!(check(&[entry(Some("saw"), 110, None)]), []);
        assert_eq!(
            check(&[entry(Some("saw"), 2, None)]),
            [(Kind::TooLittleTime, vec!["saw".to_owned()])]
        );
        // What names no step may have been sawing.
        assert_eq!(
            check(&[entry(Some("saw"), 2, None), entry(None, 100, None)]),
            []
        );
        assert_eq!(
            check(&[
                entry(Some("saw"), 120, None),
                entry(Some("mill"), 400, None)
            ]),
            [(Kind::TooMuchTime, vec!["mill".to_owned()])]
        );
        let twice = [entry(Some("saw"), 60, None), entry(Some("saw"), 60, None)];
        assert_eq!(
            check(&twice),
            [(Kind::SameTimeTwice, vec!["saw".to_owned()])]
        );
        let clocked = [
            entry(Some("saw"), 60, Some("2026-12-30T08:00:00Z")),
            entry(Some("saw"), 60, Some("2026-12-30T10:00:00Z")),
        ];
        assert_eq!(check(&clocked), []);
        // Of one's own time only too much of it can be told.
        let own = |minutes| {
            let entries = [entry(Some("saw"), minutes, None)];
            compare(&[job(steps.clone())], &entries, false).len()
        };
        assert_eq!((own(2), own(400)), (0, 1));
    }
}
