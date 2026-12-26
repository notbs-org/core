//! Synthetic loopback servers: a mock owner service, a scripted OpenAI-compatible
//! model endpoint and a client for the gateway. No external network is used.
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

#[derive(Clone)]
pub(super) struct Seen {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) headers: HashMap<String, String>,
    pub(super) body: String,
}

pub(super) struct Reply {
    pub(super) status: u16,
    pub(super) body: String,
    pub(super) delay: Duration,
}

impl Reply {
    pub(super) fn json(status: u16, body: &Value) -> Self {
        Self {
            status,
            body: body.to_string(),
            delay: Duration::ZERO,
        }
    }

    /// How many rows an export would have.
    pub(super) fn rows(count: u32) -> Self {
        Self::json(204, &json!(count))
    }

    pub(super) fn after(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

pub(super) struct Mock {
    pub(super) addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Mock {
    pub(super) fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    pub(super) fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

pub(super) async fn serve(handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Mock {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let handler = Arc::new(handler);
    let recorded = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let (handler, recorded) = (handler.clone(), recorded.clone());
            tokio::spawn(async move {
                let Some(request) = read(&mut socket).await else {
                    return;
                };
                // Tool discovery and the own company's name are no owner reads; tests list only the reads themselves.
                if request.path != nabs_assistant_tools::CATALOG_PATH
                    && (request.method.as_str(), request.path.as_str())
                        != ("GET", "/v1/company-profile")
                {
                    recorded.lock().unwrap().push(request.clone());
                }
                let reply = handler(&request);
                tokio::time::sleep(reply.delay).await;
                let response = if reply.status == 204 {
                    format!(
                        "HTTP/1.1 204 X\r\nnabs-rows: {}\r\nconnection: close\r\n\r\n",
                        reply.body
                    )
                } else {
                    format!(
                        "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        reply.status,
                        reply.body.len(),
                        reply.body
                    )
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    Mock { addr, seen }
}

async fn read(socket: &mut TcpStream) -> Option<Seen> {
    let mut buffer = Vec::new();
    let end = loop {
        let mut chunk = [0u8; 4096];
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let head = String::from_utf8(buffer[..end].to_vec()).ok()?;
    let mut lines = head.lines();
    let mut start = lines.next()?.split(' ');
    let method = start.next()?.to_owned();
    let path = start.next()?.to_owned();
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_lowercase(), value.trim().to_owned()))
        .collect();
    let length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    while buffer.len() < end + length {
        let mut chunk = [0u8; 4096];
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    Some(Seen {
        method,
        path,
        headers,
        body: String::from_utf8(buffer[end..end + length].to_vec()).ok()?,
    })
}

/// Owner routes by path prefix; unknown paths answer 404 like an owner with no record.
pub(super) async fn owner(routes: Vec<(&'static str, u16, Value)>) -> Mock {
    serve(move |request| {
        routes
            .iter()
            .find(|(prefix, ..)| request.path.starts_with(prefix))
            .map_or_else(
                || Reply::json(404, &json!({})),
                |(_, status, body)| Reply::json(*status, body),
            )
    })
    .await
}

pub(super) fn completion(text: &str, usage: Option<(u32, u32)>) -> Reply {
    let mut body = json!({"choices": [{
        "message": {"role": "assistant", "content": text}, "finish_reason": "stop"
    }]});
    if let Some((input, output)) = usage {
        body["usage"] = json!({"prompt_tokens": input, "completion_tokens": output});
    }
    Reply::json(200, &body)
}

/// A scripted OpenAI-compatible endpoint. Each request pops the next reply.
pub(super) async fn model(script: Vec<Reply>) -> Mock {
    let queue = Mutex::new(VecDeque::from(script));
    serve(move |_| {
        queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Reply::json(500, &json!({"error": "script exhausted"})))
    })
    .await
}

pub(super) fn action(tool: &str, arguments: &Value) -> String {
    let call = json!({"name": tool, "arguments": arguments});
    format!("<tool_call>\n{call}\n</tool_call>")
}

/// POST to the gateway on a fresh connection; returns the status and parsed JSON body.
pub(super) async fn post(
    gateway: SocketAddr,
    headers: &[(&str, &str)],
    body: &Value,
) -> (u16, Value) {
    exchange(gateway, "POST", "/v1/workspace/goals", headers, Some(body)).await
}

pub(super) async fn get(gateway: SocketAddr, path: &str, headers: &[(&str, &str)]) -> (u16, Value) {
    exchange(gateway, "GET", path, headers, None).await
}

pub(super) async fn exchange(
    gateway: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (u16, Value) {
    let payload = body.map(Value::to_string).unwrap_or_default();
    let mut request = format!("{method} {path} HTTP/1.1\r\nhost: gateway\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str(&format!(
        "content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
        payload.len()
    ));
    let mut socket = TcpStream::connect(gateway).await.unwrap();
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    socket.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8(response).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}
