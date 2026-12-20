use super::{
    Api, LOOKUP_TIMEOUT, READ_PARTNERS_PERMISSION, SAVE_TIMEOUT, authorize, before, bounded,
    canonical_identity,
};
use crate::{
    Scope,
    budget_policy::JsonObject,
    master_data,
    material_plan::canonical_uuid,
    partners,
    supplier_quotes::{
        Calculation, Draft, Evidence, Failure, PackRule, Policy, SaveCommand, Terms, UnitRoles,
        store::{DraftView, InsertFailure, Store},
    },
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    routing::{get, post},
};
use nabs_identity::Scope as Identity;
use serde::Serialize;
use tokio::time::Instant;
use uuid::Uuid;

pub(super) const READ: &str = "procurement.supplier-quote-draft.read";
const WRITE: &str = "procurement.supplier-quote-draft.write";
const RULE_READ: &str = "master-data.article-pack-rule.read";
pub(super) const ROLES_READ: &str = "master-data.article-unit-roles.read";
const BODY_LIMIT: usize = 4096;

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route(
            "/v1/procurement/supplier-quote-draft-preview",
            post(|State(api), request| preview(api, request, DraftView::Legacy)),
        )
        .route(
            "/v1/procurement/supplier-quote-draft-preview/policy-versioned",
            post(|State(api), request| preview(api, request, DraftView::PolicyVersioned)),
        )
        .route(
            "/v1/procurement/supplier-quote-drafts/{draft_id}",
            get(|State(api), headers, Path(id)| lookup(api, headers, id, DraftView::Legacy))
                .post(|State(api), Path(id), request| save(api, id, request, DraftView::Legacy)),
        )
        .route(
            "/v1/procurement/supplier-quote-drafts/{draft_id}/policy-versioned",
            get(|State(api), headers, Path(id)| {
                lookup(api, headers, id, DraftView::PolicyVersioned)
            })
            .post(|State(api), Path(id), request| {
                save(api, id, request, DraftView::PolicyVersioned)
            }),
        )
        .route(
            "/v1/procurement/supplier-quote-drafts/{draft_id}/policy-versioned/preview",
            post(|State(api), Path(id), request| {
                review(api, id, request, DraftView::PolicyVersioned)
            }),
        )
        .route(
            "/v1/procurement/supplier-quote-drafts/{draft_id}/configured-units",
            get(|State(api), headers, Path(id)| {
                lookup(api, headers, id, DraftView::ConfiguredUnits)
            })
            .post(|State(api), Path(id), request| {
                save(api, id, request, DraftView::ConfiguredUnits)
            }),
        )
        .route(
            "/v1/procurement/supplier-quote-drafts/{draft_id}/configured-units/preview",
            post(|State(api), Path(id), request| {
                review(api, id, request, DraftView::ConfiguredUnits)
            }),
        )
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
}

impl From<Failure> for StatusCode {
    fn from(error: Failure) -> Self {
        match error {
            Failure::Invalid => Self::UNPROCESSABLE_ENTITY,
            Failure::NotFound => Self::NOT_FOUND,
            Failure::Conflict => Self::CONFLICT,
            Failure::Unavailable => Self::SERVICE_UNAVAILABLE,
        }
    }
}

fn writer(
    api: &Api,
    headers: &HeaderMap,
    view: DraftView,
) -> Result<(Identity, HeaderValue), StatusCode> {
    let identity = canonical_identity(authorize(&api.auth, headers, WRITE)?, headers)?;
    let evidence_permission = match view {
        DraftView::Legacy | DraftView::PolicyVersioned => RULE_READ,
        DraftView::ConfiguredUnits => ROLES_READ,
    };
    authorize(&api.auth, headers, evidence_permission)?;
    authorize(&api.auth, headers, READ_PARTNERS_PERMISSION)?;
    let bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    Ok((identity, bearer.clone()))
}

fn store(api: &Api, view: DraftView) -> Store {
    match view {
        DraftView::Legacy | DraftView::PolicyVersioned => &api.supplier_quotes,
        DraftView::ConfiguredUnits => &api.configured_supplier_quotes,
    }
    .clone()
}

async fn lookup(
    api: Api,
    headers: HeaderMap,
    id: String,
    view: DraftView,
) -> Result<Json<Draft>, StatusCode> {
    let identity = canonical_identity(authorize(&api.auth, &headers, READ)?, &headers)?;
    let id = canonical_uuid(&id).ok_or(StatusCode::BAD_REQUEST)?;
    let store = store(&api, view);
    bounded(
        &api.operations,
        Instant::now() + LOOKUP_TIMEOUT,
        async move { Ok(Json(store.get(identity.into(), id, view).await?)) },
    )
    .await
}

async fn preview(
    api: Api,
    request: Request,
    view: DraftView,
) -> Result<Json<Calculation>, StatusCode> {
    let (identity, bearer) = writer(&api, request.headers(), view)?;
    let terms = body(request, &api).await?;
    bounded(
        &api.operations,
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            calculate(terms, None, &bearer, identity.into(), view)
                .await
                .map(Json)
        },
    )
    .await
}

#[derive(Serialize)]
struct Review {
    calculation: Calculation,
    review_token: String,
}

