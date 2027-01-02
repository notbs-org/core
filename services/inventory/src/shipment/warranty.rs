//! How long a delivered unit is under warranty. It runs from the acceptance, else from the
//! delivery, for the months the company sets once; an agreement that differs is kept on the
//! unit. While a unit is being commissioned the company's months have not started.
use super::{SERIAL_NUMBERS, components, duplicate};
use crate::query::{Inventory, authorize, authorize_named};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    routing::{get, put},
};
use mongodb::{
    Database,
    bson::{Bson, Document, doc},
    error::Error,
};
use nabs_assistant_tools::canonical;
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::time::Duration;

const SETTINGS: &str = "service_settings";
const READ: &str = "inventory.instance.read";
const WRITE: &str = "inventory.instance.change";
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const DB_TIME: Duration = Duration::from_secs(8);
/// Ten years.
const MOST_MONTHS: u32 = 120;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Service {
    /// The day the work of the commissioning case was done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accepted_on: Option<String>,
    /// The end of the warranty when it was agreed for this unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    warranty_until: Option<String>,
}

/// Where a unit stands; a warranty nobody can compute has no state.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Stage {
    Commissioning,
    InWarranty,
    WarrantyOver,
    /// Built here and not delivered.
    InHouse,
    /// The company uses it itself.
    Tool,
}

impl Stage {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Commissioning => "commissioning",
            Self::InWarranty => "in_warranty",
            Self::WarrantyOver => "warranty_over",
            Self::InHouse => "in_house",
            Self::Tool => "tool",
        }
    }
}

pub(super) fn today() -> String {
    let day = nabs_company_day::today();
    format!(
        "{:04}-{:02}-{:02}",
        day.year(),
        u8::from(day.month()),
        day.day()
    )
}

/// The aggregation stage that sets `warrantyEnd`, the last day of the warranty or null.
pub(super) fn end(months: Option<u32>) -> Document {
    let computed = months.map_or(Bson::Null, |months| {
        doc! {"$dateToString": {"format": "%Y-%m-%d", "date": {"$dateAdd": {
            "startDate": {"$ifNull": [
                {"$dateFromString": {"dateString": "$service.acceptedOn"}}, "$shippedAt",
            ]},
            "unit": "month", "amount": i64::from(months),
        }}}}
        .into()
    });
    doc! {"$set": {"warrantyEnd": {"$ifNull": ["$service.warrantyUntil", computed]}}}
}

/// Adds what service knows about a unit to its row.
pub(super) fn describe(
    row: &mut Map<String, Value>,
    commissioning: bool,
    service: Option<Service>,
    end: Option<String>,
    today: &str,
) {
    let service = service.unwrap_or_default();
    let agreed = service.warranty_until.is_some();
    let end = end.filter(|_| agreed || !commissioning);
    let stage = if commissioning {
        Some(Stage::Commissioning)
    } else {
        end.as_deref().map(|end| {
            if end >= today {
                Stage::InWarranty
            } else {
                Stage::WarrantyOver
            }
        })
    };
    if let Some(stage) = stage {
        row.insert("state".into(), stage.name().into());
    }
    if let Some(day) = service.accepted_on {
        row.insert("accepted_on".into(), day.into());
    }
    if let Some(day) = end {
        row.insert("warranty_until".into(), day.into());
        row.insert("warranty_agreed".into(), agreed.into());
    }
}

pub(super) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    router
        .route("/v1/inventory/service-settings", get(read).put(write))
        .route(
            "/v1/inventory/instances/{instance_id}/warranty",
            put(agree).layer(DefaultBodyLimit::max(1024)),
        )
}

/// The company's months, with who set them.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Settings {
    revision: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    warranty_months: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_by_name: Option<String>,
}

fn key(scope: Scope) -> Document {
    doc! {"_id": crate::preview::scoped(scope.tenant, scope.organization)}
}

async fn settings(db: &Database, scope: Scope) -> Result<Settings, Error> {
    Ok(db
        .collection::<Settings>(SETTINGS)
        .find_one(key(scope))
        .await?
        .unwrap_or_default())
}

pub(super) async fn months(db: &Database, scope: Scope) -> Result<Option<u32>, Error> {
    Ok(settings(db, scope).await?.warranty_months)
}

async fn bounded<T>(work: impl Future<Output = Result<T, StatusCode>>) -> Result<T, StatusCode> {
    tokio::time::timeout(DB_TIME, work)
        .await
        .map_err(|_| UNAVAILABLE)?
}

