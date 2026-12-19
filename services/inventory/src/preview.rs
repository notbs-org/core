#[cfg(test)]
use crate::consumer::ConfirmedOrder;
use crate::stock_identity::CatalogStock;
use mongodb::{
    Collection, Database,
    bson::{Document, doc},
};
#[cfg(test)]
use nabs_messaging::Envelope;
use nabs_service_runtime::{config, mongo};
use std::{env, io, time::Duration};
use uuid::Uuid;

#[derive(Debug)]
pub(super) enum Rule {
    ConflictingLine,
    ConflictingMessage,
}

pub(super) fn required(key: &'static str) -> io::Result<String> {
    config::required(key).map_err(io::Error::other)
}

pub(super) fn uuid_env(name: &'static str) -> io::Result<Uuid> {
    let id: Uuid = config::parse(name).map_err(io::Error::other)?;
    if id.is_nil() {
        return Err(io::Error::other(config::ConfigError::Invalid(name)));
    }
    Ok(id)
}

pub(super) async fn open() -> io::Result<Database> {
    mongo::open_client(&required("INVENTORY_MONGO_URI")?, Duration::from_secs(5))
        .await
        .map(|client| client.database("inventory"))
        .map_err(io::Error::other)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Warehouse {
    pub tenant: Uuid,
    pub organization: Uuid,
    pub id: Uuid,
}

/// The warehouse Inventory's event workers book a company's stock in: one per company. A
/// one-company install configures it (`INVENTORY_TENANT_ID`, `INVENTORY_ORGANIZATION_ID`,
/// `INVENTORY_WAREHOUSE_ID`); every other company uses its one active warehouse in the
/// Inventory warehouse directory. A company without one is not served.
#[derive(Clone, Copy)]
pub(super) struct Warehouses {
    default: Option<Warehouse>,
}

impl Warehouses {
    /// The configured default warehouse, if any, and the warehouse directory.
    pub(super) fn load() -> io::Result<Self> {
        let default = match env::var("INVENTORY_WAREHOUSE_ID") {
            Err(env::VarError::NotPresent) => None,
            _ => Some(Warehouse::load()?),
        };
        Ok(Self { default })
    }

    /// As [`Self::load`] for the HTTP API, which also serves a company through the warehouse
    /// directory when the one-company setting is missing or invalid.
    pub(super) fn serving() -> Self {
        Self::load().unwrap_or(Self { default: None })
    }

    /// The warehouse of this company, if Inventory serves it.
    pub(super) async fn of(
        &self,
        db: &Database,
        tenant: Uuid,
        organization: Uuid,
    ) -> mongodb::error::Result<Option<Warehouse>> {
        if let Some(default) = self
            .default
            .filter(|default| (default.tenant, default.organization) == (tenant, organization))
        {
            return Ok(Some(default));
        }
        Ok(crate::warehouse::single_active(db, tenant, organization)
            .await?
            .map(|id| Warehouse {
                tenant,
                organization,
                id,
            }))
    }
}

pub(super) fn scoped(tenant: Uuid, organization: Uuid) -> Document {
    doc! { "tenantId": tenant.to_string(), "organizationId": organization.to_string() }
}

impl Warehouse {
    pub(super) fn load() -> io::Result<Self> {
        Ok(Self {
            tenant: uuid_env("INVENTORY_TENANT_ID")?,
            organization: uuid_env("INVENTORY_ORGANIZATION_ID")?,
            id: uuid_env("INVENTORY_WAREHOUSE_ID")?,
        })
    }

    pub(super) fn stock_key(&self, sku: &str, revision: Option<&str>) -> Document {
        CatalogStock {
            tenant: self.tenant,
            organization: self.organization,
            warehouse: self.id,
            sku,
            revision,
        }
        .balance_id()
    }
}

/// Applies one v1 Sales line confirmation, as the consumer does.
#[cfg(test)]
pub(super) async fn reserve_confirmed(
    db: &Database,
    warehouse: Warehouse,
    event: &Envelope<ConfirmedOrder>,
) -> mongodb::error::Result<()> {
    let fact = crate::consumer::line_fact(event)
        .ok_or_else(|| mongodb::error::Error::custom("invalid Sales quantity"))?;
    crate::sales_order::apply(db, warehouse, &fact)
        .await
        .map(|_| ())
}

pub(super) fn reservations(db: &Database) -> Collection<Document> {
    db.collection("reservations")
}

/// Opening stock written straight into the store, for unit tests only.
#[cfg(test)]
pub(super) mod fixture {
    use super::*;
    use crate::stock_admission;
    use futures_util::FutureExt;
    use mongodb::bson::DateTime;

    pub(crate) async fn seed_warehouse(
        db: &Database,
        warehouse: Warehouse,
        physical: bool,
    ) -> mongodb::error::Result<()> {
        // The NovaMotion warehouse: no finished modules or subassemblies, a stocked
        // product for partial finished-goods allocation, and material on hand.
        seed_catalog(
            db,
            warehouse,
            physical,
            [
                ("NM-1000", Some("A"), 0),
                ("NM-2000", Some("A"), 6),
                ("NM-1100", Some("A"), 0),
                ("NM-1200", Some("A"), 0),
                ("NM-PROFILE", None, 20),
                ("NM-ENDPLATE", None, 8),
                ("NM-SCREW", None, 120),
                ("NM-MOTOR", None, 4),
                ("NM-COUPLING", None, 10),
                ("NM-SPINDLE", None, 0),
                ("NM-RAIL", None, 12),
                ("NM-SENSOR", None, 10),
                ("NM-CABLE", None, 10),
                ("NM-PACK", None, 10),
            ],
        )
        .await
    }

    async fn seed_catalog(
        db: &Database,
        warehouse: Warehouse,
        physical: bool,
        catalog: impl IntoIterator<Item = (&'static str, Option<&'static str>, i32)>,
    ) -> mongodb::error::Result<()> {
        for (sku, revision, opening) in catalog {
            seed_balance(db, warehouse.stock_key(sku, revision), opening, physical).await?;
        }
        Ok(())
    }

    pub(crate) async fn seed_balance(
        db: &Database,
        key: Document,
        opening: i32,
        physical: bool,
    ) -> mongodb::error::Result<()> {
        stock_admission::transaction(db, (db, key), |session, (db, key)| async move {
            let balances = db.collection::<Document>("balances");
            if balances.find_one(doc! {"_id": key}).session(&mut *session).await?.is_some() {
                return Ok(());
            }
            stock_admission::legacy(db, key, session).await?;
            let mut balance = doc! {"_id": key, "available": opening, "expected": 0, "schemaVersion": 1};
            // Initialize only alongside the opening movement, never on a re-seed
            // of a legacy row. Default builds still create the existing shape.
            if physical {
                balance.insert("onHand", opening);
            }
            balances.insert_one(balance).session(&mut *session).await?;
            if opening > 0 {
                db.collection::<Document>("stock_movements").insert_one(doc! {
                    "_id": {"stock": key, "kind": "opening"},
                    "quantity": opening, "actor": "inventory.test-fixture", "createdAt": DateTime::now(),
                    "schemaVersion": 1,
                }).session(session).await?;
            }
            Ok(())
        }.boxed()).await
    }
}