async fn review(
    api: Api,
    id: String,
    request: Request,
    view: DraftView,
) -> Result<Json<Review>, StatusCode> {
    let (identity, bearer) = writer(&api, request.headers(), view)?;
    let id = canonical_uuid(&id).ok_or(StatusCode::BAD_REQUEST)?;
    let terms = body(request, &api).await?;
    let key = api.supplier_quote_review_key.ok_or(Failure::Unavailable)?;
    bounded(
        &api.operations,
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let calculation = calculate(terms, None, &bearer, identity.into(), view).await?;
            let review_token = key.issue(identity, id, &calculation)?;
            Ok(Json(Review {
                calculation,
                review_token,
            }))
        },
    )
    .await
}

async fn body<T: serde::de::DeserializeOwned>(
    request: Request,
    api: &Api,
) -> Result<T, StatusCode> {
    let Json(JsonObject(value)) = Json::<JsonObject<T>>::from_request(request, api)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(value)
}

async fn save(
    api: Api,
    id: String,
    request: Request,
    view: DraftView,
) -> Result<(StatusCode, Json<Draft>), StatusCode> {
    let (identity, bearer) = writer(&api, request.headers(), view)?;
    let id = canonical_uuid(&id).ok_or(StatusCode::BAD_REQUEST)?;
    let command = match view {
        DraftView::Legacy => SaveCommand::Legacy(body(request, &api).await?),
        DraftView::PolicyVersioned | DraftView::ConfiguredUnits => {
            SaveCommand::Reviewed(body(request, &api).await?)
        }
    };
    if matches!(&command, SaveCommand::Legacy(command) if command.rule_revision < 1) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let scope = identity.into();
    let deadline = Instant::now() + SAVE_TIMEOUT;
    let store = store(&api, view);
    let review_key = api.supplier_quote_review_key;
    bounded(&api.operations, deadline, async move {
        // Check the saved receipt before consulting any mutable owner evidence.
        if let Some(saved) = store.replay(scope, id, identity.actor, &command).await? {
            return Ok((StatusCode::OK, Json(saved)));
        }
        before(deadline)?;
        let (calculation, review_token) = match &command {
            SaveCommand::Legacy(command) => (
                calculate(
                    command.terms.clone(),
                    Some((command.rule_id, command.rule_revision)),
                    &bearer,
                    scope,
                    view,
                )
                .await?,
                None,
            ),
            SaveCommand::Reviewed(command) => {
                let key = review_key.ok_or(Failure::Unavailable)?;
                let current = calculate(command.terms.clone(), None, &bearer, scope, view)
                    .await
                    .map_err(|status| match status {
                        StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY => {
                            StatusCode::CONFLICT
                        }
                        other => other,
                    })?;
                key.verify(identity, id, &current, &command.review_token)?;
                (current, Some(command.review_token))
            }
        };
        before(deadline)?;
        match store
            .insert(scope, id, identity.actor, calculation, review_token)
            .await
        {
            Ok(saved) => Ok((StatusCode::CREATED, Json(saved))),
            Err(InsertFailure::Duplicate) => {
                let saved = store
                    .replay(scope, id, identity.actor, &command)
                    .await?
                    .ok_or(Failure::Unavailable)?;
                Ok((StatusCode::OK, Json(saved)))
            }
            Err(InsertFailure::Unavailable) => Err(StatusCode::SERVICE_UNAVAILABLE),
        }
    })
    .await
}

async fn calculate(
    terms: Terms,
    expected: Option<(Uuid, i32)>,
    bearer: &HeaderValue,
    scope: Scope,
    view: DraftView,
) -> Result<Calculation, StatusCode> {
    let (evidence, suppliers) = tokio::join!(
        async {
            let article = terms.article_id;
            if view == DraftView::ConfiguredUnits {
                let roles: UnitRoles =
                    article_evidence(article, "unit-roles", bearer, scope).await?;
                roles.validate(scope, article)?;
                return Ok(Evidence::UnitRoles(roles));
            }
            let rule: PackRule =
                article_evidence(article, "purchase-pack-rule", bearer, scope).await?;
            rule.validate(scope, article)?;
            if expected.is_some_and(|expected| expected != (rule.rule_id, rule.revision)) {
                return Err(StatusCode::CONFLICT);
            }
            Ok(Evidence::PackRule(rule))
        },
        async {
            partners::resolve(bearer, scope, std::iter::once(terms.supplier_id))
                .await
                .map_err(|error| match error {
                    partners::Failure::Invalid => StatusCode::UNPROCESSABLE_ENTITY,
                    other => other.into(),
                })
        }
    );
    let evidence = evidence?;
    let supplier = suppliers?
        .remove(&terms.supplier_id)
        .ok_or(Failure::Unavailable)?;
    let policy = match view {
        DraftView::Legacy => Policy::HalfEven,
        DraftView::PolicyVersioned | DraftView::ConfiguredUnits => Policy::HalfUp,
    };
    terms
        .calculate(evidence, supplier, policy)
        .map_err(Into::into)
}

pub(super) async fn article_evidence<T: serde::de::DeserializeOwned>(
    article: Uuid,
    path: &str,
    bearer: &HeaderValue,
    scope: Scope,
) -> Result<T, StatusCode> {
    let body = master_data::get(
        bearer,
        scope,
        format!("/v1/articles/{article}/{path}"),
        None,
    )
    .await?
    .ok_or(Failure::NotFound)?;
    let JsonObject(evidence) = serde_json::from_slice(&body).map_err(|_| Failure::Unavailable)?;
    Ok(evidence)
}