async fn read(
    State(state): State<Inventory>,
    headers: HeaderMap,
) -> Result<Json<Settings>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    bounded(async {
        settings(&state.db, scope)
            .await
            .map(Json)
            .map_err(|_| UNAVAILABLE)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Put {
    expected_revision: u32,
    warranty_months: Option<u32>,
}

fn writer(state: &Inventory, headers: &HeaderMap) -> Result<(Scope, Option<String>), StatusCode> {
    let named = authorize_named(&state.auth, headers, WRITE)?;
    authorize(&state.auth, headers, READ)?;
    if named.0.actor.is_nil() {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(named)
}

async fn write(
    State(state): State<Inventory>,
    headers: HeaderMap,
    body: Result<Json<Put>, JsonRejection>,
) -> Result<Json<Settings>, StatusCode> {
    let (scope, name) = writer(&state, &headers)?;
    let Json(command) = body.map_err(|e| e.status())?;
    if command
        .warranty_months
        .is_some_and(|months| !(1..=MOST_MONTHS).contains(&months))
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    bounded(async {
        let saved = Settings {
            revision: command.expected_revision.saturating_add(1),
            warranty_months: command.warranty_months,
            updated_by_name: name,
        };
        let stored = db_document(&saved)?;
        let all = state.db.collection::<Document>(SETTINGS);
        if command.expected_revision == 0 {
            let mut first = key(scope);
            first.extend(stored);
            return match all.insert_one(first).await {
                Ok(_) => Ok(Json(saved)),
                Err(error) if duplicate(&error) => Err(StatusCode::CONFLICT),
                Err(_) => Err(UNAVAILABLE),
            };
        }
        let mut filter = key(scope);
        filter.insert("revision", i64::from(command.expected_revision));
        let written = all
            .replace_one(filter, stored)
            .await
            .map_err(|_| UNAVAILABLE)?;
        (written.matched_count == 1)
            .then_some(Json(saved))
            .ok_or(StatusCode::CONFLICT)
    })
    .await
}

fn db_document(saved: &Settings) -> Result<Document, StatusCode> {
    mongodb::bson::to_document(saved).map_err(|_| UNAVAILABLE)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Agreed {
    /// Null returns to the company's months.
    warranty_until: Option<String>,
}

/// Keeps the end that was agreed for this unit.
async fn agree(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<Agreed>, JsonRejection>,
) -> Result<Json<Map<String, Value>>, StatusCode> {
    let (scope, _) = writer(&state, &headers)?;
    canonical(&id).ok_or(StatusCode::BAD_REQUEST)?;
    let Json(command) = body.map_err(|e| e.status())?;
    let change = match &command.warranty_until {
        Some(day) if crate::consumer::valid_date(day) => {
            doc! {"$set": {"service.warrantyUntil": day}}
        }
        Some(_) => return Err(StatusCode::UNPROCESSABLE_ENTITY),
        None => doc! {"$unset": {"service.warrantyUntil": ""}},
    };
    bounded(async {
        let written = state
            .db
            .collection::<Document>(SERIAL_NUMBERS)
            .update_one(components::filter(scope, &id), change)
            .await
            .map_err(|_| UNAVAILABLE)?;
        if written.matched_count == 0 {
            return Err(StatusCode::NOT_FOUND);
        }
        super::instances::unit(&state.db, scope, &id)
            .await
            .map_err(|_| UNAVAILABLE)?
            .map(Json)
            .ok_or(StatusCode::NOT_FOUND)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(commissioning: bool, agreed: Option<&str>, end: Option<&str>) -> Map<String, Value> {
        let mut row = Map::new();
        let service = Service {
            accepted_on: None,
            warranty_until: agreed.map(str::to_owned),
        };
        let end = end.map(str::to_owned);
        describe(&mut row, commissioning, Some(service), end, "2026-12-23");
        row
    }

    #[test]
    fn the_last_day_still_counts_and_commissioning_has_not_started_the_months() {
        assert_eq!(row(false, None, Some("2026-12-23"))["state"], "in_warranty");
        assert_eq!(
            row(false, None, Some("2026-12-22"))["state"],
            "warranty_over"
        );
        assert!(row(false, None, None).is_empty());
        let started = row(true, None, Some("2027-12-23"));
        assert_eq!(started["state"], "commissioning");
        assert!(!started.contains_key("warranty_until"));
        let day = Some("2027-06-30");
        let agreed = row(true, day, day);
        assert_eq!(
            (&agreed["warranty_until"], &agreed["warranty_agreed"]),
            (&"2027-06-30".into(), &true.into())
        );
    }
}
