//! One stock per article: older data joins it, and concurrent work keeps it in line.
use super::{reservation, shelf, stock, store};
use crate::{
    consumer::{self, FactLine, Intent, OrderFact, Step},
    item::Item,
    order_receipt::{self, ArticleVersion, stock::Pool},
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

    fn fact(&self, sku: &str, requested: i32, version: Option<ArticleVersion>) -> OrderFact {
        OrderFact {
            message_id: Uuid::new_v4(),
            correlation_id: Uuid::new_v4(),
            order_id: Uuid::new_v4(),
            customer_id: None,
            revision: 2,
            intent: Intent::Confirmed,
            lines: vec![FactLine {
                line_id: Uuid::new_v4(),
                sku: sku.into(),
                product_revision: None,
                article_version: version,
                requested,
            }],
            whole_order: true,
            delivery_date: None,
        }
    }

    async fn apply(&self, fact: &OrderFact) -> (Uuid, Uuid) {
        sales_order::apply(&self.db, self.warehouse, fact)
            .await
            .unwrap();
        (fact.order_id, fact.lines[0].line_id)
    }

    async fn order(
        &self,
        sku: &str,
        requested: i32,
        version: Option<ArticleVersion>,
    ) -> (Uuid, Uuid) {
        self.apply(&self.fact(sku, requested, version)).await
    }

    /// Located stock as an older Inventory kept it: beside the pool.
    async fn old_place(&self, pool: &Document, at: Uuid, physical: i32, available: i32) {
        self.insert(
            "balances",
            doc! {
                "_id": stock::located_id(pool, at), "available": available, "onHand": physical,
                "stockRevision": 1, "schemaVersion": 1,
            },
        )
        .await;
    }

    /// Free stock at no recorded location, as an older Inventory kept it.
    async fn old_pool(&self, pool: &Document, pieces: i32) {
        self.insert(
            "balances",
            doc! {
                "_id": pool, "available": pieces, "expected": 0, "onHand": pieces,
                "schemaVersion": 1,
            },
        )
        .await;
    }

    async fn reserved(&self, line: (Uuid, Uuid)) -> i32 {
        self.line(line).await.get_i32("reserved").unwrap()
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

    /// What posting a run books: pieces reported as `version` of an article that began with
    /// `initial`.
    async fn build(
        &self,
        pool: &Document,
        quantity: i32,
        version: &ArticleVersion,
        initial: &ArticleVersion,
    ) {
        let at = self.bench;
        let context = (&self.db, pool, version, initial);
        stock_admission::transaction(
            &self.db,
            context,
            |session, (db, pool, version, initial)| {
                async move {
                    let known =
                        stock::built_as(db, session, pool, Some(version), Some(initial)).await?;
                    stock::gain(db, session, pool, at, &[(known, quantity)]).await
                }
                .boxed()
            },
        )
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
        unit: "EA".into(),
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
        shipped_on: None,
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

fn release(article: Uuid, label: &str) -> ArticleVersion {
    ArticleVersion {
        article_id: article,
        version_id: Uuid::new_v4(),
        label: label.into(),
    }
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn an_order_without_a_revision_waits_while_all_revisions_join() {
    let shop = shop().await;
    // Old stock both with and without a revision.
    let both = shop.order("BOTH", 3, None).await;
    shop.old_place(&shop.pool("BOTH", Some("A")), shop.bench, 2, 2)
        .await;
    shop.old_place(&shop.pool("BOTH", None), shop.general, 1, 1)
        .await;
    // One revision old, a sibling free in the pool and old at a place.
    let siblings = shop.order("SIBLINGS", 5, None).await;
    let b = shop.pool("SIBLINGS", Some("B"));
    shop.old_pool(&b, 2).await;
    shop.old_place(&b, shop.general, 1, 1).await;
    shop.old_place(&shop.pool("SIBLINGS", Some("A")), shop.bench, 2, 2)
        .await;
    for _ in 0..2 {
        assert_eq!(super::migrate(&shop.db).await.unwrap(), 0);
        assert_eq!(shop.reserved(both).await, 3);
        assert_eq!(shop.reserved(siblings).await, 5);
        for (sku, pieces) in [("BOTH", 3), ("SIBLINGS", 5)] {
            assert_eq!(shop.stock(&shop.pool(sku, None)).await.0, (pieces, 0));
        }
    }
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn one_bad_row_stops_only_its_article() {
    let shop = shop().await;
    let (bad, good) = (shop.pool("BAD", None), shop.pool("GOOD", None));
    shop.old_pool(&bad, 2).await;
    // More free than there: nobody can say how many pieces these are.
    shop.old_place(&bad, shop.bench, 1, 3).await;
    shop.old_place(&good, shop.bench, 4, 4).await;
    assert_eq!(super::migrate(&shop.db).await.unwrap(), 1);
    assert_eq!(shop.stock(&good).await.0, (4, 4));
    let shelves = shelf::of_warehouse(&shop.db, shop.scope, shop.warehouse.id);
    let shelves = shelves.await.unwrap().unwrap();
    let shown: Vec<_> = shelves.iter().flat_map(|shelf| &shelf.articles).collect();
    assert!(matches!(shown.as_slice(), [only] if only.sku == "GOOD" && only.pieces == 4));

    // Its orders wait to be applied again; the others are served.
    let fact = |sku| shop.fact(sku, 1, None);
    let (waits, served) = (fact("BAD"), fact("GOOD"));
    let step = consumer::apply(&shop.db, shop.warehouse, &waits).await;
    assert_eq!(step, Step::Quarantine(crate::quarantine::UNJOINED));
    let step = consumer::apply(&shop.db, shop.warehouse, &served).await;
    assert_eq!(step, Step::Done);

    // Once an administrator has corrected the row, everything catches up.
    shop.db
        .collection::<Document>("balances")
        .update_one(
            doc! {"_id": stock::located_id(&bad, shop.bench)},
            doc! {"$set": {"onHand": 3}},
        )
        .await
        .unwrap();
    assert_eq!(super::migrate(&shop.db).await.unwrap(), 0);
    let step = consumer::apply(&shop.db, shop.warehouse, &waits).await;
    assert_eq!(step, Step::Done);
    assert_eq!(shop.stock(&bad).await.0, (5, 4));
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn an_order_waits_for_stock_it_no_longer_names() {
    let shop = shop().await;
    let bad = shop.pool("BAD", None);
    shop.old_pool(&bad, 4).await;
    shop.old_pool(&shop.pool("GOOD", None), 4).await;
    let mut orders = Vec::new();
    for _ in 0..2 {
        let mut fact = shop.fact("GOOD", 1, None);
        fact.lines.extend(shop.fact("BAD", 1, None).lines);
        shop.apply(&fact).await;
        let line = fact.lines.pop().unwrap().line_id;
        (fact.message_id, fact.revision) = (Uuid::new_v4(), 3);
        orders.push((fact, line));
    }
    // The customer removes the line, or cancels an order that builds with the article.
    let [(removed, _), (cancelled, part)] = orders.as_mut_slice() else {
        unreachable!()
    };
    (removed.intent, cancelled.intent) = (Intent::Changed, Intent::Cancelled);
    preview::reservations(&shop.db)
        .update_one(
            doc! {"_id.lineId": part.to_string()},
            doc! {"$set": {"assemblyOrderId": Uuid::new_v4().to_string()}},
        )
        .await
        .unwrap();
    shop.old_place(&bad, shop.bench, 1, 3).await;
    assert_eq!(super::migrate(&shop.db).await.unwrap(), 1);
    for (fact, _) in &orders {
        let step = consumer::apply(&shop.db, shop.warehouse, fact).await;
        assert_eq!(step, Step::Quarantine(crate::quarantine::UNJOINED));
    }

    shop.db
        .collection::<Document>("balances")
        .update_one(
            doc! {"_id": stock::located_id(&bad, shop.bench)},
            doc! {"$set": {"onHand": 3}},
        )
        .await
        .unwrap();
    assert_eq!(super::migrate(&shop.db).await.unwrap(), 0);
    for (fact, _) in &orders {
        let step = consumer::apply(&shop.db, shop.warehouse, fact).await;
        assert_eq!(step, Step::Done);
    }
    assert_eq!(shop.stock(&bad).await.0, (7, 7));
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn an_order_confirmed_before_anyone_opens_inventory_is_reserved() {
    let shop = shop().await;
    let pool = shop.pool("PART-1", None);
    shop.old_pool(&pool, 1).await;
    shop.old_place(&pool, shop.bench, 4, 4).await;
    let fact = shop.fact("PART-1", 3, None);
    // Without joining first the event would fail until it was given up.
    let step = consumer::apply(&shop.db, shop.warehouse, &fact).await;
    assert_eq!(step, Step::Quarantine(crate::quarantine::UNJOINED));
    super::join_first(&shop.db).await;
    let step = consumer::apply(&shop.db, shop.warehouse, &fact).await;
    assert_eq!(step, Step::Done);
    assert_eq!(shop.stock(&pool).await.0, (5, 2));
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn a_second_update_adds_to_the_places_of_the_first() {
    let shop = shop().await;
    let pool = shop.pool("PART-1", None);
    shop.gain(&pool, shop.bench, 6).await;
    let item = Item {
        sku: "PART-1".into(),
        revision: None,
        unit: "EA".into(),
    };
    let held = Uuid::new_v4();
    let hold = reservation::Hold {
        location_id: shop.bench,
        expected_revision: 2,
        item,
        requested: 2,
        business_reference: "Probe".into(),
    };
    reservation::reserve(&shop.db, shop.scope, shop.warehouse.id, held, hold)
        .await
        .unwrap();
    assert_eq!(shop.stock(&pool).await, ((6, 4), vec![(shop.bench, 6, 2)]));

    // An older Inventory runs again: it ships one piece from the pool, receives three more and
    // notes one of them on a shelf, and puts two away beside the pool.
    shop.db
        .collection::<Document>("balances")
        .update_one(
            doc! {"_id": &pool},
            doc! {"$inc": {"onHand": 2, "available": 2}},
        )
        .await
        .unwrap();
    shop.insert(
        "shelf_stock",
        doc! {"_id": &pool, "shelves": [
            {"locationId": shop.bench.to_string(), "pieces": 1},
        ]},
    )
    .await;
    shop.old_place(&pool, shop.general, 2, 2).await;
    for _ in 0..2 {
        assert_eq!(super::migrate(&shop.db).await.unwrap(), 0);
        let (totals, places) = shop.stock(&pool).await;
        assert_eq!(totals, (10, 8));
        assert_eq!(places, shop.places((2, 0), (7, 2)));
    }
    // It only shipped: nothing old is left behind, but the places no longer add up.
    shop.db
        .collection::<Document>("balances")
        .update_one(
            doc! {"_id": &pool},
            doc! {"$inc": {"onHand": -4, "available": -4}},
        )
        .await
        .unwrap();
    assert_eq!(super::migrate(&shop.db).await.unwrap(), 0);
    assert_eq!(shop.stock(&pool).await.0, (6, 4));

    let close = reservation::Close {
        action: reservation::Action::Release,
        reason: "Not needed".into(),
    };
    reservation::close(&shop.db, shop.scope, shop.warehouse.id, held, close)
        .await
        .unwrap();
    assert_eq!(shop.stock(&pool).await.0, (6, 6));
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn built_pieces_return_to_their_revision_when_an_order_gives_them_back() {
    let shop = shop().await;
    let (built, sold) = (shop.pool("SUB", Some("A")), shop.pool("SUB", None));
    shop.gain(&built, shop.bench, 3).await;
    let mut fact = shop.fact("SUB", 3, None);
    let line = shop.apply(&fact).await;
    assert_eq!(shop.reserved(line).await, 3);
    assert_eq!(shop.stock(&built).await.0, (0, 0));
    // The customer wants one less, then nothing.
    (fact.message_id, fact.revision) = (Uuid::new_v4(), 3);
    (fact.intent, fact.lines[0].requested) = (Intent::Changed, 2);
    shop.apply(&fact).await;
    assert_eq!(shop.stock(&built).await.0, (1, 1));
    (fact.message_id, fact.revision) = (Uuid::new_v4(), 4);
    fact.intent = Intent::Cancelled;
    shop.apply(&fact).await;
    assert_eq!(shop.stock(&built).await, ((3, 3), vec![(shop.bench, 3, 0)]));
    assert_eq!(shop.stock(&sold).await.0, (0, 0));

    // Bought pieces of the same article never turn into built ones: two built ones are shipped,
    // two bought ones arrive and are given back by another order.
    let shipped = shop.order("SUB", 3, None).await;
    shipment::indexes(&shop.db).await.unwrap();
    let command = shipment::Command {
        shipped_on: None,
        scope: shop.scope,
        order_id: shipped.0,
        shipment_id: Uuid::new_v4(),
        actor_name: None,
        serial_numbered: Default::default(),
        lines: vec![shipment::ShippedQuantity {
            line_id: shipped.1,
            quantity: 3,
            serial_numbers: vec![],
            version_ids: vec![],
            components: vec![],
            location_id: None,
        }],
    };
    shipment::ship(&shop.db, &command).await.unwrap();
    shop.gain(&sold, shop.general, 2).await;
    let mut other = shop.fact("SUB", 2, None);
    shop.apply(&other).await;
    (other.message_id, other.revision) = (Uuid::new_v4(), 3);
    other.intent = Intent::Cancelled;
    shop.apply(&other).await;
    assert_eq!(shop.stock(&built).await.0, (0, 0));
    assert_eq!(shop.stock(&sold).await.0, (2, 2));
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn a_built_piece_never_claims_a_release_nobody_knows() {
    let shop = shop().await;
    let article = Uuid::new_v4();
    let (first, second) = (release(article, "v1.0"), release(article, "v2.0"));
    let built = shop.pool("MACHINE", Some("A"));
    shop.gain(&built, shop.bench, 2).await;
    // Nothing says that revision A is v2.0.
    let later = shop.order("MACHINE", 1, Some(second)).await;
    assert_eq!(shop.reserved(later).await, 0);
    assert_eq!(shop.stock(&built).await.0, (2, 2));
    // Without a recorded release it counts as the first one, as all stock does.
    let served = shop.order("MACHINE", 1, Some(first.clone())).await;
    assert_eq!(shop.reserved(served).await, 1);
    // Unless the article had later releases when it was built.
    stock_admission::transaction(&shop.db, (&shop.db, &built), |session, (db, pool)| {
        stock::note_release(db, session, pool, false).boxed()
    })
    .await
    .unwrap();
    let open = shop.order("MACHINE", 1, Some(first)).await;
    assert_eq!(shop.reserved(open).await, 0);
    assert_eq!(shop.stock(&built).await.0, (1, 1));
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn a_built_piece_serves_the_release_it_was_reported_as() {
    let shop = shop().await;
    let article = Uuid::new_v4();
    let (first, second) = (release(article, "v1.0"), release(article, "v2.0"));
    let (built, sold) = (shop.pool("MACHINE", Some("A")), shop.pool("MACHINE", None));
    // Pieces from before releases were recorded: one built, one bought.
    shop.gain(&built, shop.bench, 1).await;
    shop.gain(&sold, shop.general, 1).await;
    let waiting = shop.order("MACHINE", 1, Some(second.clone())).await;
    assert_eq!(shop.reserved(waiting).await, 0);
    shop.build(&built, 2, &second, &first).await;
    assert_eq!(shop.reserved(waiting).await, 1);
    let later = shop.order("MACHINE", 2, Some(second.clone())).await;
    assert_eq!(shop.reserved(later).await, 1);
    // The older pieces are the first release and still serve it.
    let old = shop.order("MACHINE", 3, Some(first.clone())).await;
    assert_eq!(shop.reserved(old).await, 2);
    assert_eq!(shop.stock(&built).await.0, (0, 0));
    assert_eq!(shop.stock(&sold).await.0, (4, 0));

    // Work that names the revision takes what was built from it, whatever release it is.
    let part = shop.pool("SUB", Some("A"));
    shop.build(&part, 2, &second, &first).await;
    let mut named = shop.fact("SUB", 2, None);
    named.lines[0].product_revision = Some("A".into());
    let named = shop.apply(&named).await;
    assert_eq!(shop.reserved(named).await, 2);
    assert_eq!(shop.stock(&part).await.0, (2, 0));
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn unknown_pieces_keep_new_ones_unknown_until_they_are_gone() {
    let shop = shop().await;
    let article = Uuid::new_v4();
    let (first, second) = (release(article, "v1.0"), release(article, "v2.0"));
    let built = shop.pool("MACHINE", Some("A"));
    shop.gain(&built, shop.bench, 1).await;
    stock_admission::transaction(&shop.db, (&shop.db, &built), |session, (db, pool)| {
        stock::note_release(db, session, pool, false).boxed()
    })
    .await
    .unwrap();
    shop.build(&built, 1, &second, &first).await;
    let order = shop.order("MACHINE", 2, Some(first.clone())).await;
    assert_eq!(shop.reserved(order).await, 0);
    assert_eq!(shop.stock(&built).await.0, (2, 2));
    stock_admission::transaction(&shop.db, (&shop, &built), |session, (shop, pool)| {
        async move { stock::lose(&shop.db, session, pool, shop.bench, 2, true).await }.boxed()
    })
    .await
    .unwrap()
    .unwrap();
    shop.build(&built, 2, &first, &first).await;
    assert_eq!(shop.reserved(order).await, 2);
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn only_the_order_that_drew_a_built_piece_returns_it() {
    let shop = shop().await;
    let (built, sold) = (shop.pool("SUB", Some("A")), shop.pool("SUB", None));
    let mut bought = shop.fact("SUB", 2, None);
    shop.apply(&bought).await;
    shop.gain(&sold, shop.general, 2).await;
    // Ordered first, built later.
    let mut drew = shop.fact("SUB", 2, None);
    let line = shop.apply(&drew).await;
    shop.gain(&built, shop.bench, 2).await;
    assert_eq!(shop.reserved(line).await, 2);
    (bought.message_id, bought.revision) = (Uuid::new_v4(), 3);
    bought.intent = Intent::Cancelled;
    (drew.message_id, drew.revision) = (Uuid::new_v4(), 3);
    (drew.intent, drew.lines[0].requested) = (Intent::Changed, 1);
    // Both at once, each message twice.
    join_all([&bought, &drew, &bought, &drew].map(|fact| shop.apply(fact))).await;
    assert_eq!(shop.stock(&built).await.0, (1, 1));
    assert_eq!(shop.stock(&sold).await.0, (3, 2));
    (drew.message_id, drew.revision) = (Uuid::new_v4(), 4);
    drew.intent = Intent::Cancelled;
    shop.apply(&drew).await;
    // Everything is free again, and every place holds what it held.
    let (built, sold) = (shop.stock(&built).await, shop.stock(&sold).await);
    assert_eq!((built.0, sold.0), ((2, 2), (2, 2)));
    for place in [shop.general, shop.bench] {
        let rows = built.1.iter().chain(&sold.1).filter(|row| row.0 == place);
        assert_eq!(rows.map(|row| row.1).sum::<i32>(), 2);
    }
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn notes_on_the_stock_move_to_the_orders_that_hold_the_pieces() {
    let shop = shop().await;
    let (built, sold) = (shop.pool("SUB", Some("A")), shop.pool("SUB", None));
    let mut fact = shop.fact("SUB", 2, None);
    shop.gain(&sold, shop.general, 3).await;
    let line = shop.apply(&fact).await;
    let note = doc! {"drawn": [
        {"revision": "A", "was": null, "countsAs": null, "quantity": 3}
    ]};
    let change = doc! {"$set": note};
    let balances = store::balances(&shop.db);
    balances
        .update_one(doc! {"_id": &sold}, change)
        .await
        .unwrap();
    super::migrate(&shop.db).await.unwrap();
    super::migrate(&shop.db).await.unwrap();
    let row = balances
        .find_one(doc! {"_id": &sold})
        .await
        .unwrap()
        .unwrap();
    assert!(!row.contains_key("drawn"));
    assert!(shop.line(line).await.contains_key("drawn"));
    (fact.message_id, fact.revision) = (Uuid::new_v4(), 3);
    fact.intent = Intent::Cancelled;
    shop.apply(&fact).await;
    assert!(!shop.line(line).await.contains_key("drawn"));
    assert_eq!(shop.stock(&built).await.0, (2, 2));
    assert_eq!(shop.stock(&sold).await.0, (1, 1));
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn a_shelf_move_from_before_the_update_is_still_known() {
    let shop = shop().await;
    let pool = shop.pool("PART-1", None);
    shop.gain(&pool, shop.general, 5).await;
    let command_id = Uuid::new_v4();
    shop.insert(
        "shelf_moves",
        doc! {
            "_id": {
                "tenantId": shop.scope.tenant.to_string(),
                "organizationId": shop.scope.organization.to_string(),
                "commandId": command_id.to_string(),
            },
            "intent": {
                "pool": &pool, "from": shop.general.to_string(), "to": shop.bench.to_string(),
                "pieces": 2, "actor": shop.scope.actor.to_string(),
            },
        },
    )
    .await;
    let again = |pieces| {
        let command = shelf::Move {
            command_id,
            pool: pool.clone(),
            from: Some(shop.general),
            to: Some(shop.bench),
            pieces,
        };
        shelf::relocate(&shop.db, shop.scope, command)
    };
    assert!(!again(2).await.unwrap());
    assert!(again(3).await.is_err());
    assert_eq!(
        shop.stock(&pool).await,
        ((5, 5), vec![(shop.general, 5, 0)])
    );
}

#[tokio::test]
#[ignore = "requires INVENTORY_RECEIPT_TEST_MONGO_URI"]
async fn a_booking_is_listed_with_its_shelf_move() {
    use super::journal;
    use mongodb::bson::DateTime;
    let shop = shop().await;
    store::ledger(&shop.db)
        .create_indexes(journal::indexes())
        .await
        .unwrap();
    let pool = shop.pool("BOOK", None);
    shop.old_pool(&pool, 3).await;
    let put = shelf::Move {
        command_id: Uuid::new_v4(),
        pool: pool.clone(),
        from: None,
        to: Some(shop.bench),
        pieces: 2,
    };
    assert!(shelf::relocate(&shop.db, shop.scope, put).await.unwrap());
    let mut session = shop.db.client().start_session().await.unwrap();
    let booked = journal::Booked {
        kind: journal::SHIPMENT,
        id: Uuid::new_v4(),
        line: 0,
        stock: &pool,
        location: Some(shop.bench),
        delta: -1,
        actor: shop.scope.actor,
        at: DateTime::now(),
        number: Some("DN-00000001"),
        reason: None,
    };
    journal::book(&mut session, &shop.db, booked).await.unwrap();
    let page = journal::list(&shop.db, shop.scope, shop.warehouse.id, None, 50)
        .await
        .unwrap();
    let page = serde_json::to_value(page).unwrap();
    let rows = page["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{page}");
    assert_eq!(rows[0]["kind"], "shipment");
    assert_eq!(rows[0]["warehouse_delta"], "-1");
    assert_eq!(rows[1]["kind"], "location-placement");
}

#[tokio::test]
#[ignore = "requires INVENTORY_RECEIPT_TEST_MONGO_URI"]
async fn a_popular_article_serves_the_earliest_delivery_date_first() {
    let shop = shop().await;
    for _ in 0..500 {
        shop.order("BESTSELLER", 1, None).await;
    }
    let mut due = shop.fact("BESTSELLER", 1, None);
    due.delivery_date = Some("2026-12-24".into());
    let (order, _) = shop.apply(&due).await;
    let mut session = shop.db.client().start_session().await.unwrap();
    let company = (shop.scope.tenant, shop.scope.organization);
    let pool = shop.pool("BESTSELLER", None);
    let waiting = order_receipt::in_turn(&mut session, &shop.db, company, &pool)
        .await
        .unwrap();
    assert_eq!(waiting.len(), 501);
    assert_eq!(waiting[0].0.order_id, order);
}

#[tokio::test]
#[ignore = "requires INVENTORY_RECEIPT_TEST_MONGO_URI"]
async fn a_large_shop_sees_every_article_on_its_shelves() {
    let shop = shop().await;
    let rows = (0..2001).map(|number| {
        let pool = shop.pool(&format!("BOOK-{number}"), None);
        doc! {
            "_id": stock::located_id(&pool, shop.bench), "available": 1, "onHand": 1,
            "held": 0, "stockRevision": 1, "schemaVersion": stock::LOCATED,
        }
    });
    store::balances(&shop.db).insert_many(rows).await.unwrap();
    let shelves = shelf::of_warehouse(&shop.db, shop.scope, shop.warehouse.id);
    let shelves = shelves.await.unwrap().unwrap();
    let shown: usize = shelves.iter().map(|shelf| shelf.articles.len()).sum();
    assert_eq!(shown, 2001);
}

#[tokio::test]
#[ignore = "requires INVENTORY_RECEIPT_TEST_MONGO_URI"]
async fn the_newest_count_is_listed_first() {
    use super::stock_count;
    let shop = shop().await;
    stock_count::provision(&shop.db).await.unwrap();
    // The IDs are random; here they even run against the time.
    let counts = [(3, "2026-12-01"), (2, "2026-12-02"), (1, "2026-12-02")];
    for (id, day) in counts {
        let mut key = store::key(shop.scope, shop.warehouse.id);
        key.insert("countId", Uuid::from_u128(id).to_string());
        let row = doc! {
            "_id": key, "movement_id": null, "schemaVersion": 1,
            "observation": {
                "count_id": Uuid::from_u128(id).to_string(),
                "warehouse_id": shop.warehouse.id.to_string(),
                "location_id": shop.bench.to_string(), "sku": "BOOK", "revision": null,
                "unit": "EA", "snapshot": { "warehouse_revision": 1, "stock_revision": 1 },
                "expected_physical": "1", "expected_reserved": "0", "observed_physical": "1",
                "variance": "0", "reason": "Cycle count", "actor": shop.scope.actor.to_string(),
                "recorded_at": format!("{day}T10:00:00Z"),
            },
        };
        shop.insert("stock_counts", row).await;
    }
    let position = stock_count::Position {
        location_id: shop.bench,
        item: Item {
            sku: "BOOK".into(),
            revision: None,
            unit: "EA".into(),
        },
    };
    for position in [None, Some(position)] {
        let (mut listed, mut after) = (Vec::new(), None);
        loop {
            let list = stock_count::list(
                &shop.db,
                shop.scope,
                shop.warehouse.id,
                position.clone(),
                after,
                1,
            );
            let page = serde_json::to_value(list.await.unwrap()).unwrap();
            listed.push(page["rows"][0]["count_id"].as_str().unwrap().to_owned());
            after = page["next_after"].as_str().map(|id| id.parse().unwrap());
            if after.is_none() {
                break;
            }
        }
        assert_eq!(listed, [2, 1, 3].map(|id| Uuid::from_u128(id).to_string()));
    }
}

#[tokio::test]
#[ignore = "requires INVENTORY_RECEIPT_TEST_MONGO_URI"]
async fn cable_is_received_reserved_and_used_in_metres() {
    use super::{directory, journal};
    use crate::{assembly, order_receipt::PurchaseFact, stock_correction, stock_unit};
    let shop = shop().await;
    let (db, scope) = (&shop.db, shop.scope);
    let company = (scope.tenant, scope.organization);
    store::ledger(db)
        .create_indexes(journal::indexes())
        .await
        .unwrap();
    assert_eq!(stock_unit::of(db, company, "CABLE").await.unwrap(), "EA");

    // Three machines take 2.35 M each. The parts wait until the drum is there.
    let machines = shop.order("MACHINE", 3, None).await;
    let assembly = (scope, Uuid::new_v4());
    let parts = serde_json::json!([
        {"sku": "CABLE", "quantity": {"value": "7.05", "unit": "M"}},
    ]);
    let seen = assembly::tests::reserved(db, assembly, machines, 3, parts)
        .await
        .unwrap();
    let metres = |value: &str| serde_json::json!({"value": value, "unit": "M"});
    assert_eq!(seen["components"][0]["outstanding"], metres("7.05"));
    let short = assembly::tests::completed(db, assembly, 3)
        .await
        .unwrap_err();
    let Some(assembly::Rejected::Short(detail, _)) = short.get_custom() else {
        panic!("{short}");
    };
    assert!(detail.ends_with("missing 7.05 M CABLE"), "{detail}");

    let (purchase_order_id, line_id) = (Uuid::new_v4(), Uuid::new_v4());
    let ordered = PurchaseFact::Issued {
        amended: false,
        purchase_order_id,
        revision: 2,
        number: "PO-00000001".into(),
        expected_date: "2027-01-01".into(),
        sales_order_id: None,
        lines: vec![order_receipt::OrderedLine {
            line_id,
            sku: "CABLE".into(),
            product_revision: None,
            article_version: None,
            ordered: 100_000,
            unit: "M".into(),
        }],
    };
    order_receipt::apply(db, shop.warehouse, Uuid::new_v4(), &ordered)
        .await
        .unwrap();
    assert_eq!(stock_unit::of(db, company, "CABLE").await.unwrap(), "M");
    let receipt = |unit: &str, quantity| order_receipt::Command {
        not_accepted: Vec::new(),
        scope,
        purchase_order_id,
        receipt_id: Uuid::new_v4(),
        actor_name: None,
        received_on: None,
        verified: Default::default(),
        initial: Default::default(),
        lines: vec![order_receipt::ReceivedQuantity {
            line_id,
            version_id: None,
            quantity,
            unit: unit.into(),
            location_id: Some(shop.bench),
            lot: None,
        }],
    };
    assert!(
        order_receipt::receive(db, &receipt("EA", 100))
            .await
            .is_err()
    );
    let (received, _) = order_receipt::receive(db, &receipt("M", 100_000))
        .await
        .unwrap();
    let received = serde_json::to_value(received).unwrap();
    assert_eq!(received["lines"][0]["quantity"], metres("100"));
    assert_eq!(received["allocations"][0]["quantity"], metres("7.05"));

    let seen = assembly::tests::completed(db, assembly, 3).await.unwrap();
    assert_eq!(seen["components"][0]["consumed"], metres("7.05"));
    let pool = shop.warehouse.stock_in("CABLE", None, "M");
    let left = ((92_950, 92_950), vec![(shop.bench, 92_950, 0)]);
    assert_eq!(shop.stock(&pool).await, left);
    let page = journal::list(db, scope, shop.warehouse.id, None, 50)
        .await
        .unwrap();
    let page = serde_json::to_value(page).unwrap();
    let changes: Vec<_> = page["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["item"]["sku"] == "CABLE")
        .map(|row| [&row["quantity"], &row["unit"]].map(|text| text.as_str().unwrap()))
        .collect();
    assert_eq!(changes, [["-7.05", "M"], ["100", "M"]]);
    let filter = directory::Filter {
        sku: Some(directory::Sku::Exact("CABLE".into())),
        revision: None,
        warehouse: None,
        location: None,
        placement: None,
        include_empty: false,
        sort: directory::Sort::Physical,
        order: directory::Order::Desc,
    };
    let page = directory::list(db, scope, filter, None, 50).await.unwrap();
    let page = serde_json::to_value(page).unwrap();
    assert_eq!(page["rows"].as_array().unwrap().len(), 1, "{page}");
    assert_eq!(page["rows"][0]["physical"], "92.95");
    assert_eq!(page["rows"][0]["unit"], "M");

    // Pieces of the same article are refused with the unit to use, and nothing changes.
    let kept = "CABLE is kept in M, not in EA. Name its quantity in M.";
    let mut count = stock_correction::Command {
        warehouse: shop.warehouse,
        actor: scope.actor,
        correction_id: Uuid::new_v4(),
        request: stock_correction::Request {
            sku: "CABLE".into(),
            version_id: None,
            product_revision: None,
            unit: "EA".into(),
            counted: 5,
            expected: None,
            reason: "Count".into(),
        },
    };
    let refused = stock_correction::correct(db, &count).await.unwrap_err();
    assert_eq!(stock_admission::refusal(&refused), Some(kept));
    let sale = shop.fact("CABLE", 1, None);
    assert!(matches!(
        consumer::apply(db, shop.warehouse, &sale).await,
        Step::Quarantine("other-unit")
    ));
    assert_eq!(shop.stock(&pool).await, left);
    count.request.unit = "M".into();
    count.request.counted = 90_500;
    let (booked, _) = stock_correction::correct(db, &count).await.unwrap();
    let booked = stock_correction::http::correction_view(&booked);
    let booked = serde_json::to_value(booked).unwrap();
    assert_eq!(booked["difference"], metres("-2.45"));
    assert_eq!(shop.stock(&pool).await.0, (90_500, 90_500));
}

#[tokio::test]
#[ignore = "requires INVENTORY_RECEIPT_TEST_MONGO_URI replica set"]
async fn cable_is_held_moved_and_counted_in_metres() {
    use super::{relocation, stock_count};
    use crate::stock_correction;
    let shop = shop().await;
    let (db, scope, warehouse) = (&shop.db, shop.scope, shop.warehouse.id);
    let opening = stock_correction::Command {
        warehouse: shop.warehouse,
        actor: scope.actor,
        correction_id: Uuid::new_v4(),
        request: stock_correction::Request {
            sku: "CABLE".into(),
            version_id: None,
            product_revision: None,
            unit: "M".into(),
            counted: 1_000,
            expected: None,
            reason: "Opening stock".into(),
        },
    };
    stock_correction::correct(db, &opening).await.unwrap();
    let pool = shop.warehouse.stock_in("CABLE", None, "M");
    shop.gain(&pool, shop.bench, 10_000).await;
    let cable = |unit: &str| Item {
        sku: "CABLE".into(),
        revision: None,
        unit: unit.into(),
    };

    let held = Uuid::new_v4();
    let hold = reservation::Hold {
        location_id: shop.bench,
        expected_revision: 2,
        item: cable("M"),
        requested: 2_350,
        business_reference: "JOB-1".into(),
    };
    reservation::reserve(db, scope, warehouse, held, hold)
        .await
        .unwrap();
    let close = reservation::Close {
        action: reservation::Action::Consume,
        reason: "Used".into(),
    };
    let (closed, _) = reservation::close(db, scope, warehouse, held, close)
        .await
        .unwrap();
    let closed = serde_json::to_value(closed).unwrap();
    assert_eq!(closed["physical_delta"], "-2.35");
    let read = reservation::get(db, scope, warehouse, held).await.unwrap();
    let read = serde_json::to_value(read).unwrap();
    assert_eq!(read["allocation"]["unit"], "M");
    assert_eq!(read["allocation"]["allocated"], "2.35");

    // A second warehouse gets some; its unit is the same, and the answer says so.
    let (movement_id, other) = (Uuid::new_v4(), Uuid::new_v4());
    let layout = super::Layout::new(other, "OTHER".into(), "Other".into(), false);
    let shelf = layout.locations[0].id;
    store::create(db, store::key(scope, other), layout, false)
        .await
        .unwrap();
    let transfer = relocation::Relocation {
        movement_id,
        source: relocation::Site {
            warehouse,
            location: shop.bench,
            expected_revision: 2,
        },
        destination: relocation::Site {
            warehouse: other,
            location: shelf,
            expected_revision: 1,
        },
        item: cable("M"),
        quantity: 1_150,
        business_reference: "MOVE-1".into(),
        reason: None,
    };
    relocation::post(db, scope, transfer).await.unwrap();
    let moved = relocation::get(db, scope, other, movement_id)
        .await
        .unwrap();
    let moved = serde_json::to_value(moved).unwrap();
    assert_eq!([&moved["quantity"], &moved["unit"]], ["1.15", "M"]);
    assert_eq!(
        moved["reconciliation"]["destination"]["after"]["physical"],
        "1.15"
    );
    assert_eq!(shop.stock(&pool).await.1, [(shop.bench, 6_500, 0)]);

    // The count is kept with its unit and read back when it is booked.
    let row = store::balances(db)
        .find_one(doc! {"_id": stock::located_id(&pool, shop.bench)})
        .await
        .unwrap()
        .unwrap();
    let count = |unit: &str| stock_count::Record {
        count_id: Uuid::new_v4(),
        position: stock_count::Position {
            location_id: shop.bench,
            item: cable(unit),
        },
        snapshot: stock::CountSnapshot {
            warehouse_revision: 2,
            stock_revision: row.get_i32("stockRevision").unwrap(),
        },
        observed: 6_250,
        reason: "Count".into(),
    };
    let refused = stock_count::record(db, scope, warehouse, count("EA"))
        .await
        .err()
        .unwrap();
    assert!(stock_admission::refusal(&refused).is_some(), "{refused}");
    let counted = count("M");
    let count_id = counted.count_id;
    let (counted, _) = stock_count::record(db, scope, warehouse, counted)
        .await
        .unwrap();
    let counted = serde_json::to_value(counted).unwrap();
    assert_eq!(counted["unit"], "M", "{counted}");
    assert_eq!(counted["variance"], "-0.25");
    let book = stock_count::Reconcile {
        movement_id: Uuid::new_v4(),
        reason: "Reviewed".into(),
    };
    let (booked, _) = stock_count::reconcile(db, scope, warehouse, count_id, book)
        .await
        .unwrap();
    let booked = serde_json::to_value(booked).unwrap();
    assert_eq!(booked["unit"], "M", "{booked}");
    assert_eq!(booked["after"]["physical"], "6.25");
    assert_eq!(shop.stock(&pool).await.1, [(shop.bench, 6_250, 0)]);
}

#[tokio::test]
#[ignore = "requires INVENTORY_RECEIPT_TEST_MONGO_URI replica set"]
async fn a_build_to_stock_takes_metres_and_pieces() {
    use super::stock_run::tests::posted;
    use serde_json::json;
    let shop = shop().await;
    let (db, scope) = (&shop.db, shop.scope);
    let provisioned = db.create_collection("stock_run_postings").await;
    provisioned.unwrap();
    let cable = shop.warehouse.stock_in("CABLE", None, "M");
    let screw = shop.pool("SCREW", None);
    shop.gain(&cable, shop.bench, 4_000).await;
    shop.gain(&screw, shop.bench, 10).await;

    // Two lamps of 2.35 M cable and three screws each. An old run names no unit for pieces.
    let run = Uuid::new_v4();
    let pins = ["CABLE", "SCREW", "LAMP"]
        .map(|sku| json!({"sku": sku, "article_id": Uuid::new_v4(), "unit_roles_revision": 0}));
    let completion = |unit: &str, quantity: &str| {
        json!({
            "run_id": run, "tenant_id": scope.tenant, "organization_id": scope.organization,
            "warehouse_id": shop.warehouse.id, "location_id": shop.bench,
            "sku": "LAMP", "revision": "A", "unit": "EA", "good_output": "2",
            "inputs": [
                {"sku": "CABLE", "revision": null, "unit": unit, "quantity": quantity},
                {"sku": "SCREW", "revision": null, "quantity": "6"},
            ],
            "unit_role_pins": pins,
        })
    };
    let (status, problem) = posted(db, scope, completion("M", "4.7")).await.unwrap_err();
    assert_eq!(status, 409);
    assert_eq!(problem["detail"], "CABLE: 4.7 M needed, 4 M free");
    let short = json!([
        {"sku": "CABLE", "revision": null, "unit": "M", "needed": "4.7", "free": "4"},
    ]);
    assert_eq!(problem["missing"], short);
    let (status, problem) = posted(db, scope, completion("EA", "5")).await.unwrap_err();
    assert_eq!(status, 409);
    let kind = "https://notbs.org/problems/inventory-other-unit";
    assert_eq!(problem["type"], kind, "{problem}");
    assert_eq!(shop.stock(&screw).await.0, (10, 10));

    shop.gain(&cable, shop.bench, 6_000).await;
    let posting = posted(db, scope, completion("M", "4.7")).await.unwrap();
    assert_eq!(posting["unit"], "EA");
    let rows = posting["movements"].as_array().unwrap().iter();
    let moved: Vec<_> = rows
        .map(|row| ["sku", "quantity", "unit"].map(|name| row[name].as_str().unwrap()))
        .collect();
    let expected = [
        ["CABLE", "-4.7", "M"],
        ["SCREW", "-6", "EA"],
        ["LAMP", "2", "EA"],
    ];
    assert_eq!(moved, expected);
    assert_eq!(shop.stock(&cable).await.0, (5_300, 5_300));
    assert_eq!(shop.stock(&screw).await.0, (4, 4));
    let lamps = shop.pool("LAMP", posting["movements"][2]["revision"].as_str());
    assert_eq!(shop.stock(&lamps).await.0, (2, 2));
    let again = posted(db, scope, completion("M", "4.7")).await.unwrap();
    assert_eq!(again, posting);
}

/// An order for machines of 2.35 M cable and four screws each, with the parts in stock.
async fn machines(shop: &Shop, pieces: i32, version: Option<ArticleVersion>) -> Machines {
    use super::journal;
    use crate::{assembly, order_receipt::PurchaseFact};
    let (db, scope) = (&shop.db, shop.scope);
    store::ledger(db)
        .create_indexes(journal::indexes())
        .await
        .unwrap();
    let receive = |sku: &str, unit: &str, quantity: i32| {
        let (purchase_order_id, line_id) = (Uuid::new_v4(), Uuid::new_v4());
        let fact = PurchaseFact::Issued {
            amended: false,
            purchase_order_id,
            revision: 2,
            number: "PO-00000001".into(),
            expected_date: "2027-01-01".into(),
            sales_order_id: None,
            lines: vec![order_receipt::OrderedLine {
                line_id,
                sku: sku.into(),
                product_revision: None,
                article_version: None,
                ordered: quantity,
                unit: unit.into(),
            }],
        };
        let receipt = order_receipt::Command {
            not_accepted: Vec::new(),
            scope,
            purchase_order_id,
            receipt_id: Uuid::new_v4(),
            actor_name: None,
            received_on: None,
            verified: Default::default(),
            initial: Default::default(),
            lines: vec![order_receipt::ReceivedQuantity {
                line_id,
                version_id: None,
                quantity,
                unit: unit.into(),
                location_id: Some(shop.bench),
                lot: None,
            }],
        };
        async move {
            let id = Uuid::new_v4();
            order_receipt::apply(db, shop.warehouse, id, &fact)
                .await
                .unwrap();
            order_receipt::receive(db, &receipt).await.unwrap();
        }
    };
    receive("CABLE", "M", 100_000).await;
    receive("SCREW", "EA", 50).await;
    let line = shop.order("MACHINE", pieces, version).await;
    let id = (scope, Uuid::new_v4());
    let tenths = 235 * pieces;
    let parts = serde_json::json!([
        {"sku": "CABLE", "quantity": {"value": amount(tenths * 10, "M"), "unit": "M"}},
        {"sku": "SCREW", "quantity": {"value": (4 * pieces).to_string(), "unit": "EA"}},
    ]);
    assembly::tests::reserved(db, id, line, pieces, parts)
        .await
        .unwrap();
    Machines { line, id }
}

fn amount(steps: i32, unit: &str) -> String {
    let quantity = crate::values::amount(steps, unit).unwrap();
    quantity.value.to_string()
}

struct Machines {
    line: (Uuid, Uuid),
    id: (Scope, Uuid),
}

impl Shop {
    /// Everything stock and reservations say, without when it was written.
    async fn books(&self) -> Vec<Document> {
        let mut books = Vec::new();
        for collection in ["balances", "reservations"] {
            let mine = doc! {"$or": [
                {"_id.tenantId": self.scope.tenant.to_string()},
                {"_id.stock.tenantId": self.scope.tenant.to_string()},
            ]};
            let rows: Vec<Document> = self
                .db
                .collection::<Document>(collection)
                .find(mine)
                .sort(doc! {"_id": 1})
                .await
                .unwrap()
                .try_collect()
                .await
                .unwrap();
            books.extend(rows.into_iter().map(|mut row| {
                row.remove("updatedAt");
                row.remove("stockRevision");
                row
            }));
        }
        assert!(books.len() > 5, "{books:#?}");
        books
    }

    /// The bookings of a command: article, change and reason.
    async fn booked(&self, command: Uuid) -> Vec<(String, i32, Option<String>)> {
        let rows: Vec<Document> = store::ledger(&self.db)
            .find(doc! {"_id.bookingId": command.to_string()})
            .sort(doc! {"_id.line": 1})
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        rows.iter()
            .map(|row| {
                let id = row.get_document("_id").unwrap();
                let stock = id.get_document("stock").unwrap();
                (
                    stock.get_str("catalogSku").unwrap().to_owned(),
                    row.get_i32("quantity").unwrap(),
                    row.get_str("reason").ok().map(str::to_owned),
                )
            })
            .collect()
    }
}

fn report(quantity: i32) -> (Uuid, serde_json::Value) {
    let id = Uuid::new_v4();
    let quantity = serde_json::json!({"value": quantity.to_string(), "unit": "EA"});
    (
        id,
        serde_json::json!({"command_id": id, "quantity": quantity}),
    )
}

fn take_back(completion: Uuid, quantity: i32) -> (Uuid, serde_json::Value) {
    let (id, mut body) = report(quantity);
    body["completion_id"] = serde_json::json!(completion);
    body["reason"] = "Counted twice".into();
    (id, body)
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn a_piece_reported_too_many_is_taken_back_as_if_it_never_was() {
    use crate::assembly::tests::{refused, sent};
    for version in [None, Some(release(Uuid::new_v4(), "v1.0"))] {
        let shop = shop().await;
        let Machines { line, id } = machines(&shop, 10, version).await;
        let db = &shop.db;
        let ea = |n: i32| serde_json::json!({"value": n.to_string(), "unit": "EA"});
        let (right, body) = report(3);
        sent(db, id, false, body).await.unwrap();
        let before = shop.books().await;
        let (wrong, body) = report(2);
        sent(db, id, false, body).await.unwrap();
        assert_eq!(shop.reserved(line).await, 5);

        // One of the two, then the other; each command counts once.
        let (first, body) = take_back(wrong, 1);
        let (seen, new) = sent(db, id, false, body.clone()).await.unwrap();
        assert!(new);
        assert_eq!((&seen["completed"], &seen["open"]), (&ea(4), &ea(6)));
        assert_eq!(shop.reserved(line).await, 4);
        let (again, new) = sent(db, id, false, body.clone()).await.unwrap();
        assert!(!new && again == seen);
        let mut other = body;
        other["reason"] = "Something else".into();
        let error = sent(db, id, false, other).await.unwrap_err();
        assert_eq!(refused(&error), "command_reused");
        assert_eq!(
            shop.booked(first).await,
            [("MACHINE", -1), ("CABLE", 2350), ("SCREW", 4)].map(|(sku, change)| (
                sku.to_owned(),
                change,
                Some("Counted twice".to_owned())
            ))
        );
        let (_, body) = take_back(wrong, 1);
        let (seen, _) = sent(db, id, false, body).await.unwrap();
        assert_eq!(shop.books().await, before);
        // The report stays, and what was taken back stands next to it.
        assert_eq!(seen["completions"].as_array().unwrap().len(), 2);
        assert_eq!(seen["completions"][1]["quantity"], ea(2));
        assert_eq!(seen["take_backs"].as_array().unwrap().len(), 2);
        assert_eq!(
            seen["take_backs"][0]["completion_id"],
            serde_json::json!(wrong)
        );
        let (_, body) = take_back(wrong, 1);
        let error = sent(db, id, false, body).await.unwrap_err();
        assert_eq!(refused(&error), "pieces_left");
        let (_, body) = take_back(Uuid::new_v4(), 1);
        let error = sent(db, id, false, body).await.unwrap_err();
        assert_eq!(refused(&error), "unknown_completion");

        // The machines are finished all the same, also after one of the last was taken back.
        let (last, body) = report(7);
        let (seen, _) = sent(db, id, false, body).await.unwrap();
        assert_eq!(seen["state"], "completed");
        let done = shop.books().await;
        let (_, body) = take_back(last, 1);
        assert_eq!(sent(db, id, false, body).await.unwrap().0["state"], "open");
        let (seen, _) = sent(db, id, false, report(1).1).await.unwrap();
        assert_eq!(seen["state"], "completed");
        assert_eq!(shop.books().await, done);
        assert_eq!(seen["components"][0]["consumed"]["value"], "23.5");
        let pool = shop.warehouse.stock_in("CABLE", None, "M");
        assert_eq!(shop.stock(&pool).await.0, (76_500, 76_500));
        assert_eq!(shop.stock(&shop.pool("SCREW", None)).await.0, (10, 10));
        assert_eq!(shop.stock(&shop.pool("MACHINE", None)).await.0, (10, 0));

        // A piece that left the warehouse is not taken back.
        shipment::indexes(db).await.unwrap();
        let command = shipment::Command {
            shipped_on: None,
            scope: shop.scope,
            order_id: line.0,
            shipment_id: Uuid::new_v4(),
            actor_name: None,
            serial_numbered: Default::default(),
            lines: vec![shipment::ShippedQuantity {
                line_id: line.1,
                quantity: 9,
                serial_numbers: vec![],
                version_ids: vec![],
                components: vec![],
                location_id: None,
            }],
        };
        shipment::ship(db, &command).await.unwrap();
        let shipped = shop.books().await;
        let (_, body) = take_back(right, 2);
        let error = sent(db, id, false, body).await.unwrap_err();
        assert_eq!(refused(&error), "already_shipped");
        assert_eq!(shop.books().await, shipped);
        let (_, body) = take_back(right, 1);
        sent(db, id, false, body).await.unwrap();
        assert_eq!(shop.stock(&shop.pool("MACHINE", None)).await.0, (0, 0));
    }
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn a_taken_back_piece_returns_only_the_parts_it_had() {
    use crate::assembly::tests::{late_parts_fitted, sent};
    let shop = shop().await;
    // 50 screws are there; the thirteenth machine lacks two, the last lacks four.
    let Machines { line, id } = machines(&shop, 14, None).await;
    let db = &shop.db;
    let (_, body) = report(12);
    sent(db, id, false, body).await.unwrap();
    let before = shop.books().await;
    let (short, mut body) = report(2);
    body["parts_later"] = true.into();
    let (seen, _) = sent(db, id, false, body).await.unwrap();
    let ea = |n: i32| serde_json::json!({"value": n.to_string(), "unit": "EA"});
    assert_eq!(seen["components"][1]["late"], ea(6));
    let (_, body) = take_back(short, 1);
    let (seen, _) = sent(db, id, false, body).await.unwrap();
    // Six were missing in both: the piece had none, the two fitted ones stay in the other.
    assert_eq!(seen["components"][1]["late"], ea(2));
    assert_eq!(seen["components"][1]["consumed"], ea(50));
    let (_, body) = take_back(short, 1);
    let (seen, _) = sent(db, id, false, body).await.unwrap();
    assert_eq!(seen["components"][1]["late"], ea(0));
    assert_eq!(shop.books().await, before);

    // Parts that were fitted later come back, too.
    let (late, mut body) = report(1);
    body["parts_later"] = true.into();
    sent(db, id, false, body).await.unwrap();
    shop.gain(&shop.pool("SCREW", None), shop.bench, 6).await;
    let seen = late_parts_fitted(db, id).await.unwrap();
    assert_eq!(seen["components"][1]["consumed"], ea(52));
    let (_, body) = take_back(late, 1);
    let (seen, _) = sent(db, id, false, body).await.unwrap();
    assert_eq!(seen["components"][1]["consumed"], ea(48));
    assert_eq!(seen["components"][1]["reserved"], ea(8));
    let (seen, _) = sent(db, id, false, report(2).1).await.unwrap();
    assert_eq!(seen["state"], "completed");
    assert_eq!(shop.reserved(line).await, 14);
    assert_eq!(shop.stock(&shop.pool("SCREW", None)).await.0, (0, 0));
}

#[tokio::test]
#[ignore = "requires a disposable MongoDB replica set"]
async fn a_taken_back_machine_keeps_its_number_and_a_cancelled_order_stays_as_it_is() {
    use crate::assembly::tests::{refused, sent};
    let shop = shop().await;
    let db = &shop.db;
    let mut fact = shop.fact("MACHINE", 3, None);
    let Machines { id, .. } = {
        let made = machines(&shop, 3, None).await;
        fact.order_id = made.line.0;
        fact.lines[0].line_id = made.line.1;
        made
    };
    let (three, body) = report(3);
    let (seen, _) = sent(db, id, true, body).await.unwrap();
    let numbers: Vec<String> =
        serde_json::from_value(seen["completions"][0]["serial_numbers"].clone()).unwrap();
    assert_eq!(numbers.len(), 3);
    let (_, mut body) = take_back(three, 1);
    let error = sent(db, id, true, body.clone()).await.unwrap_err();
    assert_eq!(refused(&error), "serial_numbers_needed");
    body["serial_numbers"] = serde_json::json!(["NOT-ONE-OF-THEM"]);
    let error = sent(db, id, true, body.clone()).await.unwrap_err();
    assert_eq!(refused(&error), "serial_number_unknown");
    body["serial_numbers"] = serde_json::json!([numbers[1]]);
    let (seen, _) = sent(db, id, true, body.clone()).await.unwrap();
    assert_eq!(seen["take_backs"][0]["serial_numbers"][0], numbers[1]);
    // The same number again is none that is left, also when more are asked for than there are.
    for more in [1, 3] {
        body["command_id"] = serde_json::json!(Uuid::new_v4());
        body["quantity"] = serde_json::json!({"value": more.to_string(), "unit": "EA"});
        let error = sent(db, id, true, body.clone()).await.unwrap_err();
        assert_eq!(refused(&error), "serial_number_unknown");
    }
    let building: Vec<_> = (seen["units"].as_array().unwrap().iter())
        .filter(|unit| unit["finished"] == false)
        .map(|unit| unit["serial_number"].as_str().unwrap())
        .collect();
    assert_eq!(building, [&numbers[1]]);
    // The next piece is the same unit.
    let (_, body) = report(1);
    let (seen, _) = sent(db, id, true, body).await.unwrap();
    assert_eq!(seen["completions"][1]["serial_numbers"][0], numbers[1]);
    assert_eq!(seen["units"].as_array().unwrap().len(), 3);
    // The rest of the first report needs no names.
    let (_, body) = take_back(three, 2);
    let (seen, _) = sent(db, id, true, body).await.unwrap();
    assert_eq!(
        seen["take_backs"][1]["serial_numbers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let (last, body) = report(2);
    sent(db, id, true, body).await.unwrap();

    fact.message_id = Uuid::new_v4();
    fact.revision = 3;
    fact.intent = Intent::Cancelled;
    sales_order::apply(db, shop.warehouse, &fact).await.unwrap();
    let error = sent(db, id, true, take_back(last, 2).1).await.unwrap_err();
    assert_eq!(refused(&error), "order_cancelled");
}

#[tokio::test]
#[ignore = "requires INVENTORY_RECEIPT_TEST_MONGO_URI replica set"]
async fn the_first_count_of_a_part_goes_to_the_orders_waiting_for_it() {
    use crate::stock_correction::{self, Rejected};
    let shop = shop().await;
    let db = &shop.db;
    let release = |label: &str| ArticleVersion {
        article_id: Uuid::new_v4(),
        version_id: Uuid::new_v4(),
        label: label.into(),
    };
    let count = |sku: &str, version_id, counted| stock_correction::Command {
        warehouse: shop.warehouse,
        actor: shop.scope.actor,
        correction_id: Uuid::new_v4(),
        request: stock_correction::Request {
            sku: sku.into(),
            version_id,
            product_revision: None,
            unit: "EA".into(),
            counted,
            expected: None,
            reason: "First count".into(),
        },
    };
    // Without and with the release, which need not be the first one.
    for (sku, label, named) in [
        ("PART-1", "v1.0", false),
        ("PART-2", "v1.0", true),
        ("PART-3", "v1.1", false),
        ("PART-4", "v1.1", true),
    ] {
        let version = release(label);
        let (first, _) = shop.order(sku, 2, Some(version.clone())).await;
        let (second, _) = shop.order(sku, 1, Some(version.clone())).await;
        let count = count(sku, named.then_some(version.version_id), 3);
        let (seen, seen_version) = stock_correction::preview(db, shop.warehouse, &count.request, 3)
            .await
            .unwrap();
        assert_eq!(seen_version, Some(version), "{sku}");
        let (booked, _) = stock_correction::correct(db, &count).await.unwrap();
        assert_eq!(booked.outcome, seen, "{sku}");
        let given: Vec<_> = (seen.changes.iter())
            .map(|change| (change.sales_order_id, change.quantity))
            .collect();
        assert_eq!(given, [(first, 2), (second, 1)], "{sku}");
        assert_eq!(seen.available, 0, "{sku}");
    }
    // Pieces counted before the order hold on to their first release, whoever comes later.
    let version = release("v1.0");
    stock_correction::correct(db, &count("PART-5", None, 2))
        .await
        .unwrap();
    let old = shop.order("PART-5", 1, None).await.0;
    let new = shop.order("PART-5", 3, Some(version)).await.0;
    let (more, _) = stock_correction::correct(db, &count("PART-5", None, 5))
        .await
        .unwrap();
    assert_eq!(more.outcome.changes.len(), 1);
    assert_eq!(
        (
            more.outcome.changes[0].sales_order_id,
            more.outcome.available
        ),
        (new, 1)
    );
    let (less, _) = stock_correction::correct(db, &count("PART-5", None, 0))
        .await
        .unwrap();
    let mut lost: Vec<_> = (less.outcome.changes.iter())
        .map(|change| (change.sales_order_id, change.quantity))
        .collect();
    lost.sort_by_key(|change| change.1);
    assert_eq!(lost, [(new, -3), (old, -1)]);
    // Nobody waits for that release, so nothing says which one it is.
    let error = stock_correction::correct(db, &count("PART-6", Some(Uuid::new_v4()), 1))
        .await
        .unwrap_err();
    assert_eq!(
        error.get_custom::<Rejected>(),
        Some(&Rejected::VersionRequired)
    );
}
