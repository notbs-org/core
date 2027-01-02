//! What a Sales order can ship and its shipments. Reads never write; a shipment is an explicit,
//! idempotent command.
use super::{
    Command, MAX_LINES, MAX_PIECES, MAX_SERIAL_NUMBERS, OpenLine, Rejected, Shipment,
    ShippedQuantity, articles, serial_number,
};
use crate::warehouse::shelf::ShelfRefused;
use crate::{
    order_receipt::pieces,
    query::{Inventory, authorize, authorize_named},
    values::counted,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use nabs_owner_http::problem::Problem;
use nabs_values::Quantity;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, time::Duration};
use uuid::Uuid;

pub(super) const READ: &str = "inventory.reservation.read";
pub(super) const SHIP: &str = "inventory.shipment.write";
/// A shipment names up to 50 lines and 200 serial numbers.
const BODY_LIMIT: usize = 64 * 1024;
const DB_TIME: Duration = Duration::from_secs(8);

pub(crate) fn routes(router: Router<Inventory>) -> Router<Inventory> {
    let units = super::instances::routes(super::changes::routes(super::building::routes(router)));
    let units = super::maintenance::routes(super::warranty::routes(super::cases::routes(units)));
    super::parcels::routes(super::tools::routes(units)).route(
        "/v1/inventory/sales-orders/{order_id}/shipments",
        get(read_order)
            .post(ship)
            .layer(DefaultBodyLimit::max(BODY_LIMIT)),
    )
}

pub(super) fn id(value: &str) -> Result<Uuid, StatusCode> {
    Uuid::try_parse(value)
        .ok()
        .filter(|id| !id.is_nil() && id.hyphenated().to_string() == value)
        .ok_or(StatusCode::BAD_REQUEST)
}

fn status(error: &mongodb::error::Error) -> StatusCode {
    if let Some(rule) = error.get_custom::<ShelfRefused>() {
        return rule.status();
    }
    match error.get_custom::<Rejected>() {
        Some(Rejected::NotFound) => StatusCode::NOT_FOUND,
        Some(Rejected::Conflict | Rejected::SerialShipped(_)) => StatusCode::CONFLICT,
        Some(Rejected::OverShipment | Rejected::SerialNumbers(_)) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        Some(Rejected::Inconsistent) | None => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// A refused shipment; serial number refusals say what to correct.
fn refusal(error: &mongodb::error::Error) -> Response {
    if let Some(problem) = ShelfRefused::of(error) {
        return problem;
    }
    let detail = match error.get_custom::<Rejected>() {
        Some(Rejected::SerialNumbers(rule)) => (*rule).to_owned(),
        Some(Rejected::SerialShipped(serial)) => {
            format!("Serial number {serial} was already shipped for this article")
        }
        _ => return status(error).into_response(),
    };
    Problem::new(status(error))
        .with_detail(&detail)
        .into_response()
}

pub(super) async fn bounded<T>(
    operation: impl Future<Output = mongodb::error::Result<T>>,
) -> Result<T, StatusCode> {
    tokio::time::timeout(DB_TIME, operation)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|error| status(&error))
}

#[derive(Debug, PartialEq, Serialize)]
struct ShipmentLineView {
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    versions: Vec<PickView>,
    quantity: Quantity,
    shipped_total: Quantity,
    ordered: Quantity,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    serials: Vec<SerialView>,
}

#[derive(Debug, PartialEq, Serialize)]
struct PickView {
    article_version: crate::order_receipt::http::VersionView,
    quantity: Quantity,
}

/// One shipped unit by its serial number.
#[derive(Debug, PartialEq, Serialize)]
struct SerialView {
    serial_number: String,
    /// The delivered unit; absent for units shipped before delivery records.
    #[serde(skip_serializing_if = "Option::is_none")]
    instance_id: Option<String>,
}

/// A recorded shipment: its delivery note number and what left per line.
#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct ShipmentView {
    shipment_id: Uuid,
    sales_order_id: Uuid,
    delivery_note_number: String,
    shipped_at: String,
    shipped_by: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    shipped_by_name: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    parcels: Vec<super::parcels::Parcel>,
    lines: Vec<ShipmentLineView>,
}

