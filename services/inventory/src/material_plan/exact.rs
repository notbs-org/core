//! Frozen shortage evidence in the draft `netted.payload` shape.

use super::{Bson, Document, Item, UNAVAILABLE, bson};
use crate::exact_stock::Quantity;
use crate::values::StockQuantity;
use axum::http::StatusCode;
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use std::collections::BTreeSet;
use uuid::Uuid;

pub(in crate::material_plan) mod saved;

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Plan {
    #[serde(with = "id")]
    plan_id: Uuid,
    #[serde(with = "id")]
    order_id: Uuid,
    #[serde(with = "id")]
    line_id: Uuid,
    #[serde(deserialize_with = "object")]
    bom: Bom,
    #[serde(deserialize_with = "demand_rows")]
    demand_rows: Vec<Demand>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Bom {
    sku: String,
    revision: String,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Demand {
    #[serde(with = "id")]
    demand_id: Uuid,
    sku: String,
    #[serde(deserialize_with = "required_revision")]
    revision: Option<String>,
    #[serde(deserialize_with = "object")]
    net_shortage_stock: Quantity,
    #[serde(deserialize_with = "object")]
    stock_increment: Quantity,
    #[serde(with = "id")]
    article_id: Uuid,
    unit_roles_revision: i32,
}

mod id {
    use super::*;

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Uuid, D::Error> {
        let text = String::deserialize(input)?;
        Uuid::try_parse(&text)
            .ok()
            .filter(|id| !id.is_nil() && id.hyphenated().to_string() == text)
            .ok_or_else(|| serde::de::Error::custom("expected a nonzero canonical UUID"))
    }

    pub(super) use uuid::serde::hyphenated::serialize;
}

fn required_revision<'de, D: Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    Option::deserialize(input)
}

fn object<'de, D: Deserializer<'de>, T: DeserializeOwned>(input: D) -> Result<T, D::Error> {
    bson::from_document(Document::deserialize(input)?).map_err(serde::de::Error::custom)
}

fn demand_rows<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<Demand>, D::Error> {
    Vec::<Document>::deserialize(input)?
        .into_iter()
        .map(|row| bson::from_document(row).map_err(serde::de::Error::custom))
        .collect()
}

pub(super) fn read(record: Document, order: Uuid, line: Uuid) -> Result<Plan, StatusCode> {
    if record.contains_key("plan") || record.contains_key("handoff") {
        return Err(UNAVAILABLE);
    }
    let Some(Bson::Document(payload)) = record.get("exactPlan") else {
        return Err(UNAVAILABLE);
    };
    let plan: Plan = bson::from_document(payload.clone()).map_err(|_| UNAVAILABLE)?;
    if plan.order_id != order || plan.line_id != line || !plan.valid() {
        return Err(UNAVAILABLE);
    }
    Ok(plan)
}

impl Plan {
    fn valid(&self) -> bool {
        let root = Item {
            sku: self.bom.sku.clone(),
            revision: Some(self.bom.revision.clone()),
        };
        if self.plan_id.is_nil()
            || self.order_id.is_nil()
            || self.line_id.is_nil()
            || !root.valid()
            || !(1..=32).contains(&self.demand_rows.len())
        {
            return false;
        }
        let mut previous = None;
        let mut ids = BTreeSet::new();
        for row in &self.demand_rows {
            let item = Item {
                sku: row.sku.clone(),
                revision: row.revision.clone(),
            };
            if !item.valid()
                || previous.as_ref().is_some_and(|prior| prior >= &item)
                || row.demand_id.is_nil()
                || row.article_id.is_nil()
                || !ids.insert(row.demand_id)
                || row.unit_roles_revision < 1
                || !row.net_shortage_stock.uses_increment(&row.stock_increment)
            {
                return false;
            }
            previous = Some(item);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        material_plan::{PlanPath, READ, get, handoff, key, plans, project},
        query::Inventory,
        test_auth::{fixture_auth, fixture_headers},
    };
    use axum::{
        body::Bytes,
        extract::{Path, State},
    };
    use mongodb::{Client, bson::doc};
    use nabs_identity::Scope;
    use serde_json::{Value, json};

    fn fixture() -> (Scope, Uuid, Uuid, Value, Document) {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../contracts/proposals/examples/exact-planned-purchasing.json"
        ))
        .unwrap();
        let envelope = &fixture["netted"]["envelope"];
        let scope = Scope {
            tenant: serde_json::from_value(envelope["tenantId"].clone()).unwrap(),
            organization: serde_json::from_value(envelope["organizationId"].clone()).unwrap(),
            actor: Uuid::from_u128(11),
        };
        let evidence = envelope["payload"].clone();
        let order = serde_json::from_value(evidence["orderId"].clone()).unwrap();
        let line = serde_json::from_value(evidence["lineId"].clone()).unwrap();
        let record = doc! {
            "_id": key(scope, order, line).unwrap(),
            "schemaVersion": 2,
            "planningPath": "exact-v2",
            "exactPlan": bson::to_document(&evidence).unwrap(),
        };
        (scope, order, line, evidence, record)
    }

    #[test]
    fn selects_only_the_requested_major_and_refuses_missing_or_incompatible_demand() {
        let (_, order, line, evidence, record) = fixture();
        let lookup = |record, path| {
            project(record, order, line, path).map(|view| serde_json::to_value(view).unwrap())
        };
        assert_eq!(
            lookup(record.clone(), PlanPath::Legacy),
            Err(StatusCode::NOT_FOUND)
        );
        assert_eq!(lookup(record.clone(), PlanPath::Exact).unwrap(), evidence);
        assert_eq!(
            evidence["demandRows"][3]["netShortageStock"],
            json!({"value": "0.2", "unit": "KG"})
        );

        for value in [json!("0"), json!("0.2001"), json!(0.2)] {
            let mut invalid = evidence.clone();
            invalid["demandRows"][3]["netShortageStock"]["value"] = value;
            let mut row = record.clone();
            row.insert("exactPlan", bson::to_document(&invalid).unwrap());
            assert_eq!(lookup(row, PlanPath::Exact), Err(UNAVAILABLE));
        }
        let mut positional = evidence.clone();
        positional["demandRows"][3]["netShortageStock"] = json!(["0.2", "KG"]);
        let mut row = record.clone();
        row.insert("exactPlan", bson::to_document(&positional).unwrap());
        assert_eq!(lookup(row, PlanPath::Exact), Err(UNAVAILABLE));
        let mut missing = record.clone();
        missing.remove("exactPlan");
        assert_eq!(lookup(missing, PlanPath::Exact), Err(UNAVAILABLE));
        let mut unknown = record;
        unknown.insert("planningPath", "exact-v3");
        assert_eq!(lookup(unknown, PlanPath::Exact), Err(UNAVAILABLE));
    }

    #[tokio::test]
    #[ignore = "requires a disposable MongoDB replica set"]
    async fn scoped_owner_reads_exact_evidence_without_registering_a_route() {
        let uri = std::env::var("INVENTORY_RECEIPT_TEST_MONGO_URI").unwrap();
        let db = Client::with_uri_str(uri)
            .await
            .unwrap()
            .default_database()
            .unwrap();
        let (scope, order, line, evidence, record) = fixture();
        plans(&db).insert_one(record.clone()).await.unwrap();
        let state = |scope, permissions| Inventory {
            db: db.clone(),
            auth: fixture_auth(scope, None, permissions),
            stock_warehouse: None,
        };
        let owner = state(scope, &[READ, "inventory.material-plan.send"]);
        let headers = fixture_headers(scope);
        let result = super::super::read(&owner, &headers, order, line, PlanPath::Exact).await;
        assert_eq!(serde_json::to_value(result.unwrap()).unwrap(), evidence);
        assert_eq!(
            get(State(owner.clone()), headers.clone(), Path((order, line)))
                .await
                .err(),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            handoff::send(
                State(owner.clone()),
                headers.clone(),
                Path((order, line)),
                Bytes::new(),
            )
            .await
            .err(),
            Some(StatusCode::NOT_FOUND)
        );
        let historical_line = Uuid::new_v4();
        let historical = json!({
            "id": Uuid::new_v4(), "order_id": order, "line_id": historical_line,
            "warehouse_id": Uuid::new_v4(), "source_event_id": Uuid::new_v4(),
            "sku": "ROOT", "product_revision": "A", "pieces": "1", "unit": "EA",
            "created_at": "2026-11-28T08:00:00Z",
            "production": [{"sku": "ROOT", "revision": "A", "requested": "1", "reserved": "0", "uncovered": "1"}],
            "materials": [{"sku": "LEAF", "revision": null, "requested": "1", "reserved": "1", "uncovered": "0"}],
        });
        plans(&db)
            .insert_one(doc! {
                "_id": key(scope, order, historical_line).unwrap(),
                "schemaVersion": 1,
                "plan": bson::to_document(&historical).unwrap(),
            })
            .await
            .unwrap();
        let reopened = get(
            State(owner.clone()),
            headers.clone(),
            Path((order, historical_line)),
        )
        .await
        .unwrap();
        assert_eq!(serde_json::to_value(reopened.0).unwrap(), historical);
        assert_eq!(
            super::super::read(&owner, &headers, order, historical_line, PlanPath::Exact)
                .await
                .err(),
            Some(StatusCode::NOT_FOUND)
        );
        for foreign in [
            Scope {
                tenant: Uuid::new_v4(),
                ..scope
            },
            Scope {
                organization: Uuid::new_v4(),
                ..scope
            },
        ] {
            let result = super::super::read(
                &state(foreign, &[READ]),
                &fixture_headers(foreign),
                order,
                line,
                PlanPath::Exact,
            )
            .await;
            assert_eq!(result.err(), Some(StatusCode::NOT_FOUND));
        }
        let denied =
            super::super::read(&state(scope, &[]), &headers, order, line, PlanPath::Exact).await;
        assert_eq!(denied.err(), Some(StatusCode::FORBIDDEN));
        assert_eq!(
            plans(&db)
                .find_one(doc! {"_id": key(scope, order, line).unwrap()})
                .await
                .unwrap(),
            Some(record)
        );
    }
}
