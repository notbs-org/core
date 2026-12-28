//! Standalone completion against the existing released BOM owner. Inventory
//! independently decides whether the recorded batch can post to physical stock.

use crate::{
    App,
    bom::{
        article, valid_revision, valid_sku,
        versions::{self, Built, NotBuilt},
    },
    structure::{self, Api, Reply, model},
};
use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, Uri},
    routing::get,
};
use mongodb::{
    Collection, Database,
    bson::{DateTime, Document, doc},
    error::{ErrorKind, WriteFailure},
    options::{CollectionOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const PATH: &str = "/v1/manufacturing/stock-runs/{run_id}/completion";
const LIST: &str = "/v1/manufacturing/stock-runs";
const READ: &str = "manufacturing.stock-run.read";
const COMPLETE: &str = "manufacturing.stock-run.complete";
const SCHEMA: i32 = 1;
const MAX_INPUTS: usize = 32;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route(PATH, get(get_completion).post(complete))
        .route(LIST, get(recent))
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Actuals {
    sku: String,
    revision: String,
    bom_version: i64,
    warehouse_id: Uuid,
    location_id: Uuid,
    unit: String,
    planned_output: String,
    good_output: String,
    unexplained_shortfall: String,
    inputs: Vec<Input>,
    /// The release that was built; needed once the article has more than one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_version_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Input {
    sku: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    revision: Option<String>,
    /// In `unit`: whole pieces, else at most three decimals.
    quantity: String,
    /// Runs recorded before measured parts existed name none.
    #[serde(default = "each")]
    unit: String,
}

fn each() -> String {
    model::UNIT.into()
}

impl Input {
    fn valid_quantity(&self) -> bool {
        Quantity::parse(&self.quantity, &self.unit).is_ok_and(|quantity| {
            quantity.value.to_string() == self.quantity
                && nabs_stock_steps::from_quantity(&quantity, model::UNIT)
                    .is_some_and(|steps| steps > 0)
        })
    }
}

fn pieces(text: &str) -> Option<u32> {
    let value = text.parse::<u32>().ok()?;
    (value <= model::MAX_PIECES && value.to_string() == text).then_some(value)
}

fn invalid_actuals() -> Api {
    Api::invalid(
        "invalid_stock_run_actuals",
        "Expected whole EA of output with an explicit good-output shortfall, and inputs in whole EA or in their unit with at most three decimals",
    )
}

#[derive(Serialize, Deserialize)]
struct UnitRolePin {
    sku: String,
    article_id: Uuid,
    unit_roles_revision: i32,
}

async fn unit_role_pins(
    bom: &model::BomDoc,
    bearer: &axum::http::HeaderValue,
    scope: Scope,
) -> Reply<Vec<UnitRolePin>> {
    let mut articles: Vec<_> = bom
        .lines
        .iter()
        .map(|line| (&line.sku, line.article_id, line.quantity.unit.as_str()))
        .collect();
    articles.sort_unstable_by(|a, b| a.0.cmp(b.0));
    articles.push((&bom.sku, bom.article_id, model::UNIT));
    let mut pins = Vec::with_capacity(articles.len());
    for (sku, article, unit) in articles {
        let invalid = || {
            if unit == model::UNIT {
                Api::invalid(
                    "stock_unit_not_whole_ea",
                    "An article of this bill of materials is not kept in whole pieces",
                )
            } else {
                Api::invalid(
                    "unsupported_unit",
                    format!("{sku} is not kept in {unit}, the unit of the bill of materials"),
                )
            }
        };
        let article_id = article
            .map(|id| Uuid::from_bytes(id.bytes()))
            .filter(|id| !id.is_nil())
            .ok_or_else(invalid)?;
        let unit_roles_revision = article::stock_revision(bearer, scope, article_id, unit)
            .await
            .map_err(|status| match status {
                StatusCode::UNPROCESSABLE_ENTITY => invalid(),
                other => Api::from(other),
            })?;
        pins.push(UnitRolePin {
            sku: sku.clone(),
            article_id,
            unit_roles_revision,
        });
    }
    Ok(pins)
}

/// The release the run built. Without the right to read articles nobody named one, and the run
/// is recorded without it.
async fn article_version(
    pins: &[UnitRolePin],
    named: Option<Uuid>,
    bearer: &axum::http::HeaderValue,
    scope: Scope,
) -> Reply<Option<Built>> {
    let article = pins.last().ok_or_else(unavailable)?.article_id;
    let versions = match versions::read(bearer, scope, article).await {
        Ok(versions) => versions,
        Err(StatusCode::FORBIDDEN) if named.is_none() => return Ok(None),
        Err(status) => return Err(status.into()),
    };
    match versions.built(article, named) {
        Ok(built) => Ok(Some(built)),
        Err(NotBuilt::Unknown) if named.is_none() => Ok(None),
        Err(NotBuilt::Unknown) => Err(Api::invalid(
            "article_version_unknown",
            "The article has no such released version",
        )),
        Err(NotBuilt::Ambiguous) => Err(Api::invalid(
            "article_version_required",
            "The article has several released versions; name the one that was built",
        )),
    }
}

impl Actuals {
    fn normalize(&mut self) -> Reply<()> {
        let planned = pieces(&self.planned_output).filter(|n| *n > 0);
        let good = pieces(&self.good_output).filter(|n| *n > 0);
        let (Some(planned), Some(good), Some(shortfall)) =
            (planned, good, pieces(&self.unexplained_shortfall))
        else {
            return Err(invalid_actuals());
        };
        if self.unit != model::UNIT
            || planned.checked_sub(good) != Some(shortfall)
            || !valid_sku(&self.sku)
            || !valid_revision(&self.revision)
            || self.bom_version < 1
            || self.warehouse_id.is_nil()
            || self.location_id.is_nil()
            || !(1..=MAX_INPUTS).contains(&self.inputs.len())
        {
            return Err(invalid_actuals());
        }
        self.inputs.sort_unstable_by(|a, b| a.sku.cmp(&b.sku));
        if self.inputs.windows(2).any(|xs| xs[0].sku == xs[1].sku)
            || self.inputs.iter().any(|input| {
                !valid_sku(&input.sku)
                    || input.sku == self.sku
                    || input
                        .revision
                        .as_deref()
                        .is_some_and(|pin| !valid_revision(pin))
                    || !input.valid_quantity()
            })
        {
            return Err(invalid_actuals());
        }
        Ok(())
    }

    /// The run uses exactly the parts of the bill of materials; how many is what was measured.
    fn check_bom(&self, bom: &model::BomDoc) -> Reply<()> {
        if bom.status != model::Status::Released || bom.source != model::Source::Authored {
            return Err(Api::not_found("No released authored BOM at this pin"));
        }
        if bom.version != self.bom_version {
            return Err(Api::conflict("bom_changed", "Expected BOM version differs"));
        }
        let mut lines: Vec<_> = bom.lines.iter().collect();
        lines.sort_unstable_by(|a, b| a.sku.cmp(&b.sku));
        if self.inputs.len() != lines.len()
            || self
                .inputs
                .iter()
                .zip(&lines)
                .any(|(input, line)| line.sku != input.sku || line.revision != input.revision)
        {
            return Err(Api::invalid(
                "stock_run_inputs_differ",
                "The inputs must be the direct parts of the released bill of materials",
            ));
        }
        for (input, line) in self.inputs.iter().zip(lines) {
            let unit = line.quantity.unit.as_str();
            if input.unit != unit {
                return Err(Api::invalid(
                    "unsupported_unit",
                    format!(
                        "{} is counted in {unit}. Give its quantity in {unit}.",
                        input.sku
                    ),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Key {
    // Both the stored raw BSON and the BSON query document use string UUIDs.
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    run_id: Uuid,
}

impl Key {
    fn verified(scope: Scope, run_id: Uuid) -> Reply<Self> {
        if run_id.is_nil() {
            return Err(Api::new(
                StatusCode::BAD_REQUEST,
                "invalid_run_id",
                "Expected a non-nil run ID",
            ));
        }
        Ok(Self {
            tenant_id: scope.tenant,
            organization_id: scope.organization,
            run_id,
        })
    }

    fn selector(&self) -> Reply<Document> {
        Ok(doc! {"_id": mongodb::bson::to_document(self).map_err(|_| unavailable())?})
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Saved {
    #[serde(rename = "_id")]
    key: Key,
    schema_version: i32,
    recorded_by: Uuid,
    /// Not recorded by older releases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recorded_at: Option<DateTime>,
    actuals: Actuals,
    unit_role_pins: Vec<UnitRolePin>,
    /// Not recorded by older releases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    article_version: Option<Built>,
}

#[derive(Serialize)]
struct Completion {
    #[serde(flatten)]
    key: Key,
    recorded_by: Uuid,
    recorded_at: Option<String>,
    #[serde(flatten)]
    actuals: Actuals,
    unit_role_pins: Vec<UnitRolePin>,
    #[serde(skip_serializing_if = "Option::is_none")]
    article_version: Option<Built>,
}

fn unavailable() -> Api {
    Api::from(StatusCode::SERVICE_UNAVAILABLE)
}

impl Saved {
    fn replay(self, scope: Scope, actuals: &Actuals) -> Reply<Completion> {
        if self.recorded_by != scope.actor || self.actuals != *actuals {
            return Err(Api::conflict(
                "stock_run_already_completed",
                "Run ID already has a completion with a different intent or actor",
            ));
        }
        self.view()
    }

    fn view(self) -> Reply<Completion> {
        if self.schema_version != SCHEMA || self.recorded_by.is_nil() {
            return Err(unavailable());
        }
        Ok(Completion {
            key: self.key,
            recorded_by: self.recorded_by,
            recorded_at: self
                .recorded_at
                .map(|at| at.try_to_rfc3339_string().map_err(|_| unavailable()))
                .transpose()?,
            actuals: self.actuals,
            unit_role_pins: self.unit_role_pins,
            article_version: self.article_version,
        })
    }
}

pub(crate) fn records(db: &Database) -> Collection<Saved> {
    db.collection_with_options(
        "stock_run_completions",
        CollectionOptions::builder()
            .read_concern(ReadConcern::majority())
            .write_concern(WriteConcern::majority())
            .build(),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Browse {
    sku: Option<String>,
    limit: Option<i64>,
}

#[derive(Serialize)]
struct Recent {
    items: Vec<Completion>,
}

/// The latest runs, newest first; of one article when named.
async fn recent(State(app): State<App>, headers: HeaderMap, uri: Uri) -> Reply<Json<Recent>> {
    let scope = structure::require(&app, &headers, READ)?;
    let browse: Browse = structure::query(&uri)?;
    let limit = browse.limit.unwrap_or(20);
    if !(1..=50).contains(&limit) || browse.sku.as_deref().is_some_and(|sku| !valid_sku(sku)) {
        return Err(Api::new(
            StatusCode::BAD_REQUEST,
            "invalid_query",
            "Expected an article SKU and a limit from 1 to 50",
        ));
    }
    let mut filter = doc! {
        "_id.tenant_id": scope.tenant.to_string(),
        "_id.organization_id": scope.organization.to_string(),
    };
    if let Some(sku) = browse.sku {
        filter.insert("actuals.sku", sku);
    }
    structure::within(async {
        let mut rows = app
            .stock_runs
            .find(filter)
            .sort(doc! {"recorded_at": -1, "_id": 1})
            .limit(limit)
            .await?;
        let mut items = Vec::new();
        while rows.advance().await? {
            items.push(rows.deserialize_current()?.view()?);
        }
        Ok(Json(Recent { items }))
    })
    .await
}

async fn get_completion(
    State(app): State<App>,
    headers: HeaderMap,
    Path(run_id): Path<Uuid>,
) -> Reply<Json<Completion>> {
    let scope = structure::require(&app, &headers, READ)?;
    let key = Key::verified(scope, run_id)?;
    structure::within(async {
        let saved = app
            .stock_runs
            .find_one(key.selector()?)
            .await?
            .ok_or_else(|| Api::not_found("No stock run completion in this scope"))?;
        Ok(Json(saved.view()?))
    })
    .await
}

async fn complete(
    State(app): State<App>,
    Path(run_id): Path<Uuid>,
    request: Request,
) -> Reply<(StatusCode, Json<Completion>)> {
    structure::require(&app, request.headers(), READ)?;
    let scope = structure::require(&app, request.headers(), COMPLETE)?;
    let bearer = structure::bearer(request.headers())?;
    let key = Key::verified(scope, run_id)?;
    let mut actuals: Actuals = structure::body(request).await?;
    actuals.normalize()?;
    structure::within(async {
        let records = &app.stock_runs;
        let selector = key.selector()?;
        if let Some(saved) = records.find_one(selector.clone()).await? {
            return Ok((StatusCode::OK, Json(saved.replay(scope, &actuals)?)));
        }
        let bom = structure::store::get(&app.boms, scope, &actuals.sku, &actuals.revision)
            .await?
            .ok_or_else(|| Api::not_found("No released authored BOM at this pin"))?;
        actuals.check_bom(&bom)?;
        let unit_role_pins = unit_role_pins(&bom, &bearer, scope).await?;
        let named = actuals
            .article_version_id
            .or(bom.version_id.map(|id| Uuid::from_bytes(id.bytes())));
        let article_version = article_version(&unit_role_pins, named, &bearer, scope).await?;
        let saved = Saved {
            key,
            schema_version: SCHEMA,
            recorded_by: scope.actor,
            recorded_at: Some(DateTime::now()),
            actuals,
            unit_role_pins,
            article_version,
        };
        match records.insert_one(&saved).await {
            Ok(_) => Ok((StatusCode::CREATED, Json(saved.view()?))),
            Err(error) if matches!(&*error.kind, ErrorKind::Write(WriteFailure::WriteError(write)) if write.code == 11000) => {
                let prior = records.find_one(selector).await?.ok_or_else(unavailable)?;
                Ok((StatusCode::OK, Json(prior.replay(scope, &saved.actuals)?)))
            }
            Err(error) => Err(error.into()),
        }
    }).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::structure::engine::fixtures::bom;
    use serde_json::json;

    /// Three lamps of 2.35 M cable and one socket each.
    fn actuals(cable: serde_json::Value) -> Actuals {
        let mut cable = cable;
        cable["sku"] = json!("CABLE");
        cable["revision"] = json!(null);
        serde_json::from_value(json!({
            "sku": "LAMP", "revision": "A", "bom_version": 1,
            "warehouse_id": Uuid::from_u128(1), "location_id": Uuid::from_u128(2),
            "unit": "EA", "planned_output": "3", "good_output": "3",
            "unexplained_shortfall": "0",
            "inputs": [cable, {"sku": "SOCKET", "revision": null, "quantity": "3"}],
        }))
        .unwrap()
    }

    #[test]
    fn a_run_uses_a_measured_part_in_its_unit() {
        let mut lamp = bom("LAMP", "A", &[("CABLE", None, 1), ("SOCKET", None, 1)]);
        lamp.lines[0].quantity = Quantity::parse("2.35", "M").unwrap();
        lamp.version = 1;
        let mut run = actuals(json!({"quantity": "7.05", "unit": "M"}));
        assert!(run.normalize().is_ok());
        assert!(run.check_bom(&lamp).is_ok());
        // A run without a unit, as older ones are stored, is one of pieces.
        let answer = serde_json::to_value(&run).unwrap();
        assert_eq!(answer["inputs"][0]["unit"], "M");
        assert_eq!(answer["inputs"][1]["unit"], "EA");
        let refused = actuals(json!({"quantity": "7"})).check_bom(&lamp);
        assert_eq!(
            refused.unwrap_err().detail(),
            "CABLE is counted in M. Give its quantity in M."
        );
        for (quantity, unit) in [
            ("7.0005", "M"),
            ("7.050", "M"),
            ("0", "M"),
            ("1000000.5", "M"),
            ("7.05", "EA"),
            ("7", "m"),
        ] {
            let mut run = actuals(json!({"quantity": quantity, "unit": unit}));
            assert!(run.normalize().is_err(), "{quantity} {unit}");
        }
    }
}
