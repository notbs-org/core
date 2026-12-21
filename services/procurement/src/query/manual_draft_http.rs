use super::{
    Api, LOOKUP_TIMEOUT, READ_PARTNERS_PERMISSION, SAVE_TIMEOUT, authorize, before, bounded,
    canonical_identity,
};
use crate::{
    manual_drafts::{
        Command, Draft, Failure,
        store::{Decision, Save},
    },
    partners,
    wire::JsonObject,
    wire::canonical_uuid,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    routing::get,
};
use tokio::time::Instant;

const READ_PERMISSION: &str = "procurement.manual-draft.read";
pub(super) const WRITE_PERMISSION: &str = "procurement.manual-draft.write";
const BODY_LIMIT: usize = 8 * 1024;

pub(super) fn routes() -> Router<Api> {
    Router::new().route(
        "/v1/procurement/manual-drafts/{draft_id}",
        get(lookup)
            .post(save)
            .layer(DefaultBodyLimit::max(BODY_LIMIT)),
    )
}

impl From<Failure> for StatusCode {
    fn from(error: Failure) -> Self {
        match error {
            Failure::Invalid => Self::BAD_REQUEST,
            Failure::NotFound => Self::NOT_FOUND,
            Failure::Conflict => Self::CONFLICT,
            Failure::Unavailable => Self::SERVICE_UNAVAILABLE,
        }
    }
}

async fn lookup(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Draft>, StatusCode> {
    let identity = canonical_identity(authorize(&api.auth, &headers, READ_PERMISSION)?, &headers)?;
    let id = canonical_uuid(&id).ok_or(StatusCode::BAD_REQUEST)?;
    bounded(
        &api.operations,
        Instant::now() + LOOKUP_TIMEOUT,
        async move { Ok(Json(api.manual_drafts.get(identity.into(), id).await?)) },
    )
    .await
}

async fn save(
    State(api): State<Api>,
    Path(id): Path<String>,
    request: Request,
) -> Result<(StatusCode, Json<Draft>), StatusCode> {
    let identity = canonical_identity(
        authorize(&api.auth, request.headers(), WRITE_PERMISSION)?,
        request.headers(),
    )?;
    let headers = request.headers().clone();
    let id = canonical_uuid(&id).ok_or(StatusCode::BAD_REQUEST)?;
    let Json(JsonObject(command)) = Json::<JsonObject<Command>>::from_request(request, &api)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    command.validate()?;
    if command.supplier_id().is_some() {
        authorize(&api.auth, &headers, READ_PARTNERS_PERMISSION)?;
    }
    let scope = identity.into();
    let deadline = Instant::now() + SAVE_TIMEOUT;
    bounded(&api.operations, deadline, async move {
        let revision = match api
            .manual_drafts
            .decide(scope, id, identity.actor, &command)
            .await?
        {
            Decision::Replay(draft) => return Ok((StatusCode::OK, Json(*draft))),
            Decision::Create(revision) => revision,
        };
        before(deadline)?;
        let supplier = if let Some(supplier_id) = command.supplier_id() {
            let bearer = headers
                .get(header::AUTHORIZATION)
                .ok_or(StatusCode::UNAUTHORIZED)?;
            let mut suppliers =
                partners::resolve(bearer, scope, std::iter::once(supplier_id)).await?;
            Some(
                suppliers
                    .remove(&supplier_id)
                    .ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
            )
        } else {
            None
        };
        before(deadline)?;
        let saved = api
            .manual_drafts
            .append(scope, id, identity.actor, command, revision, supplier)
            .await?;
        Ok(match saved {
            Save::Created(draft) => (StatusCode::CREATED, Json(draft)),
            Save::Replay(draft) => (StatusCode::OK, Json(draft)),
        })
    })
    .await
}
