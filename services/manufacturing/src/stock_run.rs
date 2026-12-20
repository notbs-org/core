//! Standalone completion against the existing released BOM owner. Inventory
//! independently decides whether the recorded batch can post to physical stock.

use crate::{
    App,
    bom::{article, valid_revision, valid_sku},
    structure::{self, Api, Reply, model},
};
use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use mongodb::{
    Collection, Database,
    bson::{Document, doc},
    error::{ErrorKind, WriteFailure},
    options::{CollectionOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const PATH: &str = "/v1/manufacturing/stock-runs/{run_id}/completion";
const READ: &str = "manufacturing.stock-run.read";
const COMPLETE: &str = "manufacturing.stock-run.complete";
const SCHEMA: i32 = 1;
const MAX_INPUTS: usize = 32;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route(PATH, get(get_completion).post(complete))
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
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Input {
    sku: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    revision: Option<String>,
    quantity: String,
}

fn pieces(text: &str) -> Option<u32> {
    let value = text.parse::<u32>().ok()?;
    (value <= model::MAX_PIECES && value.to_string() == text).then_some(value)
}

fn invalid_actuals() -> Api {
    Api::invalid(
        "invalid_stock_run_actuals",
        "Expected exact whole EA measurements and an explicit good-output shortfall",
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
        .map(|line| (&line.sku, line.article_id))
        .collect();
    articles.sort_unstable_by(|a, b| a.0.cmp(b.0));
    articles.push((&bom.sku, bom.article_id));
    let mut pins = Vec::with_capacity(articles.len());
    for (sku, article) in articles {
        let invalid = || {
            Api::invalid(
                "stock_unit_not_whole_ea",
                "Every BOM input and output needs an explicit EA stock unit with increment 1",
            )
        };
        let article_id = article
            .map(|id| Uuid::from_bytes(id.bytes()))
            .filter(|id| !id.is_nil())
            .ok_or_else(invalid)?;
        let unit_roles_revision = article::whole_ea_revision(bearer, scope, article_id)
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

impl Actuals {
    fn normalize(&mut self) -> Reply<u32> {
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
                    || !pieces(&input.quantity).is_some_and(|n| n > 0)
            })
        {
            return Err(invalid_actuals());
        }
        Ok(planned)
    }

    fn check_bom(&self, bom: &model::BomDoc, planned: u32) -> Reply<()> {
        if bom.status != model::Status::Released || bom.source != model::Source::Authored {
            return Err(Api::not_found("No released authored BOM at this pin"));
        }
        if bom.version != self.bom_version {
            return Err(Api::conflict("bom_changed", "Expected BOM version differs"));
        }
        let mut lines: Vec<_> = bom.lines.iter().collect();
        lines.sort_unstable_by(|a, b| a.sku.cmp(&b.sku));
        if self.inputs.len() != lines.len()
            || self.inputs.iter().zip(lines).any(|(input, line)| {
                line.unit != self.unit
                    || line.sku != input.sku
                    || line.revision != input.revision
                    || line.pieces.checked_mul(planned) != pieces(&input.quantity)
            })
        {
            return Err(Api::invalid(
                "stock_run_inputs_differ",
                "Measured inputs must match the released direct inputs for the planned batch",
            ));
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
    actuals: Actuals,
    unit_role_pins: Vec<UnitRolePin>,
}

#[derive(Serialize)]
struct Completion {
    #[serde(flatten)]
    key: Key,
    recorded_by: Uuid,
    #[serde(flatten)]
    actuals: Actuals,
    unit_role_pins: Vec<UnitRolePin>,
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
            actuals: self.actuals,
            unit_role_pins: self.unit_role_pins,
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
    let planned = actuals.normalize()?;
    structure::within(async {
        let records = &app.stock_runs;
        let selector = key.selector()?;
        if let Some(saved) = records.find_one(selector.clone()).await? {
            return Ok((StatusCode::OK, Json(saved.replay(scope, &actuals)?)));
        }
        let bom = structure::store::get(&app.boms, scope, &actuals.sku, &actuals.revision)
            .await?
            .ok_or_else(|| Api::not_found("No released authored BOM at this pin"))?;
        actuals.check_bom(&bom, planned)?;
        let unit_role_pins = unit_role_pins(&bom, &bearer, scope).await?;
        let saved = Saved {
            key,
            schema_version: SCHEMA,
            recorded_by: scope.actor,
            actuals,
            unit_role_pins,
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
