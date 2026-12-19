//! Inventory runtime plus the preserved trusted, one-shot stock fixture adapter.
use futures_util::FutureExt;
use mongodb::{
    Client, ClientSession, Database,
    bson::{DateTime, Document, doc},
    error::Error,
};
use nabs_service_runtime::telemetry;
use serde::{Deserialize, Serialize};
use std::{
    env,
    io::{self, Read},
    process::ExitCode,
};
use uuid::Uuid;

mod cancellation;
mod consumer;
#[cfg(test)]
#[path = "../../../tests/integration/exact_handoff_broker.rs"]
mod exact_handoff_broker;
mod exact_stock;
mod legacy_stock;
mod material_plan;
mod netting;
mod order_coverage;
mod order_receipt;
mod owner_http;
mod preview;
mod query;
#[cfg(test)]
#[path = "../../../tests/integration/receipt_transport.rs"]
mod receipt_transport_fixture;
mod sales_order;
mod shipment;
mod stock_admission;
mod stock_correction;
mod stock_identity;
mod stock_import;
mod stock_threshold;
#[cfg(test)]
mod test_auth;
mod values;
mod warehouse;

#[derive(Deserialize)]
#[serde(tag = "contract", deny_unknown_fields, rename_all_fields = "camelCase")]
enum Command {
    #[serde(rename = "confirmed-stock-line.v1")]
    Confirmed {
        order_id: Uuid,
        line_id: Uuid,
        warehouse_id: Uuid,
        article_id: Uuid,
        unit: Unit,
        quantity: i32,
    },
    #[serde(rename = "cancel-stock-line.v1")]
    Cancel { order_id: Uuid, line_id: Uuid },
}
use values::CountUnit as Unit;
#[derive(Serialize)]
struct Allocation {
    reserved: i32,
    outstanding: i32,
}

fn line_key(scope: &Document, order_id: Uuid, line_id: Uuid) -> Document {
    let mut key = scope.clone();
    key.extend(doc! {"orderId": order_id.to_string(), "lineId": line_id.to_string()});
    key
}

async fn reserve(
    db: Database,
    line_key: Document,
    stock_key: Document,
    requested: i32,
) -> mongodb::error::Result<Allocation> {
    stock_admission::transaction(
        &db,
        (&db, stock_key, line_key),
        |session, (db, stock, line)| allocate(session, db, stock, line, requested, None).boxed(),
    )
    .await
}

async fn allocate(
    session: &mut ClientSession,
    db: &Database,
    stock_key: &Document,
    line_key: &Document,
    requested: i32,
    offered: Option<&order_receipt::ArticleVersion>,
) -> mongodb::error::Result<Allocation> {
    let reservations = db.collection::<Document>("reservations");
    let line_filter = doc! { "_id": line_key };
    if let Some(old) = reservations
        .find_one(line_filter)
        .session(&mut *session)
        .await?
    {
        if old.get_document("stock") != Ok(stock_key) || old.get_i32("requested") != Ok(requested) {
            return Err(Error::custom(preview::Rule::ConflictingLine));
        }
        return Ok(Allocation {
            reserved: old.get_i32("reserved").map_err(Error::custom)?,
            outstanding: old.get_i32("outstanding").map_err(Error::custom)?,
        });
    }
    stock_admission::legacy(db, stock_key, session).await?;
    let stock = db.collection::<Document>("balances");
    let stock_filter = doc! { "_id": stock_key };
    let balance = stock.find_one(stock_filter).session(&mut *session).await?;
    let mut record = doc! {
        "_id": line_key, "stock": stock_key, "requested": requested,
        "reserved": 0, "schemaVersion": 1,
        "createdAt": DateTime::now(), "actor": "inventory.local-fixture",
    };
    if let Some(version) = offered {
        record.insert("offeredVersion", version.document());
    }
    let mut reserved = 0;
    if let Some(balance) = balance {
        let mut pool = order_receipt::stock::Pool::read(&balance)?;
        let adopted = offered.is_some_and(|version| pool.adopt(version));
        if let Some(version) = offered.filter(|_| adopted) {
            let initial = version.document();
            order_receipt::stock::adopt_holds(db, stock_key, &initial, session).await?;
        }
        let hold = pool.resize(&record, requested)?;
        reserved = hold.reserved;
        if reserved > 0 || adopted {
            pool.save(session, db, &balance).await?;
            hold.write(&mut record)?;
        }
    }
    let outstanding = requested - reserved;
    record.insert("outstanding", outstanding);
    reservations
        .insert_one(record)
        .session(session)
        .await
        .map_err(stock_admission::retry_first_write)?;
    Ok(Allocation {
        reserved,
        outstanding,
    })
}

