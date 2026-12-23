//! What the material a Sales order used has cost. Inventory says what was used and when; each
//! part counts at the price agreed on the latest purchase order before that, one raised for this
//! order first, else at the article's purchase price. Later purchases do not change the figure.
use super::Pieces;
use nabs_values::{Money, Rounding, UnitPrice, ValueError, line_net};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

/// Inventory's answer.
#[derive(Deserialize)]
pub(crate) struct UsedMaterial {
    pub order_id: Uuid,
    pub lines: Vec<UsedLine>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct UsedLine {
    pub sku: String,
    pub quantity: Pieces,
    pub last_used_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Source {
    pub id: Uuid,
    pub number: String,
}

/// The price a part counts at; without a purchase order it is the article's purchase price.
pub(crate) struct Price {
    pub name: String,
    pub unit_price: Option<UnitPrice>,
    pub purchase_order: Option<Source>,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct MaterialCost {
    pub sales_order_id: Uuid,
    pub parts: Vec<PartCost>,
    /// Absent as long as nothing was used, a part has no price or the currencies differ.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<Money>,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct PartCost {
    pub sku: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub quantity: Pieces,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit_price: Option<UnitPrice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purchase_order: Option<Source>,
}

pub(crate) fn material_cost(
    sales_order_id: Uuid,
    used: Vec<UsedLine>,
    mut prices: HashMap<String, Price>,
) -> Result<MaterialCost, ValueError> {
    let mut parts = Vec::with_capacity(used.len());
    for UsedLine { sku, quantity, .. } in used {
        let Some(price) = prices.remove(&sku) else {
            parts.push(PartCost {
                sku,
                name: None,
                quantity,
                unit_price: None,
                net: None,
                purchase_order: None,
            });
            continue;
        };
        let counted = quantity.quantity()?;
        // A price for another unit than the piece says nothing about these pieces.
        let priced = price.unit_price.and_then(|unit_price| {
            let net = line_net(&counted, &unit_price, Rounding::COMMERCIAL).ok()?;
            Some((unit_price, net))
        });
        let (unit_price, net) = priced.unzip();
        parts.push(PartCost {
            sku,
            name: Some(price.name),
            quantity,
            unit_price,
            net,
            purchase_order: price.purchase_order,
        });
    }
    let nets: Option<Vec<&Money>> = parts.iter().map(|part| part.net.as_ref()).collect();
    let total = nets
        .and_then(|nets| Some((nets.first()?.currency(), nets)))
        .filter(|(currency, nets)| nets.iter().all(|net| net.currency() == *currency))
        .map(|(currency, nets)| Money::sum(currency, nets))
        .transpose()?;
    Ok(MaterialCost {
        sales_order_id,
        parts,
        total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cost(prices: &[(&str, serde_json::Value)]) -> MaterialCost {
        let used = [("BOLT", 40), ("MOTOR", 2)]
            .map(|(sku, pieces)| UsedLine {
                sku: sku.into(),
                quantity: Pieces(pieces),
                last_used_at: "2026-12-01T00:00:00Z".into(),
            })
            .to_vec();
        let prices = prices
            .iter()
            .map(|(sku, price)| {
                let price = Price {
                    name: format!("Synthetic {sku}"),
                    unit_price: serde_json::from_value(price.clone()).unwrap(),
                    purchase_order: None,
                };
                ((*sku).to_owned(), price)
            })
            .collect();
        material_cost(Uuid::from_u128(1), used, prices).unwrap()
    }

    fn price(amount: &str, currency: &str, per: &str) -> serde_json::Value {
        json!({"amount": amount, "currency": currency, "per": {"value": per, "unit": "EA"}})
    }

    #[test]
    fn each_part_is_rounded_once_and_the_total_adds_them_up() {
        let cost = cost(&[
            ("BOLT", price("12.34", "EUR", "100")),
            ("MOTOR", price("410.5", "EUR", "1")),
        ]);
        let nets: Vec<_> = cost.parts.iter().map(|p| p.net.unwrap().amount()).collect();
        assert_eq!(nets, ["4.94", "821.00"]);
        assert_eq!(cost.total.unwrap().amount(), "825.94");
    }

    #[test]
    fn there_is_no_total_while_a_price_is_missing_or_the_currencies_differ() {
        let motor = ("MOTOR", price("410.5", "EUR", "1"));
        let unknown = cost(std::slice::from_ref(&motor));
        assert_eq!((unknown.parts[0].net, unknown.total), (None, None));
        let unpriced = cost(&[motor.clone(), ("BOLT", json!(null))]);
        assert_eq!(unpriced.parts[0].name.as_deref(), Some("Synthetic BOLT"));
        assert_eq!(unpriced.total, None);
        let mixed = cost(&[motor, ("BOLT", price("12.34", "USD", "100"))]);
        assert!(mixed.parts.iter().all(|part| part.net.is_some()));
        assert_eq!(mixed.total, None);
    }
}
