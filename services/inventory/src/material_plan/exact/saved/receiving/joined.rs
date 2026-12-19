//! Internal owner-to-owner rehearsal of the proposed exact receipt GET.

use super::source_receiver::SourceReceiver;
use super::{super::rows, *};
use crate::material_plan::{PlanPath, admitted_path, key as plan_key, plans};
use axum::http::{HeaderMap, StatusCode, header};
use mongodb::Client;
use nabs_identity::{Auth, ORGANIZATION_HEADER, TENANT_HEADER};
use nabs_messaging::{Contract, Delivery, HeaderMap as WireHeaders, JetStream};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    #[serde(with = "super::super::id")]
    plan_id: Uuid,
    #[serde(with = "super::super::id")]
    purchase_order_id: Uuid,
    #[serde(deserialize_with = "rows")]
    lines: Vec<SourceLine>,
}

async fn binding(
    db: &Database,
    receiver: &SourceReceiver,
    port: u16,
    (sales_order, sales_line): (Uuid, Uuid),
    request: &Request,
) -> std::result::Result<Binding, StatusCode> {
    let id = plan_key(receiver.scope(), sales_order, sales_line)?;
    let row = plans(db)
        .find_one(doc! {"_id": id})
        .max_time(Duration::from_secs(2))
        .await
        .map_err(|_| UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    admitted_path(&row, PlanPath::Exact)?;
    let plan = super::super::read(&row, sales_order, sales_line)?;
    let data = receiver.fetch_exact(port, request.order).await?;
    let mut json = serde_json::Deserializer::from_slice(&data);
    let source: Source = super::super::object(&mut json).map_err(|_| UNAVAILABLE)?;
    json.end().map_err(|_| UNAVAILABLE)?;
    if source.purchase_order_id != request.order
        || source.plan_id != plan.plan_id
        || !(1..=32).contains(&source.lines.len())
    {
        return Err(UNAVAILABLE);
    }
    let mut line_ids = std::collections::BTreeSet::new();
    let mut allocation_ids = std::collections::BTreeSet::new();
    if !source.lines.iter().all(|line| {
        line_ids.insert(line.purchase_line_id) && allocation_ids.insert(line.allocation_id)
    }) {
        return Err(UNAVAILABLE);
    }
    let line = source
        .lines
        .into_iter()
        .find(|line| {
            line.purchase_line_id == request.line && line.allocation_id == request.allocation
        })
        .ok_or(StatusCode::NOT_FOUND)?;
    Binding::checked(&plan, source.plan_id, source.purchase_order_id, line).ok_or(UNAVAILABLE)
}

async fn prepare(receipt: &Receipt<'_>, source: &Binding) -> Result<Lot> {
    stock_admission::transaction(
        receipt.db,
        &(receipt, source),
        |session, &(receipt, source)| receipt.prepare_in(session, Some(source)).boxed(),
    )
    .await
}

#[derive(Deserialize)]
struct Peer {
    port: u16,
    issued: Vec<PurchaseLine>,
}

#[derive(Deserialize)]
struct PurchaseLine {
    order: Uuid,
    line: Uuid,
}

pub(in super::super) async fn receive(
    handoff: &Path,
    uri: &str,
    scope: Scope,
    sales: (Uuid, Uuid),
    plan: Uuid,
    buys: &[Uuid],
    lots: &Value,
) {
    let auth = Auth::load(
        handoff
            .with_file_name("receipt-inventory-policy.json")
            .to_str()
            .unwrap(),
        handoff.with_file_name("issuer-jwks.json").to_str().unwrap(),
    )
    .unwrap();
    let peer: Peer = serde_json::from_slice(
        &std::fs::read(handoff.with_file_name("receipt-owner.json")).unwrap(),
    )
    .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        std::env::var("NABS_EXACT_TEST_RECEIVER")
            .unwrap()
            .parse()
            .unwrap(),
    );
    headers.insert(TENANT_HEADER, scope.tenant.to_string().parse().unwrap());
    headers.insert(
        ORGANIZATION_HEADER,
        scope.organization.to_string().parse().unwrap(),
    );
    let receiver = SourceReceiver::verify(&auth, &headers).unwrap();
    assert_eq!(receiver.scope().actor, Uuid::from_u128(504));
    for selector in [TENANT_HEADER, ORGANIZATION_HEADER] {
        let mut foreign = headers.clone();
        foreign.insert(selector, Uuid::new_v4().to_string().parse().unwrap());
        assert_eq!(
            SourceReceiver::verify(&auth, &foreign).err(),
            Some(StatusCode::FORBIDDEN)
        );
    }
    let mut wrong_grant = headers.clone();
    wrong_grant.insert(
        header::AUTHORIZATION,
        std::env::var("NABS_EXACT_TEST_RECEIVER_NO_SOURCE")
            .unwrap()
            .parse()
            .unwrap(),
    );
    let denied = SourceReceiver::verify(&auth, &wrong_grant).unwrap();
    assert_eq!(
        denied
            .fetch_exact(peer.port, peer.issued[0].order)
            .await
            .unwrap_err(),
        StatusCode::FORBIDDEN
    );

    let db = connect(uri).await;
    initialize_waiting(&db).await.unwrap();
    outbox::initialize(&db).await.unwrap();
    let broker = crate::exact_handoff_broker::connect("inventory_exact_receipt_relay").await;
    let jetstream = broker.jetstream(Duration::from_secs(3));
    assert_eq!(peer.issued.len(), buys.len());
    for ((line, allocation), (sku, remaining, total, unit)) in peer.issued.iter().zip(buys).zip([
        ("PACK-LEAF", "1", "24", "EA"),
        ("WEIGHT-LEAF", "0.025", "0.125", "KG"),
    ]) {
        let example = &lots[sku];
        let first = Request {
            order: line.order,
            line: line.line,
            allocation: *allocation,
            receipt: Uuid::new_v4(),
            predecessor: None,
            accepted: serde_json::from_value(example["accepted_purchase"].clone()).unwrap(),
        };
        let wrong_line = Request {
            line: Uuid::new_v4(),
            ..first.clone()
        };
        assert_eq!(
            binding(&db, &receiver, peer.port, sales, &wrong_line)
                .await
                .unwrap_err(),
            StatusCode::NOT_FOUND
        );
        let source = binding(&db, &receiver, peer.port, sales, &first)
            .await
            .unwrap();
        assert_eq!(source.plan, plan);
        assert_eq!(source.source.sku, sku);
        let receipt = Receipt {
            db: &db,
            scope: receiver.scope(),
            request: &first,
        };
        let prepared = prepare(&receipt, &source).await.unwrap();
        assert_eq!(
            serde_json::to_value(&prepared.stock).unwrap(),
            example["accepted_stock"]
        );
        let posted = receipt.confirm().await.unwrap();
        assert_eq!(posted.progress.sequence, 1);
        assert_eq!(posted.progress.purchase, first.accepted);
        assert_eq!(posted.progress.held, prepared.stock);
        assert_eq!(posted.physical.on_hand, prepared.stock);

        let reopened = connect(uri).await;
        let receipt = Receipt {
            db: &reopened,
            ..receipt
        };
        assert_eq!(receipt.prepare().await.unwrap(), prepared);
        assert_eq!(receipt.confirm().await.unwrap(), posted);
        let outbox = reopened.collection::<Document>(RECEIPTS);
        let pending: crate::material_plan::handoff::Handoff = field(
            &outbox
                .find_one(doc! {"_id": receipt.receipt_id()})
                .await
                .unwrap()
                .unwrap(),
            "exactOutbox",
        )
        .unwrap();
        assert!(pending.pending);
        if unit == "EA" {
            let wrong_publisher =
                crate::exact_handoff_broker::connect("inventory_exact_plan_relay")
                    .await
                    .jetstream(Duration::from_secs(2));
            assert_eq!(
                outbox::publish(&reopened, &wrong_publisher, scope, None, || Ok(())).await,
                Err("ack"),
                "publication without the receipt grant cannot clear the pending fact"
            );
            assert_eq!(
                outbox::publish(&reopened, &jetstream, scope, None, || {
                    Err("interrupted after broker ACK")
                })
                .await,
                Err("interrupted after broker ACK")
            );
        }
        let reopened = connect(uri).await;
        let resumed = crate::exact_handoff_broker::connect("inventory_exact_receipt_relay")
            .await
            .jetstream(Duration::from_secs(3));
        assert_eq!(
            outbox::publish(&reopened, &resumed, scope, None, || Ok(())).await,
            Ok(true)
        );
        assert_eq!(
            outbox::publish(&reopened, &resumed, scope, None, || Ok(())).await,
            Ok(false)
        );
        let stored: crate::material_plan::handoff::Handoff = field(
            &outbox
                .find_one(doc! {"_id": receipt.receipt_id()})
                .await
                .unwrap()
                .unwrap(),
            "exactOutbox",
        )
        .unwrap();
        assert_eq!(stored.envelope, pending.envelope);
        assert_eq!(stored.event_id, pending.event_id);
        assert!(!stored.pending);
        if unit == "EA" {
            first_pack_deliveries(&jetstream, scope, &pending.envelope).await;
        }

        let second = Request {
            receipt: Uuid::new_v4(),
            predecessor: Some(first.receipt),
            accepted: Quantity::parse(remaining, first.accepted.unit.as_str()).unwrap(),
            ..first.clone()
        };
        let source_again = binding(&reopened, &receiver, peer.port, sales, &second)
            .await
            .unwrap();
        assert_eq!(source_again, source);
        let receipt = Receipt {
            request: &second,
            ..receipt
        };
        prepare(&receipt, &source_again).await.unwrap();
        let (posted, replay) = tokio::join!(receipt.confirm(), receipt.confirm());
        let middle = posted.unwrap();
        assert_eq!(replay.unwrap(), middle);
        assert_eq!(middle.progress.sequence, 2);
        let posted = if unit == "KG" {
            // Commit the last two lots in order, then deliver the third first.
            let third = Request {
                receipt: Uuid::new_v4(),
                predecessor: Some(second.receipt),
                accepted: first.accepted.clone(),
                ..second.clone()
            };
            let receipt = Receipt {
                request: &third,
                ..receipt
            };
            prepare(&receipt, &source_again).await.unwrap();
            let posted = receipt.confirm().await.unwrap();
            assert_eq!(posted.progress.sequence, 3);
            assert_eq!(
                outbox::publish(&reopened, &jetstream, scope, Some(third.receipt), || Ok(())).await,
                Ok(true)
            );
            posted
        } else {
            middle
        };
        assert_eq!(
            outbox::publish(&reopened, &jetstream, scope, None, || Ok(())).await,
            Ok(true)
        );
        assert_eq!(posted.progress.purchase, source.source.ordered_purchase);
        let total = Quantity::parse(total, unit).unwrap();
        assert_eq!(posted.progress.held, total);
        assert_eq!(posted.physical.on_hand, total);
        assert_eq!(posted.physical.available, quantity(0, unit).unwrap());

        let excess = Request {
            receipt: Uuid::new_v4(),
            predecessor: Some(posted.lot.request.receipt),
            ..first.clone()
        };
        let excess = Receipt {
            request: &excess,
            ..receipt
        };
        let error = prepare(&excess, &source).await.unwrap_err();
        assert_eq!(error.get_custom::<Reject>(), Some(&Reject::Quantity));
        assert_eq!(
            reopened
                .collection::<Document>(RECEIPTS)
                .count_documents(doc! {"lot.binding.purchase_order": line.order.to_string()})
                .await
                .unwrap(),
            u64::try_from(posted.progress.sequence).unwrap()
        );
        let movements = reopened.collection::<Document>(stock::MOVEMENTS);
        assert_eq!(
            movements
                .count_documents(doc! {"purchaseOrderId": line.order.to_string()})
                .await
                .unwrap(),
            u64::try_from(posted.progress.sequence).unwrap()
        );
        let catalog = CatalogStock {
            tenant: scope.tenant,
            organization: scope.organization,
            warehouse: source.warehouse,
            sku,
            revision: source.source.revision.as_deref(),
        };
        for lot in [&prepared, &posted.lot] {
            let movement = movements
                .find_one(doc! {"_id": stock::movement_id(&catalog, lot)})
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                stock::read_movement(&movement, &catalog, lot).unwrap(),
                lot.stock
            );
        }
    }
    let original = receipt_stream().await.get_raw_message(6).await.unwrap();
    publish_variant(
        &jetstream,
        original.subject.as_str(),
        &original.headers,
        &original.payload,
        "/payload/receiptId",
        json!(Uuid::new_v4()),
    )
    .await;
}

