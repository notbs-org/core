//! Tools and test equipment the company uses itself: a unit with a serial number and a file like
//! any other. Somebody hands it out and takes it back in one step, so everybody sees who has it.
use super::{
    SERIAL_NUMBERS, articles, components, duplicate,
    instances::{self, Instance, Key},
};
use crate::query::{Inventory, authorize};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, post, put},
};
use mongodb::bson::{DateTime, Document, doc, to_bson};
use nabs_assistant_tools::canonical;
use nabs_identity::Scope;
use nabs_owner_http::problem::Problem;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{collections::BTreeSet, time::Duration};
use uuid::Uuid;

const READ: &str = "inventory.instance.read";
const WRITE: &str = "inventory.instance.change";
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const DB_TIME: Duration = Duration::from_secs(8);

/// Kept on the unit while the company uses it as a tool; empty while it is in its place.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Tool {
    /// The article of a bought one; no delivery or assembly says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_id: Option<String>,
    /// Who has it, or where it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    holder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since: Option<DateTime>,
}

impl Tool {
    /// Adds what is known about the tool to the row of its unit.
    pub(super) fn describe(self, row: &mut Map<String, Value>) -> mongodb::error::Result<()> {
        row.insert("state".into(), "tool".into());
        if let Some(article) = self.article_id {
            row.insert("article_id".into(), article.into());
        }
        if let (Some(holder), Some(since)) = (self.holder, self.since) {
            let since = since
                .try_to_rfc3339_string()
                .map_err(mongodb::error::Error::custom)?;
            row.insert("holder".into(), holder.into());
            row.insert("held_since".into(), since.into());
        }
        Ok(())
    }
}

pub(super) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    let small = DefaultBodyLimit::max(1024);
    router
        .route("/v1/inventory/tools", post(add).layer(small))
        .route("/v1/inventory/tools/{instance_id}", delete(remove))
        .route(
            "/v1/inventory/tools/{instance_id}/holder",
            put(hand).layer(small),
        )
}

