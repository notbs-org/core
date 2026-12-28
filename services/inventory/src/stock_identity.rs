use crate::values::valid_unit;
use mongodb::bson::{Bson, Document, doc};
use uuid::Uuid;

pub(crate) fn canonical_id(balance_id: &Document) -> Option<Document> {
    let fields = ["tenantId", "organizationId", "warehouseId"];
    let mut ordered = balance_id.keys().map(String::as_str);
    if !ordered.by_ref().take(fields.len()).eq(fields)
        || fields
            .iter()
            .any(|field| balance_id.get_str(*field).is_err())
        || !balance_id.get_str("unit").is_ok_and(valid_unit)
    {
        return None;
    }

    // The local article UUID fixture is a distinct identity namespace. Do
    // not infer a mapping between it and the catalog's SKU and revision.
    let known_shape = match ordered.next() {
        Some("catalogSku") => {
            balance_id.get_str("catalogSku").is_ok()
                && matches!(
                    balance_id.get("productRevision"),
                    Some(Bson::Null | Bson::String(_))
                )
                && ordered.eq(["productRevision", "unit"])
        }
        Some("articleId") => balance_id.get_str("articleId").is_ok() && ordered.eq(["unit"]),
        _ => false,
    };
    if !known_shape {
        return None;
    }
    let mut key = balance_id.clone();
    key.remove("unit");
    Some(key)
}

/// Inventory stock identity for the catalog. Unit and storage version describe
/// the admitted representation, not an additional stock destination.
pub(crate) struct CatalogStock<'a> {
    pub(crate) tenant: Uuid,
    pub(crate) organization: Uuid,
    pub(crate) warehouse: Uuid,
    pub(crate) sku: &'a str,
    pub(crate) revision: Option<&'a str>,
    pub(crate) unit: &'a str,
}

impl CatalogStock<'_> {
    pub(crate) fn key(&self) -> Document {
        doc! {
            "tenantId": self.tenant.to_string(),
            "organizationId": self.organization.to_string(),
            "warehouseId": self.warehouse.to_string(),
            "catalogSku": self.sku,
            "productRevision": self.revision.map_or(Bson::Null, |value| Bson::String(value.into())),
        }
    }

    pub(crate) fn balance_id(&self) -> Document {
        let mut key = self.key();
        // Keep the BSON field order. The unit says what a stored step is.
        key.insert("unit", self.unit);
        key
    }

    pub(crate) fn located_balance_id(&self, location: Uuid) -> Document {
        // Keep placed stock outside the legacy warehouse pool, including for
        // older threshold readers that select on the top-level catalogSku.
        doc! {
            "tenantId": self.tenant.to_string(),
            "organizationId": self.organization.to_string(),
            "warehouseId": self.warehouse.to_string(),
            "locationId": location.to_string(),
            "item": {
                "catalogSku": self.sku,
                "productRevision": self.revision,
                "unit": self.unit,
            },
        }
    }
}
