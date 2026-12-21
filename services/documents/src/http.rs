//! Router, shared application state and response helpers.
use crate::{owners::Owners, storage::Storage, store::Store};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use nabs_identity::{Auth, Denial, Scope};
use nabs_owner_http::set_no_store_bearer_headers;
use serde::de::DeserializeOwned;
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

const JSON_LIMIT: usize = 64 * 1024;
/// Sees and files everyone's inbox, not only one's own.
pub(crate) const INBOX_MANAGE: &str = "documents.inbox.manage";

#[derive(Clone, Copy, Debug)]
pub(crate) struct Config {
    pub(crate) max_bytes: usize,
    pub(crate) upload_ttl: Duration,
    pub(crate) grant_ttl: Duration,
}

#[derive(Clone)]
pub(crate) struct App {
    pub(crate) store: Store,
    pub(crate) storage: Arc<Storage>,
    pub(crate) owners: Arc<Owners>,
    pub(crate) auth: Auth,
    pub(crate) config: Config,
    /// The optional embedding model for search; keyword search works without it.
    pub(crate) embedder: Option<Arc<crate::search::Embedder>>,
    /// The embedding configuration could not be loaded: search ranks by keywords.
    pub(crate) embedding_invalid: bool,
    /// Company mailboxes and stored mail; without a mail file or saved settings mail is off.
    pub(crate) mail: crate::mail_api::Mail,
}

pub(crate) fn problem(status: StatusCode, detail: &'static str) -> Response {
    nabs_owner_http::problem::Problem::new(status)
        .with_detail(detail)
        .into_response()
}

/// A rejected request. Boxed so `Result` stays small on the success path.
pub(crate) struct Fail(Box<Response>);

impl Fail {
    pub(crate) fn status(&self) -> StatusCode {
        self.0.status()
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        *self.0
    }
}

impl From<Response> for Fail {
    fn from(response: Response) -> Self {
        Self(Box::new(response))
    }
}

pub(crate) fn fail(status: StatusCode, detail: &'static str) -> Fail {
    problem(status, detail).into()
}

pub(crate) type Reply<T = Response> = Result<T, Fail>;

/// Driver errors can carry deployment details, so only the failure is logged.
pub(crate) fn db_error(_: mongodb::error::Error) -> Fail {
    tracing::warn!("MongoDB request failed");
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "The Documents store is unavailable",
    )
}

pub(crate) fn not_found() -> Fail {
    fail(StatusCode::NOT_FOUND, "Resource not found")
}

pub(crate) fn unavailable() -> Fail {
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "A required dependency is unavailable; the request was not authorized",
    )
}

pub(crate) fn invalid(detail: &'static str) -> Fail {
    fail(StatusCode::UNPROCESSABLE_ENTITY, detail)
}

pub(crate) fn conflict(detail: &'static str) -> Fail {
    fail(StatusCode::CONFLICT, detail)
}

pub(crate) fn parse_uuid(value: &str) -> Reply<Uuid> {
    Uuid::try_parse(value).map_err(|_| not_found())
}

/// JSON bodies are strict: media type, syntax and unknown fields are rejected.
pub(crate) fn parse_json<T: DeserializeOwned>(headers: &HeaderMap, body: &[u8]) -> Reply<T> {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
        });
    if !is_json {
        return Err(fail(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json",
        ));
    }
    serde_json::from_slice(body).map_err(|error| {
        if error.is_syntax() || error.is_eof() {
            fail(StatusCode::BAD_REQUEST, "Malformed JSON")
        } else {
            invalid("The request does not match the contract")
        }
    })
}

pub(crate) fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(crate) fn json<T: serde::Serialize>(status: StatusCode, value: &T) -> Response {
    no_store((status, Json(value)).into_response())
}

/// For a handler that needs a second permission after the route's own.
pub(crate) fn require(app: &App, headers: &HeaderMap, permission: &'static str) -> Reply<Scope> {
    app.auth
        .authorize(headers, permission)
        .map_err(|error| denial(error).into())
}

fn denial(denial: Denial) -> Response {
    let detail = match denial {
        Denial::Unauthenticated => "A valid bearer access token is required",
        Denial::InvalidScope => "Valid tenant and organization headers are required",
        Denial::Forbidden => "Operation not permitted in the requested scope",
    };
    problem(denial.scoped_http_status(), detail)
}

