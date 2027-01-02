use super::*;
use crate::{consumer::SalesEvent, shipment};

fn release(article: u128, id: u128, label: &str) -> ArticleVersion {
    ArticleVersion {
        article_id: Uuid::from_u128(article),
        version_id: Uuid::from_u128(id),
        label: label.into(),
    }
}

#[test]
fn substitution_is_directed_and_never_crosses_articles_or_majors() {
    let offered = release(1, 2, "v1.2");
    let fits = |stock| ArticleVersion::satisfies(Some(&stock), Some(&offered));
    assert!(fits(offered.clone()));
    assert!(fits(release(1, 3, "v1.10")));
    assert!(!fits(release(1, 3, "v1.1")));
    assert!(!fits(release(1, 3, "v2.0")));
    assert!(!fits(release(4, 3, "v1.3")));
    assert!(!fits(release(1, 3, "v1.2")));
    assert!(!ArticleVersion::satisfies(None, Some(&offered)));
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn ship_the_received_release_against_an_older_offer() {
    let db =
        mongodb::Client::with_uri_str(std::env::var("INVENTORY_RECEIPT_TEST_MONGO_URI").unwrap())
            .await
            .unwrap()
            .default_database()
            .unwrap();
    let wh = preview::Warehouse {
        tenant: Uuid::new_v4(),
        organization: Uuid::new_v4(),
        id: Uuid::new_v4(),
    };
    let scope = nabs_identity::Scope {
        tenant: wh.tenant,
        organization: wh.organization,
        actor: Uuid::new_v4(),
    };
    let event = SalesEvent::Confirmed(
        serde_json::from_str(include_str!(
            "../../../../contracts/examples/nats/sales-order-confirmed-v2.1.json"
        ))
        .unwrap(),
    );
    let order = event.fact().unwrap();
    let line = &order.lines[0];
    let offered = line.article_version.as_ref().unwrap();
    let delivered = release(offered.article_id.as_u128(), 10, "v1.3");
    let mut other = order.clone();
    other.message_id = Uuid::new_v4();
    other.order_id = Uuid::new_v4();
    other.delivery_date = Some("2027-01-01".into());
    other.lines[0].article_version = Some(release(offered.article_id.as_u128(), 11, "v2.0"));
    sales_order::apply(&db, wh, &other).await.unwrap();
    sales_order::apply(&db, wh, &order).await.unwrap();
    let purchase_order_id = Uuid::new_v4();
    let line_id = Uuid::new_v4();
    let purchase = PurchaseFact::Issued {
        amended: false,
        purchase_order_id,
        revision: 2,
        number: "PO-00000001".into(),
        expected_date: "2027-01-01".into(),
        sales_order_id: None,
        lines: vec![OrderedLine {
            line_id,
            sku: line.sku.clone(),
            product_revision: None,
            article_version: Some(delivered.clone()),
            ordered: 3,
            unit: "EA".into(),
        }],
    };
    apply(&db, wh, Uuid::new_v4(), &purchase).await.unwrap();
    let receipt = Command {
        scope,
        purchase_order_id,
        receipt_id: Uuid::new_v4(),
        actor_name: None,
        received_on: None,
        verified: Default::default(),
        initial: Default::default(),
        not_accepted: Vec::new(),
        lines: vec![ReceivedQuantity {
            line_id,
            version_id: None,
            quantity: 3,
            unit: "EA".into(),
            location_id: None,
            lot: None,
        }],
    };
    let (received, created) = receive(&db, &receipt).await.unwrap();
    assert!(created);
    let received = serde_json::to_value(received).unwrap();
    assert_eq!(received["allocations"].as_array().unwrap().len(), 1);
    assert_eq!(
        received["allocations"][0]["sales_order_id"],
        order.order_id.to_string()
    );
    shipment::indexes(&db).await.unwrap();
    let ship = shipment::Command {
        shipped_on: None,
        scope,
        order_id: order.order_id,
        shipment_id: Uuid::new_v4(),
        actor_name: None,
        serial_numbered: [line.sku.clone()].into(),
        lines: vec![shipment::ShippedQuantity {
            line_id: line.line_id,
            quantity: 1,
            serial_numbers: vec!["SN-1".into()],
            version_ids: vec![],
            components: vec![],
            location_id: None,
        }],
    };
    let (view, created) = shipment::ship(&db, &ship).await.unwrap();
    assert!(created);
    let (replay, created) = shipment::ship(&db, &ship).await.unwrap();
    assert!(!created);
    assert_eq!(replay, view);
    let view = serde_json::to_value(view).unwrap();
    let pick = &view["lines"][0]["versions"][0];
    assert_eq!(
        pick["article_version"]["version_id"],
        delivered.version_id.to_string()
    );
    assert_eq!(pick["quantity"]["value"], "1");
    use shipment::instances::{search, spec};
    let tool = spec();
    let delivered_to = |scope| search(&db, scope, &tool, serde_json::Map::new());
    let records = delivered_to(scope).await.unwrap();
    assert_eq!(records.total, 1);
    assert_eq!(
        records.rows[0]["version_id"],
        delivered.version_id.to_string()
    );
    assert_eq!(records.rows[0]["shipped_at"], view["shipped_at"]);
    assert_eq!(
        records.rows[0]["customer_id"],
        order.customer_id.unwrap().to_string()
    );
    let foreign = nabs_identity::Scope {
        organization: Uuid::new_v4(),
        ..scope
    };
    assert_eq!(delivered_to(foreign).await.unwrap().total, 0);
    let balance = db
        .collection::<Document>("balances")
        .find_one(doc! {"_id": wh.stock_key(&line.sku, None)})
        .await
        .unwrap()
        .unwrap();
    assert_eq!(balance.get_i32("onHand"), Ok(2));
    assert_eq!(balance.get_i32("available"), Ok(1));

    // Older stock arrives after the newer minor. A later order takes the older
    // release first, and cancellation gives both releases to the next order.
    let mut second = receipt;
    second.purchase_order_id = Uuid::new_v4();
    second.receipt_id = Uuid::new_v4();
    second.lines[0].quantity = 1;
    let mut purchase = purchase;
    if let PurchaseFact::Issued {
        purchase_order_id,
        lines,
        ..
    } = &mut purchase
    {
        *purchase_order_id = second.purchase_order_id;
        lines[0].ordered = 1;
    }
    apply(&db, wh, Uuid::new_v4(), &purchase).await.unwrap();
    second.lines[0].version_id = Some(offered.version_id);
    assert!(receive(&db, &second).await.is_err());
    second.verified.insert(offered.version_id, offered.clone());
    let (a, b) = tokio::try_join!(receive(&db, &second), receive(&db, &second)).unwrap();
    assert_ne!(a.1, b.1);
    assert_eq!(a.0, b.0);
    second.verified.clear();
    assert!(!receive(&db, &second).await.unwrap().1);
    second.lines[0].version_id = None;
    assert!(receive(&db, &second).await.is_err());
    let next = || {
        let mut next = order.clone();
        next.order_id = Uuid::new_v4();
        next.message_id = Uuid::new_v4();
        next
    };
    let mut cancelled = next();
    let waiting = next();
    sales_order::apply(&db, wh, &cancelled).await.unwrap();
    sales_order::apply(&db, wh, &waiting).await.unwrap();
    cancelled.intent = crate::consumer::Intent::Cancelled;
    cancelled.message_id = Uuid::new_v4();
    cancelled.revision += 1;
    sales_order::apply(&db, wh, &cancelled).await.unwrap();
    use crate::stock_correction::{self as count, Rejected as CountError};
    let asked = |version_id| count::Request {
        sku: line.sku.clone(),
        product_revision: None,
        unit: "EA".into(),
        version_id,
        counted: 0,
        expected: None,
        reason: String::new(),
    };
    for id in [None, Some(Uuid::new_v4())] {
        let err = count::preview(&db, wh, &asked(id), 0).await.unwrap_err();
        assert_eq!(
            err.get_custom::<CountError>(),
            Some(&CountError::VersionRequired)
        );
    }
    let mut correction = count::Command {
        actor: scope.actor,
        warehouse: wh,
        correction_id: Uuid::new_v4(),
        request: count::Request {
            sku: line.sku.clone(),
            product_revision: None,
            unit: "EA".into(),
            version_id: Some(offered.version_id),
            counted: 0,
            expected: Some(1),
            reason: "Missing piece".into(),
        },
    };
    let (booked, created) = count::correct(&db, &correction).await.unwrap();
    assert!(created);
    assert_eq!(booked.outcome.changes[0].sales_order_id, waiting.order_id);
    assert_eq!(booked.outcome.changes[0].quantity, -1);
    assert!(!count::correct(&db, &correction).await.unwrap().1);
    let (preview, _) = count::preview(&db, wh, &asked(Some(delivered.version_id)), 2)
        .await
        .unwrap();
    assert_eq!(preview.difference(), 0);
    correction.correction_id = Uuid::new_v4();
    correction.request.expected = Some(0);
    correction.request.counted = 1;
    correction.request.reason = "Piece found".into();
    let (booked, _) = count::correct(&db, &correction).await.unwrap();
    assert_eq!(booked.outcome.changes[0].quantity, 1);
    let mut ship = ship;
    ship.order_id = waiting.order_id;
    ship.shipment_id = Uuid::new_v4();
    ship.lines[0].quantity = 2;
    ship.lines[0].serial_numbers = vec!["SN-2".into(), "SN-3".into()];
    assert!(shipment::ship(&db, &ship).await.is_err());
    ship.lines[0].version_ids = vec![delivered.version_id.to_string(); 2];
    assert!(shipment::ship(&db, &ship).await.is_err());
    ship.lines[0].version_ids[1] = offered.version_id.to_string();
    ship.lines[0].serial_numbers[1] = "SN-1".into();
    assert!(shipment::ship(&db, &ship).await.is_err());
    assert_eq!(delivered_to(scope).await.unwrap(), records);
    ship.lines[0].serial_numbers[1] = "SN-3".into();
    let view = serde_json::to_value(shipment::ship(&db, &ship).await.unwrap().0).unwrap();
    ship.lines[0].version_ids.reverse();
    assert!(shipment::ship(&db, &ship).await.is_err());
    for (serial, version) in [("SN-2", &delivered), ("SN-3", offered)] {
        let args = tool
            .arguments(
                &serde_json::json!({"serial_number":serial, "customer_id":order.customer_id}),
            )
            .unwrap();
        let table = search(&db, scope, &tool, args).await.unwrap();
        assert_eq!(table.total, 1);
        assert_eq!(table.rows[0]["version_id"], version.version_id.to_string());
    }
    let picks = view["lines"][0]["versions"].as_array().unwrap();
    assert_eq!(picks.len(), 2);
    assert_eq!(picks[0]["article_version"]["label"], "v1.2");
    assert_eq!(picks[1]["article_version"]["label"], "v1.3");
    assert!(picks.iter().all(|pick| pick["quantity"]["value"] == "1"));
    let row = db
        .collection::<Document>("balances")
        .find_one(doc! {"_id": wh.stock_key(&line.sku, None)})
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stock::Pool::read(&row).unwrap().totals(), (Some(1), 0));
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn stock_from_before_versions_is_received_allocated_and_shipped_as_the_first_release() {
    let db =
        mongodb::Client::with_uri_str(std::env::var("INVENTORY_RECEIPT_TEST_MONGO_URI").unwrap())
            .await
            .unwrap()
            .default_database()
            .unwrap();
    let warehouse = || preview::Warehouse {
        tenant: Uuid::new_v4(),
        organization: Uuid::new_v4(),
        id: Uuid::new_v4(),
    };
    let scope_of = |wh: preview::Warehouse| nabs_identity::Scope {
        tenant: wh.tenant,
        organization: wh.organization,
        actor: Uuid::new_v4(),
    };
    let mut order = SalesEvent::Confirmed(
        serde_json::from_str(include_str!(
            "../../../../contracts/examples/nats/sales-order-confirmed-v2.1.json"
        ))
        .unwrap(),
    )
    .fact()
    .unwrap();
    let sku = order.lines[0].sku.clone();
    let article = order.lines[0]
        .article_version
        .as_ref()
        .unwrap()
        .article_id
        .as_u128();
    let (v1, v11) = (release(article, 20, "v1.0"), release(article, 21, "v1.1"));
    order.lines[0].article_version = Some(v1.clone());
    let balances = db.collection::<Document>("balances");
    let pool = |wh: preview::Warehouse| {
        let balances = balances.clone();
        let sku = sku.clone();
        async move {
            let row = balances
                .find_one(doc! {"_id": wh.stock_key(&sku, None)})
                .await
                .unwrap()
                .unwrap();
            stock::Pool::read(&row)
                .unwrap()
                .layers()
                .iter()
                .map(|l| {
                    (
                        l.version.as_ref().map(|v| v.label.clone()),
                        l.available,
                        l.on_hand,
                    )
                })
                .collect::<Vec<_>>()
        }
    };
    let purchase = |wh, version: Option<&ArticleVersion>, ordered| {
        let purchase_order_id = Uuid::new_v4();
        let line_id = Uuid::new_v4();
        let fact = PurchaseFact::Issued {
            amended: false,
            purchase_order_id,
            revision: 2,
            number: "PO-00000002".into(),
            expected_date: "2027-01-01".into(),
            sales_order_id: None,
            lines: vec![OrderedLine {
                line_id,
                sku: sku.clone(),
                product_revision: None,
                article_version: version.cloned(),
                ordered,
                unit: "EA".into(),
            }],
        };
        let receipt = Command {
            scope: scope_of(wh),
            purchase_order_id,
            receipt_id: Uuid::new_v4(),
            actor_name: None,
            received_on: None,
            verified: Default::default(),
            initial: Default::default(),
            not_accepted: Vec::new(),
            lines: vec![ReceivedQuantity {
                line_id,
                version_id: None,
                quantity: ordered,
                unit: "EA".into(),
                location_id: None,
                lot: None,
            }],
        };
        (fact, receipt)
    };

    // Five pieces from before the update, three of them held by an order line of that time.
    let wh = warehouse();
    let stock = wh.stock_key(&sku, None);
    balances
        .insert_one(doc! {"_id": &stock, "available": 2, "onHand": 5, "schemaVersion": 1})
        .await
        .unwrap();
    let held = crate::line_key(
        &preview::scoped(wh.tenant, wh.organization),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let reservations = preview::reservations(&db);
    reservations
        .insert_one(
            doc! {"_id": &held, "stock": &stock, "reserved": 3, "requested": 3, "outstanding": 0},
        )
        .await
        .unwrap();
    // A later release is received once the first one is known; it is never guessed.
    let (fact, mut receipt) = purchase(wh, Some(&v11), 2);
    apply(&db, wh, Uuid::new_v4(), &fact).await.unwrap();
    let refused = receive(&db, &receipt).await.unwrap_err();
    assert_eq!(refused.get_custom::<Rejected>(), Some(&Rejected::Conflict));
    receipt.initial.insert(sku.clone(), v1.clone());
    assert!(receive(&db, &receipt).await.unwrap().1);
    assert_eq!(
        pool(wh).await,
        [
            (Some("v1.0".into()), 2, Some(5)),
            (Some("v1.1".into()), 2, Some(2))
        ]
    );
    let row = reservations
        .find_one(doc! {"_id": &held})
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.get_document("articleVersion"), Ok(&v1.document()));
    // A purchase of the first release joins the kept pieces.
    let (fact, receipt) = purchase(wh, Some(&v1), 1);
    apply(&db, wh, Uuid::new_v4(), &fact).await.unwrap();
    receive(&db, &receipt).await.unwrap();
    assert_eq!(pool(wh).await[0], (Some("v1.0".into()), 3, Some(6)));

    // An order for the first release reserves unversioned stock and ships it.
    let wh = warehouse();
    let scope = scope_of(wh);
    balances
        .insert_one(
            doc! {"_id": wh.stock_key(&sku, None), "available": 4, "onHand": 4, "schemaVersion": 1},
        )
        .await
        .unwrap();
    sales_order::apply(&db, wh, &order).await.unwrap();
    assert_eq!(pool(wh).await, [(Some("v1.0".into()), 2, Some(4))]);
    shipment::indexes(&db).await.unwrap();
    let ship = shipment::Command {
        shipped_on: None,
        scope,
        order_id: order.order_id,
        shipment_id: Uuid::new_v4(),
        actor_name: None,
        serial_numbered: Default::default(),
        lines: vec![shipment::ShippedQuantity {
            line_id: order.lines[0].line_id,
            quantity: 1,
            serial_numbers: vec![],
            version_ids: vec![],
            components: vec![],
            location_id: None,
        }],
    };
    let view = serde_json::to_value(shipment::ship(&db, &ship).await.unwrap().0).unwrap();
    assert_eq!(
        view["lines"][0]["versions"][0]["article_version"]["label"],
        "v1.0"
    );
    assert_eq!(pool(wh).await, [(Some("v1.0".into()), 2, Some(3))]);

    // An open purchase from before versions refills unversioned stock for a waiting order.
    let wh = warehouse();
    balances
        .insert_one(
            doc! {"_id": wh.stock_key(&sku, None), "available": 0, "onHand": 0, "schemaVersion": 1},
        )
        .await
        .unwrap();
    order.order_id = Uuid::new_v4();
    order.message_id = Uuid::new_v4();
    sales_order::apply(&db, wh, &order).await.unwrap();
    let (fact, receipt) = purchase(wh, None, 3);
    apply(&db, wh, Uuid::new_v4(), &fact).await.unwrap();
    let (received, _) = receive(&db, &receipt).await.unwrap();
    let received = serde_json::to_value(received).unwrap();
    assert_eq!(received["allocations"][0]["quantity"]["value"], "2");
    assert_eq!(pool(wh).await, [(Some("v1.0".into()), 1, Some(3))]);
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn goods_not_accepted_change_nothing_but_the_record() {
    let db =
        mongodb::Client::with_uri_str(std::env::var("INVENTORY_RECEIPT_TEST_MONGO_URI").unwrap())
            .await
            .unwrap()
            .default_database()
            .unwrap();
    let wh = preview::Warehouse {
        tenant: Uuid::new_v4(),
        organization: Uuid::new_v4(),
        id: Uuid::new_v4(),
    };
    let scope = nabs_identity::Scope {
        tenant: wh.tenant,
        organization: wh.organization,
        actor: Uuid::new_v4(),
    };
    let (purchase_order_id, line_id) = (Uuid::new_v4(), Uuid::new_v4());
    let purchase = PurchaseFact::Issued {
        amended: false,
        purchase_order_id,
        revision: 2,
        number: "PO-00000003".into(),
        expected_date: "2027-01-01".into(),
        sales_order_id: None,
        lines: vec![OrderedLine {
            line_id,
            sku: "SHEET-3MM".into(),
            product_revision: None,
            article_version: None,
            ordered: 70,
            unit: "EA".into(),
        }],
    };
    apply(&db, wh, Uuid::new_v4(), &purchase).await.unwrap();
    let goods = |quantity| NotAccepted {
        line_id,
        quantity,
        unit: "EA".into(),
        reason: Reason::WrongArticle,
        note: Some("Aluminium instead of steel".into()),
    };
    let mut command = Command {
        scope,
        purchase_order_id,
        receipt_id: Uuid::new_v4(),
        actor_name: None,
        received_on: None,
        verified: Default::default(),
        initial: Default::default(),
        lines: Vec::new(),
        not_accepted: vec![goods(70)],
    };
    let (view, created) = receive(&db, &command).await.unwrap();
    assert!(created);
    let view = serde_json::to_value(view).unwrap();
    assert_eq!(view["lines"], serde_json::json!([]));
    assert_eq!(view["not_accepted"][0]["reason"], "wrong_article");
    assert_eq!(view["not_accepted"][0]["quantity"]["value"], "70");
    // A retry returns it; other goods under the same ID are refused.
    assert!(!receive(&db, &command).await.unwrap().1);
    command.not_accepted = vec![goods(69)];
    assert!(receive(&db, &command).await.is_err());

    let stored = orders(&db)
        .find_one(doc! {"_id.purchaseOrderId": purchase_order_id.to_string()})
        .await
        .unwrap()
        .unwrap();
    assert!(stored.state == OrderState::Open && stored.events.is_empty());
    assert_eq!(stored.lines[0].received, 0);

    // The replacement comes in full, with more than was ordered.
    command.receipt_id = Uuid::new_v4();
    command.lines = vec![ReceivedQuantity {
        line_id,
        version_id: None,
        quantity: 70,
        unit: "EA".into(),
        location_id: None,
        lot: None,
    }];
    command.not_accepted = vec![NotAccepted {
        quantity: 5,
        reason: Reason::Surplus,
        note: None,
        ..goods(5)
    }];
    let (view, created) = receive(&db, &command).await.unwrap();
    assert!(created);
    let view = serde_json::to_value(view).unwrap();
    assert_eq!(view["lines"][0]["received_total"]["value"], "70");
    assert_eq!(view["not_accepted"][0]["reason"], "surplus");
}
