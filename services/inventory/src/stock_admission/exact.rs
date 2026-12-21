//! Historical eligibility for an exact warehouse pool representation.

use super::{Denied, guards, touch};
use crate::stock_identity::CatalogStock;
use mongodb::{
    ClientSession, Database,
    bson::{Document, doc},
    error::{Error, Result},
};
use std::time::Duration;

pub(crate) async fn lock(
    db: &Database,
    stock: &CatalogStock<'_>,
    unit: &str,
    session: &mut ClientSession,
) -> Result<bool> {
    let representation = format!("exact-v2:{unit}");
    let key = stock.key();
    crate::warehouse::lock_for_stock(db, &key, session).await?;
    touch(&guards(db), &key, &representation, session).await
}

/// Run under the admission write, before the first exact balance is written.
/// Check the canonical components rather than the old ordered BSON address:
/// a different unit or unrecognized balance shape is still historical evidence.
pub(crate) async fn prove_empty(
    db: &Database,
    stock: &CatalogStock<'_>,
    session: &mut ClientSession,
) -> Result<()> {
    let key = stock.key();
    for (collection, field) in [
        ("balances", "_id"),
        ("reservations", "stock"),
        ("purchase_receipt_lines", "stockKey"),
        ("purchase_receipts", "destination"),
        ("stock_movements", "_id.stock"),
    ] {
        let filter: Document = key
            .iter()
            .map(|(component, value)| (format!("{field}.{component}"), value.clone()))
            .collect();
        reject_existing(db, collection, filter, session).await?;
    }
    // Older bin rows use a nested item key; they still belong to this
    // canonical position and cannot be reinterpreted as free pool stock.
    reject_existing(
        db,
        "balances",
        doc! {
            "_id.tenantId": stock.tenant.to_string(),
            "_id.organizationId": stock.organization.to_string(),
            "_id.warehouseId": stock.warehouse.to_string(),
            "_id.item.catalogSku": stock.sku,
            "_id.item.productRevision": {"$eq": stock.revision, "$exists": true},
        },
        session,
    )
    .await
}

async fn reject_existing(
    db: &Database,
    collection: &str,
    filter: Document,
    session: &mut ClientSession,
) -> Result<()> {
    let found = db
        .collection::<Document>(collection)
        .find_one(filter)
        .projection(doc! {"_id": 1})
        .max_time(Duration::from_secs(2))
        .session(session)
        .await?;
    if found.is_some() {
        return Err(Error::custom(Denied::HistoricalStock));
    }
    Ok(())
}
