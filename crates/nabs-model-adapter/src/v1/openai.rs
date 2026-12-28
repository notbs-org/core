use std::{
    net::SocketAddr,
    num::{NonZeroU16, NonZeroU32},
    time::Duration,
};

use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::{
    Request, StatusCode,
    body::{Body, Bytes},
    client::conn::http1,
    header::{self, HeaderValue},
    rt::{Read, Write},
};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{
    net::TcpStream,
    time::{sleep, timeout},
};

use super::{
    CallBudget, ModelDescriptor, ModelProvider, ModelRequest, ProviderError, ProviderOutput,
    ProviderResponse, Reply, TokenUsage, ToolOffer,
};

const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// Above any caller's own deadline for one answer; a caller's deadline ends a call earlier.
const TRANSPORT_TIMEOUT: Duration = Duration::from_secs(60);
/// How long to wait before asking an overloaded endpoint again.
/// Low, so that names, figures and spelling come out as read. Endpoints start at up to 1.
const TEMPERATURE: f32 = 0.2;
const PAUSES: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_secs(2),
    Duration::from_secs(5),
];

mod https;
mod tools;
pub use https::TrustedHttps;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenAiConfigError {
    InvalidEndpoint,
    InvalidModel,
    InvalidCredential,
    InvalidTrustAnchor,
}

/// One operator-approved Chat Completions profile.
/// Credentials and endpoint configuration are private and deliberately not Debug.
pub struct OpenAiProvider {
    endpoint: Endpoint,
    profile_id: String,
    model: String,
    endpoint_max_input_tokens: NonZeroU32,
    authorization: Option<HeaderValue>,
    capability: Capability,
}

/// A profile is either a chat model or an embedding model, never both.
#[derive(Clone, Copy)]
enum Capability {
    Chat {
        json_mode: bool,
    },
    /// `None`: any size up to `MAX_EMBEDDING_DIMENSIONS`.
    Embedding {
        dimensions: Option<NonZeroU16>,
    },
}

enum Endpoint {
    Loopback(SocketAddr),
    Https(TrustedHttps),
}

impl OpenAiProvider {
    /// Accept only trusted operator configuration. The operator must verify that
    /// the endpoint enforces the declared maximum input token count (including
    /// templating) and honors `max_completion_tokens`. Compatibility with the
    /// JSON protocol alone does not establish either guarantee.
    pub fn new(
        endpoint: SocketAddr,
        profile_id: String,
        model: String,
        endpoint_max_input_tokens: NonZeroU32,
        bearer_token: Option<&str>,
    ) -> Result<Self, OpenAiConfigError> {
        if !endpoint.ip().is_loopback() || endpoint.port() == 0 {
            return Err(OpenAiConfigError::InvalidEndpoint);
        }
        Self::profile(
            Endpoint::Loopback(endpoint),
            profile_id,
            model,
            endpoint_max_input_tokens,
            bearer_token,
        )
    }

    /// The same verified input and completion limits apply to the HTTPS profile.
    pub fn new_https(
        endpoint: TrustedHttps,
        profile_id: String,
        model: String,
        endpoint_max_input_tokens: NonZeroU32,
        bearer_token: &str,
    ) -> Result<Self, OpenAiConfigError> {
        Self::profile(
            Endpoint::Https(endpoint),
            profile_id,
            model,
            endpoint_max_input_tokens,
            Some(bearer_token),
        )
    }

    fn profile(
        endpoint: Endpoint,
        profile_id: String,
        model: String,
        endpoint_max_input_tokens: NonZeroU32,
        bearer_token: Option<&str>,
    ) -> Result<Self, OpenAiConfigError> {
        if [&profile_id, &model]
            .into_iter()
            .any(|value| value.trim().is_empty() || value.len() > 256)
        {
            return Err(OpenAiConfigError::InvalidModel);
        }
        let authorization = bearer_token.map(bearer_header).transpose()?;
        Ok(Self {
            endpoint,
            profile_id,
            model,
            endpoint_max_input_tokens,
            authorization,
            capability: Capability::Chat { json_mode: false },
        })
    }