impl ShipmentView {
    /// Names the delivered unit of each shipped serial number.
    pub(super) async fn with_instances(
        mut self,
        db: &mongodb::Database,
        scope: nabs_identity::Scope,
    ) -> mongodb::error::Result<Self> {
        if self.lines.iter().all(|line| line.serials.is_empty()) {
            return Ok(self);
        }
        let ids = super::instances::of_shipment(db, scope, &self.shipment_id.to_string()).await?;
        for line in &mut self.lines {
            for serial in &mut line.serials {
                serial.instance_id = ids
                    .get(&(line.sku.clone(), serial.serial_number.clone()))
                    .cloned();
            }
        }
        Ok(self)
    }

    pub(super) fn of(shipment: &Shipment) -> Option<Self> {
        Some(Self {
            shipment_id: shipment.key.shipment_id,
            sales_order_id: shipment.sales_order_id,
            delivery_note_number: shipment.delivery_note_number.clone(),
            shipped_at: shipment.shipped_at.try_to_rfc3339_string().ok()?,
            shipped_by: shipment.actor_id,
            shipped_by_name: shipment.actor_name.clone(),
            parcels: shipment.parcels.clone(),
            lines: shipment
                .lines
                .iter()
                .map(|line| {
                    Some(ShipmentLineView {
                        versions: line
                            .versions
                            .iter()
                            .map(|pick| {
                                Some(PickView {
                                    article_version: (&pick.article_version).into(),
                                    quantity: pieces(pick.quantity)?,
                                })
                            })
                            .collect::<Option<_>>()?,
                        line_id: line.line_id,
                        sku: line.sku.clone(),
                        product_revision: line.product_revision.clone(),
                        quantity: pieces(line.quantity)?,
                        shipped_total: pieces(line.shipped_total)?,
                        ordered: pieces(line.ordered)?,
                        serials: line
                            .serials
                            .iter()
                            .map(|serial| SerialView {
                                serial_number: serial.serial_number.clone(),
                                instance_id: None,
                            })
                            .collect(),
                    })
                })
                .collect::<Option<_>>()?,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShipLine {
    line_id: String,
    quantity: Quantity,
    /// One per unit of a serial-numbered article.
    #[serde(default)]
    serial_numbers: Vec<String>,
    #[serde(default)]
    serials: Vec<Assigned>,
    /// The shelf the pieces are handed over from.
    #[serde(default)]
    location_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assigned {
    serial_number: String,
    version_id: String,
    #[serde(default)]
    components: Vec<super::components::Component>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ship {
    command_id: String,
    /// The day the goods left, when they are booked later.
    #[serde(default)]
    shipped_on: Option<String>,
    lines: Vec<ShipLine>,
}

impl Ship {
    fn lines(&self) -> Result<Vec<ShippedQuantity>, StatusCode> {
        if !(1..=MAX_LINES).contains(&self.lines.len()) {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut lines: Vec<ShippedQuantity> = Vec::with_capacity(self.lines.len());
        let mut serials = BTreeSet::new();
        for line in &self.lines {
            let line_id = id(&line.line_id)?;
            if lines.iter().any(|other| other.line_id == line_id) {
                return Err(StatusCode::BAD_REQUEST);
            }
            if !line.serials.is_empty() && !line.serial_numbers.is_empty() {
                return Err(StatusCode::BAD_REQUEST);
            }
            let version_ids = line
                .serials
                .iter()
                .map(|item| id(&item.version_id).map(|id| id.to_string()))
                .collect::<Result<_, _>>()?;
            let serial_numbers = line
                .serial_numbers
                .iter()
                .chain(line.serials.iter().map(|item| &item.serial_number))
                .map(|serial| serial_number(serial).filter(|serial| serials.insert(serial.clone())))
                .collect::<Option<Vec<_>>>()
                .ok_or(StatusCode::BAD_REQUEST)?;
            lines.push(ShippedQuantity {
                components: if line.serials.iter().all(|s| s.components.is_empty()) {
                    Vec::new()
                } else {
                    line.serials.iter().map(|s| s.components.clone()).collect()
                },
                line_id,
                quantity: counted(&line.quantity, MAX_PIECES).ok_or(StatusCode::BAD_REQUEST)?,
                serial_numbers,
                version_ids,
                location_id: line.location_id.as_deref().map(id).transpose()?,
            });
        }
        if serials.len() > MAX_SERIAL_NUMBERS {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(lines)
    }
}

async fn ship(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(order_id): Path<String>,
    payload: Result<Json<Ship>, JsonRejection>,
) -> Result<Response, StatusCode> {
    let (scope, actor_name) = authorize_named(&state.auth, &headers, SHIP)?;
    if scope.actor.is_nil() {
        return Err(StatusCode::FORBIDDEN);
    }
    let order_id = id(&order_id)?;
    let Json(request) = payload.map_err(|_| StatusCode::BAD_REQUEST)?;
    let lines = request.lines()?;
    // Ask Master Data which of the shipped articles are serial-numbered, before the transaction.
    let rows = bounded(super::order_rows(
        &state.db,
        scope.tenant,
        scope.organization,
        order_id,
        None,
    ))
    .await?;
    let skus = rows
        .iter()
        .filter_map(OpenLine::of)
        .filter(|row| lines.iter().any(|line| line.line_id == row.line_id))
        .map(|row| row.sku)
        .collect();
    let serial_numbered = articles::serial_numbered(&headers, scope, skus).await?;
    let command = Command {
        scope,
        order_id,
        shipment_id: id(&request.command_id)?,
        lines,
        shipped_on: request
            .shipped_on
            .as_deref()
            .map(crate::values::past_day)
            .transpose()?,
        actor_name,
        serial_numbered,
    };
    if command.lines.iter().any(|line| !line.components.is_empty()) {
        authorize(&state.auth, &headers, "inventory.instance.read")?;
        tokio::time::timeout(
            DB_TIME,
            super::components::verify_shipment(&state.db, &headers, &command),
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??;
    }
    let (shipment, created) =
        match tokio::time::timeout(DB_TIME, super::ship(&state.db, &command)).await {
            Err(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
            Ok(Err(error)) => return Ok(refusal(&error)),
            Ok(Ok(recorded)) => recorded,
        };
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(shipment)).into_response())
}

#[derive(Debug, PartialEq, Serialize)]
struct LineView {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    reserved_versions: Vec<PickView>,
    line_id: Uuid,
    sku: String,
    product_revision: Option<String>,
    ordered: Quantity,
    shipped: Quantity,
    /// Reserved for the line and ready to ship.
    ready: Quantity,
    /// Still waiting for stock.
    outstanding: Quantity,
    /// Master Data marks the article serial-numbered: ship one serial number per unit.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    serial_numbered: bool,
    /// Serial numbers of assembled units of the line that have not shipped yet, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    serial_numbers: Vec<String>,
}

/// What an order's lines can ship and what they shipped.
#[derive(Debug, PartialEq, Serialize)]
struct OrderShipments {
    sales_order_id: Uuid,
    lines: Vec<LineView>,
    shipments: Vec<ShipmentView>,
}

fn line_view(line: &OpenLine, serial_numbered: &BTreeSet<String>) -> Option<LineView> {
    Some(LineView {
        reserved_versions: line
            .reserved_versions
            .iter()
            .map(|p| {
                Some(PickView {
                    article_version: (&p.article_version).into(),
                    quantity: pieces(p.quantity)?,
                })
            })
            .collect::<Option<_>>()?,
        line_id: line.line_id,
        sku: line.sku.clone(),
        product_revision: line.product_revision.clone(),
        ordered: pieces(line.ordered())?,
        shipped: pieces(line.shipped)?,
        ready: pieces(line.reserved)?,
        outstanding: pieces(line.outstanding)?,
        serial_numbered: serial_numbered.contains(&line.sku),
        serial_numbers: Vec::new(),
    })
}

async fn read_order(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(order_id): Path<String>,
) -> Result<Json<OrderShipments>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let order_id = id(&order_id)?;
    let db = &state.db;
    let (rows, recorded, mut assembled) = bounded(async {
        let rows = super::order_rows(db, scope.tenant, scope.organization, order_id, None).await?;
        let mut assembled = crate::assembly::serial_numbers_by_line(db, scope, order_id).await?;
        let mut recorded = Vec::new();
        for shipment in super::of_order(db, scope, order_id).await? {
            for line in &shipment.lines {
                if let Some(numbers) = assembled.get_mut(&line.line_id) {
                    numbers.retain(|n| !line.serials.iter().any(|s| &s.serial_number == n));
                }
            }
            let view =
                ShipmentView::of(&shipment).ok_or_else(|| super::reject(Rejected::Inconsistent))?;
            recorded.push(view.with_instances(db, scope).await?);
        }
        Ok((rows, recorded, assembled))
    })
    .await?;
    if rows.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    let broken = StatusCode::SERVICE_UNAVAILABLE;
    let open = rows
        .iter()
        .filter(|row| !row.contains_key("cancellation"))
        .map(OpenLine::of)
        .collect::<Option<Vec<_>>>()
        .ok_or(broken)?;
    // Best effort: without an answer from Master Data no line asks for serial numbers, and a
    // shipment that needs them is refused with a clear message.
    let ready = open
        .iter()
        .filter(|line| line.reserved > 0)
        .map(|line| line.sku.clone())
        .collect();
    let serial_numbered = articles::serial_numbered(&headers, scope, ready)
        .await
        .unwrap_or_default();
    let lines = open
        .iter()
        .map(|line| {
            line_view(line, &serial_numbered).map(|mut view| {
                view.serial_numbers = assembled.remove(&line.line_id).unwrap_or_default();
                view
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(broken)?;
    Ok(Json(OrderShipments {
        sales_order_id: order_id,
        lines,
        shipments: recorded,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shipment_names_each_line_once_in_whole_pieces() {
        let parse = |value: serde_json::Value| {
            serde_json::from_value::<Ship>(value)
                .map_err(|_| StatusCode::BAD_REQUEST)
                .and_then(|ship| ship.lines())
        };
        let line = |quantity: &str| serde_json::json!({"line_id": Uuid::from_u128(6), "quantity": {"value": quantity, "unit": "EA"}});
        let command = |lines| serde_json::json!({"command_id": Uuid::from_u128(1), "lines": lines});
        assert_eq!(
            parse(command(serde_json::json!([line("2")]))).unwrap(),
            [ShippedQuantity {
                line_id: Uuid::from_u128(6),
                quantity: 2,
                serial_numbers: Vec::new(),
                version_ids: Vec::new(),
                components: Vec::new(),
                location_id: None,
            }]
        );
        let numbered = |serials: serde_json::Value| {
            command(serde_json::json!([{"line_id": Uuid::from_u128(6),
                "quantity": {"value": "2", "unit": "EA"}, "serial_numbers": serials}]))
        };
        assert_eq!(
            parse(numbered(serde_json::json!([" M-1 ", "M-2"]))).unwrap()[0].serial_numbers,
            ["M-1", "M-2"]
        );
        for bad in [
            command(serde_json::json!([])),
            command(serde_json::json!([line("0")])),
            command(serde_json::json!([line("1.5")])),
            command(serde_json::json!([line("2"), line("1")])),
            serde_json::json!({"command_id": Uuid::from_u128(1), "lines": [line("1")], "tenant_id": "x"}),
            numbered(serde_json::json!(["M-1", " M-1"])),
            numbered(serde_json::json!(["M-1", ""])),
            numbered(serde_json::json!(["M-1", "x".repeat(65)])),
        ] {
            assert_eq!(
                parse(bad.clone()).err(),
                Some(StatusCode::BAD_REQUEST),
                "{bad}"
            );
        }
    }
}