fn writer(state: &Inventory, headers: &HeaderMap) -> Result<Scope, StatusCode> {
    let scope = authorize(&state.auth, headers, WRITE)?;
    authorize(&state.auth, headers, READ)?;
    if scope.actor.is_nil() {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(scope)
}

async fn bounded<T>(work: impl Future<Output = Result<T, StatusCode>>) -> Result<T, StatusCode> {
    tokio::time::timeout(DB_TIME, work)
        .await
        .map_err(|_| UNAVAILABLE)?
}

fn refused(status: StatusCode, code: &str, title: &str, detail: &str) -> Response {
    Problem::new(status)
        .with_type(format!("https://notbs.org/problems/{code}"), title)
        .with_detail(detail)
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Add {
    sku: String,
    serial_number: String,
}

/// Lists a unit as a tool. One that was built here keeps its file; a bought one gets a new file.
async fn add(
    State(state): State<Inventory>,
    headers: HeaderMap,
    body: Result<Json<Add>, JsonRejection>,
) -> Result<Response, StatusCode> {
    let scope = writer(&state, &headers)?;
    let Json(command) = body.map_err(|_| StatusCode::BAD_REQUEST)?;
    let serial = super::serial_number(&command.serial_number)
        .filter(|_| (1..=64).contains(&command.sku.len()))
        .ok_or(StatusCode::BAD_REQUEST)?;
    let sku = command.sku;
    let mut known = articles::known(&headers, scope, BTreeSet::from([sku.clone()])).await?;
    let Some(article) = known.remove(&sku).filter(|known| known.serial_numbered) else {
        return Ok(refused(
            StatusCode::UNPROCESSABLE_ENTITY,
            "inventory-tool-without-serial-number",
            "No serial numbers",
            "A tool is an article with serial numbers. Switch them on in the article first.",
        ));
    };
    let tool = Tool {
        article_id: article.article.map(|id| id.to_string()),
        ..Tool::default()
    };
    bounded(async {
        let units = state.db.collection::<Instance>(SERIAL_NUMBERS);
        let mark = doc! {"$set": {"tool": to_bson(&tool).map_err(|_| UNAVAILABLE)?}};
        let unit = Instance::tool(Key::new(scope, &sku, &serial), tool);
        let (id, status) = match units.insert_one(&unit).await {
            Ok(_) => (unit.instance_id, StatusCode::CREATED),
            Err(error) if duplicate(&error) => {
                let key = super::serial_key(scope, &sku, &serial);
                units
                    .update_one(
                        doc! {
                            "_id": &key, "tool": {"$exists": false}, "installedIn": {"$exists": false},
                            "shippedAt": {"$exists": false}, "instanceId": {"$exists": true},
                        },
                        mark,
                    )
                    .await
                    .map_err(|_| UNAVAILABLE)?;
                let found = units
                    .find_one(doc! {"_id": key, "tool": {"$exists": true}})
                    .await
                    .map_err(|_| UNAVAILABLE)?;
                let Some(found) = found else {
                    return Ok(refused(
                        StatusCode::CONFLICT,
                        "inventory-tool-not-in-house",
                        "Not in house",
                        "This unit was delivered or built into another one.",
                    ));
                };
                (found.instance_id, StatusCode::OK)
            }
            Err(_) => return Err(UNAVAILABLE),
        };
        Ok((status, view(&state, scope, &id).await?).into_response())
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hand {
    /// Null when it is back.
    holder: Option<String>,
}

impl Hand {
    fn valid(&self) -> bool {
        self.holder.as_deref().is_none_or(|holder| {
            !holder.is_empty()
                && holder.trim() == holder
                && holder.chars().count() <= 80
                && !holder.chars().any(char::is_control)
        })
    }
}

/// Hands a tool out, on to the next person or takes it back.
async fn hand(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<Hand>, JsonRejection>,
) -> Result<Json<Map<String, Value>>, StatusCode> {
    let scope = writer(&state, &headers)?;
    let Json(command) = body.map_err(|_| StatusCode::BAD_REQUEST)?;
    if !command.valid() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let handed = match command.holder {
        Some(holder) => doc! {"$set": {"tool.holder": holder, "tool.since": DateTime::now()}},
        None => doc! {"$unset": {"tool.holder": "", "tool.since": ""}},
    };
    change(&state, scope, &id, handed).await
}

/// Takes a unit off the list of tools; its file stays.
async fn remove(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Map<String, Value>>, StatusCode> {
    let scope = writer(&state, &headers)?;
    change(&state, scope, &id, doc! {"$unset": {"tool": ""}}).await
}

async fn change(
    state: &Inventory,
    scope: Scope,
    id: &str,
    change: Document,
) -> Result<Json<Map<String, Value>>, StatusCode> {
    canonical(id).ok_or(StatusCode::BAD_REQUEST)?;
    bounded(async {
        let mut filter = components::filter(scope, id);
        filter.insert("tool", doc! {"$exists": true});
        let written = state
            .db
            .collection::<Document>(SERIAL_NUMBERS)
            .update_one(filter, change)
            .await
            .map_err(|_| UNAVAILABLE)?;
        if written.matched_count == 0 {
            return Err(StatusCode::NOT_FOUND);
        }
        view(state, scope, id).await
    })
    .await
}

async fn view(
    state: &Inventory,
    scope: Scope,
    id: &str,
) -> Result<Json<Map<String, Value>>, StatusCode> {
    instances::unit(&state.db, scope, id)
        .await
        .map_err(|_| UNAVAILABLE)?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

impl Instance {
    /// A bought tool: a unit in house that no order stands behind.
    fn tool(key: Key, tool: Tool) -> Self {
        Self {
            key,
            instance_id: Uuid::new_v4().to_string(),
            shipment_id: None,
            sales_order_id: None,
            line_id: None,
            shipped_at: None,
            shipped_by: None,
            customer_id: None,
            article_version: None,
            components: Vec::new(),
            assembly_order_id: None,
            started_at: Some(DateTime::now()),
            built_at: None,
            installed_in: None,
            service: None,
            tool: Some(tool),
            warranty_end: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_goes_to_somebody_or_comes_back() {
        for (holder, valid) in [
            (None, true),
            (Some("Kim Example"), true),
            (Some("Site Linz"), true),
            (Some(""), false),
            (Some(" Kim"), false),
        ] {
            let holder = holder.map(str::to_owned);
            assert_eq!(Hand { holder }.valid(), valid);
        }
        let mut row = Map::new();
        Tool::default().describe(&mut row).unwrap();
        assert_eq!(
            Value::from(row.clone()),
            serde_json::json!({"state": "tool"})
        );
        let out = Tool {
            article_id: Some("the article".into()),
            holder: Some("Kim Example".into()),
            since: Some(DateTime::from_millis(0)),
        };
        out.describe(&mut row).unwrap();
        assert_eq!(row["article_id"], "the article");
        assert_eq!(row["holder"], "Kim Example");
        assert_eq!(row["held_since"], "1970-01-01T00:00:00Z");
    }
}