async fn authorize(
    State((auth, permission)): State<(Auth, &'static str)>,
    mut request: Request,
    next: Next,
) -> Response {
    let mut response = match auth.authorize(request.headers(), permission) {
        Ok(scope) => {
            request.extensions_mut().insert(scope);
            next.run(request).await
        }
        Err(error) => denial(error),
    };
    set_no_store_bearer_headers(&mut response);
    response
}

async fn ready(State(app): State<App>) -> StatusCode {
    let (store, storage) = tokio::join!(app.store.ready(), app.storage.ping());
    if store && storage.is_ok() {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

pub(crate) fn router(app: App) -> Router {
    use crate::{documents as d, downloads as dl, uploads as u};
    let guard = |permission: &'static str| {
        middleware::from_fn_with_state((app.auth.clone(), permission), authorize)
    };
    let content_limit = DefaultBodyLimit::max(app.config.max_bytes);
    Router::new()
        .route(
            "/v1/documents/uploads",
            post(u::stage).route_layer(guard("documents.upload")),
        )
        .route(
            "/v1/documents/uploads/{id}",
            get(u::status).route_layer(guard("documents.upload")),
        )
        .route(
            "/v1/documents/uploads/{id}/content",
            put(u::content)
                .route_layer(guard("documents.upload"))
                .layer(content_limit),
        )
        .route(
            "/v1/documents/uploads/{id}/finalize",
            post(u::finalize).route_layer(guard("documents.upload")),
        )
        .route(
            "/v1/documents/categories",
            get(d::categories)
                .route_layer(guard("documents.document.read"))
                .merge(post(d::create_category).route_layer(guard("documents.category.manage"))),
        )
        .route(
            "/v1/documents/downloads/{id}",
            post(dl::redeem).route_layer(guard("documents.version.read")),
        )
        .route(
            "/v1/documents/mailbox",
            get(crate::mail_api::status).route_layer(guard("documents.mail.read")),
        )
        .route(
            "/v1/documents/mailbox/settings",
            get(crate::mail_settings::get)
                .put(crate::mail_settings::put)
                .delete(crate::mail_settings::delete)
                .route_layer(guard("documents.mail.configure")),
        )
        .route(
            "/v1/documents/mailboxes",
            get(crate::mail_settings::list)
                .post(crate::mail_settings::create)
                .route_layer(guard("documents.mail.configure")),
        )
        .route(
            "/v1/documents/mailboxes/{id}",
            put(crate::mail_settings::update)
                .delete(crate::mail_settings::remove)
                .route_layer(guard("documents.mail.configure")),
        )
        .route(
            "/v1/documents/mailboxes/{id}/enable",
            post(crate::mail_settings::enable).route_layer(guard("documents.mail.configure")),
        )
        .route(
            "/v1/documents/mailboxes/{id}/disable",
            post(crate::mail_settings::disable).route_layer(guard("documents.mail.configure")),
        )
        .route(
            "/v1/documents/mailboxes/{id}/test",
            post(crate::mail_api::test_one).route_layer(guard("documents.mailbox.manage")),
        )
        .route(
            "/v1/documents/mailbox/test",
            post(crate::mail_api::test).route_layer(guard("documents.mailbox.manage")),
        )
        .route(
            "/v1/documents/mail",
            get(crate::mail_api::list).route_layer(guard("documents.mail.read")),
        )
        .route(
            "/v1/documents/mail/senders",
            get(crate::mail_api::senders).route_layer(guard("documents.mail.read")),
        )
        .route(
            "/v1/documents/mail/outbound",
            post(crate::mail_api::send).route_layer(guard("documents.mail.send")),
        )
        .route(
            "/v1/documents/mail/work",
            get(crate::mail_work::list).route_layer(guard("documents.mail.process")),
        )
        .route(
            "/v1/documents/mail/{id}/assign",
            post(crate::mail_work::assign).route_layer(guard("documents.mail.process")),
        )
        .route(
            "/v1/documents/mail/{id}/priority",
            post(crate::mail_work::priority).route_layer(guard("documents.mail.process")),
        )
        .route(
            "/v1/documents/mail/{id}/done",
            post(crate::mail_work::done).route_layer(guard("documents.mail.process")),
        )
        .route(
            "/v1/documents/mail/{id}",
            get(crate::mail_api::get)
                .route_layer(guard("documents.mail.read"))
                .merge(
                    axum::routing::delete(crate::mail_work::delete)
                        .route_layer(guard("documents.mail.process")),
                ),
        )
        .route(
            "/v1/documents/timeline/{kind}/{id}",
            get(crate::timeline::timeline).route_layer(guard("documents.mail.read")),
        )
        .route(
            "/v1/documents/mail/{id}/attachments/{index}",
            get(crate::mail_api::attachment_file).route_layer(guard("documents.mail.read")),
        )
        .route(
            "/v1/documents/{id}/text",
            get(crate::documents::get_text).route_layer(guard("documents.document.read")),
        )
        .route(
            "/v1/documents/assistant/senders",
            get(crate::assistant_mail::get_senders)
                .put(crate::assistant_mail::put_senders)
                .route_layer(guard("documents.mail.configure")),
        )
        .route(
            "/v1/documents/assistant/requests",
            get(crate::assistant_mail::list).route_layer(guard("documents.document.read")),
        )
        .route(
            "/v1/documents/assistant/requests/{id}",
            get(crate::assistant_mail::get).route_layer(guard("documents.document.read")),
        )
        .route(
            "/v1/documents/assistant/requests/{id}/done",
            post(crate::assistant_mail::done).route_layer(guard("documents.document.read")),
        )
        .route(
            "/v1/documents/admin/search-status",
            get(crate::search::status).route_layer(guard("documents.search.admin")),
        )
        .route(
            "/v1/documents/search",
            post(crate::search::search).route_layer(guard("documents.document.read")),
        )
        .route(
            "/v1/documents",
            get(d::directory).route_layer(guard("documents.document.read")),
        )
        .route(
            "/v1/documents:tag",
            post(d::tag)
                .route_layer(guard("documents.tag.assign"))
                .route_layer(guard("documents.document.read")),
        )
        .route(
            "/v1/documents/inbox",
            get(d::inbox).route_layer(guard("documents.document.read")),
        )
        .route(
            "/v1/documents/{id}",
            get(d::get_document)
                .route_layer(guard("documents.document.read"))
                .merge(
                    axum::routing::patch(d::patch_document)
                        .route_layer(guard("documents.metadata.write")),
                )
                .merge(
                    axum::routing::delete(d::delete_document)
                        .route_layer(guard("documents.upload")),
                ),
        )
        .route(
            "/v1/documents/{id}/versions",
            get(d::versions).route_layer(guard("documents.document.read")),
        )
        .route(
            "/v1/documents/{id}/versions/{version}",
            get(d::get_version).route_layer(guard("documents.document.read")),
        )
        .route(
            "/v1/documents/{id}/links",
            post(d::add_link).route_layer(guard("documents.link.write")),
        )
        .route(
            "/v1/documents/{id}/links/{kind}/{entity}",
            axum::routing::delete(d::remove_link).route_layer(guard("documents.link.write")),
        )
        .route(
            "/v1/documents/{id}/versions/{version}/download-grants",
            post(dl::grant).route_layer(guard("documents.version.read")),
        )
        .route(
            "/v1/documents/{id}/versions/{version}/purchase-orders/{purchase_order_id}/mail-evidence",
            get(crate::mail_evidence::read).route_layer(guard("documents.version.read")),
        )
        .route(
            "/v1/documents/{id}/versions/{version}/purchase-orders/{purchase_order_id}/pdf-evidence",
            get(crate::pdf_evidence::read).route_layer(guard("documents.version.read")),
        )
        .route(
            "/v1/documents/{id}/audit",
            get(d::audit_history).route_layer(guard("documents.audit.read")),
        )
        .route("/health/live", get(|| async { StatusCode::NO_CONTENT }))
        .merge(nabs_service_runtime::version::router("documents"))
        .route("/health/ready", get(ready))
        .layer(DefaultBodyLimit::max(JSON_LIMIT))
        .with_state(app)
}
