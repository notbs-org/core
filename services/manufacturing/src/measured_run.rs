//! Released material definitions, planned requirements and immutable measured KG actuals.

mod planning;

use crate::{
    App,
    bom::{article, valid_revision, valid_sku},
    structure::{Api, Reply, bearer, body, path_key, require, within},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    routing::{get, post, put},
};
use mongodb::{
    Collection, Database,
    bson::{Document, doc},
    error::{ErrorKind, WriteFailure},
    options::{CollectionOptions, ReadConcern, WriteConcern},
};
use nabs_article_catalog::NewDocumentUse;
use nabs_identity::Scope;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeSet;
use uuid::Uuid;

const READ: &str = "manufacturing.measured-run.read";
const RELEASE: &str = "manufacturing.measured-run.release";
const COMPLETE: &str = "manufacturing.measured-run.complete";
const SCHEMA: i32 = 1;
const MAX_INPUTS: usize = 16;
const MAX_RESIDUES: usize = 8;
const MICROS_PER_UNIT: u128 = 1_000_000;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/v1/manufacturing/measured-definitions/{sku}/{revision}",
            get(get_definition).put(release),
        )
        .route(
            "/v1/manufacturing/measured-definitions/{sku}/{revision}/planned-yield",
            put(planning::set_yield),
        )
        .route(
            "/v1/manufacturing/measured-definitions/{sku}/{revision}/requirements:preview",
            post(planning::preview),
        )
        .route(
            "/v1/manufacturing/measured-runs/{run_id}/completion",
            get(get_completion).post(complete),
        )
        .layer(DefaultBodyLimit::max(16 * 1024))
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
struct Item {
    sku: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    revision: Option<String>,
}

impl Item {
    fn valid(&self) -> bool {
        valid_sku(&self.sku) && self.revision.as_deref().is_none_or(valid_revision)
    }
}

// Use the pinned Quantity wire vocabulary, restricted here to nonnegative KG.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Quantity {
    value: String,
    unit: String,
}

impl Quantity {
    fn micros(&self) -> Option<u128> {
        if self.unit != "KG" {
            return None;
        }
        decimal_micros(&self.value)
    }
}

fn decimal_micros(value: &str) -> Option<u128> {
    let (whole, fraction) = match value.split_once('.') {
        Some((whole, fraction)) if !fraction.is_empty() && !fraction.ends_with('0') => {
            (whole, fraction)
        }
        Some(_) => return None,
        None => (value, ""),
    };
    if !(1..=18).contains(&whole.len())
        || (whole != "0" && whole.starts_with('0'))
        || fraction.len() > 6
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    format!("{whole}{fraction:0<6}").parse().ok()
}

#[derive(Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    Input,
    GoodOutput,
    StockableResidue,
}

