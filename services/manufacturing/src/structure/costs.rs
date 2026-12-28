//! Purchase prices and preferred suppliers from Master Data, rolled up over an explosion.
//!
//! Master Data owns the prices; this only multiplies them with the exploded quantities, exactly
//! and rounded once per line, and sums them where every part has a price in one currency. Master
//! Data leaves prices out for someone who may not see them, and so does everything here.
use super::engine::{Total, TreeNode};
use crate::bom::article::{owner_scope, peer};
use axum::http::{HeaderValue, StatusCode};
use nabs_identity::Scope;
use nabs_owner_http::{
    Method, Request,
    hyper_transport::{JsonResponseError, check_no_store_json_response},
};
use nabs_values::{Money, Quantity, Rounding, UnitPrice, line_net};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tokio::task::JoinSet;

const CONCURRENT_LOOKUPS: usize = 8;
const ARTICLE_BYTES: usize = 64 * 1024;

/// What Master Data says about buying one article.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Purchase {
    pub(crate) unit_price: Option<UnitPrice>,
    pub(crate) preferred_supplier: bool,
}

pub(crate) type Prices = BTreeMap<String, Purchase>;

#[derive(Deserialize)]
struct Found {
    sku: String,
    commercial: Option<Commercial>,
}

#[derive(Deserialize)]
struct Commercial {
    purchase_price: Option<UnitPrice>,
    preferred_supplier: Option<serde_json::Value>,
}

async fn purchase(bearer: &HeaderValue, scope: Scope, sku: &str) -> Result<Purchase, StatusCode> {
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let reply = peer()
        .ok_or(unavailable)?
        .send(
            bearer,
            owner_scope(scope),
            Request {
                method: Method::Get,
                path: "/v1/articles:find-by-sku".into(),
                query: Some(serde_json::json!({ "sku": sku })),
                body: None,
            },
            ARTICLE_BYTES,
            &[200, 404],
        )
        .await;
    match check_no_store_json_response::<Found>(reply, ARTICLE_BYTES, &[200]) {
        Ok(found) if found.sku == sku => Ok(found
            .commercial
            .map(|commercial| Purchase {
                unit_price: commercial.purchase_price,
                preferred_supplier: commercial.preferred_supplier.is_some(),
            })
            .unwrap_or_default()),
        Ok(_) => Err(unavailable),
        Err(JsonResponseError::Status(404)) => Ok(Purchase::default()),
        Err(JsonResponseError::Status(401)) => Err(StatusCode::UNAUTHORIZED),
        Err(JsonResponseError::Status(403)) => Err(StatusCode::FORBIDDEN),
        Err(_) => Err(unavailable),
    }
}

/// The purchase facts of distinct SKUs, with bounded concurrency; one failure fails the batch.
pub(crate) async fn prices(
    bearer: &HeaderValue,
    scope: Scope,
    skus: impl IntoIterator<Item = String>,
) -> Result<Prices, StatusCode> {
    let mut skus: Vec<String> = skus.into_iter().collect();
    skus.sort();
    skus.dedup();
    let mut found = Prices::new();
    for chunk in skus.chunks(CONCURRENT_LOOKUPS) {
        let mut tasks = JoinSet::new();
        for sku in chunk {
            let (bearer, sku) = (bearer.clone(), sku.clone());
            tasks.spawn(async move {
                let result = purchase(&bearer, scope, &sku).await;
                (sku, result)
            });
        }
        while let Some(joined) = tasks.join_next().await {
            let (sku, result) = joined.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            found.insert(sku, result?);
        }
    }
    Ok(found)
}

/// `quantity` of `unit` at `price`, when the price is for that unit.
pub(crate) fn extended(quantity: &str, unit: &str, price: &UnitPrice) -> Option<Money> {
    let quantity = Quantity::parse(quantity, unit).ok()?;
    line_net(&quantity, price, Rounding::COMMERCIAL).ok()
}

/// Sums amounts when there is at least one and all share a currency.
pub(crate) fn sum<'a>(amounts: impl IntoIterator<Item = Option<&'a Money>>) -> Option<Money> {
    let mut total: Option<Money> = None;
    for amount in amounts {
        let amount = amount?;
        total = Some(match total {
            None => *amount,
            Some(sum) => sum.checked_add(amount).ok()?,
        });
    }
    total
}

