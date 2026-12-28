//! The unit of an article, for a request that names the article and no unit: the one its stock is
//! kept in, else the one an order line waits for or an issued purchase order brings, else pieces.
use crate::{
    exact_stock, preview,
    values::{pieces_unit, unit_of},
};
use futures_util::TryStreamExt;
use mongodb::{
    Database,
    bson::{Document, doc},
    error::Result,
};
use std::collections::{BTreeSet, HashMap};
use uuid::Uuid;

pub(crate) async fn of(db: &Database, company: (Uuid, Uuid), sku: &str) -> Result<String> {
    let mut found = of_all(db, company, BTreeSet::from([sku])).await?;
    Ok(found.remove(sku).unwrap_or_else(pieces_unit))
}

/// The units of several articles; one that nothing is known of is left out.
pub(crate) async fn of_all(
    db: &Database,
    (tenant, organization): (Uuid, Uuid),
    mut skus: BTreeSet<&str>,
) -> Result<HashMap<String, String>> {
    let mut units = HashMap::new();
    for (collection, stock, open) in [
        (
            "balances",
            "_id",
            doc! {"$nor": [exact_stock::pool_shape()]},
        ),
        (
            "reservations",
            "stock",
            doc! {"cancellation": {"$exists": false}, "outstanding": {"$gt": 0}},
        ),
        (
            crate::order_receipt::ORDERS,
            "lines.stock",
            doc! {"state": "open"},
        ),
    ] {
        if skus.is_empty() {
            break;
        }
        let mut filter: Document = preview::scoped(tenant, organization)
            .into_iter()
            .map(|(field, id)| (format!("_id.{field}"), id))
            .collect();
        let wanted: Vec<&str> = skus.iter().copied().collect();
        filter.insert(format!("{stock}.catalogSku"), doc! {"$in": wanted});
        filter.extend(open);
        let mut rows = db
            .collection::<Document>(collection)
            .find(filter)
            .projection(doc! {stock: 1})
            .await?;
        while let Some(row) = rows.try_next().await? {
            let keys = match stock {
                "lines.stock" => row
                    .get_array("lines")
                    .into_iter()
                    .flatten()
                    .filter_map(|line| line.as_document()?.get_document("stock").ok())
                    .collect(),
                field => Vec::from_iter(row.get_document(field).ok()),
            };
            for key in keys {
                if let Ok(sku) = key.get_str("catalogSku")
                    && skus.contains(sku)
                {
                    units.insert(sku.to_owned(), unit_of(key)?.to_owned());
                }
            }
        }
        skus.retain(|sku| !units.contains_key(*sku));
    }
    Ok(units)
}
