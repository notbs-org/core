//! Procurement draft runtime and the trusted local stdin fixture adapter.
mod approval_store;
mod budget_approvals;
mod budget_policy;
mod consumer;
mod delivery_date;
mod drafts;
#[cfg(test)]
#[path = "../../../tests/integration/exact_handoff_broker.rs"]
mod exact_handoff_broker;
mod letterhead;
mod manual_drafts;
mod master_data;
mod material_plan;
mod order_purchasing;
mod owner_http;
mod partners;
mod purchase_batch;
mod purchase_store;
mod query;
mod store;
mod supplier_confirmation;
mod supplier_confirmation_source;
mod supplier_confirmation_store;
mod supplier_invoices;
mod supplier_quotes;
mod terms;
mod terms_store;

use mongodb::Client;
use nabs_service_runtime::{config, mongo, telemetry};
use serde::{Deserialize, Serialize};
use std::{
    env,
    io::{self, Read},
    process::ExitCode,
    time::Duration,
};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(tag = "contract", deny_unknown_fields, rename_all_fields = "camelCase")]
enum Input {
    #[serde(rename = "stock-shortage.v1")]
    Shortage {
        shortage_id: Uuid,
        order_id: Uuid,
        line_id: Uuid,
        article_id: Uuid,
        unit: Unit,
        missing_quantity: u32,
    },
    #[serde(rename = "get-draft-proposal.v1")]
    Get { shortage_id: Uuid },
}

use procurement::values::{self, CountUnit as Unit};

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Shortage {
    #[serde(with = "uuid::serde::hyphenated")]
    shortage_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    order_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    line_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    article_id: Uuid,
    unit: Unit,
    quantity: i32,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Status {
    Draft,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Proposal {
    #[serde(with = "uuid::serde::hyphenated")]
    proposal_id: Uuid,
    status: Status,
    #[serde(flatten)]
    source: Shortage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Scope {
    tenant_id: Uuid,
    organization_id: Uuid,
}

fn configured_scope() -> Result<Scope, &'static str> {
    let id = |key| {
        config::parse::<Uuid>(key)
            .ok()
            .filter(|id| !id.is_nil())
            .ok_or("missing or invalid Procurement scope")
    };
    Ok(Scope {
        tenant_id: id("PROCUREMENT_TENANT_ID")?,
        organization_id: id("PROCUREMENT_ORGANIZATION_ID")?,
    })
}

async fn run() -> Result<(), &'static str> {
    let scope = configured_scope()?;
    let uri =
        config::required("PROCUREMENT_MONGO_URI").map_err(|_| "missing Procurement connection")?;
    let mut bytes = Vec::new();
    io::stdin()
        .take(8193)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read Procurement input")?;
    if bytes.len() > 8192 {
        return Err("Procurement input too large");
    }
    let input: Input = serde_json::from_slice(&bytes).map_err(|_| "invalid Procurement input")?;
    let client = open_mongo(&uri)
        .await
        .map_err(|_| "invalid Procurement connection")?;
    let outcome = process_input(&client, scope, input).await;
    // Dropping the last client spawns session cleanup that can race Tokio's runtime teardown.
    client.shutdown().await;
    println!(
        "{}",
        serde_json::to_string(&outcome?).map_err(|_| "cannot encode Procurement result")?
    );
    Ok(())
}

async fn process_input(
    client: &Client,
    scope: Scope,
    input: Input,
) -> Result<Option<Proposal>, &'static str> {
    let store = store::Store::new(&client.database("procurement"), scope);
    match input {
        Input::Shortage {
            shortage_id,
            order_id,
            line_id,
            article_id,
            unit,
            missing_quantity,
        } => {
            let quantity = i32::try_from(missing_quantity).map_err(|_| "quantity out of range")?;
            if quantity == 0 {
                return Ok(None);
            }
            store
                .record(Shortage {
                    shortage_id,
                    order_id,
                    line_id,
                    article_id,
                    unit,
                    quantity,
                })
                .await
                .map(Some)
                .map_err(store::Failure::message)
        }
        Input::Get { shortage_id } => store
            .get(shortage_id)
            .await
            .map_err(store::Failure::message),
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
    let outcome = match mode.as_deref() {
        None => run().await.map_err(io::Error::other),
        Some("serve") => query::serve().await,
        Some("provision-consumer") => consumer::provision().await,
        Some("consume") => consumer::consume().await,
        Some("consume-exact-plans") => consumer::consume_exact().await,
        Some("relay") => order_purchasing::events::relay().await,
        Some("consume-purchase-receipts") => order_purchasing::events::consume_receipts().await,
        Some(_) => Err(io::Error::other("Unknown Procurement role")),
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
