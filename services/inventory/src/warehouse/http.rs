use super::{
    Layout, Location, MAX_PAGE, Reject, Warehouse, directory, journal,
    order_admission::{self, settlement},
    relocation, reservation, stock, store, transfer, usage, valid_code, valid_name,
};
use crate::{
    netting,
    query::{Inventory, authorize},
};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header, uri::Authority},
    routing::{get, post},
};
use mongodb::error::Result as MongoResult;
use serde::{Deserialize, Deserializer, Serialize};
use std::{future::Future, time::Duration};
use uuid::Uuid;

mod count;
mod fulfillment;
mod kanban;
pub(crate) mod shelf;

pub(super) const READ: &str = "inventory.warehouse.read";
const WRITE: &str = "inventory.warehouse.write";
const STOCK_READ: &str = "inventory.warehouse-stock.read";
const DIRECTORY_READ: &str = "inventory.warehouse-stock.directory.read";
const PLACE_STOCK: &str = "inventory.warehouse-stock.place";
const TRANSFER_STOCK: &str = "inventory.warehouse-stock.transfer";
const REVERSE_TRANSFER: &str = "inventory.warehouse-stock.reverse";
const READ_JOURNAL: &str = "inventory.warehouse-stock.journal.read";
const RESERVE_STOCK: &str = "inventory.warehouse-stock.reserve";
const READ_RESERVATION: &str = "inventory.warehouse-stock.reservation.read";
const SETTLE_RESERVATION: &str = "inventory.warehouse-stock.settle";

pub(crate) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    let router = shelf::routes(router);
    super::assistant_tools::routes(fulfillment::routes(kanban::routes(count::routes(router))))
        .route(
            "/v1/inventory/order-admissions/{order_id}/{line_id}",
            get(get_order_admission).put(admit_order),
        )
        .route(
            "/v1/inventory/order-admissions/{order_id}/{line_id}/settlement",
            get(get_order_settlement)
                .put(settle_order)
                // This command echoes up to 256 exact bin commitments.
                .layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route("/v1/inventory/warehouses", get(warehouses).post(create))
        .route("/v1/inventory/stock", get(stock_directory))
        .route(
            "/v1/inventory/warehouses/{warehouse_id}",
            get(warehouse).put(edit),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/locations",
            get(locations).post(create_location),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/locations/{location_id}",
            get(location).put(edit_location),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/bin-usage",
            get(bin_usage),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/stock",
            get(observe_stock),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/stock-placements",
            post(place_stock),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/stock-movements",
            get(stock_movements),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/stock-transfers",
            post(transfer_stock),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/stock-transfers/{transfer_id}",
            get(inter_warehouse_transfer),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/stock-transfers/{transfer_id}/reversals",
            post(reverse_transfer),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/stock-reservations",
            post(reserve_stock),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/stock-reservations/{reservation_id}",
            get(get_reservation),
        )
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/stock-reservations/{reservation_id}/settlement",
            axum::routing::put(settle_reservation),
        )
}

pub(super) async fn bounded<T>(
    operation: impl Future<Output = MongoResult<T>>,
) -> Result<T, StatusCode> {
    bounded_with(operation, storage_status).await
}

pub(super) fn storage_status(error: mongodb::error::Error) -> StatusCode {
    match error.get_custom::<Reject>() {
        Some(Reject::Missing) => StatusCode::NOT_FOUND,
        Some(Reject::Conflict) => StatusCode::CONFLICT,
        Some(Reject::Invalid) => StatusCode::BAD_REQUEST,
        None => StatusCode::SERVICE_UNAVAILABLE,
    }
}

pub(super) async fn bounded_with<T, E: From<StatusCode>>(
    operation: impl Future<Output = MongoResult<T>>,
    classify: impl FnOnce(mongodb::error::Error) -> E,
) -> Result<T, E> {
    tokio::time::timeout(Duration::from_secs(8), operation)
        .await
        .map_err(|_| E::from(StatusCode::SERVICE_UNAVAILABLE))?
        .map_err(classify)
}