    /// Ask the endpoint for a JSON object (`response_format: json_object`).
    /// Only enable this for endpoints the operator verified to accept it; the
    /// caller still validates the returned text. No effect on embedding profiles.
    #[must_use]
    pub fn with_json_mode(mut self) -> Self {
        if let Capability::Chat { json_mode } = &mut self.capability {
            *json_mode = true;
        }
        self
    }

    /// Turn this profile into an embedding model with a fixed output dimension.
    /// It then calls only `POST /v1/embeddings` and never generates text.
    #[must_use]
    pub fn into_embedding(mut self, dimensions: NonZeroU16) -> Self {
        self.capability = Capability::Embedding {
            dimensions: Some(dimensions),
        };
        self
    }

    /// Like [`Self::into_embedding`] for a model whose vector size is not configured: any
    /// size up to `MAX_EMBEDDING_DIMENSIONS` is accepted, and the caller learns it.
    #[must_use]
    pub fn into_embedding_of_any_size(mut self) -> Self {
        self.capability = Capability::Embedding { dimensions: None };
        self
    }

    fn chat_request(
        &self,
        messages: &[Value],
        tools: &[Value],
        json_mode: bool,
        input_bytes: usize,
        budget: CallBudget,
    ) -> Result<Request<Full<Bytes>>, ProviderError> {
        // Plain Chat Completions has no preflight input count or per-call input
        // cap. The verified endpoint bound must fit before we send any data.
        if budget.max_input_tokens < self.endpoint_max_input_tokens.get()
            || budget.max_output_tokens == 0
            || budget.max_output_bytes == 0
            || input_bytes > budget.max_input_bytes.min(MAX_REQUEST_BYTES)
        {
            return Err(ProviderError::BudgetExceeded);
        }
        let body = serde_json::to_vec(&ChatRequest {
            model: &self.model,
            messages,
            tools,
            max_completion_tokens: budget.max_output_tokens,
            // Some endpoints take no temperature. They refuse it with the tools, and the same
            // request then goes out without either.
            temperature: (!tools.is_empty()).then_some(TEMPERATURE),
            stream: false,
            response_format: json_mode.then_some(ResponseFormat {
                kind: "json_object",
            }),
        })
        .map_err(|_| ProviderError::Unavailable)?;
        self.post("/v1/chat/completions", body)
    }

    fn embedding_request(
        &self,
        text: &str,
        budget: CallBudget,
    ) -> Result<Request<Full<Bytes>>, ProviderError> {
        if budget.max_input_tokens < self.endpoint_max_input_tokens.get()
            || text.len() > budget.max_input_bytes.min(MAX_REQUEST_BYTES)
        {
            return Err(ProviderError::BudgetExceeded);
        }
        let body = serde_json::to_vec(&EmbeddingRequest {
            model: &self.model,
            input: text,
            encoding_format: "float",
        })
        .map_err(|_| ProviderError::Unavailable)?;
        self.post("/v1/embeddings", body)
    }

    fn post(&self, path: &str, body: Vec<u8>) -> Result<Request<Full<Bytes>>, ProviderError> {
        if body.len() > MAX_REQUEST_BYTES {
            return Err(ProviderError::BudgetExceeded);
        }
        let host = match &self.endpoint {
            Endpoint::Loopback(socket) => socket.to_string(),
            Endpoint::Https(https) => https.authority().into(),
        };
        let mut request = Request::post(path)
            .header(header::HOST, host)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONNECTION, "close")
            .body(Full::new(Bytes::from(body)))
            .map_err(|_| ProviderError::Unavailable)?;
        if let Some(authorization) = &self.authorization {
            request
                .headers_mut()
                .insert(header::AUTHORIZATION, authorization.clone());
        }
        Ok(request)
    }

    async fn exchange(&self, request: Request<Full<Bytes>>) -> Result<Bytes, ProviderError> {
        // Both transports use a literal socket, with no DNS, proxy or redirect logic.
        match &self.endpoint {
            Endpoint::Loopback(endpoint) => {
                let socket = TcpStream::connect(endpoint)
                    .await
                    .map_err(|_| ProviderError::Unavailable)?;
                exchange_http(TokioIo::new(socket), request).await
            }
            Endpoint::Https(https) => {
                exchange_http(TokioIo::new(https.connect().await?), request).await
            }
        }
    }
}

