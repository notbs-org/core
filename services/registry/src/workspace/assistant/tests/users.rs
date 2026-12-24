use super::{BEARER, ORGANIZATION, TENANT, auth};
use crate::{
    access::{MANAGE, ReviewedRoles},
    workspace::{Owners, Workspace, assistant, goal_routes},
};
use axum::{
    Extension, Json, Router,
    http::{HeaderMap, StatusCode},
    routing::get,
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::{net::TcpListener, sync::Semaphore};

async fn start(permissions: &[&str], writes: Arc<AtomicUsize>) -> super::Gateway {
    let auth = auth(permissions);
    let create = writes.clone();
    let access = Router::new()
        .route("/v1/admin/roles", get(|| async {Json(json!({"roles":[
            {"id":"purchasing","name":"Purchasing"},{"id":"warehouse","name":"Warehouse"},
            {"id":"one","name":"Office"},{"id":"two","name":"Office"}
        ]}))}))
        .route("/v1/admin/users", get(|| async {Json(json!({"users":[
            {"id":TENANT,"username":"lee","first_name":"Lee","last_name":"Test","email":"lee@example.test","enabled":true,"roles":["warehouse"]},
            {"id":ORGANIZATION,"username":"lee2","first_name":"Lee","last_name":"Test","email":"lee2@example.test","enabled":true,"roles":[]}
        ]}))}).post(move |headers:HeaderMap, Json(body):Json<Value>| async move {
            assert_eq!(headers["authorization"], BEARER);
            assert_eq!(headers["x-nabs-organization"], ORGANIZATION.to_string());
            assert_eq!(body, json!({"first_name":"Pat","last_name":"Test","email":"pat@example.test","roles":["purchasing","warehouse"]}));
            create.fetch_add(1,Ordering::SeqCst);
            (StatusCode::CREATED,Json(json!({"invitation":{"token":"synthetic-once"},"user":{"id":TENANT}})))
        }))
        .route("/v1/admin/users/{id}/roles", axum::routing::put(move |Extension(before):Extension<ReviewedRoles>, Json(body):Json<Value>| async move {
            assert!(before.0.contains("warehouse"));
            assert_eq!(body["roles"],json!(["purchasing","warehouse"]));
            writes.fetch_add(1,Ordering::SeqCst);
            Json(body)
        }));
    let addr = ([127, 0, 0, 1], 1).into();
    let router = goal_routes(Arc::new(Workspace {
        access: Some(access),
        local: assistant::Local::new(auth.clone(), None, None),
        auth,
        owners: Owners::new(addr, addr, None, None, None, None).unwrap(),
        model: None,
        article_retrieval_fixture: None,
        requests: Semaphore::new(4),
        reads: Semaphore::new(4),
        proposals: Default::default(),
        memory: Default::default(),
        notes: Default::default(),
        tasks: Default::default(),
    }));
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    super::Gateway {
        addr,
        server: Some(server),
    }
}

#[tokio::test]
async fn accounts_need_management_rights_an_exact_match_and_confirmation() {
    let writes = Arc::new(AtomicUsize::new(0));
    let add = "Add Pat Test (pat@example.test) as a buyer and warehouse";
    let reader = start(&["master-data.article.read"], writes.clone()).await;
    assert_eq!(reader.ask(add).await.0, 403);
    let gateway = start(&[MANAGE], writes.clone()).await;
    for (text, hint) in [
        ("Add Pat Test as buyer", "email"),
        ("Add Pat Test (pat@example.test) as Office", "roles"),
        ("Grant buyer to Lee Test", "account"),
        ("Grant missing to lee@example.test", "roles"),
        ("Add Lee Test (lee@example.test) as buyer", "already exists"),
    ] {
        let (status, result) = gateway.ask(text).await;
        assert_eq!(status, 200, "{result}");
        assert!(result["answer"].as_str().unwrap().contains(hint));
        assert!(result.get("proposal").is_none());
    }
    let (_, replace) = gateway.ask("Set roles for lee@example.test to buyer").await;
    assert_eq!(
        replace["proposal"]["request"]["body"]["roles"],
        json!(["purchasing"])
    );
    let (_, grant) = gateway.ask("Grant buyer to lee@example.test").await;
    let (_, new) = gateway.ask(add).await;
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert_eq!(grant["proposal"]["request"]["method"], "PUT");
    assert_eq!(new["proposal"]["request"]["method"], "POST");
    assert!(!new.to_string().contains("password"));
    let tenant = TENANT.to_string();
    let org = ORGANIZATION.to_string();
    let headers = [
        ("authorization", BEARER),
        ("x-nabs-tenant", &tenant),
        ("x-nabs-organization", &org),
    ];
    for (goal, status) in [(&new, 201), (&grant, 200)] {
        let path = goal["proposal"]["confirm"].as_str().unwrap();
        let confirm = || super::support::exchange(gateway.addr, "POST", path, &headers, None);
        let (code, answer) = confirm().await;
        assert_eq!(code, status, "{answer}");
        if status == 201 {
            assert_eq!(
                answer["result"]["body"]["invitation"]["token"],
                "synthetic-once"
            );
        }
        let (_, again) = confirm().await;
        assert_eq!(again["replayed"], true);
        assert!(!again.to_string().contains("synthetic-once"));
    }
    assert_eq!(writes.load(Ordering::SeqCst), 2);
}
