//! Personal list layouts, independent of the optional assistant and inbox.
use crate::store::bounded;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State, rejection::PathRejection},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use mongodb::{
    Collection, Database,
    bson::{Document, doc},
    error::{ErrorKind, WriteFailure},
    options::{CollectionOptions, ReadConcern, WriteConcern},
};
use nabs_identity::{Auth, ORGANIZATION_HEADER, Scope, TENANT_HEADER};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{collections::HashSet, sync::Arc};
use uuid::Uuid;

struct Preferences {
    auth: Auth,
    records: Collection<Record>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    #[serde(rename = "_id")]
    id: Document,
    layout: Layout,
}

#[derive(Serialize, Deserialize)]
struct Layout {
    revision: i32,
    columns: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    expected_revision: i32,
    columns: Vec<String>,
}

pub(super) fn routes(auth: Auth, database: &Database) -> Router {
    let records = database.collection_with_options(
        "workspace_list_preferences_v1",
        CollectionOptions::builder()
            .read_concern(ReadConcern::majority())
            .write_concern(WriteConcern::majority())
            .build(),
    );
    Router::new()
        .route("/v1/workspace/preferences/{key}", get(read).put(save))
        .layer(DefaultBodyLimit::max(8192))
        .with_state(Arc::new(Preferences { auth, records }))
}

type Key = Result<Path<String>, PathRejection>;

fn canonical_id(value: &str) -> bool {
    Uuid::try_parse(value).is_ok_and(|id| !id.is_nil() && id.to_string() == value)
}

fn category(key: &str) -> bool {
    let Some((id, revision)) = key
        .strip_prefix("articles.")
        .and_then(|s| s.split_once('.'))
    else {
        return false;
    };
    canonical_id(id)
        && revision
            .parse::<i32>()
            .is_ok_and(|n| n > 0 && n.to_string() == revision)
}

