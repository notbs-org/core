//! Producer for historical material shortages recorded at legacy netting time.
use super::{
    Plan, Record,
    handoff::{DEADLINE, Handoff, poll},
    key, legacy_record, plans,
};
use crate::preview;
use mongodb::{
    ClientSession, Database, IndexModel,
    bson::{self, DateTime, Document, doc},
    error::{Error, Result},
    options::{IndexOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use nabs_messaging::{ConnectOptions, Connection, Envelope, JetStream, Version};
use nabs_notifications::{
    Binding, Category, Channel, Correlation, Details, EntityRef, Notification, Parameter,
    ParameterValue, Producer, Severity,
};
use nabs_service_runtime::config::{self, ConfigError};
use std::{io, time::Duration};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::time::timeout;
use uuid::Uuid;

const ACTOR_SETTING: &str = "INVENTORY_SHORTAGE_NOTIFICATION_ACTOR_ID";
const CODE: &str = "inventory.material-shortage";
const ENTITY: &str = "material-plan";
const PARAMETER: &str = "uncovered-materials";

struct InventoryShortage;

impl Producer for InventoryShortage {
    const DOMAIN: &'static str = "inventory";
    const CHANNEL: Channel = Channel::Business;

    fn accepts(details: &Details) -> bool {
        details.code == CODE
            && details.category == Category::BusinessAlert
            && details.severity == Severity::Warning
            && details.entity.kind == ENTITY
            && matches!(details.entity.ids.as_slice(), [_, _, plan] if *plan == details.deduplication_key)
            && matches!(details.parameters.as_slice(), [parameter]
                if parameter.name == PARAMETER && matches!(parameter.value, ParameterValue::Count(1..=256)))
    }
}

pub(crate) fn configured_scope() -> io::Result<Option<Scope>> {
    match config::parse::<Uuid>(ACTOR_SETTING) {
        Ok(actor) if !actor.is_nil() => Ok(Some(Scope {
            tenant: preview::uuid_env("INVENTORY_TENANT_ID")?,
            organization: preview::uuid_env("INVENTORY_ORGANIZATION_ID")?,
            actor,
        })),
        Err(ConfigError::Missing(_)) => Ok(None),
        _ => Err(io::Error::other(ConfigError::Invalid(ACTOR_SETTING))),
    }
}

fn uncovered(plan: &Plan) -> u32 {
    // Netting already bounds the tree and coalesces repeated leaves by item.
    // Plan rows are stored in that same order, with exactly one row per item.
    plan.materials
        .iter()
        .filter(|row| row.checked().is_some_and(|row| row.uncovered() > 0))
        .map(|_| 1)
        .sum()
}

pub(super) async fn prepare(
    db: &Database,
    session: &mut ClientSession,
    scope: Scope,
    plan: &Plan,
) -> Result<Option<Handoff>> {
    let count = uncovered(plan);
    if count == 0 {
        return Ok(None);
    }
    let mut inbox_key = preview::scoped(scope.tenant, scope.organization);
    inbox_key.insert("messageId", plan.source_event_id.to_string());
    let correlation = match db
        .collection::<Document>("sales_inbox")
        .find_one(doc! {"_id": inbox_key})
        .session(session)
        .await?
    {
        Some(row) => Correlation::CausedBy {
            correlation_id: Uuid::try_parse(row.get_str("correlationId").map_err(Error::custom)?)
                .map_err(Error::custom)?,
            message_id: plan.source_event_id,
        },
        None => Correlation::Root,
    };
    let binding = Binding::<InventoryShortage>::new(scope).map_err(Error::custom)?;
    let event = binding
        .prepare(
            Details {
                code: CODE.into(),
                category: Category::BusinessAlert,
                severity: Severity::Warning,
                entity: EntityRef {
                    kind: ENTITY.into(),
                    ids: vec![plan.order_id, plan.line_id, plan.id],
                },
                parameters: vec![Parameter {
                    name: PARAMETER.into(),
                    value: ParameterValue::Count(count),
                }],
                deduplication_key: plan.id,
            },
            OffsetDateTime::parse(&plan.created_at, &Rfc3339).map_err(Error::custom)?,
            Version::parse(env!("CARGO_PKG_VERSION")).map_err(Error::custom)?,
            correlation,
        )
        .map_err(Error::custom)?;
    Ok(Some(Handoff {
        event_id: event.message_id,
        pending: true,
        envelope: serde_json::to_string(&event).map_err(Error::custom)?,
    }))
}

async fn publish_next(
    db: &Database,
    broker: &JetStream,
    scope: Scope,
    binding: &Binding<InventoryShortage>,
) -> std::result::Result<bool, &'static str> {
    let rows = plans(db);
    let Some(row) = rows
        .find_one(doc! {
            "_id.tenantId": scope.tenant.to_string(), "_id.organizationId": scope.organization.to_string(),
            "planningPath": "legacy-v1", "shortageNotification.pending": true,
        })
        .sort(doc! {"shortageNotification.event_id": 1})
        .read_concern(ReadConcern::majority())
        .max_time(DEADLINE)
        .await
        .map_err(|_| "read")?
    else {
        return Ok(false);
    };
    let id = row.get_document("_id").map_err(|_| "identity")?.clone();
    let pending: Handoff = bson::from_document(
        row.get_document("shortageNotification")
            .map_err(|_| "outbox")?
            .clone(),
    )
    .map_err(|_| "outbox")?;
    let Record { plan } = legacy_record(row).map_err(|_| "plan")?;
    let event: Envelope<Notification<InventoryShortage>> =
        serde_json::from_str(&pending.envelope).map_err(|_| "envelope")?;
    let details = event.payload.details();
    if id != key(scope, plan.order_id, plan.line_id).map_err(|_| "identity")?
        || event.message_id != pending.event_id
        || event.timestamp != plan.created_at
        || event
            .causation_id
            .is_some_and(|id| id != plan.source_event_id)
        || details.entity.ids != [plan.order_id, plan.line_id, plan.id]
        || !matches!(details.parameters.as_slice(), [parameter]
            if parameter.value == ParameterValue::Count(uncovered(&plan)))
    {
        return Err("identity");
    }
    timeout(DEADLINE, binding.publish(broker, &event))
        .await
        .map_err(|_| "timeout")?
        .map_err(|_| "publish")?;
    rows.update_one(
        doc! {
            "_id": id, "shortageNotification.event_id": pending.event_id.to_string(),
            "shortageNotification.pending": true,
        },
        doc! {"$set": {"shortageNotification.pending": false, "shortageNotification.published_at": DateTime::now()}},
    )
    .write_concern(WriteConcern::majority())
    .await
    .map_err(|_| "mark")?;
    Ok(true)
}

pub(crate) async fn run() -> io::Result<()> {
    let scope = configured_scope()?.ok_or_else(|| {
        io::Error::other("Inventory shortage relay requires the notification service actor")
    })?;
    let binding = Binding::<InventoryShortage>::new(scope).map_err(io::Error::other)?;
    let db = preview::open().await?;
    let broker = Connection::connect(
        &preview::required("NATS_URL")?,
        ConnectOptions::with_user_and_password(
            "inventory_shortage_relay".into(),
            preview::required("NATS_PASSWORD")?,
        )
        .custom_inbox_prefix("_INBOX.inventory_shortage_relay")
        .connection_timeout(Duration::from_secs(2))
        .retry_on_initial_connect(),
    )
    .await
    .map_err(|_| io::Error::other("Could not initialize Inventory shortage relay"))?;
    plans(&db)
        .create_index(
            IndexModel::builder()
                .keys(doc! {"_id.tenantId": 1, "_id.organizationId": 1, "shortageNotification.event_id": 1})
                .options(
                    IndexOptions::builder()
                        .partial_filter_expression(doc! {"planningPath": "legacy-v1", "shortageNotification.pending": true})
                        .build(),
                )
                .build(),
        )
        .await
        .map_err(|_| io::Error::other("Could not initialize Inventory shortage outbox index"))?;
    let jetstream = broker.jetstream(DEADLINE);
    poll(async || publish_next(&db, &jetstream, scope, &binding).await).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        consumer::ConfirmedOrder, material_plan::Demand, netting, receipt_transport_fixture,
    };
    use nabs_messaging::stream;
    use serde_json::json;

    async fn freeze_shortage(
        db: &Database,
        producer_actor: Uuid,
    ) -> (Scope, Plan, Envelope<ConfirmedOrder>) {
        let sale: Envelope<ConfirmedOrder> = serde_json::from_str(include_str!(
            "../../../../contracts/examples/nats/sales-order-confirmed-v1.json"
        ))
        .unwrap();
        sale.validate().unwrap();
        let scope = Scope {
            tenant: sale.tenant_id.unwrap(),
            organization: sale.organization_id.unwrap(),
            actor: Uuid::new_v4(),
        };
        let service = Scope {
            actor: producer_actor,
            ..scope
        };
        let warehouse = preview::Warehouse {
            tenant: scope.tenant,
            organization: scope.organization,
            id: Uuid::new_v4(),
        };
        preview::fixture::seed_warehouse(db, warehouse, true)
            .await
            .unwrap();
        preview::reserve_confirmed(db, warehouse, &sale)
            .await
            .unwrap();
        let (order, line) = (sale.payload.order_id, sale.payload.line_id);
        let id = key(scope, order, line).unwrap();
        let reservation = preview::reservations(db)
            .find_one(doc! {"_id": &id})
            .await
            .unwrap()
            .unwrap();
        let demand = Demand::read(scope, order, line, &reservation).unwrap();
        let gross = serde_json::from_value(json!({
            "sku": "NM-1000", "revision": "A", "pieces": "10", "materials": [], "tree": [
                {"sku": "NM-ENDPLATE", "name": "End plate", "revision": null, "pieces": "20", "children": []}
            ]
        }))
        .unwrap();
        let tree = netting::checked(gross, &demand.root, demand.pieces).unwrap();
        let commit = || super::super::persist(db, scope, id.clone(), &demand, &tree, Some(service));
        let (plan, created) = commit().await.unwrap();
        assert!(created);
        assert_eq!(plan.materials[0].uncovered, "12");
        let (replayed, created) = commit().await.unwrap();
        assert!(!created);
        assert_eq!(replayed.id, plan.id);
        (service, plan, sale)
    }

    #[tokio::test]
    #[ignore = "seeds only the disposable loopback Inventory database for the Workspace proof"]
    async fn freeze_shortage_for_workspace() {
        use mongodb::options::{ClientOptions, ServerAddress};

        let uri = preview::required("INVENTORY_MONGO_URI").unwrap();
        assert!(uri.starts_with("mongodb://inventory_fixture:"));
        let options = ClientOptions::parse(uri).await.unwrap();
        assert!(matches!(
            options.hosts.as_slice(), [ServerAddress::Tcp { host, port: Some(_) }] if host == "127.0.0.1"
        ));
        assert_eq!(options.direct_connection, Some(true));
        let db = preview::open().await.unwrap();
        let configured = configured_scope().unwrap().unwrap();
        let (service, _, _) = freeze_shortage(&db, configured.actor).await;
        assert_eq!(service.tenant, configured.tenant);
        assert_eq!(service.organization, configured.organization);
    }

    #[tokio::test]
    #[ignore = "requires a disposable replica set and empty loopback JetStream"]
    async fn publishes_one_committed_shortage_after_broker_recovery() {
        let (db, jetstream, drop_database) = receipt_transport_fixture::connect("inventory").await;
        let ops = jetstream.operations();
        assert_eq!(ops.query_account().await.unwrap().streams, 0);
        let (service, plan, sale) = freeze_shortage(&db, Uuid::new_v4()).await;
        let id = key(service, plan.order_id, plan.line_id).unwrap();
        let binding = Binding::<InventoryShortage>::new(service).unwrap();

        assert!(matches!(
            publish_next(&db, &jetstream, service, &binding).await,
            Err("publish" | "timeout")
        ));
        let foreign = Scope {
            organization: Uuid::new_v4(),
            ..service
        };
        let foreign_binding = Binding::<InventoryShortage>::new(foreign).unwrap();
        assert_eq!(
            publish_next(&db, &jetstream, foreign, &foreign_binding).await,
            Ok(false)
        );
        let pending = plans(&db)
            .find_one(doc! {"_id": &id, "shortageNotification.pending": true})
            .await
            .unwrap()
            .unwrap();
        let original = pending
            .get_document("shortageNotification")
            .unwrap()
            .get_str("envelope")
            .unwrap();
        let event: Envelope<Notification<InventoryShortage>> =
            serde_json::from_str(original).unwrap();
        assert_eq!(event.causation_id, Some(sale.message_id));
        assert_eq!(event.correlation_id, sale.correlation_id);
        assert_eq!(event.payload.details().deduplication_key, plan.id);
        assert!(event.payload.details().parameters[0].value == ParameterValue::Count(1));
        assert!(matches!(
            foreign_binding.publish(&jetstream, &event).await,
            Err(nabs_notifications::Error::ScopeDenied)
        ));

        const STREAM: &str = "NABS_BUSINESS_EVENTS_V1";
        let stream = ops
            .create_stream(stream::Config {
                name: STREAM.into(),
                description: Some(receipt_transport_fixture::STREAM_MARKER.into()),
                subjects: vec![binding.subject().into()],
                storage: stream::StorageType::Memory,
                max_messages: 4,
                max_age: Duration::from_secs(60),
                max_message_size: 8192,
                duplicate_window: Duration::from_secs(30),
                ..Default::default()
            })
            .await
            .unwrap();
        // Simulate losing the local mark after a broker acknowledgement.
        binding.publish(&jetstream, &event).await.unwrap();
        assert_eq!(
            publish_next(&db, &jetstream, service, &binding).await,
            Ok(true)
        );
        assert_eq!(
            publish_next(&db, &jetstream, service, &binding).await,
            Ok(false)
        );
        assert_eq!(
            stream.get_raw_message(1).await.unwrap().payload.as_ref(),
            original.as_bytes()
        );
        assert!(stream.get_raw_message(2).await.is_err());
        assert!(
            plans(&db)
                .find_one(doc! {"_id": &id, "shortageNotification.pending": false})
                .await
                .unwrap()
                .is_some()
        );
        ops.delete_stream(STREAM).await.unwrap();
        if drop_database {
            db.drop().await.unwrap();
        }
    }
}
