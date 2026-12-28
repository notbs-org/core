//! Shelf moves and what lies on each shelf of a warehouse.
use super::{Inventory, Refused, STOCK_READ, authorize, body, bounded, id, item_in};
use crate::{
    item::Item,
    stock_identity::CatalogStock,
    values::{amount, steps},
    warehouse::shelf::{self, OnShelf, ShelfContents, ShelfRefused},
};
use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use futures_util::TryStreamExt;
use mongodb::bson::{Document, doc};
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Moving goods between shelves is putting them away.
const MOVE: &str = "inventory.warehouse-stock.place";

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

pub(crate) fn views(rows: Vec<OnShelf>, unit: &str) -> Option<Vec<ShelfView>> {
    rows.into_iter()
        .map(|row| {
            Some(ShelfView {
                location_id: row.location_id,
                code: row.code,
                name: row.name,
                quantity: amount(row.pieces, unit)?,
            })
        })
        .collect()
}

fn classify(error: mongodb::error::Error) -> Refused {
    match ShelfRefused::of(&error) {
        Some(problem) => problem.into(),
        None => super::refused(error),
    }
}

/// The article's pool: in the named warehouse, or in the one warehouse that keeps it.
async fn pool(
    state: &Inventory,
    scope: nabs_identity::Scope,
    item: &Item,
    warehouse: Option<Uuid>,
) -> Result<Document, StatusCode> {
    if let Some(warehouse) = warehouse {
        return Ok(CatalogStock {
            tenant: scope.tenant,
            organization: scope.organization,
            warehouse,
            sku: &item.sku,
            revision: item.revision.as_deref(),
            unit: &item.unit,
        }
        .balance_id());
    }
    let filter = doc! {
        "_id.tenantId": scope.tenant.to_string(),
        "_id.organizationId": scope.organization.to_string(),
        "_id.catalogSku": &item.sku,
        "_id.productRevision": &item.revision,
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
        [row] => {
            let mut pool = row
                .get_document("_id")
                .cloned()
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            // As the command names it; the stock refuses another unit than its own.
            pool.insert("unit", &item.unit);
            Ok(pool)
        }
        [] => Err(StatusCode::NOT_FOUND),
        _ => Err(StatusCode::UNPROCESSABLE_ENTITY),
    }
}

async fn relocate(
    State(state): State<Inventory>,
    headers: HeaderMap,
    payload: Result<Json<MoveRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ArticleShelves>), Refused> {
    let scope = authorize(&state.auth, &headers, MOVE)?;
    if scope.actor.is_nil() {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let request = body(payload)?;
    let unit = request.quantity.unit.to_string();
    let item = item_in(request.sku, request.product_revision, unit)?;
    let quantity = steps(&request.quantity).ok_or(StatusCode::BAD_REQUEST)?;
    let warehouse = request.warehouse_id.map(id).transpose()?;
    let pool = pool(&state, scope, &item, warehouse).await?;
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
        warehouse_id,
        shelves: views(rows, &item.unit).ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        unshelved: amount(unshelved, &item.unit).ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        sku: item.sku,
        product_revision: item.revision,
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
                    quantity: amount(article.pieces, &article.unit)?,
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
