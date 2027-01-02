//! "Can we do this?" for a quotation: when it is ready at the end of the queue, and if that is too
//! late, whether it is in time in front of the others, who would then be too late, and whether
//! more hours help without anybody waiting. Nothing is saved and nothing is reserved.

use std::collections::{BTreeSet, HashMap};

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use nabs_identity::Scope;
use serde::Serialize;
use uuid::Uuid;

use super::{
    App, Changes, Exception, Hours, JobView, Known, READ, Reply, Starts, Workload, date, in_queue,
    known,
    relief::{self, Way},
};
use crate::structure;

#[derive(Debug, Serialize)]
pub(crate) struct Promise {
    today: String,
    /// The day the customer wants it.
    #[serde(skip_serializing_if = "Option::is_none")]
    delivery_date: Option<String>,
    /// At the end of the queue, without anybody waiting for it.
    #[serde(flatten)]
    last: Ready,
    /// The machine group where it waits longest for the orders in front.
    #[serde(skip_serializing_if = "Option::is_none")]
    waits_at: Option<String>,
    /// A week is over 100 percent with orders whose steps nobody saved, so `ready` is the
    /// earliest day.
    full_week: bool,
    /// Work of the calculation that no machine group does; it takes no time here.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    not_planned: Vec<String>,
    /// Only if it is too late at the end of the queue.
    #[serde(skip_serializing_if = "Option::is_none")]
    first: Option<First>,
    /// Only if it is too late at the end of the queue, and then in time.
    #[serde(skip_serializing_if = "Option::is_none")]
    more_hours: Option<MoreHours>,
}

#[derive(Debug, Serialize)]
struct Ready {
    /// The day the last step ends; absent if no machine group does it or has hours for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    ready: Option<String>,
    /// Not ready before the delivery date.
    late: bool,
}

/// Won, and in front of the orders that are due later; of all others if that is not enough.
#[derive(Debug, Serialize)]
struct First {
    #[serde(flatten)]
    own: Ready,
    /// The orders that are in time now and would then be too late.
    delayed: Vec<Delayed>,
}

#[derive(Debug, Serialize)]
struct Delayed {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    customer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delivery_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ready: Option<String>,
}

/// More hours at one machine group, and nobody waits.
#[derive(Debug, Serialize)]
struct MoreHours {
    group: String,
    way: Way,
    /// The name of the shift on top, where the company has shifts.
    #[serde(skip_serializing_if = "Option::is_none")]
    shift: Option<String>,
    hours: Vec<Exception>,
}

impl Promise {
    /// In words, for the assistant: what would bring it in time, and what is not counted.
    fn told(&self) -> String {
        let mut told = Vec::new();
        if let Some(first) = &self.first {
            let day = first.own.ready.as_deref().unwrap_or("an unknown day");
            let late = if first.own.late {
                ", still too late"
            } else {
                ", in time"
            };
            let waiting: Vec<String> = (first.delayed.iter())
                .map(|own| {
                    format!(
                        "{} ({}, due {}, then ready {})",
                        own.number.as_deref().unwrap_or("an order"),
                        own.customer.as_deref().unwrap_or("no customer"),
                        own.delivery_date.as_deref().unwrap_or("without a date"),
                        own.ready.as_deref().unwrap_or("later")
                    )
                })
                .collect();
            let waiting = if waiting.is_empty() {
                "No other order would be too late for that.".to_owned()
            } else {
                format!("Too late because of that: {}.", waiting.join(", "))
            };
            told.push(format!(
                "Taken in front of other orders it is ready on {day}{late}. {waiting}"
            ));
            told.push(
                (self.more_hours.as_ref())
                    .and_then(|own| {
                        relief::told(own.way, own.shift.as_deref(), &own.group, &own.hours)
                    })
                    .map_or_else(
                        || "Neither Saturdays nor another shift bring it in time.".to_owned(),
                        |way| format!("{way} would bring it in time, and no order waits."),
                    ),
            );
        }
        if !self.not_planned.is_empty() {
            told.push(format!(
                "Work no machine group does is not counted: {}.",
                self.not_planned.join(", ")
            ));
        }
        told.push(
            "Delivery times of parts are not included. Nothing is saved; a person decides.".into(),
        );
        told.join(" ")
    }
}

/// What the assistant is told about one quotation.
pub(crate) async fn told(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    id: Uuid,
) -> Reply<Option<String>> {
    let known = known(app, headers, scope, Some(id), Changes::default()).await?;
    Ok(known.promise(id).map(|own| own.told()))
}

fn job(load: &Workload, id: Uuid) -> Option<&JobView> {
    load.jobs.iter().find(|job| job.id == id)
}

