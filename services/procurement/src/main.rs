//! Procurement: purchase orders, supplier quotes and supplier invoices.
mod db;
mod documents_owner;
mod export;
mod letterhead;
mod manual_drafts;
mod master_data;
mod money;
mod numbers;
mod order_purchasing;
mod owner_http;
mod partners;
mod query;
mod supplier_invoices;
mod supplier_quotes;
mod wire;

use mongodb::Client;
use nabs_service_runtime::{config, mongo, telemetry};
use procurement::values;
use std::{env, io, process::ExitCode, time::Duration};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Scope {
    tenant_id: Uuid,
    organization_id: Uuid,
}

#[tokio::main]
async fn main() -> ExitCode {
    let mode = env::args().nth(1);
    if let Err(error) = telemetry::init_json() {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    if let Err(error) = values::configure() {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    let outcome = match mode.as_deref() {
        Some("serve") => query::serve().await,
        Some("provision-consumer") => order_purchasing::events::provision().await,
        Some("relay") => order_purchasing::events::relay().await,
        Some("consume-purchase-receipts") => order_purchasing::events::consume_receipts().await,
        _ => Err(io::Error::other("Unknown Procurement role")),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn required(key: &'static str) -> io::Result<String> {
    config::required(key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| io::Error::other(format!("Missing {key}")))
}

async fn open_mongo(uri: &str) -> Result<Client, mongo::MongoError> {
    mongo::open_client(uri, Duration::from_secs(5)).await
}
