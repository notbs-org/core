use std::{future::pending, io::ErrorKind, net::Ipv4Addr};

use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::oneshot,
    time::Instant,
};

use super::*;
use crate::v1::{
    ChatMessage, ChatRole, FallbackReason, ModelAdapter, ModelError, ModelOutcome, ModelOutput,
};

const TOKEN: &str = "synthetic-bearer-fixture";
const INPUT_BOUND: NonZeroU32 = NonZeroU32::new(32).unwrap();
const BUDGET: CallBudget = CallBudget {
    max_input_bytes: 128,
    max_output_bytes: 128,
    max_input_tokens: 32,
    max_output_tokens: 16,
};
const GENERATE: ModelRequest<'_> = ModelRequest::Generate {
    prompt: "Synthetic question?",
};
const COMPLETE: &str = r#"{"choices":[{"message":{"role":"assistant","content":"Synthetic answer."},"finish_reason":"stop"}]}"#;

fn provider(
    endpoint: SocketAddr,
    token: Option<&str>,
) -> Result<OpenAiProvider, OpenAiConfigError> {
    OpenAiProvider::new(
        endpoint,
        "fixture".into(),
        "fixture-model".into(),
        INPUT_BOUND,
        token,
    )
}

async fn setup(token: Option<&str>) -> (TcpListener, ModelAdapter<OpenAiProvider>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let provider = provider(listener.local_addr().unwrap(), token).unwrap();
    (listener, ModelAdapter::Enabled(provider))
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

async fn read_request(socket: &mut TcpStream) -> (String, Value) {
    let mut reader = BufReader::new(socket);
    let mut headers = String::new();
    loop {
        let mut line = String::new();
        assert_ne!(
            reader.read_line(&mut line).await.unwrap(),
            0,
            "missing headers"
        );
        if line == "\r\n" {
            break;
        }
        headers.push_str(&line);
    }
    let length: usize = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap()
        .parse()
        .unwrap();
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();
    (headers, serde_json::from_slice(&body).unwrap())
}

async fn call_with_response(
    status: &str,
    headers: &str,
    body: &str,
    budget: CallBudget,
) -> (Result<ModelOutcome, ModelError>, String, Value) {
    let (listener, adapter) = setup(Some(TOKEN)).await;
    timeout(Duration::from_secs(6), async {
        let (result, (request_headers, request_body)) = tokio::join!(
            adapter.execute(GENERATE, budget, deadline(), pending()),
            async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_request(&mut socket).await;
                let reply = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{headers}\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
                request
            }
        );
        (result, request_headers, request_body)
    })
    .await
    .expect("mock exchange hung")
}

#[test]
fn rejects_non_loopback_and_redacts_invalid_credentials() {
    for endpoint in ["192.0.2.1:8080", "0.0.0.0:8080", "[::]:8080", "127.0.0.1:0"] {
        assert!(matches!(
            provider(endpoint.parse().unwrap(), Some(TOKEN)),
            Err(OpenAiConfigError::InvalidEndpoint)
        ));
    }
    let endpoint = "[::1]:8080".parse().unwrap();
    assert!(provider(endpoint, None).is_ok());
    let invalid = format!("{TOKEN}\r\n");
    let Err(error) = provider(endpoint, Some(&invalid)) else {
        panic!("credential should have been rejected");
    };
    assert_eq!(error, OpenAiConfigError::InvalidCredential);
    assert!(!format!("{error:?}").contains(TOKEN));
    let authorization = bearer_header(TOKEN).unwrap();
    assert!(authorization.is_sensitive());
    assert!(!format!("{authorization:?}").contains(TOKEN));
}

