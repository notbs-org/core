use super::{
    Api, LOOKUP_TIMEOUT, authorize, bounded, canonical_identity,
    manual_draft_http::WRITE_PERMISSION,
};
use crate::{
    manual_drafts::{Command, MissingDetail},
    master_data::articles::{self, Candidate, Resolution},
    wire::JsonObject,
    wire::canonical_id,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Request, State},
    http::{StatusCode, header},
    routing::post,
};
use nabs_identity::Scope;
use procurement::purchase_intent::{ArticleLookup, Intent, InvalidIntent};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use uuid::Uuid;

const BODY_LIMIT: usize = 4 * 1024;
const ARTICLE_READ: &str = "master-data.article.read";
// SaveManualDraft only accepts six whole digits.
const MAX_PIECES: u32 = 999_999;

pub(super) fn routes() -> Router<Api> {
    Router::new().route(
        "/v1/procurement/manual-draft-preview",
        post(preview).layer(DefaultBodyLimit::max(BODY_LIMIT)),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewRequest {
    #[serde(rename = "origin")]
    _origin: Origin,
    #[serde(with = "canonical_id")]
    draft_id: Uuid,
    #[serde(with = "canonical_id")]
    command_id: Uuid,
    input: JsonObject<Input>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Origin {
    Manual,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Text { text: String },
    ExactName { name: String, quantity: u32 },
    ExactSku { sku: String, quantity: u32 },
    FreeText { description: String, quantity: u32 },
}

impl Input {
    fn article_intent(&self) -> Result<Intent<'_>, InvalidIntent> {
        match self {
            Self::Text { text } => Intent::parse(text),
            Self::ExactName { name, quantity } => {
                Intent::new(ArticleLookup::ExactName(name), *quantity)
            }
            Self::ExactSku { sku, quantity } => {
                Intent::new(ArticleLookup::ExactSku(sku), *quantity)
            }
            Self::FreeText { .. } => Err(InvalidIntent::UnsupportedSyntax),
        }
    }
}

#[derive(Serialize)]
struct Preview {
    tenant_id: Uuid,
    organization_id: Uuid,
    actor_id: Uuid,
    quantity: String,
    unit: &'static str,
    resolution: Review,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Review {
    ExactArticle {
        article: Candidate,
        proposal: Proposal,
    },
    FreeText {
        proposal: Proposal,
    },
    NoMatch,
    Ambiguous {
        candidates: Vec<Candidate>,
        has_more: bool,
    },
}

#[derive(Serialize)]
struct Proposal {
    draft_id: Uuid,
    missing_details: [MissingDetail; 2],
    command: Command,
}

async fn preview(State(api): State<Api>, request: Request) -> Result<Json<Preview>, StatusCode> {
    let headers = request.headers().clone();
    let identity = canonical_identity(authorize(&api.auth, &headers, WRITE_PERMISSION)?, &headers)?;
    let Json(JsonObject(PreviewRequest {
        draft_id,
        command_id,
        input: JsonObject(input),
        ..
    })) = Json::<JsonObject<PreviewRequest>>::from_request(request, &api)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;

    let propose = |description, quantity| {
        Ok::<_, StatusCode>(Proposal {
            draft_id,
            missing_details: [MissingDetail::Supplier, MissingDetail::Price],
            command: Command::proposed_create(command_id, description, quantity)?,
        })
    };
    let (quantity, resolution) = if let Input::FreeText {
        description,
        quantity,
    } = input
    {
        let quantity = pieces(quantity)?;
        let proposal = propose(description, quantity.clone())?;
        (quantity, Review::FreeText { proposal })
    } else {
        authorize(&api.auth, &headers, ARTICLE_READ)?;
        let bearer = headers
            .get(header::AUTHORIZATION)
            .cloned()
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let (quantity, article) = bounded(
            &api.operations,
            Instant::now() + LOOKUP_TIMEOUT,
            async move {
                let intent = input
                    .article_intent()
                    .map_err(|_| StatusCode::BAD_REQUEST)?;
                let quantity = pieces(intent.pieces())?;
                let article = articles::lookup(&bearer, identity.into(), intent.article()).await?;
                Ok((quantity, article))
            },
        )
        .await?;
        let resolution = match article {
            Resolution::Exact(article) => Review::ExactArticle {
                proposal: propose(article.name.clone(), quantity.clone())?,
                article,
            },
            Resolution::NoMatch => Review::NoMatch,
            Resolution::Ambiguous {
                candidates,
                has_more,
            } => Review::Ambiguous {
                candidates,
                has_more,
            },
        };
        (quantity, resolution)
    };
    Ok(Json(Preview::new(identity, quantity, resolution)))
}

fn pieces(quantity: u32) -> Result<String, StatusCode> {
    if !(1..=MAX_PIECES).contains(&quantity) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(quantity.to_string())
}

impl Preview {
    fn new(identity: Scope, quantity: String, resolution: Review) -> Self {
        Self {
            tenant_id: identity.tenant,
            organization_id: identity.organization,
            actor_id: identity.actor,
            quantity,
            unit: procurement::values::count_unit(),
            resolution,
        }
    }
}
