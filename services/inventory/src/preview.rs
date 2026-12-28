use crate::{stock_identity::CatalogStock, values::count_unit};
use mongodb::{
    Collection, Database,
    bson::{Document, doc},
};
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
/// `INVENTORY_WAREHOUSE_ID`); every other company uses its warehouse in the Inventory warehouse
/// directory. A company has a first one without creating it (see `for_event`).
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
        Ok(crate::warehouse::of_company(db, tenant, organization)
            .await?
            .map(|id| Warehouse {
                tenant,
                organization,
                id,
            }))
    }

    /// The warehouse of the company an event names, if Inventory serves it.
    ///
    /// Only Sales and Procurement can publish the events read here (the broker's accounts see to
    /// that), and they write each one together with an order that a person with a grant in the
    /// company placed. The event is therefore evidence that the company exists, and its first
    /// warehouse is created when it has none. An installation configured for one company serves
    /// another one only once a person has created a warehouse for it.
    pub(super) async fn for_event(
        &self,
        db: &Database,
        tenant: Uuid,
        organization: Uuid,
    ) -> mongodb::error::Result<Option<Warehouse>> {
        let own =
            |default: Warehouse| (default.tenant, default.organization) == (tenant, organization);
        if self.default.is_some_and(|default| !own(default))
            && !crate::warehouse::kept(db, tenant, organization).await?
        {
            return Ok(None);
        }
        self.ensure(db, tenant, organization).await.map(Some)
    }

    /// The warehouse of the company a verified person books in; its first one is created when it
    /// has none.
    pub(super) async fn ensure(
        &self,
        db: &Database,
        tenant: Uuid,
        organization: Uuid,
    ) -> mongodb::error::Result<Warehouse> {
        if let Some(default) = self
            .default
            .filter(|default| (default.tenant, default.organization) == (tenant, organization))
        {
            return Ok(default);
        }
        let id = crate::warehouse::ensure_for_company(db, tenant, organization).await?;
        Ok(Warehouse {
            tenant,
            organization,
            id,
        })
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

    /// The pool of an article kept in pieces, as everything sold is.
    pub(super) fn stock_key(&self, sku: &str, revision: Option<&str>) -> Document {
        self.stock_in(sku, revision, count_unit())
    }

    pub(super) fn stock_in(&self, sku: &str, revision: Option<&str>, unit: &str) -> Document {
        CatalogStock {
            tenant: self.tenant,
            organization: self.organization,
            warehouse: self.id,
            sku,
            revision,
            unit,
        }
        .balance_id()
    }
}

pub(super) fn reservations(db: &Database) -> Collection<Document> {
    db.collection("reservations")
}

#[cfg(test)]
impl Warehouses {
    pub(super) fn of_one_company(default: Option<Warehouse>) -> Self {
        Self { default }
    }
}

/// Opening stock written straight into the store, for unit tests only.
#[cfg(test)]
pub(super) mod fixture {
    use super::*;
    use crate::stock_admission;
    use futures_util::FutureExt;
    use mongodb::bson::DateTime;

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
