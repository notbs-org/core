use super::{
    BEARER, Gateway, ORGANIZATION, QUESTION, Setup, TENANT, default_owner, done, scripted, tool,
};
use axum::{body::Body, http::Request};
use http_body_util::BodyExt;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::net::TcpStream;
use uuid::Uuid;

async fn stream(gateway: &Gateway, tenant: Uuid) -> hyper::body::Incoming {
    let socket = TcpStream::connect(gateway.addr).await.unwrap();
    let (mut client, connection) = http1::handshake(TokioIo::new(socket)).await.unwrap();
    tokio::spawn(connection);
    let request = Request::post("/v1/workspace/goals")
        .header("host", "gateway")
        .header("authorization", BEARER)
        .header("x-nabs-tenant", tenant.to_string())
        .header("x-nabs-organization", ORGANIZATION.to_string())
        .header("content-type", "application/json")
        .header("accept", "text/event-stream, application/json")
        .body(Body::from(
            json!({"text": QUESTION, "mode":"assistant_v1", "allow_model":true}).to_string(),
        ))
        .unwrap();
    let response = client.send_request(request).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    response.into_body()
}

async fn events(body: hyper::body::Incoming) -> Vec<(String, Value)> {
    let bytes = body.collect().await.unwrap().to_bytes();
    std::str::from_utf8(&bytes)
        .unwrap()
        .trim()
        .split("\n\n")
        .map(|frame| {
            let (name, data) = frame.split_once('\n').unwrap();
            (
                name.trim_start_matches("event:").trim().to_owned(),
                serde_json::from_str(data.trim_start_matches("data:")).unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn only_permitted_tools_emit_closed_steps_before_the_normal_answer() {
    let owner = default_owner().await;
    let model = scripted(vec![
        tool("article_search", &json!({"query":"motor"})),
        done("Article NM2-AUT-00002 is Motor 24V."),
    ])
    .await;
    let gateway = Gateway::start(&Setup::new(), Some(&model), &owner).await;
    let denied = events(stream(&gateway, Uuid::new_v4()).await).await;
    assert_eq!(denied.len(), 1);
    assert_eq!(denied[0].0, "error");
    assert_eq!(denied[0].1["status"], 403);
    assert_eq!(model.count(), 0);
    let frames = events(stream(&gateway, TENANT).await).await;
    assert_eq!(frames.len(), 3);
    assert_eq!(
        frames[0],
        (
            "step".into(),
            json!({"id":"1","kind":"search_articles","state":"running"})
        )
    );
    assert_eq!(
        frames[1],
        (
            "step".into(),
            json!({"id":"1","kind":"search_articles","state":"done"})
        )
    );
    assert_eq!(frames[2].0, "result");
    assert_eq!(frames[2].1["answer"], "Article NM2-AUT-00002 is Motor 24V.");
    assert_eq!(frames[2].1["usage"]["tool_calls"], 1);
}

#[tokio::test]
async fn dropping_a_live_response_stops_the_next_read() {
    let owner = default_owner().await;
    let model = scripted(vec![
        tool("article_search", &json!({"query":"motor"})),
        tool("article_search", &json!({"query":"later"})).after(Duration::from_millis(250)),
    ])
    .await;
    let gateway = Gateway::start(&Setup::new(), Some(&model), &owner).await;
    let mut body = stream(&gateway, TENANT).await;
    let mut received = Vec::new();
    while !String::from_utf8_lossy(&received).contains("\"done\"") {
        received.extend_from_slice(&body.frame().await.unwrap().unwrap().into_data().unwrap());
    }
    drop(body);
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert_eq!(owner.count(), 1);
}