#[tokio::test]
async fn sends_one_fixed_text_operation_and_normalizes_known_or_unknown_usage() {
    let mut known: Value = serde_json::from_str(COMPLETE).unwrap();
    known["usage"] = json!({"prompt_tokens": 6, "completion_tokens": 4});
    let mut null = known.clone();
    null["usage"] = Value::Null;
    for (response, expected) in [
        (
            known.to_string(),
            Some(TokenUsage {
                input_tokens: 6,
                output_tokens: 4,
            }),
        ),
        (null.to_string(), None),
        (COMPLETE.into(), None),
    ] {
        let (result, headers, body) = call_with_response("200 OK", "", &response, BUDGET).await;
        assert!(headers.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        assert!(headers.contains(&format!("authorization: Bearer {TOKEN}\r\n")));
        assert_eq!(
            body,
            json!({
                "model": "fixture-model",
                "stream": false,
                "messages": [{"role": "user", "content": "Synthetic question?"}],
                "max_completion_tokens": 16
            })
        );
        let Ok(ModelOutcome::Model(response)) = result else {
            panic!("expected successful generation")
        };
        assert_eq!(response.usage, expected);
        assert!(
            matches!(response.output, ModelOutput::Generation(text) if text == "Synthetic answer.")
        );
    }
}

#[tokio::test]
async fn rejects_unsupported_operations_and_unenforceable_budgets_without_connecting() {
    let (listener, adapter) = setup(None).await;
    for request in [
        ModelRequest::Propose {
            prompt: "fixture",
            operation: "fixture.review",
        },
        ModelRequest::Embed { text: "fixture" },
    ] {
        assert!(matches!(
            adapter
                .execute(request, BUDGET, deadline(), pending())
                .await,
            Err(ModelError::UnsupportedCapability)
        ));
    }
    for budget in [
        CallBudget {
            max_input_tokens: 31,
            ..BUDGET
        },
        CallBudget {
            max_output_tokens: 0,
            ..BUDGET
        },
        CallBudget {
            max_input_bytes: 1,
            ..BUDGET
        },
    ] {
        assert!(matches!(
            adapter
                .execute(GENERATE, budget, deadline(), pending())
                .await,
            Err(ModelError::BudgetExceeded)
        ));
    }
    // The logical prompt fits, but JSON escaping would exceed the wire cap.
    let escaped_prompt = "\0".repeat(MAX_REQUEST_BYTES / 4);
    assert!(matches!(
        adapter
            .execute(
                ModelRequest::Generate {
                    prompt: &escaped_prompt
                },
                CallBudget {
                    max_input_bytes: MAX_REQUEST_BYTES,
                    ..BUDGET
                },
                deadline(),
                pending(),
            )
            .await,
        Err(ModelError::BudgetExceeded)
    ));
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn accepts_empty_tool_call_lists_sent_by_compatible_servers() {
    for field in ["tool_calls", "function_call"] {
        let mut body: Value = serde_json::from_str(COMPLETE).unwrap();
        body["choices"][0]["message"][field] = if field == "tool_calls" {
            json!([])
        } else {
            Value::Null
        };
        let (result, ..) = call_with_response("200 OK", "", &body.to_string(), BUDGET).await;
        assert!(matches!(result, Ok(ModelOutcome::Model(_))), "{field}");
    }
}

#[tokio::test]
async fn rejects_wrong_shape_tool_calls_and_incomplete_usage() {
    for body in [
        "invalid JSON",
        "[]",
        r#"{"choices":[]}"#,
        r#"{"choices":[["stop",{"role":"assistant","content":"answer"}]]}"#,
        r#"{"choices":[{"message":{"role":"assistant","content":{}},"finish_reason":"stop"}]}"#,
        r#"{"choices":[{"message":{"role":"user","content":"answer"},"finish_reason":"stop"}]}"#,
        r#"{"choices":[{"message":{"role":"assistant","content":"answer","tool_calls":[{}]},"finish_reason":"tool_calls"}]}"#,
        r#"{"choices":[{"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":6}}"#,
    ] {
        let (result, ..) = call_with_response("200 OK", "", body, BUDGET).await;
        assert!(matches!(result, Err(ModelError::MalformedResult)), "{body}");
    }
}

#[tokio::test]
async fn rejects_refusal_truncation_and_reported_budget_violations() {
    for (body, expected) in [
        (
            r#"{"choices":[{"message":{"role":"assistant","content":null,"refusal":"fixture refusal"},"finish_reason":"stop"}]}"#,
            ModelError::Refused,
        ),
        (
            r#"{"choices":[{"message":{"role":"assistant","content":null},"finish_reason":"content_filter"}]}"#,
            ModelError::Refused,
        ),
        (
            r#"{"choices":[{"message":{"role":"assistant","content":"partial"},"finish_reason":"length"}]}"#,
            ModelError::BudgetExceeded,
        ),
        (
            r#"{"choices":[{"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":33,"completion_tokens":4}}"#,
            ModelError::BudgetExceeded,
        ),
        (
            r#"{"choices":[{"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":6,"completion_tokens":17}}"#,
            ModelError::BudgetExceeded,
        ),
    ] {
        let (result, ..) = call_with_response("200 OK", "", body, BUDGET).await;
        assert!(matches!(result, Err(error) if error == expected), "{body}");
    }
    let budget = CallBudget {
        max_output_bytes: 1,
        ..BUDGET
    };
    let (result, ..) = call_with_response("200 OK", "", COMPLETE, budget).await;
    assert!(matches!(result, Err(ModelError::BudgetExceeded)));
}

#[tokio::test]
async fn caps_chunked_wire_response_without_trusting_content_length() {
    let (listener, adapter) = setup(None).await;
    timeout(Duration::from_secs(6), async {
        let (result, ()) = tokio::join!(
            adapter.execute(GENERATE, BUDGET, deadline(), pending()),
            async {
                let (mut socket, _) = listener.accept().await.unwrap();
                read_request(&mut socket).await;
                let chunk = " ".repeat(MAX_RESPONSE_BYTES + 1);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{chunk}\r\n0\r\n\r\n",
                    chunk.len()
                );
                // The client may close while the mock is still writing.
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        );
        assert!(matches!(result, Err(ModelError::BudgetExceeded)));
    }).await.expect("mock exchange hung");
}

#[tokio::test]
async fn does_not_follow_redirects_or_return_provider_credentials_and_errors() {
    let redirect = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let headers = format!(
        "location: http://{}/other\r\n",
        redirect.local_addr().unwrap()
    );
    let (result, ..) = call_with_response("307 Temporary Redirect", &headers, TOKEN, BUDGET).await;
    assert!(matches!(result, Err(ModelError::MalformedResult)));
    assert!(
        timeout(Duration::from_millis(50), redirect.accept())
            .await
            .is_err()
    );

    let (result, ..) = call_with_response("200 OK", "", TOKEN, BUDGET).await;
    let Err(error) = result else {
        panic!("expected redacted parse error")
    };
    assert_eq!(error, ModelError::MalformedResult);
    assert!(!format!("{error:?}").contains(TOKEN));
    let (result, ..) = call_with_response("401 Unauthorized", "", TOKEN, BUDGET).await;
    assert!(matches!(
        result,
        Ok(ModelOutcome::DeterministicFallback(
            FallbackReason::Unavailable
        ))
    ));
}

#[tokio::test]
async fn an_overloaded_or_late_endpoint_is_asked_again() {
    for refused in ["429 Too Many Requests", "504 Gateway Timeout"] {
        let (listener, adapter) = setup(None).await;
        let (result, ()) = tokio::join!(
            adapter.execute(GENERATE, BUDGET, deadline(), pending()),
            async {
                for (status, body) in [(refused, "{}"), ("200 OK", COMPLETE)] {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    read_request(&mut socket).await;
                    let length = body.len();
                    let reply =
                        format!("HTTP/1.1 {status}\r\ncontent-length: {length}\r\n\r\n{body}");
                    socket.write_all(reply.as_bytes()).await.unwrap();
                }
            }
        );
        assert!(matches!(result, Ok(ModelOutcome::Model(_))), "{refused}");
    }
}

#[tokio::test]
async fn deadline_and_cancellation_close_in_flight_socket() {
    for cancel in [true, false] {
        let (listener, adapter) = setup(None).await;
        let (body_started, cancelled) = oneshot::channel();
        let deadline = Instant::now() + Duration::from_secs(if cancel { 5 } else { 1 });
        timeout(Duration::from_secs(6), async {
            let (result, ()) = tokio::join!(
                adapter.execute(GENERATE, BUDGET, deadline, async {
                    if cancel {
                        cancelled.await.unwrap();
                    } else {
                        pending::<()>().await;
                    }
                }),
                async {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    read_request(&mut socket).await;
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 500\r\n\r\n{")
                        .await
                        .unwrap();
                    if cancel {
                        body_started.send(()).unwrap();
                    }
                    match socket.read(&mut [0]).await {
                        Ok(0) => {}
                        Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
                        other => panic!("expected socket to close, got {other:?}"),
                    }
                }
            );
            if cancel {
                assert!(matches!(result, Err(ModelError::Cancelled)));
            } else {
                assert!(matches!(
                    result,
                    Ok(ModelOutcome::DeterministicFallback(
                        FallbackReason::TimedOut
                    ))
                ));
            }
        })
        .await
        .expect("mock exchange hung");
    }
}

async fn exchange_with(
    provider: impl FnOnce(SocketAddr) -> OpenAiProvider,
    request: ModelRequest<'_>,
    body: &str,
) -> (Result<ModelOutcome, ModelError>, Value) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let adapter = ModelAdapter::Enabled(provider(listener.local_addr().unwrap()));
    timeout(Duration::from_secs(6), async {
        let (result, (_, sent)) = tokio::join!(
            adapter.execute(request, BUDGET, deadline(), pending()),
            async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_request(&mut socket).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
                request
            }
        );
        (result, sent)
    })
    .await
    .expect("mock exchange hung")
}

#[tokio::test]
async fn chat_sends_separate_system_and_user_roles_and_optional_json_mode() {
    for json_mode in [false, true] {
        let (result, sent) = exchange_with(
            |endpoint| {
                let provider = provider(endpoint, None).unwrap();
                if json_mode {
                    provider.with_json_mode()
                } else {
                    provider
                }
            },
            ModelRequest::Chat {
                system: "Follow the schema.",
                user: "Untrusted question?",
            },
            COMPLETE,
        )
        .await;
        assert!(matches!(result, Ok(ModelOutcome::Model(_))));
        assert_eq!(
            sent["messages"],
            json!([
                {"role": "system", "content": "Follow the schema."},
                {"role": "user", "content": "Untrusted question?"}
            ])
        );
        assert_eq!(
            sent.get("response_format"),
            json_mode.then(|| json!({"type": "json_object"})).as_ref()
        );
    }
}

#[tokio::test]
async fn embedding_profile_posts_one_input_and_validates_dimension_and_usage() {
    const DIMENSIONS: NonZeroU16 = NonZeroU16::new(3).unwrap();
    let embedding = |endpoint| provider(endpoint, None).unwrap().into_embedding(DIMENSIONS);
    let request = ModelRequest::Embed { text: "motor" };
    let valid = json!({
        "data": [{"index": 0, "embedding": [0.5, -1.0, 0.25]}],
        "usage": {"prompt_tokens": 3, "total_tokens": 3}
    })
    .to_string();
    let (result, sent) = exchange_with(embedding, request, &valid).await;
    assert_eq!(
        sent,
        json!({"model": "fixture-model", "input": "motor", "encoding_format": "float"})
    );
    let Ok(ModelOutcome::Model(response)) = result else {
        panic!("expected an embedding");
    };
    assert_eq!(
        response.usage,
        Some(TokenUsage {
            input_tokens: 3,
            output_tokens: 0
        })
    );
    assert!(
        matches!(response.output, ModelOutput::Embedding(values) if values == [0.5, -1.0, 0.25])
    );
    for malformed in [
        json!({"data": [{"embedding": [0.5, -1.0]}]}),
        json!({"data": [{"embedding": [0.5, -1.0, 0.25, 1.0]}]}),
        json!({"data": [{"embedding": [0.5, -1.0, "x"]}]}),
        json!({"data": [{"embedding": [0.5, -1.0, 1e60]}]}),
        json!({"data": [{"embedding": [0.5, -1.0, 0.25]}, {"embedding": [0.5, -1.0, 0.25]}]}),
        json!({"data": []}),
        json!({"embedding": [0.5, -1.0, 0.25]}),
    ] {
        let (result, _) = exchange_with(embedding, request, &malformed.to_string()).await;
        assert!(
            matches!(result, Err(ModelError::MalformedResult)),
            "{malformed}"
        );
    }
    let excess = json!({
        "data": [{"embedding": [0.5, -1.0, 0.25]}],
        "usage": {"prompt_tokens": 33}
    });
    let (result, _) = exchange_with(embedding, request, &excess.to_string()).await;
    assert!(matches!(result, Err(ModelError::BudgetExceeded)));
}

#[tokio::test]
async fn embedding_and_chat_profiles_never_serve_each_others_operations() {
    const DIMENSIONS: NonZeroU16 = NonZeroU16::new(3).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let adapter = ModelAdapter::Enabled(
        provider(listener.local_addr().unwrap(), None)
            .unwrap()
            .into_embedding(DIMENSIONS),
    );
    for request in [
        GENERATE,
        ModelRequest::Chat {
            system: "fixture",
            user: "fixture",
        },
    ] {
        assert!(matches!(
            adapter
                .execute(request, BUDGET, deadline(), pending())
                .await,
            Err(ModelError::UnsupportedCapability)
        ));
    }
    // A 3-dimension vector does not fit a zero output allowance.
    let tiny = CallBudget {
        max_output_bytes: 8,
        ..BUDGET
    };
    assert!(matches!(
        adapter
            .execute(
                ModelRequest::Embed { text: "x" },
                tiny,
                deadline(),
                pending()
            )
            .await,
        Err(ModelError::BudgetExceeded)
    ));
}

#[tokio::test]
async fn an_embedding_profile_of_any_size_takes_the_size_of_the_answer() {
    let body = |size: usize| json!({"data": [{"embedding": vec![0.5; size]}]}).to_string();
    for size in [1, 3, 1024, usize::from(crate::v1::MAX_EMBEDDING_DIMENSIONS)] {
        let Ok(response) = decode_embedding(body(size).as_bytes(), None, 32) else {
            panic!("size {size}");
        };
        assert!(
            matches!(response.output, ProviderOutput::Embedding(values) if values.len() == size)
        );
    }
    for size in [0, usize::from(crate::v1::MAX_EMBEDDING_DIMENSIONS) + 1] {
        assert!(
            decode_embedding(body(size).as_bytes(), None, 32).is_err(),
            "{size}"
        );
    }
    // The budget must fit the largest vector it may answer with.
    let any = |endpoint| {
        provider(endpoint, None)
            .unwrap()
            .into_embedding_of_any_size()
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let adapter = ModelAdapter::Enabled(any(listener.local_addr().unwrap()));
    assert!(matches!(
        adapter
            .execute(
                ModelRequest::Embed { text: "x" },
                BUDGET,
                deadline(),
                pending()
            )
            .await,
        Err(ModelError::BudgetExceeded)
    ));
}

/// One refused request says nothing about the next: only it is written as text.
#[tokio::test]
async fn a_refused_request_does_not_take_the_tools_from_the_next() {
    let (listener, adapter) = setup(Some(TOKEN)).await;
    let budget = CallBudget {
        max_input_bytes: 4096,
        ..BUDGET
    };
    let messages = [
        ChatMessage {
            role: ChatRole::System,
            content: "Synthetic rules.",
            calls: &[],
            results: &[],
        },
        ChatMessage {
            role: ChatRole::User,
            content: "Synthetic question?",
            calls: &[],
            results: &[],
        },
    ];
    let tools = [ToolOffer {
        name: "orders".into(),
        description: "Lists orders.".into(),
        parameters: json!({"type": "object", "properties": {}}),
    }];
    let ask = || {
        adapter.execute(
            ModelRequest::Converse {
                messages: &messages,
                tools: &tools,
            },
            budget,
            deadline(),
            pending(),
        )
    };
    let serve = async {
        let mut offered = Vec::new();
        for (status, body) in [
            ("400 Bad Request", "{}"),
            ("200 OK", COMPLETE),
            ("200 OK", COMPLETE),
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (_, request) = read_request(&mut socket).await;
            offered.push(request.get("tools").is_some());
            // An endpoint without a temperature must still answer the second request.
            assert_eq!(
                request.get("temperature").is_some(),
                request.get("tools").is_some()
            );
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
        offered
    };
    let (answers, offered) = tokio::join!(async { (ask().await, ask().await) }, serve);
    assert!(matches!(answers.0, Ok(ModelOutcome::Model(_))));
    assert!(matches!(answers.1, Ok(ModelOutcome::Model(_))));
    assert_eq!(offered, [true, false, true]);
}
