//! The exact pool representation shared by held receipts and free-stock postings.

use crate::stock_identity::CatalogStock;
pub(crate) use crate::values::StockQuantity;
use mongodb::bson::{self, Document, doc};
pub(crate) use nabs_values::Quantity;
use serde::{Deserialize, Serialize};

pub(crate) const VERSION: i32 = 2;

/// Bulk count-unit readers omit exact pools without hiding unknown or mixed legacy rows.
pub(crate) fn pool_shape() -> Document {
    doc! {
        "schemaVersion": VERSION,
        "exactBalance": {"$type": "object"},
        "onHand": {"$exists": false},
        "available": {"$exists": false},
    }
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Balance {
    pub(crate) on_hand: Quantity,
    pub(crate) available: Quantity,
    pub(crate) increment: Quantity,
}

impl Balance {
    pub(crate) fn read(row: &Document, stock: &CatalogStock<'_>) -> Option<Self> {
        if row.get_i32("schemaVersion") != Ok(VERSION)
            || row.get_document("_id") != Ok(&stock.balance_id())
            || row.contains_key("available")
            || row.contains_key("onHand")
        {
            return None;
        }
        let balance: Self =
            bson::from_document(row.get_document("exactBalance").ok()?.clone()).ok()?;
        (balance.available.on_increment(&balance.increment)?
            <= balance.on_hand.on_increment(&balance.increment)?)
        .then_some(balance)
    }

    pub(crate) fn document(&self, id: &Document) -> mongodb::error::Result<Document> {
        Ok(doc! {
            "_id": id, "schemaVersion": VERSION,
            "exactBalance": bson::to_document(self).map_err(mongodb::error::Error::custom)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    /// A pool as Inventory stored it before it used `nabs-values`: the same text shape.
    #[test]
    fn stored_pools_still_read() {
        let stock = CatalogStock {
            tenant: Uuid::from_u128(1),
            organization: Uuid::from_u128(2),
            warehouse: Uuid::from_u128(3),
            sku: "NM-OIL",
            revision: None,
            unit: "EA",
        };
        let stored = |on_hand: &str| {
            doc! {
                "_id": stock.balance_id(), "schemaVersion": 2,
                "exactBalance": {
                    "onHand": {"value": on_hand, "unit": "KG"},
                    "available": {"value": "0.5", "unit": "KG"},
                    "increment": {"value": "0.005", "unit": "KG"},
                },
            }
        };
        let balance = Balance::read(&stored("1.25"), &stock).unwrap();
        assert_eq!(balance.on_hand.microunits(), Some(1_250_000));
        assert_eq!(
            balance.document(&stock.balance_id()).unwrap(),
            stored("1.25")
        );
        for invalid in ["1.250", "01.25", "-1", "0.4", "1.251"] {
            assert!(
                Balance::read(&stored(invalid), &stock).is_none(),
                "{invalid}"
            );
        }
    }
}