async fn exchange_http(
    socket: impl Read + Write + Unpin,
    request: Request<Full<Bytes>>,
) -> Result<Bytes, ProviderError> {
    let (mut sender, connection) = http1::Builder::new()
        .max_buf_size(16 * 1024)
        .handshake(socket)
        .await
        .map_err(transport_error)?;
    let exchange = async move {
        let response = sender
            .send_request(request)
            .await
            .map_err(transport_error)?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => {
                return Err(ProviderError::TimedOut);
            }
            status if status.is_redirection() || status.is_success() => {
                return Err(ProviderError::MalformedResult);
            }
            StatusCode::BAD_REQUEST
            | StatusCode::NOT_FOUND
            | StatusCode::UNPROCESSABLE_ENTITY
            | StatusCode::NOT_IMPLEMENTED => return Err(ProviderError::Rejected),
            StatusCode::TOO_MANY_REQUESTS
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE => return Err(ProviderError::Overloaded),
            _ => return Err(ProviderError::Unavailable),
        }
        let body = response.into_body();
        if body.size_hint().lower() > MAX_RESPONSE_BYTES as u64 {
            return Err(ProviderError::BudgetExceeded);
        }
        Limited::new(body, MAX_RESPONSE_BYTES)
            .collect()
            .await
            .map(|body| body.to_bytes())
            .map_err(|error| {
                if error.is::<LengthLimitError>() {
                    ProviderError::BudgetExceeded
                } else {
                    ProviderError::MalformedResult
                }
            })
    };
    // Drive the connection inside the call, so dropping the call also drops
    // the socket. When the driver completes, the exchange can drain its
    // buffered result or observe the closed channel.
    tokio::pin!(exchange);
    tokio::select! {
        result = &mut exchange => result,
        _ = connection => exchange.await,
    }
}

impl ModelProvider for OpenAiProvider {
    fn descriptor(&self) -> ModelDescriptor<'_> {
        ModelDescriptor {
            model_id: &self.profile_id,
            generation: matches!(self.capability, Capability::Chat { .. }),
            structured_proposals: false,
            embedding_dimensions: match self.capability {
                Capability::Embedding { dimensions } => dimensions,
                Capability::Chat { .. } => None,
            },
            embedding_any_size: matches!(
                self.capability,
                Capability::Embedding { dimensions: None }
            ),
        }
    }

    async fn invoke(
        &self,
        request: ModelRequest<'_>,
        budget: CallBudget,
    ) -> Result<ProviderResponse, ProviderError> {
        let size = request.size();
        let user = |text| json!({"role": "user", "content": text});
        let (messages, json_mode) = match (request, self.capability) {
            (ModelRequest::Generate { prompt }, Capability::Chat { json_mode }) => {
                (vec![user(prompt)], json_mode)
            }
            (
                ModelRequest::Chat {
                    system,
                    user: question,
                },
                Capability::Chat { json_mode },
            ) => (
                vec![json!({"role": "system", "content": system}), user(question)],
                json_mode,
            ),
            (ModelRequest::Converse { messages, tools }, Capability::Chat { .. }) => {
                if !tools.is_empty() {
                    let (messages, offers) = tools::native(messages, tools);
                    let http = self.chat_request(&messages, &offers, false, size, budget)?;
                    match self.answer(http).await {
                        // Refused may be the tools or only this one request, nobody can tell. So
                        // the text is for this request, and the next one starts here again.
                        Err(ProviderError::Rejected) => {}
                        body => return self.read(&body?, budget, Some(tools)),
                    }
                }
                let messages = tools::as_text(messages, tools);
                let http = self.chat_request(&messages, &[], false, size, budget)?;
                let body = self.answer(http).await?;
                return self.read(&body, budget, Some(tools));
            }
            (ModelRequest::Embed { text }, Capability::Embedding { .. }) => {
                let body = self.answer(self.embedding_request(text, budget)?).await?;
                return self.read(&body, budget, None);
            }
            _ => return Err(ProviderError::UnsupportedCapability),
        };
        let http = self.chat_request(&messages, &[], json_mode, size, budget)?;
        let body = self.answer(http).await?;
        self.read(&body, budget, None)
    }
}

