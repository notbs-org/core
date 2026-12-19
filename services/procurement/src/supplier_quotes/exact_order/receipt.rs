//! Decode an exact Inventory fact against one verified Procurement order.
//! The caller must establish the Inventory publisher and the allowed scope.

use super::{Order, Quantity, object, positive};
use crate::{
    Scope,
    material_plan::{canonical_id, canonical_uuid, required_revision, revision, sku},
};
use nabs_messaging::{
    Contract, Delivery, Envelope, Error, HeaderMap, Kind, Layer, Route, Scope as SubjectScope,
};
use procurement::values::{is_multiple_of, least_common_multiple, microunits, times};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

const MAX_BODY_BYTES: usize = 7 * 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Posted {
    #[serde(with = "canonical_id")]
    pub(crate) receipt_id: Uuid,
    #[serde(with = "canonical_id")]
    pub(crate) plan_id: Uuid,
    #[serde(with = "canonical_id")]
    demand_id: Uuid,
    #[serde(with = "canonical_id")]
    allocation_id: Uuid,
    #[serde(with = "canonical_id")]
    pub(crate) purchase_order_id: Uuid,
    #[serde(with = "canonical_id")]
    pub(crate) purchase_line_id: Uuid,
    sku: String,
    #[serde(deserialize_with = "required_revision")]
    revision: Option<String>,
    #[serde(deserialize_with = "object")]
    accepted_stock: Quantity,
    pub(crate) receipt_sequence: i32,
}

impl Contract for Posted {
    const ROUTE: Route<'static> = Route {
        layer: Layer::Business,
        domain: "inventory",
        kind: Kind::Event,
        resource: "purchase-receipt",
        action: "posted",
    };
    const SCHEMA_VERSION: &'static str = "2.0.0";
    const PROTOCOL_SUPPORT: &'static str = "=1.0.0";
    const SCHEMA_SUPPORT: &'static str = "=2.0.0";
    const DELIVERY: Delivery = Delivery::JetStream("NABS_BUSINESS_EVENTS_V2");

    fn validate(&self) -> Result<(), Error> {
        if !sku(&self.sku)
            || self
                .revision
                .as_deref()
                .is_some_and(|value| !revision(value))
            || self.receipt_sequence < 1
            || positive(&self.accepted_stock, self.accepted_stock.unit.as_str()).is_err()
        {
            return Err(Error::InvalidEnvelope("exact receipt payload"));
        }
        Ok(())
    }
}

pub(crate) fn decode(
    scope: Scope,
    subject: &str,
    headers: &HeaderMap,
    bytes: &[u8],
) -> Result<Envelope<Posted>, Error> {
    let invalid = || Error::InvalidEnvelope("exact receipt evidence");
    if bytes.len() > MAX_BODY_BYTES
        || Posted::ROUTE.subject(1, SubjectScope::Tenant(scope.tenant_id), 2)? != subject
    {
        return Err(invalid());
    }
    let event = Envelope::<Posted>::decode(subject, headers, bytes)?;
    let fact = &event.payload;
    let raw: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if event.source_service != "nabs.inventory"
        || event.tenant_id != Some(scope.tenant_id)
        || event.organization_id != Some(scope.organization_id)
        || event.message_id != event.correlation_id
        || event.message_id == fact.receipt_id
        || raw.get("causationId").is_some()
        || !raw.get("payload").is_some_and(Value::is_object)
        || event
            .actor
            .as_ref()
            .and_then(|actor| canonical_uuid(&actor.id))
            .is_none()
        || !raw
            .get("actor")
            .and_then(Value::as_object)
            .is_some_and(|actor| actor.len() == 2)
    {
        return Err(invalid());
    }
    Ok(event)
}

pub(crate) struct Limit {
    pub(crate) accepted: u128,
    pub(crate) ordered: u128,
    pub(crate) minimum_step: u128,
}

