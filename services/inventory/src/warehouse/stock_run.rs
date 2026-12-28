//! Physical posting of standalone Manufacturing completions. No request
//! quantities reach Inventory's balance writer.

use super::{Reject, http::bounded_with, journal, stock, store};
use crate::{
    item,
    order_receipt::{ArticleVersion, releases, stock::INITIAL},
    owner_http, preview,
    query::Inventory,
    refusal, stock_admission,
};
use crate::{
    order_receipt::stocked_under,
    values::{count_unit, pieces_unit, shown},
};
use axum::{
    Extension, Json, Router,
    body::to_bytes,
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header, uri::Authority},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::FutureExt;
use mongodb::{
    ClientSession, Collection, Database,
    bson::{self, DateTime, Document, doc},
    error::{Error, Result},
    options::{CollectionOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use nabs_owner_http::{
    Method, Request as OwnerRequest, Scope as OwnerScope,
    hyper_transport::{JsonResponseError, check_no_store_json_response},
};
use nabs_service_runtime::config::{self, ConfigError};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{io, time::Duration};
use uuid::Uuid;

const PATH: &str = "/v1/inventory/stock-runs/{run_id}/posting";
const READ: &str = "inventory.stock-run.read";
const POST: &str = "inventory.stock-run.post";
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const LIMIT: usize = 16 * 1024;
pub(super) const MOVEMENT_KIND: &str = "stock-run-posting";

#[derive(Clone)]
pub(super) struct ManufacturingPeer(pub(super) Option<Authority>);

pub(crate) fn routes(router: Router<Inventory>) -> io::Result<Router<Inventory>> {
    let authority = match config::parse::<Authority>("INVENTORY_STOCK_RUN_MANUFACTURING_PEER") {
        Ok(peer)
            if !peer.host().is_empty()
                && peer.port_u16().is_some_and(|port| port > 0)
                && !peer.as_str().contains('@') =>
        {
            Some(peer)
        }
        Err(ConfigError::Missing(_)) => None,
        _ => {
            return Err(io::Error::other(
                "Inventory stock runs require a trusted host:port",
            ));
        }
    };
    Ok(router.merge(
        super::measured_run::routes(Router::new().route(PATH, get(read_posting).post(post_run)))
            .layer(Extension(ManufacturingPeer(authority))),
    ))
}

#[derive(Deserialize)]
struct Completion {
    run_id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    warehouse_id: Uuid,
    location_id: Uuid,
    sku: String,
    revision: String,
    unit: String,
    good_output: String,
    inputs: Vec<Input>,
    unit_role_pins: Vec<UnitRolePin>,
    /// Not recorded by an older Manufacturing.
    article_version: Option<BuiltVersion>,
}

#[derive(Deserialize)]
struct BuiltVersion {
    article_id: Uuid,
    version_id: Uuid,
    label: String,
}

#[derive(Deserialize)]
struct Input {
    sku: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    revision: Option<String>,
    /// Runs recorded before parts were measured have none.
    #[serde(default = "pieces_unit")]
    unit: String,
    quantity: String,
}

#[derive(Deserialize)]
struct UnitRolePin {
    sku: String,
    article_id: Uuid,
    unit_roles_revision: i32,
}

struct Batch {
    warehouse: Uuid,
    location: Uuid,
    deltas: Vec<Delta>,
    /// The release that was built, and the article's first one.
    version: Option<ArticleVersion>,
    initial: Option<ArticleVersion>,
    /// The built article has its first release and no other; asked when no release is named.
    only_first: bool,
}

struct Delta {
    item: item::Item,
    /// Steps of the item's unit.
    quantity: i32,
}

impl Completion {
    fn batch(self, scope: Scope, run: Uuid) -> std::result::Result<Batch, StatusCode> {
        if self.run_id != run
            || self.tenant_id != scope.tenant
            || self.organization_id != scope.organization
            || self.warehouse_id.is_nil()
            || self.location_id.is_nil()
            || self.unit != count_unit()
            || !(1..=32).contains(&self.inputs.len())
        {
            return Err(UNAVAILABLE);
        }
        let output = item::Item {
            sku: self.sku,
            revision: stocked_under(Some(self.revision)),
            unit: pieces_unit(),
        };
        let good = item::positive(&self.good_output, count_unit()).ok_or(UNAVAILABLE)?;
        if !output.valid() || self.inputs.windows(2).any(|xs| xs[0].sku >= xs[1].sku) {
            return Err(UNAVAILABLE);
        }
        let mut deltas = Vec::with_capacity(self.inputs.len() + 1);
        for input in self.inputs {
            let item = item::Item {
                sku: input.sku,
                revision: stocked_under(input.revision),
                unit: input.unit,
            };
            if !item.valid() || item.sku == output.sku {
                return Err(UNAVAILABLE);
            }
            let used = item::positive(&input.quantity, &item.unit).ok_or(UNAVAILABLE)?;
            deltas.push(Delta {
                item,
                quantity: -used,
            });
        }
        deltas.push(Delta {
            item: output,
            quantity: good,
        });
        if self.unit_role_pins.len() != deltas.len()
            || self.unit_role_pins.iter().zip(&deltas).any(|(pin, delta)| {
                pin.sku != delta.item.sku || pin.article_id.is_nil() || pin.unit_roles_revision < 0
            })
        {
            return Err(UNAVAILABLE);
        }
        let output = self.unit_role_pins.last().ok_or(UNAVAILABLE)?.article_id;
        let version = self.article_version.map(|version| ArticleVersion {
            article_id: version.article_id,
            version_id: version.version_id,
            label: version.label,
        });
        if version
            .as_ref()
            .is_some_and(|version| !version.valid() || version.article_id != output)
        {
            return Err(UNAVAILABLE);
        }
        Ok(Batch {
            warehouse: self.warehouse_id,
            location: self.location_id,
            deltas,
            initial: version.clone().filter(|v| v.label == INITIAL),
            version,
            only_first: false,
        })
    }
}

pub(super) async fn read_owner_completion<T: DeserializeOwned>(
    authority: &Authority,
    scope: Scope,
    bearer: &HeaderValue,
    path: String,
    limit: usize,
) -> std::result::Result<T, StatusCode> {
    let peer = owner_http::peer(authority.as_str(), authority.as_str())?;
    let request = OwnerRequest {
        method: Method::Get,
        path,
        query: None,
        body: None,
    };
    let reply = peer
        .send(
            bearer,
            OwnerScope {
                tenant_id: scope.tenant,
                organization_id: scope.organization,
            },
            request,
            limit,
            &[200],
        )
        .await;
    check_no_store_json_response(reply, limit, &[200]).map_err(|error| match error {
        JsonResponseError::Status(401) => StatusCode::UNAUTHORIZED,
        JsonResponseError::Status(403) => StatusCode::FORBIDDEN,
        JsonResponseError::Status(404) => StatusCode::NOT_FOUND,
        _ => UNAVAILABLE,
    })
}

#[derive(Debug, Deserialize, Serialize)]
struct Posting {
    run_id: Uuid,
    posting_id: Uuid,
    warehouse_id: Uuid,
    location_id: Uuid,
    posted_by: Uuid,
    posted_at: String,
    unit: String,
    movements: Vec<Movement>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Movement {
    movement_id: Uuid,
    #[serde(flatten, serialize_with = "item::with_unit")]
    item: item::Item,
    quantity: String,
}

#[derive(Deserialize, Serialize)]
struct Saved {
    #[serde(rename = "_id")]
    key: Document,
    schema_version: i32,
    posting: Posting,
}

impl Saved {
    fn view(self) -> Result<Posting> {
        if self.schema_version != stock::SCHEMA {
            return Err(Error::custom("Unsupported stock run posting"));
        }
        Ok(self.posting)
    }

    fn replay(self, scope: Scope) -> Result<(StatusCode, Json<Posting>)> {
        let posting = self.view()?;
        if posting.posted_by != scope.actor {
            return Err(Error::custom(Reject::Conflict));
        }
        Ok((StatusCode::OK, Json(posting)))
    }
}

fn postings(db: &Database) -> Collection<Saved> {
    db.collection("stock_run_postings")
}

pub(super) async fn provision(db: &Database) -> Result<()> {
    store::ensure_collection(db, postings(db).name()).await
}

pub(super) fn posting_key(scope: Scope, run_id: Uuid) -> Document {
    let mut key = preview::scoped(scope.tenant, scope.organization);
    key.insert("runId", run_id.to_string());
    key
}

async fn committed(db: &Database, key: &Document) -> Result<Option<Saved>> {
    let records = db.collection_with_options::<Saved>(
        "stock_run_postings",
        CollectionOptions::builder()
            .read_concern(ReadConcern::majority())
            .build(),
    );
    records.find_one(doc! {"_id": key}).await
}

pub(super) fn run_id(id: Uuid) -> std::result::Result<Uuid, StatusCode> {
    (!id.is_nil()).then_some(id).ok_or(StatusCode::BAD_REQUEST)
}

pub(super) fn status(error: Error) -> StatusCode {
    super::http::storage_status(error)
}

async fn read_posting(
    State(inventory): State<Inventory>,
    headers: HeaderMap,
    Path(run): Path<Uuid>,
) -> std::result::Result<Json<Posting>, StatusCode> {
    let scope = crate::query::authorize(&inventory.auth, &headers, READ)?;
    let key = posting_key(scope, run_id(run)?);
    bounded_with(
        async {
            committed(&inventory.db, &key)
                .await?
                .map(Saved::view)
                .transpose()
        },
        status,
    )
    .await?
    .map(Json)
    .ok_or(StatusCode::NOT_FOUND)
}

/// An input with less free stock at the run's location than it used.
#[derive(Clone, Debug, Serialize)]
struct Missing {
    #[serde(flatten, serialize_with = "item::with_unit")]
    item: item::Item,
    needed: String,
    free: String,
}

/// Why a posting was refused.
enum Refused {
    Status(StatusCode),
    Unit(String),
    Short(Vec<Missing>),
}

impl From<StatusCode> for Refused {
    fn from(status: StatusCode) -> Self {
        Self::Status(status)
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let missing = match self {
            Self::Status(status) => return status.into_response(),
            Self::Unit(detail) => return refusal::other_unit(&detail),
            Self::Short(missing) => missing,
        };
        let listed = missing
            .iter()
            .map(|row| {
                let unit = Some(&row.item.unit).filter(|unit| *unit != count_unit());
                let unit = unit.map_or_else(String::new, |unit| format!(" {unit}"));
                let (sku, needed, free) = (&row.item.sku, &row.needed, &row.free);
                format!("{sku}: {needed}{unit} needed, {free}{unit} free")
            })
            .collect::<Vec<_>>()
            .join("; ");
        // The same members as any problem, and which inputs are short.
        let body = serde_json::json!({
            "type": "https://notbs.org/problems/inventory-inputs-short",
            "title": "Not enough parts at this location", "status": 409,
            "detail": listed, "missing": missing,
        });
        let mut response = (StatusCode::CONFLICT, Json(body)).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        response
    }
}

fn refused(error: Error) -> Refused {
    if let Some(missing) = error.get_custom::<Vec<Missing>>() {
        return Refused::Short(missing.clone());
    }
    match stock_admission::refusal(&error) {
        Some(detail) => Refused::Unit(detail.to_owned()),
        None => status(error).into(),
    }
}

async fn post_run(
    State(inventory): State<Inventory>,
    Extension(ManufacturingPeer(peer)): Extension<ManufacturingPeer>,
    Path(run): Path<Uuid>,
    request: Request,
) -> std::result::Result<(StatusCode, Json<Posting>), Refused> {
    crate::query::authorize(&inventory.auth, request.headers(), READ)?;
    let scope = crate::query::authorize(&inventory.auth, request.headers(), POST)?;
    let run = run_id(run)?;
    let headers = empty_body(request).await?;
    let key = posting_key(scope, run);
    let db = &inventory.db;
    if let Some(saved) = bounded_with(committed(db, &key), status).await? {
        return saved.replay(scope).map_err(refused);
    }
    let peer = peer.ok_or(UNAVAILABLE)?;
    let bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let completion: Completion = read_owner_completion(
        &peer,
        scope,
        bearer,
        format!("/v1/manufacturing/stock-runs/{run}/completion"),
        LIMIT,
    )
    .await?;
    let output = completion
        .unit_role_pins
        .iter()
        .find(|pin| pin.sku == completion.sku)
        .map(|pin| pin.article_id)
        .ok_or(UNAVAILABLE)?;
    let sku = completion.sku.clone();
    let mut batch = completion.batch(scope, run)?;
    let owner = OwnerScope {
        tenant_id: scope.tenant,
        organization_id: scope.organization,
    };
    if batch.version.is_none() {
        batch.only_first = releases::only_first(&headers, owner, output).await;
    } else if batch.initial.is_none() {
        let company = (scope.tenant, scope.organization);
        // Who may not read articles still posts; the release stays unknown where it matters.
        let found = match releases::initial(&headers, company, &[sku]).await {
            Err(StatusCode::FORBIDDEN) => Default::default(),
            found => found?,
        };
        batch.initial = found
            .into_values()
            .next()
            .map(|version| bson::from_document(version).map_err(|_| UNAVAILABLE))
            .transpose()?;
    }
    bounded_with(post_batch(db, scope, run, key, batch), refused).await
}

pub(super) async fn empty_body(request: Request) -> std::result::Result<HeaderMap, StatusCode> {
    let (parts, body) = request.into_parts();
    tokio::time::timeout(Duration::from_secs(2), to_bytes(body, 0))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(parts.headers)
}

async fn post_batch(
    db: &Database,
    scope: Scope,
    run: Uuid,
    key: Document,
    batch: Batch,
) -> Result<(StatusCode, Json<Posting>)> {
    // Otherwise an article kept in another unit would look as if nothing of it were there.
    for delta in &batch.deltas {
        let pool = stock::stock_key(scope, batch.warehouse, &delta.item).balance_id();
        stock_admission::check_unit(db, &pool).await?;
    }
    let mut session = db.client().start_session().await?;
    session
        .start_transaction()
        .read_concern(ReadConcern::snapshot())
        .write_concern(WriteConcern::majority())
        .and_run((db, key, batch), |session, (db, key, batch)| {
            async move {
                let postings = postings(db);
                if let Some(saved) = postings
                    .find_one(doc! {"_id": &*key})
                    .session(&mut *session)
                    .await?
                {
                    return saved.replay(scope);
                }
                let posting = apply(db, session, scope, run, batch).await?;
                let saved = Saved {
                    key: key.clone(),
                    schema_version: stock::SCHEMA,
                    posting,
                };
                postings.insert_one(&saved).session(session).await?;
                Ok((StatusCode::CREATED, Json(saved.view()?)))
            }
            .boxed()
        })
        .await
}

async fn apply(
    db: &Database,
    session: &mut ClientSession,
    scope: Scope,
    run: Uuid,
    batch: &Batch,
) -> Result<Posting> {
    let warehouse = store::key(scope, batch.warehouse);
    let layout = store::load_for_update(db, &warehouse, session).await?;
    if !layout.warehouse.active
        || !layout
            .location(batch.location)
            .map_err(Error::custom)?
            .active
    {
        return Err(Error::custom(Reject::Conflict));
    }
    let posting = Uuid::new_v4();
    let at = DateTime::now();
    let ledger = store::ledger(db);
    let mut movements = Vec::with_capacity(batch.deltas.len());
    let mut missing = Vec::new();
    for delta in &batch.deltas {
        let pool = stock::stock_key(scope, batch.warehouse, &delta.item).balance_id();
        if delta.quantity < 0 {
            let needed = -delta.quantity;
            // Received pieces at no recorded location are in the workshop, too.
            if let Err(free) = stock::lose(db, session, &pool, batch.location, needed, true).await?
            {
                missing.push(Missing {
                    item: delta.item.clone(),
                    needed: shown(needed, &delta.item.unit),
                    free: shown(free, &delta.item.unit),
                });
            }
        } else if missing.is_empty() {
            let (version, initial) = (batch.version.as_ref(), batch.initial.as_ref());
            let version = stock::built_as(db, session, &pool, version, initial).await?;
            if version.is_none() {
                stock::note_release(db, session, &pool, batch.only_first).await?;
            }
            let output = [(version, delta.quantity)];
            stock::gain(db, session, &pool, batch.location, &output).await?;
        }
        if !missing.is_empty() {
            continue;
        }
        let movement = Uuid::new_v4();
        ledger
            .insert_one(doc! {
                "_id": {"stock": pool, "kind": MOVEMENT_KIND, "movementId": movement.to_string()},
                "schemaVersion": stock::SCHEMA, "postingId": posting.to_string(),
                "runId": run.to_string(), "locationId": batch.location.to_string(),
                "quantity": delta.quantity, "createdAt": at, "actor": scope.actor.to_string(),
            })
            .session(&mut *session)
            .await?;
        movements.push(Movement {
            movement_id: movement,
            item: delta.item.clone(),
            quantity: shown(delta.quantity, &delta.item.unit),
        });
    }
    if !missing.is_empty() {
        return Err(Error::custom(missing));
    }
    Ok(Posting {
        run_id: run,
        posting_id: posting,
        warehouse_id: batch.warehouse,
        location_id: batch.location,
        posted_at: journal::timestamp(at)?,
        posted_by: scope.actor,
        unit: count_unit().to_owned(),
        movements,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::Value;

    /// Posts a completion as Manufacturing answers it: the posting, or status and problem.
    pub(in crate::warehouse) async fn posted(
        db: &Database,
        scope: Scope,
        completion: Value,
    ) -> std::result::Result<Value, (StatusCode, Value)> {
        let completion: Completion = serde_json::from_value(completion).unwrap();
        let run = completion.run_id;
        let batch = completion.batch(scope, run).ok().unwrap();
        match post_batch(db, scope, run, posting_key(scope, run), batch).await {
            Ok((_, Json(posting))) => Ok(serde_json::to_value(posting).unwrap()),
            Err(error) => {
                let response = refused(error).into_response();
                let status = response.status();
                let body = to_bytes(response.into_body(), LIMIT).await.unwrap();
                Err((status, serde_json::from_slice(&body).unwrap()))
            }
        }
    }
}