impl Known {
    /// `None` if there is no such open quotation with calculated hours.
    fn promise(mut self, id: Uuid) -> Option<Promise> {
        let offered = (self.sold.quotations.iter_mut()).find(|own| own.id == id)?;
        // Without a date it is planned from today on, not as late as the date allows.
        let wanted = offered.delivery_date.take();
        let work = offered.work.clone();
        let today = date(&self.sold.today)?;
        let due = wanted.as_deref().and_then(date);
        let told = |own: &JobView| {
            let possible = own.steps.iter().all(|step| !step.impossible);
            let ready = own.ready.clone().filter(|_| possible);
            let day = ready.as_deref().and_then(date);
            Ready {
                late: due.is_some_and(|due| day.map_or(!possible, |day| day >= due)),
                ready,
            }
        };
        let now = self.weigh(&self.plant, 1)?;
        let own = job(&now, id)?;
        let group = |id: Uuid| {
            (self.plant.groups.iter())
                .find(|group| group.id == id)
                .map(|group| group.name.clone())
        };
        let mut promise = Promise {
            today: now.today.clone(),
            delivery_date: wanted.clone(),
            last: told(own),
            waits_at: own.waits_at.and_then(group),
            full_week: own.full_week,
            not_planned: Vec::new(),
            first: None,
            more_hours: None,
        };
        for step in own.steps.iter().filter(|step| step.group().is_none()) {
            let left = work.iter().find(|hours| hours.id == step.step.input.id);
            // The same work in several packages is named once.
            if let Some(Hours { name, .. }) = left
                && !promise.not_planned.contains(name)
            {
                promise.not_planned.push(name.clone());
            }
        }
        // What no machine group has hours for is not in time in front either.
        let Some(due) = due.filter(|_| promise.last.late && promise.last.ready.is_some()) else {
            return Some(promise);
        };
        let places: BTreeSet<Uuid> = own.steps.iter().filter_map(|step| step.group()).collect();
        let gain = |plant: &_| {
            let load = self.weigh(plant, 1);
            let own = load.as_ref().and_then(|load| job(load, id));
            usize::from(own.is_some_and(|own| !told(own).late))
        };
        promise.more_hours = relief::search(&self.plant, &places, today, due, gain)
            .into_iter()
            .next()
            .and_then(|own| {
                Some(MoreHours {
                    group: group(own.group_id)?,
                    way: own.way,
                    shift: own.shift,
                    hours: own.hours,
                })
            });
        let steps: Vec<Uuid> = own.steps.iter().map(|step| step.step.input.id).collect();
        if let Some(offered) = (self.sold.quotations.iter_mut()).find(|own| own.id == id) {
            offered.delivery_date = wanted;
        }
        // Behind what is due earlier, and only if that is too late in front of everybody.
        for start in [None, Some(now.today.clone())] {
            self.facts.starts = (steps.iter())
                .map(|step| ((id, *step), start.clone()))
                .collect::<Starts>();
            let won = self.weigh(&self.plant, 1)?;
            let first = First {
                own: told(job(&won, id)?),
                delayed: delayed(&now, &won, id),
            };
            let enough = !first.own.late;
            promise.first = Some(first);
            if enough {
                break;
            }
        }
        Some(promise)
    }
}

/// The orders of the queue that are too late after the change and were not before.
fn delayed(now: &Workload, won: &Workload, id: Uuid) -> Vec<Delayed> {
    let before: HashMap<Uuid, bool> = now.jobs.iter().map(|job| (job.id, job.late)).collect();
    (won.jobs.iter())
        .filter(|job| job.id != id && in_queue(job) && job.late)
        .filter(|job| before.get(&job.id) == Some(&false))
        .map(|job| Delayed {
            id: job.id,
            number: job.number.clone(),
            customer: job.customer.clone(),
            delivery_date: job.delivery_date.clone(),
            ready: job.ready.clone(),
        })
        .collect()
}

