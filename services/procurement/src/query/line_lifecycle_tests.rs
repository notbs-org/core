use super::line_lifecycle_store::{
    Fact, IssuedLine, Source, State as LifecycleState, attest_fixture,
};
use super::{
    expected_supply_tests::request,
    receipt_source_tests::{ACTOR, AUDIENCE, ORG, PLAN, TENANT, auth, headers},
    *,
};
use crate::purchase_store::{BATCHES, tests::receipt_fixture};
use axum::http::Method;
use mongodb::{
    Client,
    bson::{DateTime, Document, doc},
};
use serde_json::json;

#[tokio::test]
#[ignore = "requires PROCUREMENT_LIFECYCLE_TEST_MONGO_URI for a dedicated disposable replica set"]
async fn mongo_lifecycle_read_binds_exact_issuance_without_attesting_balance() {
    let uri = env::var("PROCUREMENT_LIFECYCLE_TEST_MONGO_URI").expect("dedicated Mongo URI");
    let db = Client::with_uri_str(uri)
        .await
        .unwrap()
        .default_database()
        .expect("dedicated fixture database");
    let store = Store::new(db.clone());
    let terms = store.open_terms().await.unwrap();
    let api = Api {
        supplier_quote_review_key: None,
        order_purchases: crate::order_purchasing::store::Store::open(store.database())
            .await
            .unwrap(),
        inventory: crate::order_purchasing::owners::Inventory::none(),
        print_on_issue: false,
        letterheads: crate::letterhead::Letterheads::open(store.database())
            .await
            .unwrap(),
        manual_drafts: store.open_manual_drafts().await.unwrap(),
        supplier_quotes: crate::supplier_quotes::store::Store::open(store.database())
            .await
            .unwrap(),
        configured_supplier_quotes: crate::supplier_quotes::store::Store::open_configured(
            store.database(),
        )
        .await
        .unwrap(),
        approvals: store.open_approvals().await.unwrap(),
        store,
        terms: terms.clone(),
        budget_policy: None,
        auth: auth(ACTOR, AUDIENCE, &[READ_PURCHASE_PERMISSION]),
        operations: Arc::new(Semaphore::new(MAX_OPERATIONS)),
    };
    let router = Router::new()
        .nest(
            "/enabled",
            line_lifecycle_http::routes(true, &db)
                .merge(purchase_directory_http::routes())
                .with_state(api.clone()),
        )
        .nest(
            "/disabled",
            line_lifecycle_http::routes(false, &db).with_state(api.clone()),
        )
        .nest(
            "/denied",
            line_lifecycle_http::routes(true, &db).with_state(Api {
                auth: auth(ACTOR, AUDIENCE, &[READ_RECEIPT_SOURCE_PERMISSION]),
                ..api
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let (scope, plan, issued) = receipt_fixture();
    let batches = db.collection::<Document>(BATCHES);
    batches.insert_one(&issued).await.unwrap();
    let batch = terms.purchases().get(scope, plan).await.unwrap();
    let (sales_order, sales_line) = batch.source_sales_line().unwrap();
    let source = batch.receipt_source().unwrap();
    let endplate = source
        .lines
        .iter()
        .find(|line| line.sku == "NM-ENDPLATE")
        .unwrap();
    let other = source
        .lines
        .iter()
        .find(|line| line.purchase_order_id != endplate.purchase_order_id)
        .unwrap();
    let path = |prefix, plan, order, line| {
        format!(
            "/{prefix}/v1/procurement/proposals/by-plan/{plan}/purchase-orders/{order}/lines/{line}/lifecycle"
        )
    };
    let order = endplate.purchase_order_id;
    let line = endplate.purchase_line_id;
    let url = path("enabled", plan, order, line);
    let get = async |url: &str, headers| request(address, url, Method::GET, headers).await;
    let local = || headers(TENANT, ORG);

    let (status, mut evidence) = get(&url, local()).await;
    assert_eq!(status, StatusCode::OK);
    let observed = evidence
        .as_object_mut()
        .unwrap()
        .remove("issuance_observed_at")
        .unwrap();
    assert!(DateTime::parse_rfc3339_str(observed.as_str().unwrap()).unwrap() >= batch.issued_at());
    assert_eq!(
        evidence,
        json!({
            "tenant_id": TENANT, "organization_id": ORG, "plan_id": plan,
            "order_id": sales_order, "line_id": sales_line, "batch_id": batch.batch_id(),
            "purchase_order_id": order, "purchase_line_id": line, "sku": "NM-ENDPLATE",
            "revision": null, "unit": "EA", "ordered_pieces": "12",
            "issued_at": batch.issued_at().try_to_rfc3339_string().unwrap(),
            "lifecycle_status": "unavailable", "balance_status": "unavailable",
            "outstanding_pieces": null,
        })
    );
    assert_eq!(
        get(&url, HeaderMap::new()).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get(&path("denied", plan, order, line), local()).await.0,
        StatusCode::FORBIDDEN
    );
    for outside in [headers(PLAN, ORG), headers(TENANT, PLAN)] {
        assert_eq!(get(&url, outside).await.0, StatusCode::NOT_FOUND);
    }
    for missing in [
        path("disabled", plan, order, line),
        path("enabled", Uuid::new_v4(), order, line),
        path("enabled", plan, other.purchase_order_id, line),
        path("enabled", plan, order, other.purchase_line_id),
    ] {
        assert_eq!(get(&missing, local()).await.0, StatusCode::NOT_FOUND);
    }
    assert_eq!(
        get(&path("enabled", plan, order, Uuid::nil()), local())
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        request(address, &url, Method::POST, local()).await.0,
        StatusCode::METHOD_NOT_ALLOWED
    );

    let target = IssuedLine {
        scope,
        plan_id: plan,
        batch_id: batch.batch_id(),
        purchase_order_id: order,
        purchase_line_id: line,
        issued_at: batch.issued_at(),
    };
    let now = DateTime::now();
    let fact = Fact {
        schema_version: 1,
        revision: 1,
        state: LifecycleState::Closed,
        source: Source::SyntheticProcurementFixture,
        source_id: Uuid::new_v4(),
        recorded_at: now,
        valid_until: DateTime::from_millis(now.timestamp_millis() + 60_000),
    };
    let foreign_batch = IssuedLine {
        batch_id: Uuid::new_v4(),
        ..target
    };
    attest_fixture(&db, &foreign_batch, &fact).await.unwrap();
    let (status, response) = get(&url, local()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(response.get("lifecycle_attestation").is_none());

    attest_fixture(&db, &target, &fact).await.unwrap();
    attest_fixture(&db, &target, &fact).await.unwrap();
    let contradiction = Fact {
        state: LifecycleState::Cancelled,
        ..fact
    };
    assert!(matches!(
        attest_fixture(&db, &target, &contradiction).await,
        Err(IssueFailure::Conflict)
    ));
    let (status, response) = get(&url, local()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response["lifecycle_attestation"],
        json!({
            "state": "closed", "revision": 1, "source": "synthetic_procurement_fixture",
            "source_id": fact.source_id, "recorded_at": now.try_to_rfc3339_string().unwrap(),
            "valid_until": fact.valid_until.try_to_rfc3339_string().unwrap()
        })
    );
    assert_eq!(response["lifecycle_status"], "unavailable");
    assert_eq!(response["balance_status"], "unavailable");
    assert_eq!(response["outstanding_pieces"], serde_json::Value::Null);
    let (status, directory) = get(
        &format!("/enabled/v1/procurement/purchase-orders?purchase_order_id={order}"),
        local(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let entry = &directory["items"][0];
    assert_eq!(entry["state"], "issued");
    assert_eq!(entry["order"]["purchase_order_id"], json!(order));
    assert!(entry["purchase_order_number"].is_null());
    assert_eq!(entry["receipt_evidence"][0]["state"], "unknown");
    assert_eq!(get(&url, headers(PLAN, ORG)).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        get(&path("denied", plan, order, line), local()).await.0,
        StatusCode::FORBIDDEN
    );

    let stale_line = IssuedLine {
        purchase_order_id: other.purchase_order_id,
        purchase_line_id: other.purchase_line_id,
        ..target
    };
    let stale = Fact {
        source_id: Uuid::new_v4(),
        state: LifecycleState::Cancelled,
        recorded_at: batch.issued_at(),
        valid_until: DateTime::from_millis(batch.issued_at().timestamp_millis() + 1),
        ..fact
    };
    attest_fixture(&db, &stale_line, &stale).await.unwrap();
    let (status, response) = get(
        &path(
            "enabled",
            plan,
            other.purchase_order_id,
            other.purchase_line_id,
        ),
        local(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(response.get("lifecycle_attestation").is_none());
    assert_eq!(batches.find_one(doc! {}).await.unwrap().unwrap(), issued);

    batches
        .update_one(doc! {}, doc! { "$set": { "schemaVersion": 2 } })
        .await
        .unwrap();
    assert_eq!(get(&url, local()).await.0, StatusCode::SERVICE_UNAVAILABLE);
    server.abort();
}
