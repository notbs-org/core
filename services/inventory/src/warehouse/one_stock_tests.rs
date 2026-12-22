//! One stock per article: older data joins it, and concurrent work keeps it in line.
use super::{reservation, shelf, stock, store};
use crate::{
    consumer::{FactLine, Intent, OrderFact},
    item::Item,
    order_receipt::{ArticleVersion, stock::Pool},
    preview, sales_order, shipment, stock_admission,
};
use futures_util::{FutureExt, TryStreamExt, future::join_all};
use mongodb::{
    Database,
    bson::{Document, doc},
};
use nabs_identity::Scope;
use uuid::Uuid;

struct Shop {
    db: Database,
    scope: Scope,
    warehouse: preview::Warehouse,
    general: Uuid,
    bench: Uuid,
}

async fn shop() -> Shop {
    let uri = std::env::var("INVENTORY_RECEIPT_TEST_MONGO_URI").unwrap();
    let db = mongodb::Client::with_uri_str(uri)
        .await
        .unwrap()
        .default_database()
        .unwrap();
    store::code_index(&db).await.unwrap();
    let scope = Scope {
        tenant: Uuid::new_v4(),
        organization: Uuid::new_v4(),
        actor: Uuid::new_v4(),
    };
    let id = store::ensure_for_company(&db, scope.tenant, scope.organization)
        .await
        .unwrap();
    let bench = Uuid::new_v4();
    let add = store::Edit::CreateLocation {
        id: bench,
        code: "WERKBANK".into(),
        name: "Werkbank".into(),
        parent_id: None,
        capacity: None,
    };
    let layout = store::edit(&db, store::key(scope, id), 1, add)
        .await
        .unwrap();
    Shop {
        db,
        scope,
        warehouse: preview::Warehouse {
            tenant: scope.tenant,
            organization: scope.organization,
            id,
        },
        general: layout.locations[0].id,
        bench,
    }
}

impl Shop {
    fn pool(&self, sku: &str, revision: Option<&str>) -> Document {
        self.warehouse.stock_key(sku, revision)
    }

    async fn insert(&self, collection: &str, row: Document) {
        self.db
            .collection::<Document>(collection)
            .insert_one(row)
            .await
            .unwrap();
    }

    async fn order(
        &self,
        sku: &str,
        requested: i32,
        version: Option<ArticleVersion>,
    ) -> (Uuid, Uuid) {
        let (order_id, line_id) = (Uuid::new_v4(), Uuid::new_v4());
        let fact = OrderFact {
            message_id: Uuid::new_v4(),
            correlation_id: Uuid::new_v4(),
            order_id,
            customer_id: None,
            revision: 2,
            intent: Intent::Confirmed,
            lines: vec![FactLine {
                line_id,
                sku: sku.into(),
                product_revision: None,
                article_version: version,
                requested,
            }],
            whole_order: true,
            delivery_date: None,
        };
        sales_order::apply(&self.db, self.warehouse, &fact)
            .await
            .unwrap();
        (order_id, line_id)
    }

    async fn line(&self, (order, line): (Uuid, Uuid)) -> Document {
        preview::reservations(&self.db)
            .find_one(doc! {"_id.orderId": order.to_string(), "_id.lineId": line.to_string()})
            .await
            .unwrap()
            .unwrap()
    }

    /// The pool's (physical, available) and each place's pieces, after checking that the places
    /// add up to the pool and that everything not available is reserved or held.
    async fn stock(&self, pool: &Document) -> ((i32, i32), Vec<(Uuid, i32, i32)>) {
        let row = store::balances(&self.db)
            .find_one(doc! {"_id": pool})
            .await
            .unwrap()
            .unwrap();
        let (physical, available) = Pool::read(&row).unwrap().totals();
        let physical = physical.unwrap();
        let rows: Vec<Document> = store::balances(&self.db)
            .find(stock::located_filter(pool))
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        let spots: Vec<_> = rows
            .iter()
            .map(|row| stock::Spot::read(row).unwrap())
            .collect();
        if !spots.is_empty() {
            let rest = row.get_document("unshelved").unwrap();
            let sum = |of: fn(&stock::Spot) -> i32| spots.iter().map(of).sum::<i32>();
            assert_eq!(
                rest.get_i32("onHand").unwrap() + sum(|s| s.physical),
                physical
            );
            assert_eq!(
                rest.get_i32("available").unwrap() + sum(|s| s.available),
                available
            );
        }
        let reserved: Vec<Document> = preview::reservations(&self.db)
            .find(doc! {"stock": pool, "cancellation": {"$exists": false}})
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        let reserved: i32 = reserved
            .iter()
            .map(|r| r.get_i32("reserved").unwrap())
            .sum();
        let held: i32 = spots.iter().map(|spot| spot.held).sum();
        assert_eq!(physical - available, reserved + held);
        let mut places: Vec<_> = spots
            .iter()
            .map(|spot| (spot.location, spot.physical, spot.held))
            .collect();
        places.sort_unstable();
        ((physical, available), places)
    }

