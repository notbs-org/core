use super::{
    receipt_source_tests::{ACTOR, AUDIENCE, ORG, PLAN, TENANT, auth, headers},
    *,
};
use crate::{
    purchase_store::{BATCHES, tests::receipt_fixture},
    supplier_confirmation::{Command, Target},
    supplier_confirmation_store::Save,
};
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request as HttpRequest, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use mongodb::{
    Client,
    bson::{DateTime, Document, doc},
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use tokio::{net::TcpStream, time::timeout};

pub(super) async fn request(
    address: SocketAddr,
    path: &str,
    method: Method,
    headers: HeaderMap,
) -> (StatusCode, Value) {
    let (status, body, _) = request_json(address, path, method, headers, None).await;
    (status, body)
}

pub(super) async fn request_json(
    address: SocketAddr,
    path: &str,
    method: Method,
    mut headers: HeaderMap,
    body: Option<&Value>,
) -> (StatusCode, Value, HeaderMap) {
    timeout(Duration::from_secs(8), async {
        let socket = TcpStream::connect(address).await.unwrap();
        let (mut client, connection) = http1::handshake(TokioIo::new(socket)).await.unwrap();
        tokio::spawn(connection);
        let body = body.map_or_else(Bytes::new, |value| {
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            Bytes::from(serde_json::to_vec(value).unwrap())
        });
        let mut request = HttpRequest::builder()
            .uri(path)
            .method(method)
            .body(Full::new(body))
            .unwrap();
        *request.headers_mut() = headers;
        let response = client.send_request(request).await.unwrap();
        let (response, body) = response.into_parts();
        let status = response.status;
        let bytes = body.collect().await.unwrap().to_bytes();
        let value = if matches!(status, StatusCode::OK | StatusCode::CREATED) {
            serde_json::from_slice(&bytes).unwrap()
        } else {
            assert!(bytes.is_empty());
            Value::Null
        };
        (status, value, response.headers)
    })
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires PROCUREMENT_RECEIPT_TEST_MONGO_URI for a dedicated disposable replica set"]
async fn mongo_serves_scoped_issuance_and_latest_delivery_without_an_open_balance() {
    let uri = env::var("PROCUREMENT_RECEIPT_TEST_MONGO_URI").expect("dedicated Mongo URI");
    let name = format!("procurement_supply_test_{}", Uuid::new_v4().simple());
    let db = Client::with_uri_str(uri).await.unwrap().database(&name);
    let store = Store::new(db.clone());
    let terms = store.open_terms().await.unwrap();
    let router = expected_supply_http::routes()
        .merge(supplier_confirmation_http::routes(None))
        .with_state(Api {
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
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let (scope, plan, issued) = receipt_fixture();
    let batches = db.collection::<Document>(BATCHES);
    let base = format!("/v1/procurement/proposals/by-plan/{plan}/purchase-orders/expected-supply");
    let url = format!("{base}?sku=NM-ENDPLATE");
    let get = async |path: &str, headers| request(address, path, Method::GET, headers).await;
    let local = || headers(TENANT, ORG);
    assert_eq!(get(&url, local()).await.0, StatusCode::NOT_FOUND);
    batches.insert_one(&issued).await.unwrap();

    assert_eq!(
        get(&url, HeaderMap::new()).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get(&url, headers(PLAN, PLAN)).await.0,
        StatusCode::FORBIDDEN
    );
    for outside in [headers(PLAN, ORG), headers(TENANT, PLAN)] {
        assert_eq!(get(&url, outside).await.0, StatusCode::NOT_FOUND);
    }
    for suffix in [
        "",
        "?sku=nm-endplate",
        "?sku=NM-ENDPLATE&sku=NM-ENDPLATE",
        "?sku=NM-ENDPLATE&warehouse_id=x",
    ] {
        assert_eq!(
            get(&format!("{base}{suffix}"), local()).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        request(address, &url, Method::POST, local()).await.0,
        StatusCode::METHOD_NOT_ALLOWED,
    );
    let (status, empty) = get(&format!("{base}?sku=OTHER"), local()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["lines"], json!([]));
    assert_eq!(empty["balance_status"], "unavailable");

    let batch = terms.purchases().get(scope, plan).await.unwrap();
    let source = batch
        .receipt_source()
        .unwrap()
        .lines
        .into_iter()
        .find(|line| line.sku == "NM-ENDPLATE")
        .unwrap();
    let target = Target {
        plan_id: plan,
        purchase_order_id: source.purchase_order_id,
        purchase_line_id: source.purchase_line_id,
    };
    let (status, mut initial) = get(&url, local()).await;
    assert_eq!(status, StatusCode::OK);
    let observed = |value: Value| DateTime::parse_rfc3339_str(value.as_str().unwrap()).unwrap();
    assert!(
        observed(
            initial
                .as_object_mut()
                .unwrap()
                .remove("observed_at")
                .unwrap()
        ) >= batch.issued_at()
    );
    assert_eq!(
        initial,
        json!({
            "plan_id": plan, "batch_id": batch.batch_id(), "sku": "NM-ENDPLATE",
            "issued_at": batch.issued_at().try_to_rfc3339_string().unwrap(),
            "balance_status": "unavailable", "outstanding_pieces": null, "lines": [{
                "sku": "NM-ENDPLATE", "revision": null, "unit": "EA", "ordered_pieces": "12",
                "purchase_order_id": target.purchase_order_id, "purchase_line_id": target.purchase_line_id,
                "delivery": {"status": "unknown"},
            }],
        })
    );

    let line = batch
        .issued_line(target.purchase_order_id, target.purchase_line_id)
        .unwrap()
        .unwrap();
    let supplier = line.supplier;
    let identity = nabs_identity::Scope {
        tenant: scope.tenant_id,
        organization: scope.organization_id,
        actor: ACTOR,
    };
    let record = async |revision, date| {
        let excerpt = format!(
            "Supplier: {}\nPurchase order: {}\nLine: {}\nQuantity: 12 EA\nDelivery date: {date}",
            supplier.code, target.purchase_order_id, target.purchase_line_id
        );
        let command: Command = serde_json::from_value(json!({
            "command_id": Uuid::new_v4(), "expected_revision": revision,
            "supplier_id": supplier.id, "supplier_code": supplier.code,
            "confirmed_pieces": "12", "confirmed_delivery_date": date, "source_excerpt": excerpt,
        }))
        .unwrap();
        command.validate(target).unwrap();
        let Save::Created(record) = terms
            .confirmations()
            .save(
                terms.guard(),
                identity,
                target,
                command,
                Instant::now() + SAVE_TIMEOUT,
            )
            .await
            .unwrap()
        else {
            panic!("each command has a fresh ID");
        };
        serde_json::to_value(record).unwrap()
    };
    let reliability = format!(
        "/v2/procurement/proposals/by-plan/{plan}/purchase-orders/{}/lines/{}/delivery-reliability",
        target.purchase_order_id, target.purchase_line_id
    );
    let (status, mut assessment) = get(&reliability, local()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(assessment["status"], "unknown");
    assert_eq!(assessment["requested_delivery"], Value::Null);
    assert_eq!(assessment["original_confirmation"], Value::Null);
    assert_eq!(assessment["latest_confirmation"], Value::Null);
    for outside in [headers(PLAN, ORG), headers(TENANT, PLAN)] {
        assert_eq!(get(&reliability, outside).await.0, StatusCode::NOT_FOUND);
    }

    let first = record(0, "2099-01-01").await;
    // The later revision wins even with a historical delivery date.
    let last = record(1, "2020-01-01").await;
    let (status, mut latest) = get(&url, local()).await;
    assert_eq!(status, StatusCode::OK);
    let read_at = observed(
        latest
            .as_object_mut()
            .unwrap()
            .remove("observed_at")
            .unwrap(),
    );
    let recorded_at = last["recorded_at"].clone();
    assert!((batch.issued_at()..=read_at).contains(&observed(recorded_at.clone())));
    initial["lines"][0]["delivery"] = json!({
        "status": "confirmed", "confirmed_delivery_date": "2020-01-01",
        "confirmation_revision": 2, "recorded_at": recorded_at,
    });
    assert_eq!(latest, initial);

    let commitment = |record: &Value| {
        json!({
            "revision": record["revision"],
            "confirmed_delivery_date": record["confirmed_delivery_date"],
            "recorded_at": record["recorded_at"],
            "command_id": record["command_id"],
            "actor_id": ACTOR,
        })
    };
    assessment["original_confirmation"] = commitment(&first);
    assessment["latest_confirmation"] = commitment(&last);
    assert_eq!(
        get(&reliability, local()).await,
        (StatusCode::OK, assessment)
    );

    // Keep the latest confirmation intact but invalidate the original source.
    // The reliability read must not silently rebase to the latest revision.
    db.collection::<Document>("supplier_confirmation_revisions")
        .update_one(
            doc! {"result.command_id": first["command_id"].as_str().unwrap()},
            doc! {"$set": {"result.confirmed_delivery_date": "2099-01-02"}},
        )
        .await
        .unwrap();
    assert_eq!(
        get(&reliability, local()).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(get(&url, local()).await.0, StatusCode::OK);

    batches
        .update_one(doc! {}, doc! { "$set": { "schemaVersion": 2 } })
        .await
        .unwrap();
    assert_eq!(get(&url, local()).await.0, StatusCode::SERVICE_UNAVAILABLE);
    server.abort();
    db.drop().await.unwrap();
}
