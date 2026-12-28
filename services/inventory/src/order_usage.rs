//! What one Sales order took out of the warehouse for good: the pieces shipped and the components
//! consumed for it, without what its own assembly orders built. Procurement reads this to say
//! what the order's material cost. A read only; nothing is written.
use crate::{
    assembly,
    query::{Inventory, authorize},
    shipment,
    values::amount,
};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use mongodb::bson::DateTime;
use nabs_values::Quantity;
use serde::Serialize;
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

pub(crate) const PATH: &str = "/v1/inventory/sales-orders/{order_id}/used-material";
const READ: &str = "inventory.reservation.read";
const DB_TIME: Duration = Duration::from_secs(5);

/// What was taken of an article for the order in steps of its unit, or built for it when
/// negative.
pub(crate) struct Taken {
    pub sku: String,
    pub unit: String,
    pub steps: i64,
    pub at: DateTime,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Used {
    order_id: Uuid,
    lines: Vec<Line>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Line {
    sku: String,
    quantity: Quantity,
    /// When the last of these pieces was taken.
    last_used_at: String,
}

/// The quantity per article, by SKU. An article the order built itself counts with its components
/// instead, also as long as it is not shipped.
fn used(taken: &[Taken]) -> Option<Vec<Line>> {
    let mut articles: BTreeMap<(&str, &str), (i64, Option<DateTime>)> = BTreeMap::new();
    for entry in taken {
        let (steps, last) = articles.entry((&entry.sku, &entry.unit)).or_default();
        *steps = steps.checked_add(entry.steps)?;
        if entry.steps > 0 {
            *last = (*last).max(Some(entry.at));
        }
    }
    articles
        .into_iter()
        .filter(|(_, (steps, _))| *steps > 0)
        .map(|((sku, unit), (steps, last))| {
            Some(Line {
                sku: sku.to_owned(),
                quantity: amount(steps, unit)?,
                last_used_at: last?.try_to_rfc3339_string().ok()?,
            })
        })
        .collect()
}

pub(crate) async fn get(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path(order_id): Path<String>,
) -> Result<Json<Used>, StatusCode> {
    let scope = authorize(&state.auth, &headers, READ)?;
    let order_id = Uuid::try_parse(&order_id)
        .ok()
        .filter(|id| !id.is_nil() && id.hyphenated().to_string() == order_id)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let read = async {
        let mut taken = shipment::taken(&state.db, scope, order_id).await?;
        taken.extend(assembly::taken(&state.db, scope, order_id).await?);
        Ok::<_, mongodb::error::Error>(taken)
    };
    let lines = tokio::time::timeout(DB_TIME, read)
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|taken| used(&taken))
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(Used { order_id, lines }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_built_machine_counts_with_its_components() {
        let taken = |sku: &str, steps: i64, second: i64| Taken {
            sku: sku.into(),
            unit: "EA".into(),
            steps,
            at: DateTime::from_millis(second * 1000),
        };
        let lines = |taken: &[Taken]| -> Vec<(String, String, String)> {
            used(taken)
                .unwrap()
                .into_iter()
                .map(|line| (line.sku, line.quantity.value.to_string(), line.last_used_at))
                .collect()
        };
        let line = |sku: &str, pieces: &str, at: &str| (sku.into(), pieces.into(), at.into());
        // Three machines of two motors each were built for the order, one more came from stock.
        let mut order = vec![
            taken("MOTOR", 6, 1),
            taken("MACHINE", -3, 1),
            taken("MOTOR", 1, 3),
        ];
        assert_eq!(lines(&order), [line("MOTOR", "7", "1970-01-01T00:00:03Z")]);
        order.push(taken("MACHINE", 4, 2));
        assert_eq!(
            lines(&order),
            [
                line("MACHINE", "1", "1970-01-01T00:00:02Z"),
                line("MOTOR", "7", "1970-01-01T00:00:03Z"),
            ]
        );
        order.push(Taken {
            unit: "M".into(),
            ..taken("CABLE", 7_050, 4)
        });
        assert_eq!(
            lines(&order)[0],
            line("CABLE", "7.05", "1970-01-01T00:00:04Z")
        );
        assert!(lines(&[]).is_empty());
    }
}
