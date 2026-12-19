use super::*;
use crate::{
    line_key,
    material_plan::exact::saved::{Allocation, Evidence, Intent, Leaf},
    preview::Warehouse,
    query::authorize,
    test_auth::{fixture_auth, fixture_headers},
};
use mongodb::Client;
use serde_json::{Value, json};

const PERMISSION: &str = "inventory.purchase-receipt.post";

fn fixture(index: usize, warehouse: Uuid) -> (View, Binding, Quantity, Quantity) {
    let example: Value = serde_json::from_str(include_str!(
        "../../../../../../../contracts/proposals/examples/exact-planned-purchasing.json"
    ))
    .unwrap();
    let document = &example["documents"][0];
    let original = &document["lines"][index];
    // Same issued-order projection as the Procurement reader fixture:
    // order 1000, line 1001/1002, no price or approval data in the source.
    let order = Uuid::from_u128(1000);
    let mut source = json!({"purchase_line_id": Uuid::from_u128(1001 + index as u128)});
    for field in [
        "demand_id",
        "allocation_id",
        "sku",
        "revision",
        "ordered_purchase",
        "ordered_stock",
        "conversion",
    ] {
        source[field] = original[field].clone();
    }
    let source: SourceLine = serde_json::from_value(source).unwrap();
    let conversion = &source.conversion;
    let plan = View {
        plan_id: serde_json::from_value(document["plan_id"].clone()).unwrap(),
        order_id: Uuid::new_v4(),
        line_id: Uuid::new_v4(),
        evidence: Evidence {
            source_event_id: Uuid::new_v4(),
            basis: Basis::Material {
                warehouse_id: warehouse,
                bom: crate::material_plan::exact::Bom {
                    sku: "ROOT".into(),
                    revision: "A".into(),
                },
                pieces: 1,
            },
            leaves: vec![Leaf {
                sku: source.sku.clone(),
                revision: source.revision.clone(),
                article_id: conversion.article_id,
                unit_roles_revision: conversion.unit_roles_revision,
                stock_increment: conversion.stock_increment.clone(),
                gross_stock: source.ordered_stock.clone(),
                covered_stock: quantity(0, source.ordered_stock.unit.as_str()).unwrap(),
                net_shortage_stock: source.ordered_stock.clone(),
                demand_id: Some(source.demand_id),
            }],
        },
        allocations: vec![Allocation {
            allocation_id: source.allocation_id,
            command_id: Uuid::new_v4(),
            actor_id: Uuid::new_v4(),
            intent: Intent {
                demand_id: source.demand_id,
                allocated_stock: source.ordered_stock.clone(),
                sourcing: Sourcing::Buy {
                    supplier_id: serde_json::from_value(document["supplier_id"].clone()).unwrap(),
                    purchase: source.ordered_purchase.clone(),
                    purchase_increment: conversion.purchase_increment.clone(),
                    pack: conversion.rule_id.map(|rule_id| Pack {
                        rule_id,
                        rule_revision: conversion.rule_revision.unwrap(),
                        stock_per_pack: conversion.to.clone(),
                    }),
                },
            },
        }],
    };
    let lot = &example["lots"][&source.sku];
    let purchase = serde_json::from_value(lot["accepted_purchase"].clone()).unwrap();
    let stock = serde_json::from_value(lot["accepted_stock"].clone()).unwrap();
    let mut changed = source.clone();
    changed.conversion.unit_roles_revision += 1;
    assert!(Binding::checked(&plan, plan.plan_id, order, changed).is_none());
    let binding = Binding::checked(&plan, plan.plan_id, order, source).unwrap();
    (plan, binding, purchase, stock)
}

fn scope() -> Scope {
    Scope {
        tenant: Uuid::new_v4(),
        organization: Uuid::new_v4(),
        actor: Uuid::new_v4(),
    }
}

fn request(binding: &Binding, accepted: Quantity) -> Request {
    Request {
        order: binding.purchase_order,
        line: binding.source.purchase_line_id,
        allocation: binding.source.allocation_id,
        receipt: Uuid::new_v4(),
        predecessor: None,
        accepted,
    }
}

fn rejected<T: std::fmt::Debug>(result: Result<T>, reason: Reject) {
    assert_eq!(result.unwrap_err().get_custom::<Reject>(), Some(&reason));
}

