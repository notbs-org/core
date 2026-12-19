use super::{Api, LOOKUP_TIMEOUT, SAVE_TIMEOUT, authorize, bounded, purchase_identity};
use crate::{
    Scope,
    budget_policy::JsonObject,
    material_plan::canonical_uuid,
    purchase_batch::ConfirmationLine,
    purchase_store,
    supplier_confirmation::{
        Command, Confirmation, Recorded, Review, ReviewV2, State as ConfirmationState, StateV2,
        Target,
    },
    supplier_confirmation_source::DocumentsOwner,
    supplier_confirmation_store::{CommitmentEvidence, Save},
    terms::RequestedDelivery,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Path, RawQuery, Request, State},
    http::{HeaderMap, StatusCode, header},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::time::Instant;
use uuid::Uuid;

const BODY_LIMIT: usize = 8 * 1024;
const WRITE_PERMISSION: &str = "procurement.purchase-order.confirmation.write";

pub(super) fn routes(documents: Option<Arc<DocumentsOwner>>) -> Router<Api> {
    Router::new()
        .route(
            "/v1/procurement/proposals/by-plan/{plan_id}/purchase-orders/confirmation-preview",
            post(preview).layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route(
            "/v1/procurement/proposals/by-plan/{plan_id}/purchase-orders/{purchase_order_id}/lines/{purchase_line_id}/supplier-confirmation",
            get(current)
                .post(move |state, path, request| apply(state, path, request, documents))
                .layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route(
            "/v2/procurement/proposals/by-plan/{plan_id}/purchase-orders/confirmation-preview",
            post(preview_v2).layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route(
            "/v2/procurement/proposals/by-plan/{plan_id}/purchase-orders/{purchase_order_id}/lines/{purchase_line_id}/supplier-confirmation",
            get(current_v2),
        )
        .route(
            "/v2/procurement/proposals/by-plan/{plan_id}/purchase-orders/{purchase_order_id}/lines/{purchase_line_id}/delivery-reliability",
            get(delivery_reliability),
        )
}

#[derive(Deserialize)]
struct LinePath {
    plan_id: String,
    purchase_order_id: String,
    purchase_line_id: String,
}

impl LinePath {
    fn target(&self) -> Result<Target, StatusCode> {
        let id = |value| canonical_uuid(value).ok_or(StatusCode::BAD_REQUEST);
        Ok(Target {
            plan_id: id(&self.plan_id)?,
            purchase_order_id: id(&self.purchase_order_id)?,
            purchase_line_id: id(&self.purchase_line_id)?,
        })
    }
}

async fn issued_line(
    api: &Api,
    identity: nabs_identity::Scope,
    target: Target,
) -> Result<ConfirmationLine, StatusCode> {
    api.terms
        .purchases()
        .get(identity.into(), target.plan_id)
        .await?
        .issued_line(target.purchase_order_id, target.purchase_line_id)?
        .ok_or(StatusCode::NOT_FOUND)
}

async fn current(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(path): Path<LinePath>,
) -> Result<Json<ConfirmationState>, StatusCode> {
    let identity = purchase_identity(&api.auth, &headers, false)?;
    let target = path.target()?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            issued_line(&api, identity, target).await?;
            Ok(Json(
                api.terms
                    .confirmations()
                    .state(identity.into(), target)
                    .await?,
            ))
        },
    )
    .await
}

async fn current_v2(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(path): Path<LinePath>,
) -> Result<Json<StateV2>, StatusCode> {
    let identity = purchase_identity(&api.auth, &headers, false)?;
    let target = path.target()?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let issued = api
                .terms
                .purchases()
                .issued_record(identity.into(), target.plan_id)
                .await?;
            let line = issued
                .batch()
                .issued_line(target.purchase_order_id, target.purchase_line_id)?
                .ok_or(StatusCode::NOT_FOUND)?;
            Ok(Json(
                verified_state(&api, identity.into(), &issued, &line).await?,
            ))
        },
    )
    .await
}

async fn verified_state(
    api: &Api,
    scope: Scope,
    issued: &purchase_store::Record,
    line: &ConfirmationLine,
) -> Result<StateV2, StatusCode> {
    let target = Target {
        plan_id: issued.batch().plan_id(),
        purchase_order_id: line.purchase_order_id,
        purchase_line_id: line.purchase_line_id,
    };
    let requested = issued.requested_delivery(scope, target)?;
    let current = api
        .terms
        .confirmations()
        .delivery_evidence(
            scope,
            target,
            &line.ordered_pieces,
            issued.batch().issued_at(),
        )
        .await?;
    Ok(StateV2::new(requested, current))
}

