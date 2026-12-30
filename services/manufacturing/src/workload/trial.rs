//! Tries the workload out: steps start in another week, quotations are taken as if they were won,
//! machine groups work other hours. Nothing is saved. Whoever takes a trial over saves the steps
//! and the hours of the groups as always.

use std::collections::HashMap;

use axum::{
    Json,
    extract::{Request, State},
};
use serde::Deserialize;
use uuid::Uuid;

use super::{App, Asked, Exception, Plant, READ, Reply, Workload, date, invalid};
use crate::structure;

const MOST: usize = 200;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Trial {
    #[serde(default)]
    moved: Vec<Moved>,
    #[serde(default)]
    hours: Vec<Hours>,
}

/// A step of an order or a quotation starts on another day.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Moved {
    /// The order or the quotation.
    id: Uuid,
    step_id: Uuid,
    /// Absent: as late as the delivery date allows, as without a person's choice.
    start: Option<String>,
}

/// Other hours of a machine group for a while.
#[derive(Deserialize)]
struct Hours {
    group_id: Uuid,
    #[serde(flatten)]
    own: Exception,
}

/// The day each moved step starts, by order or quotation and step.
pub(super) type Starts = HashMap<(Uuid, Uuid), Option<String>>;

/// What a trial changes; without one, nothing.
#[derive(Default)]
pub(crate) struct Changes {
    pub(super) starts: Starts,
    pub(super) hours: Vec<(Uuid, Exception)>,
}

impl Trial {
    fn changes(self) -> Reply<Changes> {
        if self.moved.len() > MOST || self.hours.len() > MOST {
            return Err(invalid(
                "A trial has at most 200 moved steps and 200 periods",
            ));
        }
        let day = |own: &Moved| own.start.as_deref().is_none_or(|day| date(day).is_some());
        if !self.moved.iter().all(day) {
            return Err(invalid("The day a step starts must be a date"));
        }
        if !self.hours.iter().all(|hours| hours.own.valid()) {
            return Err(invalid(
                "Other hours need a first and a last day and 0 to 24 hours",
            ));
        }
        Ok(Changes {
            starts: (self.moved.into_iter())
                .map(|own| ((own.id, own.step_id), own.start))
                .collect(),
            hours: (self.hours.into_iter())
                .map(|hours| (hours.group_id, hours.own))
                .collect(),
        })
    }
}

impl Changes {
    /// The machine groups with the other hours; the last one counts, as when it is saved.
    pub(super) fn plant(&self, mut plant: Plant) -> Plant {
        for (id, own) in &self.hours {
            if let Some(group) = plant.groups.iter_mut().find(|group| group.id == *id) {
                group.exceptions.push(own.clone());
            }
        }
        plant
    }
}

pub(super) async fn post(State(app): State<App>, request: Request) -> Reply<Json<Workload>> {
    let scope = structure::require(&app, request.headers(), READ)?;
    let asked: Asked = structure::query(request.uri())?;
    let headers = request.headers().clone();
    let trial: Trial = structure::body(request).await?;
    super::read_with(&app, &headers, scope, asked, trial.changes()?)
        .await
        .map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_trial_is_read_and_checked() {
        let own = Uuid::from_u128(1);
        let trial = |moved: serde_json::Value, hours: &str| {
            let hours = json!([{"group_id": own, "from": "2027-01-09", "through": "2027-01-09",
                                "hours": hours, "reason": "Overtime"}]);
            serde_json::from_value::<Trial>(json!({"moved": moved, "hours": hours}))
                .unwrap()
                .changes()
        };
        let moved = json!([{"id": own, "step_id": own, "start": "2027-01-11"}]);
        let changes = trial(moved.clone(), "7.50").unwrap();
        assert_eq!(changes.starts[&(own, own)].as_deref(), Some("2027-01-11"));
        assert_eq!(changes.hours[0].1.reason.as_deref(), Some("Overtime"));
        assert!(trial(moved, "25").is_err());
        assert!(trial(json!([{"id": own, "step_id": own, "start": "soon"}]), "8").is_err());
        assert!(serde_json::from_value::<Trial>(json!({"days": 3})).is_err());
    }
}