async fn database() -> Database {
    Client::with_uri_str(std::env::var("INVENTORY_RECEIPT_TEST_MONGO_URI").unwrap())
        .await
        .unwrap()
        .default_database()
        .unwrap()
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn mongo_posts_exact_receipts_with_frozen_deltas_and_atomic_replay() {
    let db = database().await;
    let actor = scope();
    let auth = fixture_auth(actor, None, &[PERMISSION]);
    let headers = fixture_headers(actor);
    let verified = authorize(&auth, &headers, PERMISSION).unwrap();
    assert!(authorize(&fixture_auth(actor, None, &[]), &headers, PERMISSION).is_err());
    for index in 0..2 {
        let (_, binding, accepted, delta) = fixture(index, Uuid::new_v4());
        provision(&db, verified, &binding).await.unwrap();
        let first = request(&binding, accepted.clone());
        let receipt = |scope, request| Receipt {
            db: &db,
            scope,
            request,
        };
        let first_receipt = receipt(verified, &first);
        rejected(first_receipt.confirm().await, Reject::Missing);
        let off_increment = Request {
            accepted: Quantity::parse(
                if index == 0 { "0.5" } else { "0.0501" },
                accepted.unit.as_str(),
            )
            .unwrap(),
            ..first.clone()
        };
        rejected(
            receipt(verified, &off_increment).prepare().await,
            Reject::Quantity,
        );
        let lot = first_receipt.prepare().await.unwrap();
        assert_eq!(lot.stock, delta);
        assert_eq!(first_receipt.prepare().await.unwrap(), lot);

        let another = request(&binding, accepted.clone());
        rejected(
            receipt(verified, &another).prepare().await,
            Reject::Sequence,
        );
        let wrong_line = Request {
            line: Uuid::new_v4(),
            ..first.clone()
        };
        rejected(
            receipt(verified, &wrong_line).confirm().await,
            Reject::ChangedIntent,
        );
        let wrong_line = Request {
            receipt: Uuid::new_v4(),
            ..wrong_line.clone()
        };
        rejected(
            receipt(verified, &wrong_line).prepare().await,
            Reject::WrongLine,
        );
        let changed = Request {
            accepted: binding.source.ordered_purchase.clone(),
            ..first.clone()
        };
        rejected(
            receipt(verified, &changed).prepare().await,
            Reject::ChangedIntent,
        );
        rejected(
            receipt(verified, &changed).confirm().await,
            Reject::ChangedIntent,
        );
        rejected(
            receipt(
                Scope {
                    actor: Uuid::new_v4(),
                    ..verified
                },
                &first,
            )
            .confirm()
            .await,
            Reject::ChangedIntent,
        );
        for outside in [
            Scope {
                tenant: Uuid::new_v4(),
                ..verified
            },
            Scope {
                organization: Uuid::new_v4(),
                ..verified
            },
        ] {
            rejected(receipt(outside, &first).prepare().await, Reject::Missing);
            rejected(receipt(outside, &first).confirm().await, Reject::Missing);
        }

        let (one, two) = tokio::join!(first_receipt.confirm(), first_receipt.confirm());
        let one = one.unwrap();
        assert_eq!(two.unwrap(), one);
        assert_eq!(one.progress.purchase, accepted);
        assert_eq!(one.progress.held, delta);
        assert_eq!(one.physical.on_hand, delta);
        assert_eq!(one.physical.available.value.to_string(), "0");

        let destination = CatalogStock {
            tenant: verified.tenant,
            organization: verified.organization,
            warehouse: binding.warehouse,
            sku: &binding.source.sku,
            revision: binding.source.revision.as_deref(),
        };
        let balances = db.collection::<Document>("balances");
        let balance_id = doc! {"_id": destination.balance_id()};
        let original = balances
            .find_one(balance_id.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stock::read_balance(
                &original,
                &destination,
                &binding.source.conversion.stock_increment
            )
            .unwrap(),
            one.physical
        );
        assert!(crate::legacy_stock::available(&original).is_err());
        let ledger = db.collection::<Document>(stock::MOVEMENTS);
        let first_move = ledger
            .find_one(doc! {"_id": stock::movement_id(&destination, &lot)})
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stock::read_movement(&first_move, &destination, &lot).unwrap(),
            delta
        );

        rejected(
            receipt(verified, &another).prepare().await,
            Reject::Sequence,
        );
        let second = Request {
            predecessor: Some(first.receipt),
            ..another.clone()
        };
        let over = Request {
            accepted: binding.source.ordered_purchase.clone(),
            ..second.clone()
        };
        rejected(receipt(verified, &over).prepare().await, Reject::Quantity);
        let second_receipt = receipt(verified, &second);
        let prepared = second_receipt.prepare().await.unwrap();

        // Force a late duplicate movement after the other writes. The
        // transaction must leave the prepared lot and all earlier facts intact.
        let second_move = doc! {"_id": stock::movement_id(&destination, &prepared)};
        ledger.insert_one(&second_move).await.unwrap();
        let waiting = db.collection::<Document>(WAITING);
        let waiting_id = doc! {"_id": second_receipt.waiting_id()};
        let before = waiting.find_one(waiting_id.clone()).await.unwrap();
        assert!(second_receipt.confirm().await.is_err());
        assert_eq!(balances.find_one(balance_id).await.unwrap(), Some(original));
        assert_eq!(waiting.find_one(waiting_id).await.unwrap(), before);
        let stored = db
            .collection::<Document>(RECEIPTS)
            .find_one(doc! {"_id": second_receipt.receipt_id()})
            .await
            .unwrap()
            .unwrap();
        assert!(!stored.contains_key("posted"));
        assert!(!stored.contains_key("exactOutbox"));
        let duplicate = ledger.find_one(second_move.clone()).await.unwrap().unwrap();
        assert!(stock::read_movement(&duplicate, &destination, &prepared).is_err());
        ledger.delete_one(second_move).await.unwrap();

        let two = second_receipt.confirm().await.unwrap();
        assert_eq!(two.lot.sequence, 2);
        assert_eq!(
            two.progress.held.value.to_string(),
            if index == 0 { "24" } else { "0.1" }
        );
        assert_eq!(two.physical.on_hand, two.progress.held);
        assert_eq!(two.physical.available, one.physical.available);
        assert_eq!(first_receipt.confirm().await.unwrap(), one);
        assert_eq!(
            ledger
                .find_one(doc! {"_id": stock::movement_id(&destination, &lot)})
                .await
                .unwrap(),
            Some(first_move)
        );
        assert_eq!(
            ledger
                .count_documents(doc! {"_id.stock": destination.balance_id()})
                .await
                .unwrap(),
            2
        );
    }
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn mongo_exact_confirmation_competes_with_legacy_zero_allocation() {
    let db = database().await;
    let scope = scope();
    let (_, binding, accepted, _) = fixture(1, Uuid::new_v4());
    provision(&db, scope, &binding).await.unwrap();
    let request = request(&binding, accepted);
    let receipt = Receipt {
        db: &db,
        scope,
        request: &request,
    };
    receipt.prepare().await.unwrap();
    let warehouse = Warehouse {
        tenant: scope.tenant,
        organization: scope.organization,
        id: binding.warehouse,
    };
    let stock = warehouse.stock_key(&binding.source.sku, binding.source.revision.as_deref());
    let line = line_key(
        &scoped(scope.tenant, scope.organization),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let reserve = || crate::reserve(db.clone(), line.clone(), stock.clone(), 5);
    let (legacy, exact) = tokio::join!(reserve(), receipt.confirm());
    let denial = |error: &Error| {
        error.get_custom::<stock_admission::Denied>()
            == Some(&stock_admission::Denied::IncompatibleRepresentation)
    };
    let posted = match (legacy, exact) {
        (Ok(allocation), Err(error)) if denial(&error) => {
            assert_eq!(allocation.reserved, 0);
            assert_eq!(reserve().await.unwrap().reserved, 0);
            assert!(receipt.confirm().await.is_err_and(|error| denial(&error)));
            false
        }
        (Err(error), Ok(result)) if denial(&error) => {
            assert_eq!(receipt.confirm().await.unwrap(), result);
            assert!(reserve().await.is_err_and(|error| denial(&error)));
            true
        }
        _ => panic!("expected exactly one committed representation"),
    };
    assert_eq!(
        db.collection::<Document>("balances")
            .count_documents(doc! {"_id": &stock})
            .await
            .unwrap(),
        u64::from(posted)
    );
    assert_eq!(
        db.collection::<Document>(stock::MOVEMENTS)
            .count_documents(doc! {"_id.stock": &stock})
            .await
            .unwrap(),
        u64::from(posted)
    );
    assert_eq!(
        db.collection::<Document>("reservations")
            .count_documents(doc! {"_id": line})
            .await
            .unwrap(),
        u64::from(!posted)
    );
}