    fn places(&self, general: (i32, i32), bench: (i32, i32)) -> Vec<(Uuid, i32, i32)> {
        let mut places = vec![
            (self.general, general.0, general.1),
            (self.bench, bench.0, bench.1),
        ];
        places.sort_unstable();
        places
    }

    async fn gain(&self, pool: &Document, location: Uuid, quantity: i32) {
        stock_admission::transaction(&self.db, (&self.db, pool), |session, (db, pool)| {
            async move { stock::gain(db, session, pool, location, &[(None, quantity)]).await }
                .boxed()
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn older_stock_joins_once_and_loses_nothing() {
    let shop = shop().await;
    let pool = shop.pool("PART-1", None);
    // Ten pieces in the pool, seven of them noted on two shelves, four reserved for an order
    // that waits for two more.
    shop.insert(
        "balances",
        doc! {
            "_id": &pool, "available": 0, "expected": 0, "onHand": 4, "schemaVersion": 1,
        },
    )
    .await;
    shop.db
        .collection::<Document>("balances")
        .update_one(doc! {"_id": &pool}, doc! {"$set": {"available": 4}})
        .await
        .unwrap();
    let waiting = shop.order("PART-1", 6, None).await;
    assert_eq!(shop.line(waiting).await.get_i32("outstanding"), Ok(2));
    shop.insert(
        "shelf_stock",
        doc! {"_id": &pool, "shelves": [
            {"locationId": shop.general.to_string(), "pieces": 3},
            {"locationId": shop.bench.to_string(), "pieces": 2},
        ]},
    )
    .await;
    // Beside the pool: eight pieces at the bench, two held by a reservation, one by a hold
    // without an owner.
    let item = Item {
        sku: "PART-1".into(),
        revision: None,
    };
    let place =
        stock::stock_key(shop.scope, shop.warehouse.id, &item).located_balance_id(shop.bench);
    assert_eq!(place, stock::located_id(&pool, shop.bench));
    shop.insert(
        "balances",
        doc! {
            "_id": &place, "available": 5, "onHand": 8, "stockRevision": 7, "schemaVersion": 1,
        },
    )
    .await;
    let held = Uuid::new_v4();
    let key = store::key(shop.scope, shop.warehouse.id);
    shop.insert("stock_movements", doc! {
        "_id": {"warehouse": &key, "kind": reservation::ALLOCATION, "reservationId": held.to_string()},
        "schemaVersion": 1, "allocated": 2, "actor": shop.scope.actor.to_string(),
        "createdAt": mongodb::bson::DateTime::now(),
        "intent": mongodb::bson::to_document(&reservation::Hold {
            location_id: shop.bench, expected_revision: 2, item, requested: 2,
            business_reference: "Probe".into(),
        }).unwrap(),
    }).await;

    // A finished machine lies at the bench; the order that waits for it names no revision.
    let machine = shop.order("MACHINE", 1, None).await;
    assert_eq!(shop.line(machine).await.get_i32("outstanding"), Ok(1));
    let built = shop.pool("MACHINE", Some("A"));
    shop.insert(
        "balances",
        doc! {
            "_id": stock::located_id(&built, shop.bench), "available": 1, "onHand": 1,
            "stockRevision": 1, "schemaVersion": 1,
        },
    )
    .await;

    // Several processes may start at once, and every start runs it again.
    for _ in 0..2 {
        for result in join_all((0..4).map(|_| super::migrate(&shop.db))).await {
            result.unwrap();
        }
        // 4 + 8 pieces; the shelf notes named one piece more than the pool had, which had left
        // from the first shelf. The waiting order got its two pieces.
        let ((physical, available), places) = shop.stock(&pool).await;
        assert_eq!((physical, available), (12, 4));
        assert_eq!(places, shop.places((2, 0), (10, 2)));
        assert_eq!(shop.line(waiting).await.get_i32("reserved"), Ok(6));
        assert_eq!(shop.line(machine).await.get_i32("reserved"), Ok(1));
        assert_eq!(
            shop.stock(&shop.pool("MACHINE", None)).await,
            ((1, 0), vec![(shop.bench, 1, 0)])
        );
    }
    let left = shop
        .db
        .collection::<Document>("shelf_stock")
        .count_documents(doc! {})
        .await;
    assert_eq!(left.unwrap(), 0);

    // The reservation from before still ends, once.
    let close = || reservation::Close {
        action: reservation::Action::Consume,
        reason: "Used".into(),
    };
    for _ in 0..2 {
        reservation::close(&shop.db, shop.scope, shop.warehouse.id, held, close())
            .await
            .unwrap();
    }
    let (totals, places) = shop.stock(&pool).await;
    assert_eq!((totals, places), ((10, 4), shop.places((2, 0), (8, 0))));
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn concurrent_changes_keep_locations_and_pool_in_line() {
    let shop = shop().await;
    let pool = shop.pool("PART-1", None);
    shop.gain(&pool, shop.general, 20).await;
    let lost = |quantity| {
        let pool = &pool;
        let shop = &shop;
        async move {
            stock_admission::transaction(&shop.db, (&shop.db, pool), |session, (db, pool)| {
                stock::lose(db, session, pool, shop.general, quantity, true).boxed()
            })
            .await
        }
    };
    let command_id = Uuid::new_v4();
    let moved = || {
        shelf::relocate(
            &shop.db,
            shop.scope,
            shelf::Move {
                command_id,
                pool: pool.clone(),
                from: Some(shop.general),
                to: Some(shop.bench),
                pieces: 5,
            },
        )
    };
    let (_, _, orders, used, moves) = tokio::join!(
        shop.gain(&pool, shop.bench, 3),
        shop.gain(&pool, shop.general, 2),
        join_all((0..3).map(|_| shop.order("PART-1", 4, None))),
        join_all((0..2).map(|_| lost(3))),
        join_all((0..3).map(|_| moved())),
    );
    // The same move three times is one move.
    let moves: Vec<bool> = moves.into_iter().map(Result::unwrap).collect();
    assert_eq!(moves.iter().filter(|created| **created).count(), 1);
    assert!(used.into_iter().all(|used| used.unwrap().is_ok()));
    let (totals, places) = shop.stock(&pool).await;
    assert_eq!(totals, (19, 7));
    assert_eq!(places, shop.places((11, 0), (8, 0)));
    for order in &orders {
        assert_eq!(shop.line(*order).await.get_i32("reserved"), Ok(4));
    }
    // Production never takes what an order has reserved, wherever it lies.
    assert_eq!(lost(8).await.unwrap(), Err(7));
    assert_eq!(shop.stock(&pool).await.0, (19, 7));
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn a_built_machine_reaches_the_order_that_names_the_article() {
    let shop = shop().await;
    let version = ArticleVersion {
        article_id: Uuid::new_v4(),
        version_id: Uuid::new_v4(),
        label: "v1.0".into(),
    };
    let built = shop.pool("MACHINE", Some("A"));
    let sold = shop.pool("MACHINE", None);
    // Ordered first, built later: the finished machine goes to the waiting order.
    let waiting = shop.order("MACHINE", 2, Some(version.clone())).await;
    shop.gain(&built, shop.bench, 1).await;
    assert_eq!(shop.line(waiting).await.get_i32("reserved"), Ok(1));
    assert_eq!(shop.stock(&built).await.0, (0, 0));
    assert_eq!(shop.stock(&sold).await, ((1, 0), vec![(shop.bench, 1, 0)]));
    // Built for stock, ordered later.
    shop.gain(&built, shop.bench, 3).await;
    assert_eq!(shop.line(waiting).await.get_i32("reserved"), Ok(2));
    assert_eq!(shop.stock(&built).await.0, (2, 2));
    let later = shop.order("MACHINE", 1, Some(version)).await;
    assert_eq!(shop.line(later).await.get_i32("reserved"), Ok(1));
    assert_eq!(shop.stock(&built).await, ((1, 1), vec![(shop.bench, 1, 0)]));
    assert_eq!(shop.stock(&sold).await, ((3, 0), vec![(shop.bench, 3, 0)]));
    shipment::indexes(&shop.db).await.unwrap();
    let command = shipment::Command {
        scope: shop.scope,
        order_id: later.0,
        shipment_id: Uuid::new_v4(),
        actor_name: None,
        serial_numbered: Default::default(),
        lines: vec![shipment::ShippedQuantity {
            line_id: later.1,
            quantity: 1,
            serial_numbers: vec![],
            version_ids: vec![],
            components: vec![],
            location_id: Some(shop.bench),
        }],
    };
    shipment::ship(&shop.db, &command).await.unwrap();
    shipment::ship(&shop.db, &command).await.unwrap();
    assert_eq!(shop.stock(&sold).await, ((2, 0), vec![(shop.bench, 2, 0)]));
}