enum Access {
    Company(&'static str, &'static [&'static str]),
    // The session's own scopes need only membership. Diagnostic lists also need platform grants.
    Session(&'static [&'static str]),
}

fn access(key: &str) -> Result<Access, StatusCode> {
    use Access::{Company, Session};
    const ARTICLE: &str = "master-data.article.read";
    const PARTNER: &str = "master-data.partner.read";
    const PURCHASE: &str = "procurement.purchase-order.read";
    const RESERVATION: &str = "inventory.reservation.read";
    const STOCK: &str = "inventory.warehouse-stock.read";
    Ok(match key {
        "articles" | "article-history" | "article-versions" => Company(ARTICLE, &[]),
        "classification.candidates" | "classification.attributes" => {
            Company("master-data.classification.read", &[])
        }
        "partners" => Company(PARTNER, &[]),
        "supplier-prices" => Company("master-data.supplier-catalog.read", &[PARTNER]),
        "sales-orders" | "sales-orders.lines" => Company("sales.order.read", &[]),
        "sales-orders.fulfillment" => Company("sales.order.read", &[RESERVATION]),
        "sales-quotations" | "sales-quotations.lines" => Company("sales.quotation.read", &[]),
        "sales-calculations" => Company("sales.calculation.read", &[]),
        "delivered-units" | "service-cases" | "tools" => Company("inventory.instance.read", &[]),
        "working-time" => Company("registry.working-time.record", &[]),
        "sales-invoices" | "recurring-invoices" => Company("sales.invoice.read", &[]),
        "purchase-orders.sales-stock" | "purchase-orders.lines" => Company(PURCHASE, &[]),
        "goods-receipt" | "goods-receipt.lines" => Company(PURCHASE, &[RESERVATION]),
        "reorder" => Company(PURCHASE, &[RESERVATION, ARTICLE, PARTNER]),
        "warehouses" => Company("inventory.warehouse.read", &[]),
        "warehouse-stock" => Company(STOCK, &["inventory.warehouse-stock.directory.read"]),
        "warehouse-balances" | "stock-run.balances" => Company(STOCK, &[]),
        "stock-run.journal" => Company("inventory.warehouse-stock.journal.read", &[]),
        "stock-counts" => Company("inventory.warehouse-stock.count.read", &[]),
        "stock-threshold" => Company("inventory.stock-threshold.read", &[]),
        "kanban.requests" => Company("inventory.kanban.read", &[]),
        "bom-revisions" | "build-builds" | "build-parts" => Company("manufacturing.plan.read", &[]),
        "build-recent" | "stock-run-used" => Company("manufacturing.stock-run.read", &[]),
        "manufacturing.assembly-orders" => Company("manufacturing.assembly-order.read", &[]),
        "documents" => Company("documents.document.read", &["documents.directory.read"]),
        "documents.files" => Company("documents.document.read", &[]),
        "admin.users" | "admin.roles" => Company(crate::access::MANAGE, &[]),
        "admin.directory-users" | "admin.directory-organizations" => {
            Company("master-data.identity-directory.read", &[])
        }
        "admin.scopes" => Session(&[]),
        "admin.services" | "admin.history" => Session(&["platform.services.read"]),
        "admin.runtime" => Session(&["platform.services.read", "platform.runtime.read"]),
        "admin.logs" | "admin.log-window" => Session(&["platform.logs.read"]),
        "admin.databases" => Session(&["platform.database.read"]),
        "admin.messaging" => Session(&["platform.nats.read"]),
        "admin.consumers" | "admin.health" => Session(&["platform.health.read"]),
        _ if category(key) => Company(ARTICLE, &["master-data.classification.read"]),
        _ => return Err(StatusCode::BAD_REQUEST),
    })
}

// Platform access alone never establishes company membership. The pinned SDK exposes
// the verified principal's memberships via serialization, as in Master Data's session.
pub(crate) fn membership(auth: &Auth, headers: &HeaderMap) -> Result<Scope, StatusCode> {
    #[derive(Deserialize)]
    struct Membership {
        tenant_id: Uuid,
        organization_id: Uuid,
    }
    #[derive(Deserialize)]
    struct Principal {
        grants: Vec<Membership>,
    }
    let principal = auth.authenticate(headers).map_err(crate::denial_status)?;
    let tenant = crate::scope_header(headers, TENANT_HEADER).ok_or(StatusCode::BAD_REQUEST)?;
    let organization =
        crate::scope_header(headers, ORGANIZATION_HEADER).ok_or(StatusCode::BAD_REQUEST)?;
    let verified: Principal = serde_json::to_value(principal.as_ref())
        .and_then(serde_json::from_value)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if !verified
        .grants
        .iter()
        .any(|g| g.tenant_id == tenant && g.organization_id == organization)
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(Scope {
        actor: principal.actor_id(),
        tenant,
        organization,
    })
}

impl Preferences {
    // The list grant permits managing only one's own layout, never the underlying data.
    fn target(&self, headers: &HeaderMap, key: Key) -> Result<(Document, bool), StatusCode> {
        let Path(key) = key.map_err(|_| StatusCode::BAD_REQUEST)?;
        let scope = match access(&key)? {
            Access::Company(first, more) => {
                let authorize = |permission: &str| {
                    self.auth
                        .authorize(headers, permission)
                        .map_err(crate::denial_status)
                };
                let scope = authorize(first)?;
                for permission in more {
                    if authorize(permission)?.actor != scope.actor {
                        return Err(StatusCode::FORBIDDEN);
                    }
                }
                scope
            }
            Access::Session(permissions) => {
                let scope = membership(&self.auth, headers)?;
                for permission in permissions {
                    if self
                        .auth
                        .platform_actor(headers, permission)
                        .map_err(crate::denial_status)?
                        != scope.actor
                    {
                        return Err(StatusCode::FORBIDDEN);
                    }
                }
                scope
            }
        };
        if scope.actor.is_nil() || scope.tenant.is_nil() || scope.organization.is_nil() {
            return Err(StatusCode::FORBIDDEN);
        }
        let attributes = key.starts_with("articles.");
        let id = doc! {
            "tenantId": scope.tenant.to_string(),
            "organizationId": scope.organization.to_string(),
            "actorId": scope.actor.to_string(),
            "list": key,
        };
        Ok((id, attributes))
    }
}

fn valid_columns(columns: &[String], attributes: bool) -> bool {
    let mut seen = HashSet::new();
    columns.len() <= 64
        && columns.iter().all(|id| {
            let valid = if attributes {
                canonical_id(id)
            } else {
                id.len() <= 64
                    && id.starts_with(|c: char| c.is_ascii_alphabetic())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            };
            valid && seen.insert(id)
        })
}

async fn read(
    State(state): State<Arc<Preferences>>,
    key: Key,
    headers: HeaderMap,
) -> Result<Json<Layout>, StatusCode> {
    let (id, attributes) = state.target(&headers, key)?;
    let record = bounded(state.records.find_one(doc! { "_id": id }))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if record.layout.revision < 1 || !valid_columns(&record.layout.columns, attributes) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok(Json(record.layout))
}

async fn save(
    State(state): State<Arc<Preferences>>,
    key: Key,
    request: Request,
) -> Result<Json<Layout>, StatusCode> {
    let (id, attributes) = state.target(request.headers(), key)?;
    let raw: Box<RawValue> = crate::request_json(request).await?;
    // Serde also accepts positional arrays for structs; the wire format is an object.
    let invalid = StatusCode::UNPROCESSABLE_ENTITY;
    if !raw.get().starts_with('{') {
        return Err(invalid);
    }
    let Change {
        expected_revision,
        columns,
    } = serde_json::from_str(raw.get()).map_err(|_| invalid)?;
    if !(0..i32::MAX).contains(&expected_revision) || !valid_columns(&columns, attributes) {
        return Err(invalid);
    }
    let record = Record {
        id,
        layout: Layout {
            revision: expected_revision + 1,
            columns,
        },
    };
    // A unique scoped _id arbitrates first saves. Later writes never upsert.
    if expected_revision == 0 {
        bounded(state.records.insert_one(&record))
            .await
            .map_err(|error| match error.kind.as_ref() {
                ErrorKind::Write(WriteFailure::WriteError(e)) if e.code == 11000 => {
                    StatusCode::CONFLICT
                }
                _ => StatusCode::SERVICE_UNAVAILABLE,
            })?;
    } else {
        let filter = doc! { "_id": record.id.clone(), "layout.revision": expected_revision };
        let result = bounded(state.records.replace_one(filter, &record))
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if result.matched_count == 0 {
            return Err(StatusCode::CONFLICT);
        }
    }
    Ok(Json(record.layout))
}