impl OpenAiProvider {
    /// Sends the request, again after a short pause while the endpoint has too much to do. The
    /// caller's deadline ends the waiting too.
    async fn answer(&self, request: Request<Full<Bytes>>) -> Result<Bytes, ProviderError> {
        let mut late = false;
        for pause in PAUSES {
            match self.once(request.clone()).await {
                Err(ProviderError::Overloaded) => sleep(pause).await,
                // Waiting may have cost half a minute already: once more, not again and again.
                Err(ProviderError::TimedOut) if !late => {
                    late = true;
                    sleep(pause).await;
                }
                answer => return answer,
            }
        }
        self.once(request).await
    }

    async fn once(&self, request: Request<Full<Bytes>>) -> Result<Bytes, ProviderError> {
        timeout(TRANSPORT_TIMEOUT, self.exchange(request))
            .await
            .map_err(|_| ProviderError::TimedOut)?
    }

    /// Reads an answer; `conversation` holds the tools the model could call in it.
    fn read(
        &self,
        body: &[u8],
        budget: CallBudget,
        conversation: Option<&[ToolOffer]>,
    ) -> Result<ProviderResponse, ProviderError> {
        let response = match self.capability {
            Capability::Chat { .. } => decode(
                body,
                self.endpoint_max_input_tokens.get(),
                budget,
                conversation,
            )?,
            Capability::Embedding { dimensions } => {
                decode_embedding(body, dimensions, self.endpoint_max_input_tokens.get())?
            }
        };
        if matches!(self.endpoint, Endpoint::Https(_)) && response.usage.is_none() {
            return Err(ProviderError::MalformedResult);
        }
        Ok(response)
    }
}

fn bearer_header(token: &str) -> Result<HeaderValue, OpenAiConfigError> {
    if token.is_empty()
        || token.len() > 4096
        || !token.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'+' | b'/' | b'=')
        })
    {
        return Err(OpenAiConfigError::InvalidCredential);
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| OpenAiConfigError::InvalidCredential)?;
    value.set_sensitive(true);
    Ok(value)
}

fn transport_error(error: hyper::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::TimedOut
    } else if error.is_parse() {
        ProviderError::MalformedResult
    } else {
        // The connection broke before an answer came.
        ProviderError::Overloaded
    }
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [Value],
    #[serde(skip_serializing_if = "<[Value]>::is_empty")]
    tools: &'a [Value],
    max_completion_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat>,
}

#[derive(Serialize)]
struct ResponseFormat {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct EmbeddingRequest<'a> {
    model: &'a str,
    input: &'a str,
    encoding_format: &'static str,
}

