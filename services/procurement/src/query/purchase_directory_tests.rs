use super::{
    expected_supply_tests::{request, request_json},
    receipt_source_tests::{ACTOR, AUDIENCE, ORG, PLAN, TENANT, auth, headers},
    *,
};
use crate::{
    drafts::{DRAFTS, scoped_key},
    purchase_batch::tests::{ISSUER, approval_fixture_for_plan},
    purchase_store::{BATCHES, SEQUENCES, tests::receipt_fixture},
};
use axum::http::Method;
use mongodb::{
    Client, Database,
    bson::{self, Document, doc},
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, net::SocketAddr};
use tokio::{
    io::AsyncWriteExt,
    net::TcpStream,
    time::{sleep, timeout},
};

const DIRECTORY: &str = "/v1/procurement/purchase-orders";
const GRANTS: &[&str] = &[READ_PURCHASE_PERMISSION, ISSUE_PURCHASE_PERMISSION];

async fn approved_plan(db: &Database) -> (String, Value, Policy) {
    let plan = Uuid::new_v4();
    let (scope, draft, terms, policy, intent, approvals) = approval_fixture_for_plan(plan);
    let mut document = doc! {"_id": scoped_key(scope, "planId", plan)};
    document.extend(bson::to_document(&draft).unwrap());
    db.collection::<Document>(DRAFTS)
        .insert_one(document)
        .await
        .unwrap();

    let fields = terms_store::scoped_plan(scope, plan);
    let mut revision = fields.clone();
    revision.extend(bson::to_document(&terms).unwrap());
    db.collection::<Document>("purchase_terms_revisions")
        .insert_one(revision)
        .await
        .unwrap();
    let decisions = approvals.iter().map(|approval| {
        let mut document = fields.clone();
        document.extend(bson::to_document(approval).unwrap());
        document
    });
    db.collection::<Document>("purchase_budget_approval_decisions")
        .insert_many(decisions)
        .await
        .unwrap();
    (
        format!("/v1/procurement/proposals/by-plan/{plan}/purchase-orders"),
        json!(intent),
        policy,
    )
}

fn routes() -> Router<Api> {
    purchase_directory_http::routes().route(
        "/v1/procurement/proposals/by-plan/{plan_id}/purchase-orders",
        get(get_purchase_batch).post(issue_purchase_batch),
    )
}

async fn start(
    db: &Database,
    budget_policy: Option<Policy>,
) -> (SocketAddr, tokio::task::JoinHandle<io::Result<()>>) {
    let store = Store::new(db.clone());
    let api = Api {
        supplier_quote_review_key: None,
        order_purchases: crate::order_purchasing::store::Store::open(store.database())
            .await
            .unwrap(),
        inventory: crate::order_purchasing::owners::Inventory::none(),
        print_on_issue: false,
        assembly_lead_time_days: 2,
        letterheads: crate::letterhead::Letterheads::open(store.database())
            .await
            .unwrap(),
        manual_drafts: store.open_manual_drafts().await.unwrap(),
        supplier_quotes: crate::supplier_quotes::store::Store::open(db)
            .await
            .unwrap(),
        configured_supplier_quotes: crate::supplier_quotes::store::Store::open_configured(db)
            .await
            .unwrap(),
        terms: store.open_terms().await.unwrap(),
        approvals: store.open_approvals().await.unwrap(),
        store,
        budget_policy: budget_policy.map(Arc::new),
        auth: auth(ISSUER, AUDIENCE, GRANTS),
        operations: Arc::new(Semaphore::new(MAX_OPERATIONS)),
    };
    let with_actor = |actor, permissions| Api {
        auth: auth(actor, AUDIENCE, permissions),
        ..api.clone()
    };
    let router = routes()
        .nest(
            "/read-only",
            routes().with_state(with_actor(ACTOR, &[READ_PURCHASE_PERMISSION])),
        )
        .nest(
            "/other-issuer",
            routes().with_state(with_actor(ACTOR, GRANTS)),
        )
        .nest(
            "/denied",
            routes().with_state(with_actor(ACTOR, &[READ_RECEIPT_SOURCE_PERMISSION])),
        )
        .nest(
            "/receiver",
            Router::new()
                .route(
                    "/v1/procurement/proposals/by-plan/{plan_id}/purchase-orders/receipt-source",
                    get(get_receipt_source),
                )
                .with_state(with_actor(ACTOR, &[READ_RECEIPT_SOURCE_PERMISSION])),
        )
        .with_state(api);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    (address, server)
}

async fn post(
    address: SocketAddr,
    path: &str,
    body: &Value,
) -> (StatusCode, Value, Option<String>) {
    let (status, body, headers) = request_json(
        address,
        path,
        Method::POST,
        headers(TENANT, ORG),
        Some(body),
    )
    .await;
    let numbers = headers
        .get(PURCHASE_ORDER_NUMBERS_HEADER)
        .map(|value| value.to_str().unwrap().to_owned());
    (status, body, numbers)
}

