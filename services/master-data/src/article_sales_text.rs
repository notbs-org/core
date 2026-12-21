//! The sales text of an Article: what a customer reads about it on a quotation line. It is a
//! template: clients offer it when a line gets a text and the line keeps its own copy, so
//! changing it here never changes a document. It is read on its own, not with the Article.
use crate::{
    article_pack_rules::article_id,
    domain::Scope,
    http::{authorize, problem, unavailable},
    store::Store,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::get,
};
use mongodb::bson::{doc, to_bson};
use nabs_identity::Auth;
use nabs_values::FormattedText;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const READ: &str = "master-data.article.read";
const WRITE: &str = "master-data.article-commercial.write";

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    let permit = |permission| middleware::from_fn_with_state((auth.clone(), permission), authorize);
    Router::new().route(
        "/v1/articles/{id}/sales-text",
        get(find)
            .layer(permit(READ))
            // A text of 2000 characters with escapes is larger than the other commands.
            .merge(
                axum::routing::put(set)
                    .layer(axum::extract::DefaultBodyLimit::max(16 * 1024))
                    .layer(permit(WRITE)),
            ),
    )
}

/// The stored text, with who changed it last.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct SalesText {
    text: FormattedText,
    updated_at: String,
    #[serde(with = "uuid::serde::hyphenated")]
    updated_by: Uuid,
}

/// The Article's revision and its text, if it has one.
#[derive(Serialize)]
struct View {
    article_id: Uuid,
    revision: u32,
    #[serde(flatten)]
    saved: Option<SalesText>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetText {
    expected_revision: u32,
    /// `null` removes the text.
    #[serde(deserialize_with = "Option::deserialize")]
    text: Option<String>,
}

async fn find(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Response {
    let Some(id) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    match store.get(scope, id).await {
        Ok(Some(article)) => Json(View {
            article_id: id,
            revision: article.revision,
            saved: article.sales_text,
        })
        .into_response(),
        Ok(None) => problem(StatusCode::NOT_FOUND, "Article not found"),
        Err(error) => unavailable("find_article_sales_text", error),
    }
}

async fn set(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    body: Result<Json<SetText>, JsonRejection>,
) -> Response {
    const OPERATION: &str = "set_article_sales_text";
    let Some(id) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    let Json(command) = match body {
        Ok(body) => body,
        Err(rejection) => return problem(rejection.status(), "Invalid JSON request"),
    };
    if command.expected_revision == 0 || command.expected_revision == u32::MAX {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid expected revision",
        );
    }
    let update = match command.text.map(FormattedText::try_from).transpose() {
        Ok(None) => doc! { "$unset": { "sales_text": "" }, "$inc": { "revision": 1 } },
        Ok(Some(text)) => {
            let saved = SalesText {
                text,
                updated_at: crate::article_management::now(),
                updated_by: scope.actor,
            };
            let Ok(saved) = to_bson(&saved) else {
                return problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Cannot encode Article sales text",
                );
            };
            doc! { "$set": { "sales_text": saved }, "$inc": { "revision": 1 } }
        }
        Err(error) => {
            return problem(StatusCode::UNPROCESSABLE_ENTITY, rejected(error));
        }
    };
    let mut filter = Store::scoped_id(scope, id);
    filter.insert("revision", i64::from(command.expected_revision));
    let updated = store
        .articles()
        .find_one_and_update(filter, update)
        .return_document(mongodb::options::ReturnDocument::After)
        .await;
    match updated {
        Ok(Some(article)) => Json(View {
            article_id: id,
            revision: article.revision,
            saved: article.sales_text,
        })
        .into_response(),
        Ok(None) => match store.get(scope, id).await {
            Ok(Some(_)) => problem(StatusCode::CONFLICT, "Article revision no longer matches"),
            Ok(None) => problem(StatusCode::NOT_FOUND, "Article not found"),
            Err(error) => unavailable(OPERATION, error),
        },
        Err(error) => unavailable(OPERATION, error),
    }
}

fn rejected(error: nabs_values::TextError) -> &'static str {
    use nabs_values::TextError;
    match error {
        TextError::Empty => "The sales text is empty; send null to remove it",
        TextError::TooLong => "The sales text is longer than 2000 characters",
        TextError::ControlCharacter => "The sales text has control characters",
        TextError::Html => "The sales text has HTML; use **bold**, *italic* and lists",
        TextError::Link => "The sales text has a link or an image",
    }
}