#[derive(Clone, Deserialize, Serialize)]
struct Pin {
    item: Item,
    role: Role,
    article_id: Uuid,
    unit_roles_revision: i32,
    stock_increment: Quantity,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Define {
    inputs: Vec<Item>,
    stockable_residues: Vec<String>,
}

impl Define {
    fn normalize(&mut self, good_sku: &str) -> Reply<()> {
        let mut skus = BTreeSet::from([good_sku]);
        if !(1..=MAX_INPUTS).contains(&self.inputs.len())
            || self.stockable_residues.len() > MAX_RESIDUES
            || self
                .inputs
                .iter()
                .any(|item| !item.valid() || !skus.insert(&item.sku))
            || self
                .stockable_residues
                .iter()
                .any(|sku| !valid_sku(sku) || !skus.insert(sku))
        {
            return Err(invalid_definition());
        }
        self.inputs.sort_unstable();
        self.stockable_residues.sort_unstable();
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct Definition {
    sku: String,
    revision: String,
    released_by: Uuid,
    materials: Vec<Pin>,
}

async fn pinned_materials(
    records: &Records,
    scope: Scope,
    bearer: &HeaderValue,
    good: Item,
    intent: &Define,
) -> Reply<Vec<Pin>> {
    let items = intent
        .inputs
        .iter()
        .cloned()
        .map(|item| (item, Role::Input))
        .chain([(good, Role::GoodOutput)])
        .chain(intent.stockable_residues.iter().cloned().map(|sku| {
            (
                Item {
                    sku,
                    revision: None,
                },
                Role::StockableResidue,
            )
        }));
    let items: Vec<_> = items.collect();
    let skus: Vec<_> = items.iter().map(|(item, _)| item.sku.clone()).collect();
    let facts = article::facts_many(bearer, scope, &skus).await?;
    let mut pins = Vec::with_capacity(items.len());
    for (item, role) in items {
        let article = facts
            .get(&item.sku)
            .and_then(Option::as_ref)
            .filter(|fact| {
                matches!(
                    fact.new_document_use,
                    NewDocumentUse::Allowed | NewDocumentUse::Discouraged
                )
            })
            .ok_or_else(invalid_definition)?;
        let roles = article::stock_roles(bearer, scope, article.id)
            .await
            .map_err(|status| {
                if status == StatusCode::UNPROCESSABLE_ENTITY {
                    invalid_definition()
                } else {
                    status.into()
                }
            })?;
        let increment = Quantity {
            unit: roles.stock.unit,
            value: roles.stock.increment,
        };
        if article.id.is_nil() || !increment.micros().is_some_and(|n| n > 0) {
            return Err(invalid_definition());
        }
        if let (Role::Input, Some(revision)) = (role, &item.revision) {
            let prior = read(
                &records.definitions,
                definition_key(scope, &item.sku, revision),
            )
            .await?
            .ok_or_else(invalid_definition)?;
            if !prior.view.materials.iter().any(|pin| {
                pin.role == Role::GoodOutput
                    && pin.item == item
                    && pin.article_id == article.id
                    && pin.stock_increment == increment
            }) {
                return Err(invalid_definition());
            }
        }
        pins.push(Pin {
            item,
            role,
            article_id: article.id,
            unit_roles_revision: roles.revision,
            stock_increment: increment,
        });
    }
    Ok(pins)
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Measurement {
    item: Item,
    quantity: Quantity,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Actuals {
    definition_sku: String,
    definition_revision: String,
    warehouse_id: Uuid,
    inputs: Vec<Measurement>,
    good_output: Quantity,
    stockable_residues: Vec<Measurement>,
    unexplained_variance: Quantity,
}

#[derive(Deserialize, Serialize)]
struct MaterialActual {
    pin: Pin,
    quantity: Quantity,
}

#[derive(Deserialize, Serialize)]
struct Completion {
    run_id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    recorded_by: Uuid,
    definition_sku: String,
    definition_revision: String,
    materials: Vec<MaterialActual>,
    unexplained_variance: Quantity,
}

impl Actuals {
    fn normalize(&mut self) -> Reply<()> {
        if !valid_sku(&self.definition_sku)
            || !valid_revision(&self.definition_revision)
            || self.warehouse_id.is_nil()
            || !(1..=MAX_INPUTS).contains(&self.inputs.len())
            || self.stockable_residues.len() > MAX_RESIDUES
        {
            return Err(invalid_actuals());
        }
        self.inputs.sort_unstable_by(|a, b| a.item.cmp(&b.item));
        self.stockable_residues
            .sort_unstable_by(|a, b| a.item.cmp(&b.item));
        Ok(())
    }

    fn measure(&self, definition: Definition) -> Reply<Vec<MaterialActual>> {
        let good = Item {
            sku: self.definition_sku.clone(),
            revision: Some(self.definition_revision.clone()),
        };
        let measured = self
            .inputs
            .iter()
            .map(|m| (&m.item, &m.quantity, Role::Input))
            .chain([(&good, &self.good_output, Role::GoodOutput)])
            .chain(
                self.stockable_residues
                    .iter()
                    .map(|m| (&m.item, &m.quantity, Role::StockableResidue)),
            );
        let mut inputs = 0;
        let mut outputs = 0;
        let mut materials = Vec::with_capacity(definition.materials.len());
        if definition.materials.len() != self.inputs.len() + 1 + self.stockable_residues.len() {
            return Err(invalid_actuals());
        }
        for (pin, (item, quantity, role)) in definition.materials.into_iter().zip(measured) {
            if &pin.item != item || pin.role != role {
                return Err(invalid_actuals());
            }
            let step = pin
                .stock_increment
                .micros()
                .filter(|n| *n > 0)
                .ok_or_else(unavailable)?;
            let value = quantity
                .micros()
                .filter(|n| *n > 0 && n.is_multiple_of(step))
                .ok_or_else(invalid_actuals)?;
            // Each term has at most 24 digits in microunits and a batch has at most 25 terms.
            if role == Role::Input {
                inputs += value;
            } else {
                outputs += value;
            }
            materials.push(MaterialActual {
                pin,
                quantity: quantity.clone(),
            });
        }
        if inputs
            .checked_sub(outputs)
            .zip(self.unexplained_variance.micros())
            .is_none_or(|(a, b)| a != b)
        {
            return Err(invalid_actuals());
        }
        Ok(materials)
    }
}

#[derive(Deserialize, Serialize)]
struct Record<I, V> {
    #[serde(rename = "_id")]
    key: Document,
    schema_version: i32,
    actor: Uuid,
    intent: I,
    view: V,
}

type DefinitionRecord = Record<Define, Definition>;
type CompletionRecord = Record<Actuals, Completion>;

#[derive(Clone)]
pub(crate) struct Records {
    definitions: Collection<DefinitionRecord>,
    completions: Collection<CompletionRecord>,
    planned_yields: Collection<planning::YieldRecord>,
}

impl Records {
    pub(crate) fn new(db: &Database) -> Self {
        fn collection<T: Send + Sync>(db: &Database, name: &str) -> Collection<T> {
            db.collection_with_options(
                name,
                CollectionOptions::builder()
                    .read_concern(ReadConcern::majority())
                    .write_concern(WriteConcern::majority())
                    .build(),
            )
        }
        Self {
            definitions: collection(db, "measured_run_definitions"),
            completions: collection(db, "measured_run_completions"),
            planned_yields: collection(db, "measured_run_planned_yields"),
        }
    }
}

fn scoped(scope: Scope) -> Document {
    doc! {"tenantId": scope.tenant.to_string(), "organizationId": scope.organization.to_string()}
}

fn definition_key(scope: Scope, sku: &str, revision: &str) -> Document {
    let mut key = scoped(scope);
    key.extend(doc! {"sku": sku, "revision": revision});
    key
}

fn run_key(scope: Scope, run_id: Uuid) -> Reply<Document> {
    if run_id.is_nil() {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let mut key = scoped(scope);
    key.insert("runId", run_id.to_string());
    Ok(key)
}

fn invalid_definition() -> Api {
    Api::invalid(
        "invalid_measured_definition",
        "Expected distinct usable Articles with positive KG stock increments and compatible input revisions",
    )
}

fn invalid_actuals() -> Api {
    Api::invalid(
        "invalid_measured_actuals",
        "Expected exact positive KG measurements at the pinned increments and a reconciled explicit variance",
    )
}

fn unavailable() -> Api {
    StatusCode::SERVICE_UNAVAILABLE.into()
}

type Written<V> = (StatusCode, Json<V>);

impl<I: PartialEq, V> Record<I, V> {
    fn replay(self, actor: Uuid, intent: &I) -> Reply<Written<V>> {
        if self.actor != actor || &self.intent != intent {
            return Err(Api::conflict(
                "measured_record_exists",
                "This immutable key already has a different intent or actor",
            ));
        }
        Ok((StatusCode::OK, Json(self.view)))
    }
}

async fn read<I: DeserializeOwned + Send + Sync, V: DeserializeOwned + Send + Sync>(
    records: &Collection<Record<I, V>>,
    key: Document,
) -> Reply<Option<Record<I, V>>> {
    let record = records.find_one(doc! {"_id": key}).await?;
    if record
        .as_ref()
        .is_some_and(|r| r.schema_version != SCHEMA || r.actor.is_nil())
    {
        return Err(unavailable());
    }
    Ok(record)
}

async fn insert<I, V>(
    records: &Collection<Record<I, V>>,
    key: Document,
    actor: Uuid,
    intent: I,
    view: V,
) -> Reply<Written<V>>
where
    I: DeserializeOwned + Serialize + PartialEq + Send + Sync,
    V: DeserializeOwned + Serialize + Send + Sync,
{
    let record = Record {
        key,
        schema_version: SCHEMA,
        actor,
        intent,
        view,
    };
    match records.insert_one(&record).await {
        Ok(_) => Ok((StatusCode::CREATED, Json(record.view))),
        Err(error) if matches!(&*error.kind, ErrorKind::Write(WriteFailure::WriteError(write)) if write.code == 11000) => {
            read(records, record.key)
                .await?
                .ok_or_else(unavailable)?
                .replay(actor, &record.intent)
        }
        Err(error) => Err(error.into()),
    }
}

async fn get_definition(
    State(app): State<App>,
    headers: HeaderMap,
    Path((sku, revision)): Path<(String, String)>,
) -> Reply<Json<Definition>> {
    let scope = require(&app, &headers, READ)?;
    let (sku, revision) = path_key(&sku, &revision)?;
    let key = definition_key(scope, &sku, &revision);
    within(async { released_definition(&app.measured_runs, key).await.map(Json) }).await
}

async fn released_definition(records: &Records, key: Document) -> Reply<Definition> {
    read(&records.definitions, key)
        .await?
        .map(|r| r.view)
        .ok_or_else(|| Api::not_found("No measured definition at this pin"))
}

async fn release(
    State(app): State<App>,
    Path((sku, revision)): Path<(String, String)>,
    request: Request,
) -> Reply<Written<Definition>> {
    require(&app, request.headers(), READ)?;
    let scope = require(&app, request.headers(), RELEASE)?;
    let bearer = bearer(request.headers())?;
    let (sku, revision) = path_key(&sku, &revision)?;
    let mut intent: Define = body(request).await?;
    intent.normalize(&sku)?;
    within(async {
        let records = &app.measured_runs;
        let key = definition_key(scope, &sku, &revision);
        if let Some(record) = read(&records.definitions, key.clone()).await? {
            return record.replay(scope.actor, &intent);
        }
        let good = Item {
            sku: sku.clone(),
            revision: Some(revision.clone()),
        };
        let materials = pinned_materials(records, scope, &bearer, good, &intent).await?;
        let view = Definition {
            sku,
            revision,
            released_by: scope.actor,
            materials,
        };
        insert(&records.definitions, key, scope.actor, intent, view).await
    })
    .await
}

async fn get_completion(
    State(app): State<App>,
    headers: HeaderMap,
    Path(run_id): Path<Uuid>,
) -> Reply<Json<Completion>> {
    let scope = require(&app, &headers, READ)?;
    let key = run_key(scope, run_id)?;
    within(async {
        read(&app.measured_runs.completions, key)
            .await?
            .map(|r| Json(r.view))
            .ok_or_else(|| Api::not_found("No measured completion at this run ID"))
    })
    .await
}

async fn complete(
    State(app): State<App>,
    Path(run_id): Path<Uuid>,
    request: Request,
) -> Reply<Written<Completion>> {
    require(&app, request.headers(), READ)?;
    let scope = require(&app, request.headers(), COMPLETE)?;
    let key = run_key(scope, run_id)?;
    let mut intent: Actuals = body(request).await?;
    intent.normalize()?;
    within(async {
        let records = &app.measured_runs;
        if let Some(record) = read(&records.completions, key.clone()).await? {
            return record.replay(scope.actor, &intent);
        }
        let definition_key =
            definition_key(scope, &intent.definition_sku, &intent.definition_revision);
        let definition = released_definition(records, definition_key).await?;
        let materials = intent.measure(definition)?;
        let view = Completion {
            run_id,
            tenant_id: scope.tenant,
            organization_id: scope.organization,
            recorded_by: scope.actor,
            warehouse_id: intent.warehouse_id,
            definition_sku: intent.definition_sku.clone(),
            definition_revision: intent.definition_revision.clone(),
            materials,
            unexplained_variance: intent.unexplained_variance.clone(),
        };
        insert(&records.completions, key, scope.actor, intent, view).await
    })
    .await
}