async fn receipt_stream() -> nabs_messaging::stream::Stream<()> {
    let Delivery::JetStream(name) = outbox::Fact::DELIVERY else {
        panic!("expected JetStream")
    };
    let provisioner = crate::exact_handoff_broker::connect("provisioner").await;
    provisioner
        .jetstream(Duration::from_secs(3))
        .operations()
        .get_stream_no_info(name)
        .await
        .unwrap()
}

async fn first_pack_deliveries(broker: &JetStream, scope: Scope, envelope: &str) {
    let subject = outbox::Fact::ROUTE
        .subject(1, nabs_messaging::Scope::Tenant(scope.tenant), 2)
        .unwrap();
    let original = receipt_stream()
        .await
        .get_last_raw_message_by_subject(&subject)
        .await
        .unwrap();
    assert_eq!(
        original.sequence, 6,
        "one publish despite the lost local marker"
    );
    assert_eq!(original.payload.as_ref(), envelope.as_bytes());
    broker.replay::<outbox::Fact>(&original).await.unwrap();

    // Send synthetic invalid variants through the owner-only subject, so
    // the receiving owner must still check both scope and business evidence.
    for (pointer, value) in [
        ("/organizationId", json!(Uuid::new_v4())),
        ("/payload/purchaseLineId", json!(Uuid::new_v4())),
        ("/payload/acceptedStock/value", json!("1")),
        ("/payload/receiptSequence", json!(3)),
    ] {
        publish_variant(
            broker,
            &subject,
            &original.headers,
            &original.payload,
            pointer,
            value,
        )
        .await;
    }
}

async fn publish_variant(
    broker: &JetStream,
    subject: &str,
    headers: &WireHeaders,
    body: &[u8],
    pointer: &str,
    value: Value,
) {
    let mut event: Value = serde_json::from_slice(body).unwrap();
    let mut headers = headers.clone();
    let message = Uuid::new_v4().to_string();
    event["messageId"] = json!(message);
    event["correlationId"] = json!(message);
    *event.pointer_mut(pointer).unwrap() = value;
    headers.insert(
        "Nabs-Organization-Id",
        event["organizationId"].as_str().unwrap(),
    );
    headers.insert("Nabs-Message-Id", message.as_str());
    headers.insert("Nabs-Correlation-Id", message.as_str());
    headers.insert("Nats-Msg-Id", message.as_str());
    broker
        .operations()
        .publish_with_headers(
            subject.to_owned(),
            headers,
            serde_json::to_vec(&event).unwrap().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
}

async fn connect(uri: &str) -> Database {
    Client::with_uri_str(uri)
        .await
        .unwrap()
        .default_database()
        .unwrap()
}