async fn get_order_admission(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((order, line)): Path<(Uuid, Uuid)>,
) -> Result<Json<order_admission::Admission>, StatusCode> {
    let scope = authorize(&state.auth, &headers, "inventory.reservation.read")?;
    bounded(order_admission::lookup(
        &state.db,
        scope,
        id(order)?,
        id(line)?,
        None,
        order_admission::Kind::Terminal,
    ))
    .await?
    .map(Json)
    .ok_or(StatusCode::NOT_FOUND)
}

async fn admit_order(
    State(state): State<Inventory>,
    Extension(peer): Extension<Option<Authority>>,
    headers: HeaderMap,
    Path((order, line)): Path<(Uuid, Uuid)>,
    payload: Result<Json<order_admission::Command>, JsonRejection>,
) -> Result<(StatusCode, Json<order_admission::Admission>), StatusCode> {
    admit_with_kind(
        state,
        peer,
        headers,
        order,
        line,
        payload,
        order_admission::Kind::Terminal,
    )
    .await
}

async fn admit_with_kind(
    state: Inventory,
    peer: Option<Authority>,
    headers: HeaderMap,
    order: Uuid,
    line: Uuid,
    payload: Result<Json<order_admission::Command>, JsonRejection>,
    kind: order_admission::Kind,
) -> Result<(StatusCode, Json<order_admission::Admission>), StatusCode> {
    let scope = authorize(&state.auth, &headers, RESERVE_STOCK)?;
    let (order, line) = (id(order)?, id(line)?);
    let command = body(payload)?;
    id(command.warehouse_id)?;
    revision(command.expected_warehouse_revision)?;
    if command.expected_order_revision == 0 {
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some(saved) = bounded(order_admission::lookup(
        &state.db,
        scope,
        order,
        line,
        Some(&command),
        kind,
    ))
    .await?
    {
        return Ok(acknowledge((saved, false)));
    }
    let peer = peer.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?
        .clone();
    let revision = command.expected_order_revision;
    let confirmed = match kind {
        order_admission::Kind::Terminal => {
            order_admission::read_confirmed(peer, scope, bearer, order, line, revision).await
        }
        order_admission::Kind::Partial => {
            order_admission::read_partial(peer, scope, bearer, order, line, revision).await
        }
    }?;
    bounded(order_admission::admit(
        &state.db, scope, command, confirmed, kind,
    ))
    .await
    .map(acknowledge)
}

fn body<T>(value: Result<Json<T>, JsonRejection>) -> Result<T, StatusCode> {
    value
        .map(|Json(value)| value)
        .map_err(|error| match error.status() {
            StatusCode::UNPROCESSABLE_ENTITY => StatusCode::BAD_REQUEST,
            status => status,
        })
}

fn id(id: Uuid) -> Result<Uuid, StatusCode> {
    if id.is_nil() {
        Err(StatusCode::BAD_REQUEST)
    } else {
        Ok(id)
    }
}

fn name(name: &str) -> Result<(), StatusCode> {
    valid_name(name)
        .then_some(())
        .ok_or(StatusCode::BAD_REQUEST)
}

fn code(code: &str) -> Result<(), StatusCode> {
    valid_code(code)
        .then_some(())
        .ok_or(StatusCode::BAD_REQUEST)
}

fn revision(revision: i32) -> Result<i32, StatusCode> {
    (revision > 0)
        .then_some(revision)
        .ok_or(StatusCode::BAD_REQUEST)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Browse {
    prefix: String,
    after: String,
    limit: Option<usize>,
}

impl Browse {
    fn limit(&self) -> Result<usize, StatusCode> {
        for value in [&self.prefix, &self.after] {
            if !value.is_empty() {
                code(value)?;
            }
        }
        page_limit(self.limit)
    }
}

fn page_limit(limit: Option<usize>) -> Result<usize, StatusCode> {
    let limit = limit.unwrap_or(MAX_PAGE);
    (1..=MAX_PAGE)
        .contains(&limit)
        .then_some(limit)
        .ok_or(StatusCode::BAD_REQUEST)
}

#[derive(Serialize)]
struct Page<T> {
    rows: Vec<T>,
    next_after: Option<String>,
}

impl<T> Page<T> {
    fn new(mut rows: Vec<T>, limit: usize, code: impl Fn(&T) -> &str) -> Self {
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        Self {
            next_after: rows.last().filter(|_| has_more).map(|row| code(row).into()),
            rows,
        }
    }
}

async fn warehouses(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Query(browse): Query<Browse>,
) -> Result<Json<Page<Warehouse>>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let limit = browse.limit()?;
    let rows = bounded(store::list(
        &state.db,
        scope,
        &browse.prefix,
        &browse.after,
        (limit + 1) as i64,
    ))
    .await?;
    Ok(Json(Page::new(rows, limit, |row| &row.code)))
}

async fn warehouse(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
) -> Result<Json<Warehouse>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let layout = bounded(store::load(&state.db, &store::key(scope, id(warehouse)?))).await?;
    Ok(Json(layout.warehouse))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateWarehouse {
    code: String,
    name: String,
    adopt_warehouse_id: Option<Uuid>,
}

async fn create(
    State(state): State<Inventory>,
    headers: HeaderMap,
    payload: Result<Json<CreateWarehouse>, JsonRejection>,
) -> Result<(StatusCode, Json<Warehouse>), StatusCode> {
    let scope = authorize(&state.auth, &headers, WRITE)?;
    let request = body(payload)?;
    code(&request.code)?;
    name(&request.name)?;
    let warehouse = request
        .adopt_warehouse_id
        .map(id)
        .transpose()?
        .unwrap_or_else(Uuid::new_v4);
    let known = state.stock_warehouse.is_some_and(|known| {
        (known.tenant, known.organization, known.id)
            == (scope.tenant, scope.organization, warehouse)
    });
    let layout = Layout::new(
        warehouse,
        request.code,
        request.name,
        request.adopt_warehouse_id.is_some(),
    );
    bounded(store::create(
        &state.db,
        store::key(scope, warehouse),
        layout,
        known,
    ))
    .await
    .map(|warehouse| (StatusCode::CREATED, Json(warehouse)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditWarehouse {
    expected_revision: i32,
    name: String,
    active: bool,
}

async fn edit(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
    payload: Result<Json<EditWarehouse>, JsonRejection>,
) -> Result<Json<Warehouse>, StatusCode> {
    let scope = authorize(&state.auth, &headers, WRITE)?;
    let request = body(payload)?;
    name(&request.name)?;
    let command = store::Edit::Warehouse {
        name: request.name,
        active: request.active,
    };
    let layout = bounded(store::edit(
        &state.db,
        store::key(scope, id(warehouse)?),
        revision(request.expected_revision)?,
        command,
    ))
    .await?;
    Ok(Json(layout.warehouse))
}

#[derive(Serialize)]
struct Locations {
    warehouse_revision: i32,
    #[serde(flatten)]
    page: Page<Location>,
}

#[derive(Serialize)]
struct LocationView {
    warehouse_revision: i32,
    #[serde(flatten)]
    location: Location,
}

impl LocationView {
    fn from_layout(layout: &Layout, location: Uuid) -> Result<Self, StatusCode> {
        Ok(Self {
            warehouse_revision: layout.warehouse.revision,
            location: layout
                .location(location)
                .map_err(|_| StatusCode::NOT_FOUND)?
                .clone(),
        })
    }
}

async fn bin_usage(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
) -> Result<Json<usage::Usage>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    authorize(&state.auth, &headers, DIRECTORY_READ)?;
    bounded(usage::read(&state.db, scope, id(warehouse)?))
        .await
        .map(Json)
}

async fn locations(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
    Query(browse): Query<Browse>,
) -> Result<Json<Locations>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let limit = browse.limit()?;
    let layout = bounded(store::load(&state.db, &store::key(scope, id(warehouse)?))).await?;
    let mut rows: Vec<_> = layout
        .locations
        .into_iter()
        .filter(|row| row.code.starts_with(&browse.prefix) && row.code > browse.after)
        .collect();
    rows.sort_unstable_by(|a, b| a.code.cmp(&b.code));
    Ok(Json(Locations {
        warehouse_revision: layout.warehouse.revision,
        page: Page::new(rows, limit, |row| &row.code),
    }))
}

async fn location(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((warehouse, location)): Path<(Uuid, Uuid)>,
) -> Result<Json<LocationView>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let layout = bounded(store::load(&state.db, &store::key(scope, id(warehouse)?))).await?;
    LocationView::from_layout(&layout, id(location)?).map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateLocation {
    expected_revision: i32,
    code: String,
    name: String,
    parent_id: Option<Uuid>,
    capacity: Option<usage::Capacity>,
}

async fn create_location(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
    payload: Result<Json<CreateLocation>, JsonRejection>,
) -> Result<(StatusCode, Json<LocationView>), StatusCode> {
    let scope = authorize(&state.auth, &headers, WRITE)?;
    let request = body(payload)?;
    code(&request.code)?;
    name(&request.name)?;
    let location = Uuid::new_v4();
    let command = store::Edit::CreateLocation {
        id: location,
        code: request.code,
        name: request.name,
        parent_id: request.parent_id.map(id).transpose()?,
        capacity: request.capacity,
    };
    let layout = bounded(store::edit(
        &state.db,
        store::key(scope, id(warehouse)?),
        revision(request.expected_revision)?,
        command,
    ))
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(LocationView::from_layout(&layout, location)?),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditLocation {
    expected_revision: i32,
    name: String,
    parent_id: Option<Uuid>,
    active: bool,
    #[serde(default, deserialize_with = "capacity_change")]
    capacity: Option<Option<usage::Capacity>>,
}

// Older clients omit the field. Only an explicit null clears the saved limit.
fn capacity_change<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Option<Option<usage::Capacity>>, D::Error> {
    Option::deserialize(input).map(Some)
}

#[test]
fn older_edits_preserve_capacity_and_only_null_clears_it() {
    use serde_json::json;
    let mut body = json!({"expected_revision": 5, "name": "Rack", "active": true});
    let edit = |value| serde_json::from_value::<EditLocation>(value);
    assert!(edit(body.clone()).unwrap().capacity.is_none());
    body["capacity"] = json!(null);
    assert!(matches!(edit(body.clone()).unwrap().capacity, Some(None)));
    body["capacity"] = json!({"value": "25", "unit": "EA"});
    let saved = edit(body.clone()).unwrap().capacity.flatten().unwrap();
    assert_eq!(serde_json::to_value(saved).unwrap(), body["capacity"]);
    for (n, unit) in [("0", "EA"), ("1.5", "EA"), ("2", "KG")] {
        body["capacity"] = json!({"value": n, "unit": unit});
        assert!(edit(body.clone()).is_err());
    }
}

async fn edit_location(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((warehouse, location)): Path<(Uuid, Uuid)>,
    payload: Result<Json<EditLocation>, JsonRejection>,
) -> Result<Json<LocationView>, StatusCode> {
    let scope = authorize(&state.auth, &headers, WRITE)?;
    let request = body(payload)?;
    name(&request.name)?;
    let location = id(location)?;
    let command = store::Edit::UpdateLocation {
        id: location,
        name: request.name,
        parent_id: request.parent_id.map(id).transpose()?,
        active: request.active,
        capacity: request.capacity,
    };
    let layout = bounded(store::edit(
        &state.db,
        store::key(scope, id(warehouse)?),
        revision(request.expected_revision)?,
        command,
    ))
    .await?;
    LocationView::from_layout(&layout, location).map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StockQuery {
    sku: String,
    revision: Option<String>,
    location_id: Option<Uuid>,
}

fn stock_item(sku: String, revision: Option<String>) -> Result<netting::Item, StatusCode> {
    let item = netting::Item { sku, revision };
    item.valid().then_some(item).ok_or(StatusCode::BAD_REQUEST)
}

async fn observe_stock(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
    Query(query): Query<StockQuery>,
) -> Result<Json<stock::Observation>, StatusCode> {
    let scope = authorize(&state.auth, &headers, STOCK_READ)?;
    let item = stock_item(query.sku, query.revision)?;
    let location = query.location_id.map(id).transpose()?;
    bounded(stock::observe(
        &state.db,
        scope,
        id(warehouse)?,
        item,
        location,
    ))
    .await
    .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectoryQuery {
    sku: Option<String>,
    sku_prefix: Option<String>,
    revision: Option<String>,
    warehouse_id: Option<Uuid>,
    location_id: Option<Uuid>,
    placement: Option<directory::Placement>,
    include_empty: Option<bool>,
    sort: Option<directory::Sort>,
    order: Option<directory::Order>,
    after: Option<String>,
    limit: Option<usize>,
}

impl DirectoryQuery {
    fn filter(self) -> Result<directory::Filter, StatusCode> {
        let sku = match (self.sku, self.sku_prefix) {
            (Some(sku), None) => Some((sku, true)),
            (None, Some(prefix)) => Some((prefix, false)),
            (None, None) => None,
            _ => return Err(StatusCode::BAD_REQUEST),
        };
        if self.revision.is_some() && !sku.as_ref().is_some_and(|(_, exact)| *exact) {
            return Err(StatusCode::BAD_REQUEST);
        }
        if self.location_id.is_some() && matches!(self.placement, Some(directory::Placement::Pool))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        let sku = sku
            .map(|(sku, exact)| {
                let item = stock_item(sku, self.revision.clone())?;
                Ok::<_, StatusCode>(if exact {
                    directory::Sku::Exact(item.sku)
                } else {
                    directory::Sku::Prefix(item.sku)
                })
            })
            .transpose()?;
        Ok(directory::Filter {
            sku,
            revision: self.revision,
            warehouse: self.warehouse_id.map(id).transpose()?,
            location: self.location_id.map(id).transpose()?,
            placement: self.placement,
            include_empty: self.include_empty.unwrap_or(false),
            sort: self.sort.unwrap_or(directory::Sort::Article),
            order: self.order.unwrap_or(directory::Order::Asc),
        })
    }
}

async fn stock_directory(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Query(query): Query<DirectoryQuery>,
) -> Result<Json<directory::Page>, StatusCode> {
    let scope = authorize(&state.auth, &headers, DIRECTORY_READ)?;
    let limit = page_limit(query.limit)?;
    let after = query
        .after
        .as_deref()
        .map(journal::decode_cursor)
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let filter = query.filter()?;
    bounded(directory::list(&state.db, scope, filter, after, limit))
        .await
        .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalQuery {
    after: Option<String>,
    limit: Option<usize>,
}

async fn stock_movements(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
    Query(query): Query<JournalQuery>,
) -> Result<Json<journal::Page>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ_JOURNAL)?;
    let after = query
        .after
        .as_deref()
        .map(journal::decode_cursor)
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    bounded(journal::list(
        &state.db,
        scope,
        id(warehouse)?,
        after,
        page_limit(query.limit)?,
    ))
    .await
    .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlaceStock {
    movement_id: Uuid,
    location_id: Uuid,
    expected_revision: i32,
    sku: String,
    revision: Option<String>,
    direction: stock::Direction,
    quantity: String,
}

async fn place_stock(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
    payload: Result<Json<PlaceStock>, JsonRejection>,
) -> Result<(StatusCode, Json<stock::Posted>), StatusCode> {
    let scope = authorize(&state.auth, &headers, PLACE_STOCK)?;
    let request = body(payload)?;
    let command = stock::Placement {
        movement_id: id(request.movement_id)?,
        location_id: id(request.location_id)?,
        expected_revision: revision(request.expected_revision)?,
        item: stock_item(request.sku, request.revision)?,
        direction: request.direction,
        quantity: netting::positive(&request.quantity).ok_or(StatusCode::BAD_REQUEST)?,
    };
    bounded(stock::place(&state.db, scope, id(warehouse)?, command))
        .await
        .map(acknowledge)
}

fn acknowledge<T>((result, created): (T, bool)) -> (StatusCode, Json<T>) {
    (
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(result),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferStock {
    movement_id: Uuid,
    source_location_id: Uuid,
    destination_location_id: Uuid,
    expected_revision: i32,
    destination_warehouse_id: Option<Uuid>,
    destination_expected_revision: Option<i32>,
    sku: String,
    revision: Option<String>,
    #[serde(rename = "unit", default)]
    _unit: crate::Unit,
    quantity: String,
    business_reference: String,
    #[serde(default, deserialize_with = "posting_reason")]
    reason: Option<String>,
}

fn posting_reason<'de, D: Deserializer<'de>>(value: D) -> Result<Option<String>, D::Error> {
    String::deserialize(value).map(Some)
}

async fn inter_warehouse_transfer(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((warehouse, movement)): Path<(Uuid, Uuid)>,
) -> Result<Json<relocation::Detail>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ_JOURNAL)?;
    bounded(relocation::get(
        &state.db,
        scope,
        id(warehouse)?,
        id(movement)?,
    ))
    .await
    .map(Json)
}

async fn transfer_stock(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
    payload: Result<Json<TransferStock>, JsonRejection>,
) -> Result<(StatusCode, Json<stock::Posted>), StatusCode> {
    let scope = authorize(&state.auth, &headers, TRANSFER_STOCK)?;
    let request = body(payload)?;
    let warehouse = id(warehouse)?;
    let source = id(request.source_location_id)?;
    let destination = id(request.destination_location_id)?;
    name(&request.business_reference)?;
    let movement_id = id(request.movement_id)?;
    let expected_revision = revision(request.expected_revision)?;
    let item = stock_item(request.sku, request.revision)?;
    let quantity = netting::positive(&request.quantity).ok_or(StatusCode::BAD_REQUEST)?;
    match (
        request.destination_warehouse_id,
        request.destination_expected_revision,
    ) {
        (None, None) => {
            if source == destination || request.reason.is_some() {
                return Err(StatusCode::BAD_REQUEST);
            }
            let command = transfer::Command {
                movement_id,
                expected_revision,
                action: transfer::Action::Transfer(transfer::Transfer {
                    source,
                    destination,
                    item,
                    quantity,
                    business_reference: request.business_reference,
                }),
            };
            bounded(transfer::post(&state.db, scope, warehouse, command))
                .await
                .map(acknowledge)
        }
        (Some(other), Some(other_revision)) if other != warehouse => {
            if let Some(reason) = &request.reason {
                name(reason)?;
            }
            let command = relocation::Relocation {
                movement_id,
                source: relocation::Site {
                    warehouse,
                    location: source,
                    expected_revision,
                },
                destination: relocation::Site {
                    warehouse: id(other)?,
                    location: destination,
                    expected_revision: revision(other_revision)?,
                },
                item,
                quantity,
                business_reference: request.business_reference,
                reason: request.reason,
            };
            bounded(relocation::post(&state.db, scope, command))
                .await
                .map(acknowledge)
        }
        _ => Err(StatusCode::BAD_REQUEST),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReverseTransfer {
    movement_id: Uuid,
    expected_revision: i32,
    reason: String,
}

async fn reverse_transfer(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((warehouse, original)): Path<(Uuid, Uuid)>,
    payload: Result<Json<ReverseTransfer>, JsonRejection>,
) -> Result<(StatusCode, Json<stock::Posted>), StatusCode> {
    let scope = authorize(&state.auth, &headers, REVERSE_TRANSFER)?;
    let request = body(payload)?;
    name(&request.reason)?;
    let command = transfer::Command {
        movement_id: id(request.movement_id)?,
        expected_revision: revision(request.expected_revision)?,
        action: transfer::Action::Reverse {
            original: id(original)?,
            reason: request.reason,
        },
    };
    bounded(transfer::post(&state.db, scope, id(warehouse)?, command))
        .await
        .map(acknowledge)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReserveStock {
    reservation_id: Uuid,
    location_id: Uuid,
    expected_revision: i32,
    sku: String,
    revision: Option<String>,
    quantity: String,
    business_reference: String,
}

async fn reserve_stock(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
    payload: Result<Json<ReserveStock>, JsonRejection>,
) -> Result<(StatusCode, Json<reservation::Allocation>), StatusCode> {
    let scope = authorize(&state.auth, &headers, RESERVE_STOCK)?;
    let request = body(payload)?;
    name(&request.business_reference)?;
    let hold = reservation::Hold {
        location_id: id(request.location_id)?,
        expected_revision: revision(request.expected_revision)?,
        item: stock_item(request.sku, request.revision)?,
        requested: netting::positive(&request.quantity).ok_or(StatusCode::BAD_REQUEST)?,
        business_reference: request.business_reference,
    };
    bounded(reservation::reserve(
        &state.db,
        scope,
        id(warehouse)?,
        id(request.reservation_id)?,
        hold,
    ))
    .await
    .map(acknowledge)
}

async fn get_order_settlement(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((order, line)): Path<(Uuid, Uuid)>,
) -> Result<Json<settlement::Lifecycle>, StatusCode> {
    let scope = authorize(&state.auth, &headers, "inventory.reservation.read")?;
    bounded(settlement::get(&state.db, scope, id(order)?, id(line)?))
        .await
        .map(Json)
}

async fn settle_order(
    State(state): State<Inventory>,
    Extension(peer): Extension<Option<Authority>>,
    headers: HeaderMap,
    Path((order, line)): Path<(Uuid, Uuid)>,
    payload: Result<Json<settlement::Command>, JsonRejection>,
) -> Result<(StatusCode, Json<settlement::Settlement>), StatusCode> {
    let scope = authorize(&state.auth, &headers, SETTLE_RESERVATION)?;
    let (order, line) = (id(order)?, id(line)?);
    let command = body(payload)?;
    if !command.valid() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if peer.is_none() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    bounded(settlement::close(&state.db, scope, order, line, command))
        .await
        .map(acknowledge)
}

async fn get_reservation(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((warehouse, reservation_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<reservation::Reservation>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ_RESERVATION)?;
    bounded(reservation::get(
        &state.db,
        scope,
        id(warehouse)?,
        id(reservation_id)?,
    ))
    .await
    .map(Json)
}

async fn settle_reservation(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((warehouse, reservation_id)): Path<(Uuid, Uuid)>,
    payload: Result<Json<reservation::Close>, JsonRejection>,
) -> Result<(StatusCode, Json<reservation::Settlement>), StatusCode> {
    let scope = authorize(&state.auth, &headers, SETTLE_RESERVATION)?;
    let command = body(payload)?;
    name(&command.reason)?;
    bounded(reservation::close(
        &state.db,
        scope,
        id(warehouse)?,
        id(reservation_id)?,
        command,
    ))
    .await
    .map(acknowledge)
}