#[derive(Serialize)]
struct DeliveryReliability {
    plan_id: Uuid,
    batch_id: Uuid,
    line: ConfirmationLine,
    requested_delivery: Option<RequestedDelivery>,
    original_confirmation: Option<CommitmentEvidence>,
    latest_confirmation: Option<CommitmentEvidence>,
    assessment_version: u32,
    status: &'static str,
    unavailable_sources: [&'static str; 2],
}

async fn delivery_reliability(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(path): Path<LinePath>,
    RawQuery(query): RawQuery,
) -> Result<Json<DeliveryReliability>, StatusCode> {
    let identity = purchase_identity(&api.auth, &headers, false)?;
    let target = path.target()?;
    if query.is_some_and(|query| !query.is_empty()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let scope = identity.into();
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let evidence = reliability_evidence(&api, scope, target).await?;
            Ok(Json(evidence))
        },
    )
    .await
}

async fn reliability_evidence(
    api: &Api,
    scope: Scope,
    target: Target,
) -> Result<DeliveryReliability, StatusCode> {
    let issued = api
        .terms
        .purchases()
        .issued_record(scope, target.plan_id)
        .await?;
    let batch = issued.batch();
    let line = batch
        .issued_line(target.purchase_order_id, target.purchase_line_id)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let requested_delivery = issued.requested_delivery(scope, target)?;
    let (original_confirmation, latest_confirmation) = match api
        .terms
        .confirmations()
        .original_and_latest(scope, target, &line, batch.issued_at())
        .await?
    {
        Some((original, latest)) => (Some(original), Some(latest)),
        None => (None, None),
    };
    Ok(DeliveryReliability {
        plan_id: target.plan_id,
        batch_id: batch.batch_id(),
        line,
        requested_delivery,
        original_confirmation,
        latest_confirmation,
        assessment_version: 1,
        status: "unknown",
        unavailable_sources: [
            "accepted_receipt_timeline_at_cutoff",
            "business_date_cutoff",
        ],
    })
}

async fn apply(
    State(api): State<Api>,
    Path(path): Path<LinePath>,
    request: Request,
    documents: Option<Arc<DocumentsOwner>>,
) -> Result<(StatusCode, Json<Recorded>), StatusCode> {
    let identity = purchase_identity(&api.auth, request.headers(), false)?;
    authorize(&api.auth, request.headers(), WRITE_PERMISSION)?;
    let target = path.target()?;
    let bearer = request.headers().get(header::AUTHORIZATION).cloned();
    let Json(JsonObject(command)) = Json::<JsonObject<Command>>::from_request(request, &api)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    command.validate(target)?;
    let deadline = Instant::now() + SAVE_TIMEOUT;
    if let Some(source) = command.source() {
        documents
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
            .verify(
                identity.into(),
                &bearer.ok_or(StatusCode::UNAUTHORIZED)?,
                target.purchase_order_id,
                source,
                &command.source_excerpt,
            )
            .await?;
    }
    bounded(&api.operations.clone(), deadline, async move {
        command.check_issued_line(&issued_line(&api, identity, target).await?)?;
        match api
            .terms
            .confirmations()
            .save(api.terms.guard(), identity, target, command, deadline)
            .await?
        {
            Save::Created(result) => Ok((StatusCode::CREATED, Json(result))),
            Save::Replay(result) => Ok((StatusCode::OK, Json(result))),
        }
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewRequest {
    text: String,
}

async fn preview(
    State(api): State<Api>,
    Path(plan): Path<String>,
    request: Request,
) -> Result<Json<Review>, StatusCode> {
    let (scope, plan_id, confirmation) = preview_input(&api, &plan, request).await?;
    bounded(
        &api.operations,
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let batch = api.terms.purchases().get(scope, plan_id).await?;
            Ok(Json(confirmation.review(&batch)?))
        },
    )
    .await
}

async fn preview_v2(
    State(api): State<Api>,
    Path(plan): Path<String>,
    request: Request,
) -> Result<Json<ReviewV2>, StatusCode> {
    let (scope, plan_id, confirmation) = preview_input(&api, &plan, request).await?;
    bounded(
        &api.operations.clone(),
        Instant::now() + LOOKUP_TIMEOUT,
        async move {
            let issued = api.terms.purchases().issued_record(scope, plan_id).await?;
            let review = confirmation.review(issued.batch())?;
            let current_confirmation = match review.matched_line() {
                Some(line) => Some(verified_state(&api, scope, &issued, line).await?),
                None => None,
            };
            Ok(Json(ReviewV2 {
                review,
                current_confirmation,
            }))
        },
    )
    .await
}

async fn preview_input(
    api: &Api,
    plan: &str,
    request: Request,
) -> Result<(Scope, Uuid, Confirmation), StatusCode> {
    let identity = purchase_identity(&api.auth, request.headers(), false)?;
    let plan_id = canonical_uuid(plan).ok_or(StatusCode::BAD_REQUEST)?;
    let Json(JsonObject(input)) = Json::<JsonObject<PreviewRequest>>::from_request(request, api)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let confirmation = Confirmation::parse(&input.text).map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok((identity.into(), plan_id, confirmation))
}