async fn run() -> Result<(), &'static str> {
    let id = |key| {
        env::var(key)
            .ok()
            .and_then(|s| Uuid::parse_str(&s).ok())
            .map(|id| id.to_string())
            .ok_or("missing Inventory scope")
    };
    let scope = doc! {"tenantId":id("INVENTORY_TENANT_ID")?, "organizationId":id("INVENTORY_ORGANIZATION_ID")?};
    let uri = env::var("INVENTORY_MONGO_URI").map_err(|_| "missing Inventory connection")?;
    let mut bytes = Vec::new();
    io::stdin()
        .take(8193)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read fixture")?;
    if bytes.len() > 8192 {
        return Err("fixture too large");
    }
    let command: Command =
        serde_json::from_slice(&bytes).map_err(|_| "invalid Inventory command")?;
    let client = Client::with_uri_str(uri)
        .await
        .map_err(|_| "invalid Inventory connection")?;
    let reply = async {
        let db = client.database("inventory");
        let encoded = match command {
            Command::Confirmed {
                order_id,
                line_id,
                warehouse_id,
                article_id,
                unit: Unit,
                quantity,
            } => {
                if quantity <= 0 {
                    return Err("quantity must be positive");
                }
                let key = line_key(&scope, order_id, line_id);
                let mut stock_key = scope;
                stock_key.extend(doc! {
                    "warehouseId": warehouse_id.to_string(),
                    "articleId": article_id.to_string(),
                    "unit": values::count_unit(),
                });
                let allocation = reserve(db, key, stock_key, quantity)
                    .await
                    .map_err(|_| "reservation not acknowledged")?;
                serde_json::to_string(&allocation)
            }
            Command::Cancel { order_id, line_id } => {
                let release = cancellation::cancel(&db, line_key(&scope, order_id, line_id))
                    .await
                    .map_err(|_| "cancellation not acknowledged")?;
                serde_json::to_string(&release)
            }
        };
        encoded.map_err(|_| "cannot encode result")
    }
    .await;
    // Let the driver finish session cleanup before Tokio tears down its pool workers.
    client.shutdown().await;
    let reply = reply?;
    println!("{reply}");
    Ok(())
}
async fn run_role(mode: Option<&str>) -> io::Result<()> {
    if let Some(warehouse) = preview::automation_warehouse()? {
        return match mode {
            Some("serve") => query::serve(Some(warehouse)).await,
            Some("seed-preview") => preview::seed(warehouse).await,
            Some("provision-consumer") => consumer::provision().await,
            Some("consume") => consumer::consume(preview::Warehouses::only(warehouse)).await,
            Some("relay-plans") => material_plan::handoff::relay(warehouse).await,
            _ => Err(io::Error::other(
                "Unsupported Inventory Automation proof role",
            )),
        };
    }
    match mode {
        None => run().await.map_err(io::Error::other),
        Some("serve") => query::serve(None).await,
        Some("provision-stock-threshold") => stock_threshold::provision().await,
        Some("provision-warehouse") => warehouse::provision().await,
        Some("seed-preview") => preview::seed(preview::Warehouse::load_legacy()?).await,
        Some("provision-consumer") => consumer::provision().await,
        Some("consume") => consumer::consume(preview::Warehouses::load()?).await,
        Some("consume-purchase-orders") => {
            order_receipt::events::consume(preview::Warehouses::load()?).await
        }
        Some("relay-purchase-receipts") => order_receipt::events::relay().await,
        Some("relay-plans") => {
            material_plan::handoff::relay(preview::Warehouse::load_legacy()?).await
        }
        Some("relay-exact-plans") => material_plan::relay_exact().await,
        Some("relay-shortage-notifications") => material_plan::shortage_notification::run().await,
        Some(_) => Err(io::Error::other("Unknown Inventory role")),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let mode = env::args().nth(1);
    if mode.is_some()
        && let Err(error) = telemetry::init_json()
    {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    if let Err(error) = values::configure() {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    match run_role(mode.as_deref()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
