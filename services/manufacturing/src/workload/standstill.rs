//! A machine stands still: reported by the person who sees it, with the day it probably runs
//! again. Its hours are missing until then, and longer as long as nobody says that it runs.
use super::{Company, WRITE, changed, date, invalid, now, saved_groups, text};
use crate::{
    App,
    structure::{self, Api, Reply},
};
use axum::{
    Json,
    extract::{Path, Request, State},
};
use futures_util::TryStreamExt;
use mongodb::bson::{doc, to_document};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use time::{Date, Duration};
use uuid::Uuid;

/// What stood still earlier counts for steps that began meanwhile, this many days back.
const KEPT: i64 = 366;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Saved {
    #[serde(rename = "_id")]
    key: String,
    #[serde(flatten)]
    company: Company,
    pub group_id: String,
    #[serde(flatten)]
    pub own: Standstill,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Standstill {
    id: String,
    machines: u32,
    since: String,
    /// The day they probably run again.
    until: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// The day they did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended: Option<String>,
    updated_at: String,
    by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    by_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Put {
    #[serde(default = "one")]
    machines: u32,
    /// Today when absent.
    #[serde(default)]
    since: Option<String>,
    /// The next working day when absent.
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    /// The day it runs again; absent while it stands.
    #[serde(default)]
    ended: Option<String>,
}

fn one() -> u32 {
    1
}

impl Standstill {
    pub(super) fn open(&self) -> bool {
        self.ended.is_none()
    }

    pub(super) fn told(&self, all: u32) -> String {
        let (machines, since, until) = (self.machines, &self.since, &self.until);
        let reason = (self.reason.as_ref()).map_or_else(String::new, |own| format!(": {own}"));
        format!("{machines} of {all} since {since}, probably runs again on {until}{reason}")
    }

    /// The first and the last day without the machines. They stand today as long as nobody says
    /// otherwise; the day they run again counts in full.
    pub(super) fn span(&self, today: Date) -> Option<(Date, Date, i64)> {
        let since = date(&self.since)?;
        let through = match &self.ended {
            Some(ended) => date(ended)? - Duration::DAY,
            None => (date(&self.until)? - Duration::DAY).max(today),
        };
        (since <= through).then_some((since, through, i64::from(self.machines)))
    }
}

impl Put {
    fn checked(self, today: Date, machines: u32) -> Result<(u32, Date, Date, Self), &'static str> {
        let day = |own: &Option<String>, usual: Date| match own {
            Some(own) => date(own).ok_or("A day must be a date"),
            None => Ok(usual),
        };
        let since = day(&self.since, today)?;
        let until = day(&self.until, super::schedule::next_working_day(today))?;
        let ended = day(&self.ended, today)?;
        if !(1..=machines).contains(&self.machines) {
            return Err("The group does not have so many machines");
        }
        if since > today || since < today - Duration::days(KEPT) {
            return Err("A machine stands since today or an earlier day of the last year");
        }
        if self.ended.is_some() && !(since..=today).contains(&ended) {
            return Err("It runs again today or since a day after it stopped");
        }
        if self.ended.is_none() && until <= today {
            return Err("The day it runs again is after today");
        }
        if (self.reason.as_deref()).is_some_and(|reason| !text(reason, 80)) {
            return Err("A reason has up to 80 characters");
        }
        Ok((self.machines, since, until, self))
    }
}

/// The standstills of the last year by machine group.
pub(super) async fn read(
    app: &App,
    scope: Scope,
    today: Date,
) -> Reply<HashMap<String, Vec<Standstill>>> {
    let company = Company::new(scope);
    let back = (today - Duration::days(KEPT)).to_string();
    let saved: Vec<Saved> = (app.workload.standstills)
        .find(
            doc! {"tenant_id": company.tenant_id, "organization_id": company.organization_id,
            "$or": [{"ended": {"$exists": false}}, {"ended": {"$gte": back}}]},
        )
        .sort(doc! {"since": 1, "_id": 1})
        .await?
        .try_collect()
        .await?;
    let mut groups: HashMap<String, Vec<Standstill>> = HashMap::new();
    for own in saved {
        groups.entry(own.group_id).or_default().push(own.own);
    }
    Ok(groups)
}

/// Reports that machines stand still, changes that, or reports that they run again.
pub(super) async fn put(
    State(app): State<App>,
    Path((group, id)): Path<(Uuid, Uuid)>,
    request: Request,
) -> Reply<Json<Standstill>> {
    let by = structure::require_named(&app, request.headers(), WRITE)?;
    let put: Put = structure::body(request).await?;
    structure::within(async {
        let plant = saved_groups(&app, by.scope).await?;
        let machines = plant
            .and_then(|saved| saved.plant.groups.into_iter().find(|own| own.id == group))
            .map(|own| own.machines)
            .ok_or_else(|| Api::not_found("There is no such machine group"))?;
        let today = nabs_company_day::today();
        let (machines, since, until, put) = put.checked(today, machines).map_err(invalid)?;
        let company = Company::new(by.scope);
        let saved = Saved {
            key: format!("{}/{}/{id}", company.tenant_id, company.organization_id),
            company,
            group_id: group.to_string(),
            own: Standstill {
                id: id.to_string(),
                machines,
                since: since.to_string(),
                until: until.to_string(),
                reason: put.reason,
                ended: put.ended,
                updated_at: now()?,
                by: by.scope.actor.to_string(),
                by_name: by.actor_name.clone(),
            },
        };
        let known = (app.workload.standstills)
            .find_one(doc! {"_id": &saved.key})
            .await?;
        if known.is_some_and(|known| known.group_id != saved.group_id) {
            return Err(changed());
        }
        let record = to_document(&saved)
            .map_err(|_| Api::from(axum::http::StatusCode::SERVICE_UNAVAILABLE))?;
        (app.workload.standstills)
            .clone_with_type::<mongodb::bson::Document>()
            .replace_one(doc! {"_id": &saved.key}, record)
            .upsert(true)
            .await?;
        Ok(Json(saved.own))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn day(text: &str) -> Date {
        date(text).unwrap()
    }

    #[test]
    fn a_machine_stands_until_somebody_says_that_it_runs() {
        let own = |until: &str, ended: Option<&str>| {
            let own: Standstill = serde_json::from_value(json!({
                "id": Uuid::from_u128(1), "machines": 1, "since": "2027-01-04", "until": until,
                "ended": ended, "updated_at": "", "by": ""}))
            .unwrap();
            own.span(day("2027-01-06"))
                .map(|(_, through, _)| through.to_string())
        };
        assert_eq!(own("2027-01-11", None).unwrap(), "2027-01-10");
        // It should run since yesterday, but nobody reported it.
        assert_eq!(own("2027-01-05", None).unwrap(), "2027-01-06");
        assert_eq!(own("2027-01-11", Some("2027-01-06")).unwrap(), "2027-01-05");
        assert_eq!(own("2027-01-11", Some("2027-01-04")), None);
    }

    #[test]
    fn a_report_is_checked() {
        let check = |body: serde_json::Value| {
            serde_json::from_value::<Put>(body)
                .unwrap()
                .checked(day("2027-01-08"), 2)
                .map(|(machines, since, until, _)| (machines, since.to_string(), until.to_string()))
        };
        // Friday: probably it runs again on Monday.
        assert_eq!(
            check(json!({})).unwrap(),
            (1, "2027-01-08".into(), "2027-01-11".into())
        );
        assert!(check(json!({"machines": 2, "reason": "Spindle"})).is_ok());
        assert!(check(json!({"since": "2027-01-04", "ended": "2027-01-08"})).is_ok());
        for wrong in [
            json!({"machines": 3}),
            json!({"machines": 0}),
            json!({"since": "2027-01-09"}),
            json!({"since": "2025-01-09"}),
            json!({"until": "2027-01-08"}),
            json!({"until": "soon"}),
            json!({"since": "2027-01-06", "ended": "2027-01-05"}),
            json!({"ended": "2027-01-09"}),
            json!({"reason": " "}),
        ] {
            assert!(check(wrong).is_err());
        }
    }
}