pub(super) async fn get(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Reply<Json<Promise>> {
    let scope = structure::require(&app, &headers, READ)?;
    known(&app, &headers, scope, Some(id), Changes::default())
        .await?
        .promise(id)
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workload::{Facts, Plant, Sold};
    use serde_json::{Value, json};

    const ASKED: Uuid = Uuid::from_u128(4);

    /// One lathe that works from Monday to Thursday and two orders of 15 and 7.5 hours; the
    /// quotation needs 15 more.
    fn ask(wanted: Option<&str>, name: &str, hours: &str) -> Value {
        serde_json::to_value(promise(wanted, name, hours)).unwrap()
    }

    fn promise(wanted: Option<&str>, name: &str, hours: &str) -> Promise {
        let lathe = Uuid::from_u128(2);
        let plant: Plant = serde_json::from_value(json!({"gap_days": 0, "groups": [
            {"id": lathe, "name": "Turning", "machines": 1,
             "hours": [hours, hours, hours, hours, "0", "0", "0"]}]}))
        .unwrap();
        let job = |id: Uuid, due: Option<&str>, work: Value| {
            json!({"id": id, "number": format!("SO-{}", id.as_u128()), "customer": "Synthetic",
                   "subject": null, "delivery_date": due, "work": work})
        };
        let work = |id: u128, package: Option<&str>, hours: &str| {
            json!({"id": Uuid::from_u128(id), "name": name, "package": package, "sku": null,
                   "hours": hours})
        };
        let work = json!([work(40, Some("Housing"), "10"), work(41, None, "5")]);
        let sold: Sold = serde_json::from_value(json!({
            "today": "2027-01-04", "truncated": false,
            "orders": [job(Uuid::from_u128(1), Some("2027-01-07"), json!([])),
                       job(Uuid::from_u128(3), Some("2027-01-12"), json!([]))],
            "quotations": [job(ASKED, wanted, work)]}))
        .unwrap();
        let saved = [1, 3].map(|id| {
            let order = Uuid::from_u128(id);
            let own = json!({"_id": {"tenant_id": "t", "organization_id": "o",
                "order_id": order.to_string()}, "revision": 1, "updated_at": "",
                "updated_by": "", "steps": [{"id": order, "title": "Work", "group_id": lathe,
                                            "hours": if id == 1 { "15" } else { "7.5" }}]});
            (order.to_string(), serde_json::from_value(own).unwrap())
        });
        let known = Known {
            plant,
            sold,
            saved: saved.into(),
            facts: Facts::default(),
        };
        known.promise(ASKED).unwrap()
    }

    #[test]
    fn the_assistant_is_told_what_would_bring_it_in_time() {
        let told = |wanted, name| promise(Some(wanted), name, "7.5").told();
        let soon = told("2027-01-07", "Turning");
        assert!(soon.starts_with(
            "Taken in front of other orders it is ready on 2027-01-05, in time. Too late because \
             of that: SO-1 (Synthetic, due 2027-01-07, then ready 2027-01-07). A second shift at \
             Turning from "
        ));
        assert!(soon.contains(" would bring it in time, and no order waits."));
        let never = told("2027-01-05", "Turning");
        assert!(never.contains("2027-01-05, still too late."));
        assert!(never.contains("Neither Saturdays nor another shift bring it in time."));
        // In time anyway: only what the answer leaves out.
        assert_eq!(
            told("2027-01-12", "Drawing"),
            "Work no machine group does is not counted: Drawing. Delivery times of parts are not \
             included. Nothing is saved; a person decides."
        );
    }

    #[test]
    fn a_quotation_is_answered_in_up_to_three_ways() {
        let answer = |wanted| ask(wanted, "Turning", "7.5");
        // The orders take the lathe until Wednesday, and on Friday it is closed.
        assert_eq!(
            answer(None),
            json!({"today": "2027-01-04", "ready": "2027-01-11", "late": false,
                   "waits_at": "Turning", "full_week": false})
        );
        let in_time = answer(Some("2027-01-12"));
        assert_eq!(in_time["late"], json!(false));
        assert!(in_time.get("first").is_none() && in_time.get("more_hours").is_none());
        // In front of the later order only, and that one can wait; or with one Saturday.
        let late = answer(Some("2027-01-11"));
        assert_eq!(
            (&late["ready"], &late["late"]),
            (&json!("2027-01-11"), &json!(true))
        );
        assert_eq!(
            late["first"],
            json!({"ready": "2027-01-07", "late": false, "delayed": []})
        );
        assert_eq!(
            late["more_hours"],
            json!({"group": "Turning", "way": "saturday", "hours": [
                {"from": "2027-01-09", "through": "2027-01-09", "hours": "7.5"}]})
        );
        // In front of everybody, and the order that was first is too late.
        let soon = answer(Some("2027-01-07"));
        assert_eq!(
            soon["first"],
            json!({"ready": "2027-01-05", "late": false, "delayed": [
                {"id": Uuid::from_u128(1), "number": "SO-1", "customer": "Synthetic",
                 "delivery_date": "2027-01-07", "ready": "2027-01-07"}]})
        );
        assert_eq!(soon["more_hours"]["way"], json!("second_shift"));
        // Nothing brings it in time: the answer still says when it is ready at the earliest.
        let never = answer(Some("2027-01-05"));
        assert_eq!(never["first"]["ready"], json!("2027-01-05"));
        assert_eq!(never["first"]["late"], json!(true));
        assert!(never.get("more_hours").is_none());
    }

    #[test]
    fn work_without_a_machine_group_or_without_hours_gets_no_day() {
        let drawing = ask(Some("2027-01-11"), "Drawing", "7.5");
        assert_eq!(drawing["not_planned"], json!(["Drawing"]));
        assert!(drawing.get("ready").is_none() && drawing["late"] == json!(false));
        let closed = ask(Some("2027-01-11"), "Turning", "0");
        assert!(closed.get("ready").is_none() && closed["late"] == json!(true));
        assert!(closed.get("first").is_none());
    }
}
