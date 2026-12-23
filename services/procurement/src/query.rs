use crate::{
    Scope,
    db::{Store, WriteGuard},
    numbers::Numbers,
    partners, required,
    wire::canonical_uuid,
};
use axum::{
    Router,
    extract::Request,
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    routing::get,
};
use nabs_identity::{Auth, Denial, ORGANIZATION_HEADER, TENANT_HEADER};
use nabs_owner_http::set_no_store_bearer_headers;
use std::{env, future::Future, io, sync::Arc, time::Duration};
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout_at},
};

mod assistant_tools_http;
mod delivery_date_http;
mod delivery_times_http;
mod manual_draft_http;
mod manual_preview_http;
mod material_cost_http;
mod material_needs_http;
mod order_purchasing_http;
mod price_history_http;
mod prices;
mod refusal;
mod stock_purchasing_http;
mod supplier_invoice_export_http;
mod supplier_invoice_http;
mod supplier_quote_http;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const SAVE_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_OPERATIONS: usize = 16;
const READ_PARTNERS_PERMISSION: &str = "master-data.partner.read";
const READ_PURCHASE_PERMISSION: &str = "procurement.purchase-order.read";
const ISSUE_PURCHASE_PERMISSION: &str = "procurement.purchase-order.issue";

#[derive(Clone)]
struct Api {
    manual_drafts: crate::manual_drafts::store::Store,
    supplier_quotes: crate::supplier_quotes::store::Store,
    configured_supplier_quotes: crate::supplier_quotes::store::Store,
    supplier_quote_review_key: Option<Arc<crate::supplier_quotes::review::ReviewKey>>,
    order_purchases: crate::order_purchasing::store::Store,
    letterheads: crate::letterhead::Letterheads,
    inventory: crate::order_purchasing::owners::Inventory,
    manufacturing: crate::order_purchasing::owners::Manufacturing,
    /// Serializes the commands on one purchase order or on one Sales order's drafts.
    guard: WriteGuard,
    numbers: Numbers,
    /// Days an assembly takes once its last component is there.
    assembly_lead_time_days: u16,
    auth: Auth,
    operations: Arc<Semaphore>,
}

/// Days from an assembly order's last component to the finished piece, for delivery dates:
/// `PROCUREMENT_ASSEMBLY_LEAD_TIME_DAYS`, two days unless configured.
fn assembly_lead_time_days() -> io::Result<u16> {
    match env::var("PROCUREMENT_ASSEMBLY_LEAD_TIME_DAYS") {
        Err(_) => Ok(2),
        Ok(value) => value
            .parse::<u16>()
            .ok()
            .filter(|days| *days <= 365)
            .ok_or_else(|| io::Error::other("Invalid PROCUREMENT_ASSEMBLY_LEAD_TIME_DAYS")),
    }
}

fn authorize(
    auth: &Auth,
    headers: &HeaderMap,
    permission: &str,
) -> Result<nabs_identity::Scope, StatusCode> {
    let scope = auth
        .authorize(headers, permission)
        .map_err(Denial::scoped_http_status)?;
    if scope.tenant.is_nil() || scope.organization.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(scope)
}

/// The actor's display name as the verified token gives it, for a command that records a step.
fn actor_name(
    auth: &Auth,
    headers: &HeaderMap,
    permission: &str,
) -> Result<Option<String>, StatusCode> {
    auth.authorize_named(headers, permission)
        .map(|named| named.actor_name)
        .map_err(Denial::scoped_http_status)
}

impl From<nabs_identity::Scope> for Scope {
    fn from(scope: nabs_identity::Scope) -> Self {
        Self {
            tenant_id: scope.tenant,
            organization_id: scope.organization,
        }
    }
}

impl From<partners::Failure> for StatusCode {
    fn from(error: partners::Failure) -> Self {
        match error {
            partners::Failure::Invalid => Self::BAD_REQUEST,
            partners::Failure::Unauthenticated => Self::UNAUTHORIZED,
            partners::Failure::Forbidden => Self::FORBIDDEN,
            partners::Failure::Unavailable => Self::SERVICE_UNAVAILABLE,
        }
    }
}

async fn bounded<T: Send + 'static>(
    operations: &Arc<Semaphore>,
    deadline: Instant,
    task: impl Future<Output = Result<T, StatusCode>> + Send + 'static,
) -> Result<T, StatusCode> {
    // A short burst (several sessions opening their task lists at once) waits for a slot
    // until the deadline instead of failing at once: a failed read made Sales' board drop a
    // blocked order from the task list.
    let permit = timeout_at(deadline, operations.clone().acquire_owned())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // Timing out a request must not drop MongoDB driver futures. The detached
    // operation retains its slot until it ends, even when the client disconnects.
    let handle = tokio::spawn(async move {
        let _permit = permit;
        before(deadline)?;
        task.await
    });
    timeout_at(deadline, handle)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
}

fn before(deadline: Instant) -> Result<(), StatusCode> {
    if Instant::now() >= deadline {
        Err(StatusCode::SERVICE_UNAVAILABLE)
    } else {
        Ok(())
    }
}

fn purchase_identity(
    auth: &Auth,
    headers: &HeaderMap,
    issue: bool,
) -> Result<nabs_identity::Scope, StatusCode> {
    let identity = authorize(auth, headers, READ_PURCHASE_PERMISSION)?;
    if issue {
        authorize(auth, headers, ISSUE_PURCHASE_PERMISSION)?;
    }
    canonical_identity(identity, headers)
}

fn canonical_identity(
    identity: nabs_identity::Scope,
    headers: &HeaderMap,
) -> Result<nabs_identity::Scope, StatusCode> {
    if identity.actor.is_nil() {
        return Err(StatusCode::FORBIDDEN);
    }
    canonical_scope(headers)?;
    Ok(identity)
}