fn decode(
    body: &[u8],
    endpoint_max_input_tokens: u32,
    budget: CallBudget,
    conversation: Option<&[ToolOffer]>,
) -> Result<ProviderResponse, ProviderError> {
    let response: Value =
        serde_json::from_slice(body).map_err(|_| ProviderError::MalformedResult)?;
    let usage = match response.get("usage") {
        None | Some(Value::Null) => None,
        Some(usage) => Some(TokenUsage {
            input_tokens: token_count(usage, "prompt_tokens")?,
            output_tokens: token_count(usage, "completion_tokens")?,
        }),
    };
    if let Some(usage) = usage
        && (usage.input_tokens > endpoint_max_input_tokens
            || usage.output_tokens > budget.max_output_tokens)
    {
        return Err(ProviderError::UsageOutsideBounds(usage));
    }
    let Some([choice]) = response
        .get("choices")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    else {
        return Err(ProviderError::MalformedResult);
    };
    let message = choice
        .get("message")
        .ok_or(ProviderError::MalformedResult)?;
    if message.get("role").and_then(Value::as_str) != Some("assistant")
        // Only a conversation may answer with a tool call; everywhere else it is no answer.
        || conversation.is_none()
            && (!absent_or_null(message.get("tool_calls"))
                || !absent_or_null(message.get("function_call")))
    {
        return Err(ProviderError::MalformedResult);
    }
    match (
        choice.get("finish_reason").and_then(Value::as_str),
        message.get("refusal"),
    ) {
        (Some("content_filter"), _) | (_, Some(Value::String(_))) => {
            return Err(ProviderError::Refused);
        }
        // In a conversation the caller may ask for a shorter answer.
        (Some("length"), _) if conversation.is_some() => {}
        (Some("length"), _) => return Err(ProviderError::BudgetExceeded),
        (Some("stop"), None | Some(Value::Null)) => {}
        (Some("tool_calls" | "function_call"), None | Some(Value::Null))
            if conversation.is_some() => {}
        _ => return Err(ProviderError::MalformedResult),
    }
    let output = if let Some(tools) = conversation {
        let cut = choice["finish_reason"] == "length";
        ProviderOutput::Reply(Reply {
            cut,
            ..tools::reply(message, tools)
        })
    } else {
        let content = message
            .get("content")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .ok_or(ProviderError::MalformedResult)?;
        if content.len() > budget.max_output_bytes {
            return Err(ProviderError::BudgetExceeded);
        }
        ProviderOutput::Generation(content.to_owned())
    };
    Ok(ProviderResponse { output, usage })
}

fn decode_embedding(
    body: &[u8],
    dimensions: Option<NonZeroU16>,
    endpoint_max_input_tokens: u32,
) -> Result<ProviderResponse, ProviderError> {
    let response: Value =
        serde_json::from_slice(body).map_err(|_| ProviderError::MalformedResult)?;
    let usage = match response.get("usage") {
        None | Some(Value::Null) => None,
        Some(usage) => Some(TokenUsage {
            input_tokens: token_count(usage, "prompt_tokens")?,
            output_tokens: 0,
        }),
    };
    if let Some(usage) = usage
        && usage.input_tokens > endpoint_max_input_tokens
    {
        return Err(ProviderError::UsageOutsideBounds(usage));
    }
    let Some([item]) = response
        .get("data")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    else {
        return Err(ProviderError::MalformedResult);
    };
    let values = item
        .get("embedding")
        .and_then(Value::as_array)
        .filter(|values| match dimensions {
            Some(size) => values.len() == usize::from(size.get()),
            None => (1..=usize::from(super::MAX_EMBEDDING_DIMENSIONS)).contains(&values.len()),
        })
        .ok_or(ProviderError::MalformedResult)?;
    let embedding = values
        .iter()
        .map(|value| {
            value
                .as_f64()
                .map(|number| number as f32)
                .filter(|number| number.is_finite())
                .ok_or(ProviderError::MalformedResult)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ProviderResponse {
        output: ProviderOutput::Embedding(embedding),
        usage,
    })
}

/// Compatible servers (vLLM, LiteLLM) often send `null` or an empty list when no tool was called.
fn absent_or_null(value: Option<&Value>) -> bool {
    value.is_none_or(|value| value.is_null() || value.as_array().is_some_and(Vec::is_empty))
}

fn token_count(usage: &Value, key: &str) -> Result<u32, ProviderError> {
    usage
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|count| u32::try_from(count).ok())
        .ok_or(ProviderError::MalformedResult)
}

#[cfg(test)]
mod tests;
