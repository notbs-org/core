//! Shelf moves and what lies on each shelf of a warehouse.
use super::{Inventory, STOCK_READ, authorize, body, bounded, id, stock_item};
use crate::{
    stock_identity::CatalogStock,
    values::{count_unit, counted},
    warehouse::shelf::{self, OnShelf, ShelfContents, ShelfRefused},
};
use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::TryStreamExt;
use mongodb::bson::{Bson, Document, doc};
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Moving goods between shelves is putting them away.
const MOVE: &str = "inventory.warehouse-stock.place";
const MAX_PIECES: i32 = 1_000_000;

pub(super) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    router
        .route("/v1/inventory/shelf-moves", post(relocate))
        .route(
            "/v1/inventory/warehouses/{warehouse_id}/shelves",
            get(contents),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveRequest {
    command_id: Uuid,
    sku: String,
    #[serde(default)]
    product_revision: Option<String>,
    #[serde(default)]
    warehouse_id: Option<Uuid>,
    #[serde(default)]
    from_location_id: Option<Uuid>,
    #[serde(default)]
    to_location_id: Option<Uuid>,
    quantity: Quantity,
}

/// The shelves of one article in one warehouse after the move.
#[derive(Serialize)]
pub(crate) struct ArticleShelves {
    sku: String,
    product_revision: Option<String>,
    warehouse_id: Uuid,
    shelves: Vec<ShelfView>,
    unshelved: Quantity,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct ShelfView {
    location_id: Uuid,
    code: String,
    name: String,
    quantity: Quantity,
}

pub(crate) fn pieces(value: i32) -> Option<Quantity> {
    crate::order_receipt::pieces(value)
}

pub(crate) fn views(rows: Vec<OnShelf>) -> Option<Vec<ShelfView>> {
    rows.into_iter()
        .map(|row| {
            Some(ShelfView {
                location_id: row.location_id,
                code: row.code,
                name: row.name,
                quantity: pieces(row.pieces)?,
            })
        })
        .collect()
}

enum Failure {
    Status(StatusCode),
    Refused(ShelfRefused),
}

impl From<StatusCode> for Failure {
    fn from(status: StatusCode) -> Self {
        Self::Status(status)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        match self {
            Self::Status(status) => status.into_response(),
            Self::Refused(rule) => rule.problem(),
        }
    }
}

fn classify(error: mongodb::error::Error) -> Failure {
    match error.get_custom::<ShelfRefused>() {
        Some(rule) => Failure::Refused(rule.clone()),
        None => Failure::Status(super::storage_status(error)),
    }
}

/// The article's pool: in the named warehouse, or in the one warehouse that keeps it.
async fn pool(
    state: &Inventory,
    scope: nabs_identity::Scope,
    sku: &str,
    revision: Option<&str>,
    warehouse: Option<Uuid>,
) -> Result<Document, StatusCode> {
    if let Some(warehouse) = warehouse {
        return Ok(CatalogStock {
            tenant: scope.tenant,
            organization: scope.organization,
            warehouse,
            sku,
            revision,
        }
        .balance_id());
    }
    let filter = doc! {
        "_id.tenantId": scope.tenant.to_string(),
        "_id.organizationId": scope.organization.to_string(),
        "_id.catalogSku": sku,
        "_id.productRevision": revision.map_or(Bson::Null, |value| Bson::String(value.into())),
        "_id.unit": count_unit(),
    };
    let rows: Vec<Document> = bounded(async {
        state
            .db
            .collection::<Document>("balances")
            .find(filter)
            .projection(doc! {"_id": 1})
            .limit(2)
            .await?
            .try_collect()
            .await
    })
    .await?;
    match rows.as_slice() {
        [row] => row
            .get_document("_id")
            .cloned()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE),
        [] => Err(StatusCode::NOT_FOUND),
        _ => Err(StatusCode::UNPROCESSABLE_ENTITY),
    }
}

async fn relocate(
    State(state): State<Inventory>,
    headers: HeaderMap,
    payload: Result<Json<MoveRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ArticleShelves>), Failure> {
    let scope = authorize(&state.auth, &headers, MOVE)?;
    if scope.actor.is_nil() {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let request = body(payload)?;
    let item = stock_item(request.sku, request.product_revision)?;
    let quantity = counted(&request.quantity, MAX_PIECES)
        .filter(|pieces| *pieces > 0)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let warehouse = request.warehouse_id.map(id).transpose()?;
    let pool = pool(
        &state,
        scope,
        &item.sku,
        item.revision.as_deref(),
        warehouse,
    )
    .await?;
    let command = shelf::Move {
        command_id: id(request.command_id)?,
        pool: pool.clone(),
        from: request.from_location_id.map(id).transpose()?,
        to: request.to_location_id.map(id).transpose()?,
        pieces: quantity,
    };
    let created = super::bounded_with(shelf::relocate(&state.db, scope, command), classify).await?;
    let (rows, unshelved) = bounded(shelf::of_pool(&state.db, &pool)).await?;
    let warehouse_id = pool
        .get_str("warehouseId")
        .ok()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let view = ArticleShelves {
        sku: item.sku,
        product_revision: item.revision,
        warehouse_id,
        shelves: views(rows).ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        unshelved: pieces(unshelved).ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
    };
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(view)))
}

#[derive(Serialize)]
struct WarehouseShelves {
    warehouse_id: Uuid,
    shelves: Vec<ShelfContentsView>,
}

#[derive(Serialize)]
struct ShelfContentsView {
    location_id: Uuid,
    code: String,
    name: String,
    articles: Vec<ArticleOnShelf>,
}

#[derive(Serialize)]
struct ArticleOnShelf {
    sku: String,
    product_revision: Option<String>,
    quantity: Quantity,
}

fn contents_view(shelf: ShelfContents) -> Option<ShelfContentsView> {
    Some(ShelfContentsView {
        location_id: shelf.location_id,
        code: shelf.code,
        name: shelf.name,
        articles: shelf
            .articles
            .into_iter()
            .map(|article| {
                Some(ArticleOnShelf {
                    sku: article.sku,
                    product_revision: article.product_revision,
                    quantity: pieces(article.pieces)?,
                })
            })
            .collect::<Option<_>>()?,
    })
}

async fn contents(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(warehouse): Path<Uuid>,
) -> Result<Json<WarehouseShelves>, StatusCode> {
    let scope = authorize(&state.auth, &headers, STOCK_READ)?;
    let warehouse = id(warehouse)?;
    let shelves = bounded(shelf::of_warehouse(&state.db, scope, warehouse))
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(WarehouseShelves {
        warehouse_id: warehouse,
        shelves: shelves
            .into_iter()
            .map(contents_view)
            .collect::<Option<_>>()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
    }))
}