fn canonical_scope(headers: &HeaderMap) -> Result<(), StatusCode> {
    for name in [TENANT_HEADER, ORGANIZATION_HEADER] {
        if headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(canonical_uuid)
            .is_none()
        {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    Ok(())
}

pub(super) async fn serve() -> io::Result<()> {
    let auth = Auth::load(
        &required("NABS_IDENTITY_POLICY")?,
        &required("NABS_ISSUER_JWKS")?,
    )?;
    let store = Store::open().await?;
    let manual_drafts = crate::manual_drafts::store::Store::open(store.database()).await?;
    let supplier_quotes = crate::supplier_quotes::store::Store::open(store.database()).await?;
    let configured_supplier_quotes =
        crate::supplier_quotes::store::Store::open_configured(store.database()).await?;
    let guard = WriteGuard::open(store.database()).await?;
    let numbers = Numbers::open(store.database()).await?;
    let supplier_quote_review_key =
        crate::supplier_quotes::review::ReviewKey::load()?.map(Arc::new);
    let documents = crate::documents_owner::DocumentsOwner::from_env()?;
    let mail_intake = supplier_invoice_http::MailIntakeKey::from_env()?.map(Arc::new);
    let order_purchases = crate::order_purchasing::store::Store::open(store.database()).await?;
    let supplier_invoices = crate::supplier_invoices::store::Store::open(store.database()).await?;
    let material_invoices = supplier_invoices.clone();
    let invoice_exports =
        crate::supplier_invoices::exports::Exports::open(store.database()).await?;
    let inventory = crate::order_purchasing::owners::Inventory::from_env()?;
    let manufacturing = crate::order_purchasing::owners::Manufacturing::from_env()?;
    let assembly_lead_time_days = assembly_lead_time_days()?;
    crate::master_data::configure()?;
    let letterheads = crate::letterhead::Letterheads::open(store.database()).await?;
    let ready = store.clone();
    let operations = Arc::new(Semaphore::new(MAX_OPERATIONS));
    let ready_operations = operations.clone();
    let bind = env::var("NABS_BIND").unwrap_or_else(|_| {
        let port = env::var("NABS_PROCUREMENT_PORT").unwrap_or_else(|_| "8094".into());
        format!("127.0.0.1:{port}")
    });
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let earlier = order_purchases.clone();
    tokio::spawn(async move {
        if let Err(error) = earlier.keep_earlier_papers().await {
            tracing::warn!(%error, "Procurement keeps the documents issued before later");
        }
    });
    let exports = auth.clone();
    let router = Router::new()
        .route("/health/live", get(|| async { StatusCode::NO_CONTENT }))
        .merge(nabs_service_runtime::version::router("procurement"))
        .route(
            "/health/ready",
            get(move || async move {
                bounded(
                    &ready_operations,
                    Instant::now() + LOOKUP_TIMEOUT,
                    async move {
                        if ready.ready().await {
                            Ok(StatusCode::NO_CONTENT)
                        } else {
                            Err(StatusCode::SERVICE_UNAVAILABLE)
                        }
                    },
                )
                .await
            }),
        )
        .merge(assistant_tools_http::routes(supplier_invoices.clone()))
        .merge(manual_draft_http::routes())
        .merge(manual_preview_http::routes())
        .merge(supplier_quote_http::routes())
        .merge(supplier_invoice_export_http::routes(
            supplier_invoices.clone(),
            invoice_exports,
        ))
        .merge(supplier_invoice_http::routes(
            supplier_invoices,
            documents,
            mail_intake,
        ))
        .merge(delivery_date_http::routes())
        .merge(material_needs_http::routes())
        .merge(
            order_purchasing_http::routes()
                .merge(stock_purchasing_http::routes())
                .merge(delivery_times_http::routes())
                .merge(price_history_http::routes())
                .merge(material_cost_http::routes(material_invoices))
                .route_layer(middleware::from_fn_with_state(auth.clone(), prices::layer)),
        )
        .layer(middleware::from_fn(refusal::explain))
        .layer(middleware::from_fn(
            |request: Request, next: Next| async move {
                let mut response = next.run(request).await;
                set_no_store_bearer_headers(&mut response);
                response
            },
        ))
        .with_state(Api {
            manual_drafts,
            supplier_quotes,
            configured_supplier_quotes,
            supplier_quote_review_key,
            order_purchases,
            letterheads,
            inventory,
            manufacturing,
            guard,
            numbers,
            assembly_lead_time_days,
            auth,
            operations,
        });
    axum::serve(
        listener,
        nabs_table_export::with_exports(
            router,
            &exports,
            crate::export::LISTS,
            crate::export::RECORDS,
        )
        .layer(axum::middleware::map_response(
            nabs_owner_http::problem::fill_empty_errors,
        )),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    #[tokio::test]
    async fn deadline_leaves_in_flight_work_running_and_bounded() {
        let slots = Arc::new(Semaphore::new(1));
        let (release, waiting) = tokio::sync::oneshot::channel();
        let (complete, completed) = tokio::sync::oneshot::channel();
        let result = bounded(
            &slots,
            Instant::now() + Duration::from_millis(50),
            async move {
                waiting.await.unwrap();
                complete.send(()).unwrap();
                Ok(())
            },
        )
        .await;
        assert_eq!(result, Err(StatusCode::SERVICE_UNAVAILABLE));
        assert_eq!(slots.available_permits(), 0);
        release.send(()).unwrap();
        timeout(Duration::from_secs(1), completed)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before(Instant::now()), Err(StatusCode::SERVICE_UNAVAILABLE));
    }
}