pub(crate) fn check_order(fact: &Posted, order: &Order) -> Result<Limit, Error> {
    let invalid = || Error::InvalidEnvelope("exact receipt evidence");
    if fact.plan_id != order.plan_id || fact.purchase_order_id != order.purchase_order_id {
        return Err(invalid());
    }
    let line = order
        .lines
        .iter()
        .find(|line| line.purchase_line_id == fact.purchase_line_id)
        .ok_or_else(invalid)?;
    let unit = line.ordered_stock.unit.as_str();
    let accepted = positive(&fact.accepted_stock, unit).map_err(|_| invalid())?;
    let increment = positive(&line.conversion.stock_increment, unit).map_err(|_| invalid())?;
    let limit = positive(&line.ordered_stock, unit).map_err(|_| invalid())?;
    // Stock-only evidence must also represent an exact lot on the frozen
    // purchase increment, not simply fit the finer stock increment.
    let conversion = &line.conversion;
    let purchase_step = positive(
        &conversion.purchase_increment,
        line.ordered_purchase.unit.as_str(),
    )
    .map_err(|_| invalid())?;
    let factor = positive(&conversion.to, unit).map_err(|_| invalid())?;
    let converted_step = times(&purchase_step, &factor).ok_or_else(invalid)?;
    if line.demand_id != fact.demand_id
        || line.allocation_id != fact.allocation_id
        || line.sku != fact.sku
        || line.revision != fact.revision
        || !is_multiple_of(&accepted, &increment)
        || !is_multiple_of(&accepted, &converted_step)
        || limit < accepted
    {
        return Err(invalid());
    }
    let accepted = microunits(&accepted).ok_or_else(invalid)?;
    let ordered = microunits(&limit).ok_or_else(invalid)?;
    // For steps finer than six decimal places, scale the stock increment to
    // common integer units first. The LCM is the minimum representable lot.
    let minimum_step = least_common_multiple(&increment, &converted_step)
        .as_ref()
        .and_then(microunits)
        .ok_or_else(invalid)?;
    let preceding = u128::try_from(fact.receipt_sequence - 1).map_err(|_| invalid())?;
    if accepted + preceding * minimum_step > ordered {
        return Err(invalid());
    }
    Ok(Limit {
        accepted,
        ordered,
        minimum_step,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supplier_quotes::exact_order::tests::orders;
    use serde_json::json;

    fn decode(
        scope: Scope,
        order: &Order,
        subject: &str,
        headers: &HeaderMap,
        bytes: &[u8],
    ) -> Result<Envelope<Posted>, Error> {
        let event = super::decode(scope, subject, headers, bytes)?;
        check_order(&event.payload, order)?;
        Ok(event)
    }

    #[test]
    fn reads_original_receipt_evidence_and_rejects_other_scope_line_or_major() {
        let mut sample: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/examples/nats/inventory-purchase-receipt-posted-v1.json"
        ))
        .unwrap();
        let mut event = sample["envelope"].take();
        let scope = Scope {
            tenant_id: serde_json::from_value(event["tenantId"].clone()).unwrap(),
            organization_id: serde_json::from_value(event["organizationId"].clone()).unwrap(),
        };
        let subject = sample["subject"].as_str().unwrap().to_owned();
        let values = orders();
        let order: Order = serde_json::from_value(values[0].clone()).unwrap();
        let order = order.checked().unwrap();
        let line = &order.lines[1];
        let subject = subject.strip_suffix(".v1").unwrap().to_owned() + ".v2";
        event["messageType"] = json!(subject);
        event["schemaVersion"] = json!("2.0.0");
        let mut payload = json!({
            "receiptId": event["payload"]["receiptId"],
            "planId": order.plan_id,
            "demandId": line.demand_id,
            "allocationId": line.allocation_id,
            "purchaseOrderId": order.purchase_order_id,
            "purchaseLineId": line.purchase_line_id,
            "sku": line.sku,
            "revision": line.revision,
            "acceptedStock": {"value": "0.05", "unit": "KG"},
            "receiptSequence": 1,
        });
        event["payload"] = payload.clone();
        let mut headers = HeaderMap::new();
        for (header, field) in [
            ("Protocol-Version", "protocolVersion"),
            ("Schema-Version", "schemaVersion"),
            ("Service-Version", "serviceVersion"),
            ("Message-Id", "messageId"),
            ("Correlation-Id", "correlationId"),
            ("Source", "sourceService"),
            ("Tenant-Id", "tenantId"),
            ("Organization-Id", "organizationId"),
        ] {
            headers.insert(
                format!("Nabs-{header}").as_str(),
                event[field].as_str().unwrap(),
            );
        }
        headers.insert("Content-Type", "application/json");
        headers.insert("Nats-Msg-Id", event["messageId"].as_str().unwrap());
        let bytes = serde_json::to_vec(&event).unwrap();
        let original = decode(scope, &order, &subject, &headers, &bytes).unwrap();
        assert_eq!(serde_json::to_value(original.payload).unwrap(), payload);
        assert!(
            decode(
                Scope {
                    organization_id: Uuid::new_v4(),
                    ..scope
                },
                &order,
                &subject,
                &headers,
                &bytes
            )
            .is_err()
        );
        assert!(
            decode(
                Scope {
                    tenant_id: Uuid::new_v4(),
                    ..scope
                },
                &order,
                &subject,
                &headers,
                &bytes
            )
            .is_err()
        );

        headers.insert(
            "Nats-Msg-Id",
            format!("replay-10-{}", event["messageId"].as_str().unwrap()).as_str(),
        );
        assert_eq!(
            serde_json::to_value(
                decode(scope, &order, &subject, &headers, &bytes)
                    .unwrap()
                    .payload
            )
            .unwrap(),
            payload
        );

        for quantity in [
            json!({"value": "0", "unit": "KG"}),
            json!({"value": "0.0501", "unit": "KG"}),
            json!({"value": "1", "unit": "KG"}),
            json!({"value": "0.05", "unit": "EA"}),
        ] {
            event["payload"]["acceptedStock"] = quantity;
            assert!(
                decode(
                    scope,
                    &order,
                    &subject,
                    &headers,
                    &serde_json::to_vec(&event).unwrap()
                )
                .is_err()
            );
        }
        event["payload"] = payload.clone();
        event["payload"]["allocationId"] = json!(order.lines[0].allocation_id);
        assert!(
            decode(
                scope,
                &order,
                &subject,
                &headers,
                &serde_json::to_vec(&event).unwrap()
            )
            .is_err()
        );
        payload.as_object_mut().unwrap().remove("acceptedStock");
        event["payload"] = payload;
        assert!(
            decode(
                scope,
                &order,
                &subject,
                &headers,
                &serde_json::to_vec(&event).unwrap()
            )
            .is_err()
        );
    }
}