/// Prices every bought part of the tree and rolls the cost up into the assemblies.
/// Returns the cost of the listed nodes together.
pub(crate) fn cost_tree(nodes: &mut [TreeNode], prices: &Prices) -> Option<Money> {
    for node in nodes.iter_mut() {
        if node.revision.is_some() {
            node.cost = cost_tree(&mut node.children, prices);
        } else {
            let purchase = prices.get(&node.sku).cloned().unwrap_or_default();
            node.cost = purchase
                .unit_price
                .as_ref()
                .and_then(|price| extended(&node.quantity, &node.unit, price));
            node.supplier = Some(supplier(&purchase));
            node.unit_price = purchase.unit_price;
        }
    }
    sum(nodes.iter().map(|node| node.cost.as_ref()))
}

pub(crate) fn cost_totals(totals: &mut [Total], prices: &Prices) {
    for total in totals {
        let purchase = prices.get(&total.sku).cloned().unwrap_or_default();
        total.cost = purchase
            .unit_price
            .as_ref()
            .and_then(|price| extended(&total.quantity, &total.unit, price));
        total.supplier = Some(supplier(&purchase));
        total.unit_price = purchase.unit_price;
    }
}

fn supplier(purchase: &Purchase) -> &'static str {
    if purchase.preferred_supplier {
        "preferred"
    } else {
        "missing"
    }
}

/// The material cost of the whole structure: the total when every bought part has a price.
#[derive(Debug, Serialize)]
pub(crate) struct Summary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) total: Option<Money>,
    pub(crate) priced: usize,
    pub(crate) unpriced: usize,
    pub(crate) without_supplier: usize,
}

pub(crate) fn summary(materials: &[Total], tree_total: Option<Money>) -> Summary {
    Summary {
        total: tree_total,
        priced: materials.iter().filter(|m| m.cost.is_some()).count(),
        unpriced: materials.iter().filter(|m| m.cost.is_none()).count(),
        without_supplier: materials
            .iter()
            .filter(|m| m.supplier == Some("missing"))
            .count(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::engine::{explode, fixtures::machines};
    use super::*;

    fn price(amount: &str, per: &str) -> UnitPrice {
        serde_json::from_value(serde_json::json!({
            "amount": amount, "currency": "EUR", "per": {"value": per, "unit": "EA"}
        }))
        .unwrap()
    }

    #[test]
    fn rolls_part_costs_up_into_assemblies() {
        let recipes = machines();
        let root = &recipes[&("MACHINE-A".to_owned(), "A".to_owned())];
        let mut result = explode(&recipes, root, 1, None).unwrap();
        let prices: Prices = [
            (
                "MOTOR".to_owned(),
                Purchase {
                    unit_price: Some(price("120", "1")),
                    preferred_supplier: true,
                },
            ),
            (
                "M8".to_owned(),
                Purchase {
                    unit_price: Some(price("4.5", "100")),
                    preferred_supplier: false,
                },
            ),
        ]
        .into();
        let total = cost_tree(&mut result.tree, &prices).unwrap();
        // 2 motors at 120 plus 36 screws at 0.045: 2 × (120 + 0.36) + 0.18 + 0.72.
        assert_eq!(total.amount(), "241.62");
        assert_eq!(result.tree[0].cost.unwrap().amount(), "240.72");
        assert_eq!(result.tree[0].children[1].supplier, Some("missing"));
        cost_totals(&mut result.materials, &prices);
        let summary = summary(&result.materials, Some(total));
        assert_eq!(
            (summary.priced, summary.unpriced, summary.without_supplier),
            (2, 0, 1)
        );
        assert_eq!(result.materials[0].cost.unwrap().amount(), "1.62");
    }

    #[test]
    fn a_measured_part_costs_its_length_at_the_price_per_metre() {
        let cable = |per: &str, unit: &str| -> UnitPrice {
            serde_json::from_value(serde_json::json!({
                "amount": "120", "currency": "EUR", "per": {"value": per, "unit": unit}
            }))
            .unwrap()
        };
        // 7.05 m at 120 EUR per 100 m.
        let cost = extended("7.05", "M", &cable("100", "M")).unwrap();
        assert_eq!(cost.amount(), "8.46");
        assert_eq!(extended("7.05", "M", &cable("1", "EA")), None);
    }

    #[test]
    fn an_unpriced_part_leaves_its_assemblies_without_a_total() {
        let recipes = machines();
        let root = &recipes[&("MACHINE-B".to_owned(), "A".to_owned())];
        let mut result = explode(&recipes, root, 1, None).unwrap();
        assert_eq!(cost_tree(&mut result.tree, &Prices::new()), None);
        assert_eq!(result.tree[0].children[0].supplier, Some("missing"));
    }
}