async fn get_local(address: SocketAddr, path: &str) -> Value {
    let (status, body) = request(address, path, Method::GET, headers(TENANT, ORG)).await;
    assert_eq!(status, StatusCode::OK, "{path}");
    body
}

async fn send_issue_without_reading_reply(
    address: SocketAddr,
    path: &str,
    intent: &Value,
) -> TcpStream {
    let body = intent.to_string();
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len(),
    );
    for (name, value) in &headers(TENANT, ORG) {
        request.push_str(&format!("{name}: {}\r\n", value.to_str().unwrap()));
    }
    request.push_str("\r\n");
    request.push_str(&body);
    let mut socket = TcpStream::connect(address).await.unwrap();
    socket.write_all(request.as_bytes()).await.unwrap();
    socket
}

#[tokio::test]
#[ignore = "requires PROCUREMENT_LIFECYCLE_TEST_MONGO_URI for a dedicated disposable replica set"]
async fn mongo_numbers_and_lists_issued_orders_over_http() {
    let uri = env::var("PROCUREMENT_LIFECYCLE_TEST_MONGO_URI").expect("dedicated Mongo URI");
    let db = Client::with_uri_str(uri)
        .await
        .unwrap()
        .default_database()
        .expect("dedicated fixture database");
    let (_, legacy_plan, legacy) = receipt_fixture();
    let batches = db.collection::<Document>(BATCHES);
    batches.insert_one(&legacy).await.unwrap();
    let (first_path, first_intent, policy) = approved_plan(&db).await;
    let (second_path, second_intent, _) = approved_plan(&db).await;
    let (collision_path, collision_intent, _) = approved_plan(&db).await;
    let (address, server) = start(&db, Some(policy)).await;

    assert_eq!(
        request(address, DIRECTORY, Method::GET, HeaderMap::new())
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(
            address,
            &format!("/denied{DIRECTORY}"),
            Method::GET,
            headers(TENANT, ORG)
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    for outside in [headers(PLAN, ORG), headers(TENANT, PLAN)] {
        assert_eq!(
            request(address, DIRECTORY, Method::GET, outside).await,
            (StatusCode::OK, json!({"items": [], "next_cursor": null}))
        );
    }
    for invalid in [
        "limit=0",
        "limit=26",
        "state=closed",
        "after=bad",
        "supplier_id=bad",
        "sku=lower-case",
        "sku=A&sku=B",
        "purchase_order_number=PO-1",
        "tenant_id=somewhere",
    ] {
        let path = format!("{DIRECTORY}?{invalid}");
        assert_eq!(
            request(address, &path, Method::GET, headers(TENANT, ORG))
                .await
                .0,
            StatusCode::BAD_REQUEST,
            "{path}"
        );
    }
    let initial = get_local(address, DIRECTORY).await;
    let old = initial["items"].as_array().unwrap();
    assert_eq!(old.len(), 2);
    for order in old {
        assert_eq!(order["plan_id"], json!(legacy_plan));
        assert!(order["purchase_order_number"].is_null());
        // No supplier confirmation yet: awaited, and due on the expected date.
        assert!(order["confirmed_date"].is_null() && order["overdue"].is_boolean());
        for line in order["receipt_evidence"].as_array().unwrap() {
            assert_eq!(line["state"], "unknown");
            assert!(line["received_pieces"].is_null());
        }
    }
    assert_eq!(
        post(address, &format!("/read-only{first_path}"), &first_intent)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (first, replay, second) = tokio::join!(
        post(address, &first_path, &first_intent),
        post(address, &first_path, &first_intent),
        post(address, &second_path, &second_intent),
    );
    assert!(matches!(
        (first.0, replay.0),
        (StatusCode::CREATED, StatusCode::OK) | (StatusCode::OK, StatusCode::CREATED)
    ));
    assert_eq!(first.1, replay.1);
    assert_eq!(first.2, replay.2);
    assert_eq!(second.0, StatusCode::CREATED);
    assert_eq!(
        post(
            address,
            &format!("/other-issuer{first_path}"),
            &first_intent
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    let all = get_local(address, DIRECTORY).await;
    let items = all["items"].as_array().unwrap();
    assert_eq!(items.len(), 6);
    let numbers: BTreeSet<_> = items
        .iter()
        .filter_map(|row| row["purchase_order_number"].as_str())
        .collect();
    assert_eq!(
        numbers,
        BTreeSet::from(["PO-00000001", "PO-00000002", "PO-00000003", "PO-00000004"])
    );
    for outside in [headers(PLAN, ORG), headers(TENANT, PLAN)] {
        assert_eq!(
            request(
                address,
                &format!("{DIRECTORY}?purchase_order_number=PO-00000001"),
                Method::GET,
                outside
            )
            .await,
            (StatusCode::OK, json!({"items": [], "next_cursor": null}))
        );
    }
    let mut cursor = None;
    for expected in items {
        let mut path = format!("{DIRECTORY}?state=issued&limit=1");
        if let Some(after) = cursor {
            path.push_str(&format!("&after={after}"));
        }
        let page = get_local(address, &path).await;
        assert_eq!(page["items"], json!([expected]));
        cursor = page["next_cursor"].as_str().map(str::to_owned);
    }
    assert!(cursor.is_none());

    let found = get_local(
        address,
        &format!("{DIRECTORY}?purchase_order_number=PO-00000001"),
    )
    .await;
    let found = &found["items"][0];
    let supplier = &found["order"]["supplier"];
    let line = &found["order"]["lines"][0];
    assert_eq!(found["currency"], "EUR");
    assert!(line["unit_price"].is_string());
    let filtered = format!(
        "{DIRECTORY}?purchase_order_number=PO-00000001&supplier_id={}&supplier_code={}&sku={}",
        supplier["id"].as_str().unwrap(),
        supplier["code"].as_str().unwrap(),
        line["sku"].as_str().unwrap(),
    );
    assert_eq!(get_local(address, &filtered).await["items"], json!([found]));
    let other_sku = items
        .iter()
        .find(|row| row["plan_id"] == found["plan_id"] && row["order"]["supplier"] != *supplier)
        .unwrap()["order"]["lines"][0]["sku"]
        .as_str()
        .unwrap();
    let mismatch = format!("{DIRECTORY}?purchase_order_number=PO-00000001&sku={other_sku}");
    assert_eq!(get_local(address, &mismatch).await["items"], json!([]));
    let supplier_only = format!(
        "{DIRECTORY}?supplier_code={}",
        supplier["code"].as_str().unwrap()
    );
    assert_eq!(
        get_local(address, &supplier_only).await["items"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    let source = get_local(address, &format!("/receiver{first_path}/receipt-source")).await;
    let issued_orders = first.1["purchase_orders"].as_array().unwrap();
    let header = issued_orders
        .iter()
        .map(|order| {
            items.iter().find(|row| row["order"] == *order).unwrap()["purchase_order_number"]
                .as_str()
                .unwrap()
        })
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(first.2.as_deref(), Some(header.as_str()));
    for issued in issued_orders {
        assert!(issued.get("purchase_order_number").is_none());
        for line in issued["lines"].as_array().unwrap() {
            assert!(source["lines"].as_array().unwrap().contains(&json!({
                "purchase_order_id": issued["purchase_order_id"],
                "purchase_line_id": line["purchase_line_id"], "sku": line["sku"],
                "revision": line["revision"], "unit": line["unit"], "ordered_pieces": line["pieces"],
            })));
        }
    }

    let counters = db.collection::<Document>(SEQUENCES);
    let sequence = doc! {"_id": {"tenantId": TENANT, "organizationId": ORG}};
    let counter = async || {
        counters
            .find_one(sequence.clone())
            .await
            .unwrap()
            .unwrap()
            .get_i64("last")
            .unwrap()
    };
    assert_eq!(counter().await, 4);
    counters
        .update_one(sequence.clone(), doc! {"$set": {"last": 0_i64}})
        .await
        .unwrap();
    assert_eq!(
        post(address, &collision_path, &collision_intent).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(counter().await, 0);
    assert_eq!(get_local(address, DIRECTORY).await, all);
    assert_eq!(
        request(address, &collision_path, Method::GET, headers(TENANT, ORG))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    counters
        .update_one(sequence.clone(), doc! {"$set": {"last": 4_i64}})
        .await
        .unwrap();

    // Send the repaired command, confirm persistence independently, then drop
    // the issuing connection without reading any response.
    let unread =
        send_issue_without_reading_reply(address, &collision_path, &collision_intent).await;
    let original = timeout(Duration::from_secs(8), async {
        loop {
            let (status, batch) =
                request(address, &collision_path, Method::GET, headers(TENANT, ORG)).await;
            if status == StatusCode::OK {
                break batch;
            }
            assert_eq!(status, StatusCode::NOT_FOUND);
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    drop(unread);
    let with_repaired_issue = get_local(address, DIRECTORY).await;
    assert_eq!(counter().await, 6);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    let (reopened, server) = start(&db, None).await;
    assert_eq!(
        post(reopened, &collision_path, &collision_intent).await,
        (
            StatusCode::OK,
            original,
            Some("PO-00000005,PO-00000006".into())
        )
    );
    let old_path = format!("/v1/procurement/proposals/by-plan/{legacy_plan}/purchase-orders");
    let old_intent = legacy
        .get_document("batch")
        .unwrap()
        .get_document("origin")
        .unwrap()
        .get_document("intent")
        .unwrap();
    assert_eq!(
        post(
            reopened,
            &old_path,
            &serde_json::to_value(old_intent).unwrap()
        )
        .await,
        (StatusCode::OK, get_local(reopened, &old_path).await, None)
    );
    assert_eq!(get_local(reopened, DIRECTORY).await, with_repaired_issue);
    assert_eq!(counter().await, 6);
    assert_eq!(batches.count_documents(doc! {}).await.unwrap(), 4);
    assert_eq!(
        batches
            .find_one(doc! {"_id": legacy.get_document("_id").unwrap()})
            .await
            .unwrap(),
        Some(legacy)
    );
    server.abort();
}
