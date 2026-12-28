//! Merging a duplicate into the record a person keeps, from the list of likely duplicates.
//!
//! Kept simple and safe: no reference in another service is rewritten, and nothing is deleted.
//! A duplicate Article becomes obsolete with the kept one as its approved, preferred
//! replacement, so documents that name it stay readable and point to its successor; its tags
//! and pictures move over. A duplicate partner is marked as merged into the kept one, leaves
//! the lists and searches, and its tags move over; the kept partner lists what was merged
//! into it and is the preferred supplier of the duplicate's Articles. Repeating a merge
//! answers the same.
use crate::{
    article_images, article_management, article_substitution,
    domain::Scope,
    http::{authorize, problem, unavailable},
    partners::contacts,
    store::Store,
};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::post,
};
use mongodb::{
    ClientSession,
    bson::{self, Bson, Document, doc},
};
use nabs_identity::Auth;
use nabs_record_tags::{RecordTags, TagChange};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::time::timeout;
use uuid::Uuid;

pub(crate) const ARTICLE_MERGE: &str = "master-data.article.merge";
pub(crate) const PARTNER_MERGE: &str = "master-data.partner.merge";
const DEADLINE: Duration = Duration::from_secs(10);
const MAX_TAGS: usize = 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Merge {
    duplicate_id: Uuid,
    kept_id: Uuid,
}

#[derive(Clone, Serialize)]
struct Side {
    id: Uuid,
    /// SKU or partner code.
    code: String,
    name: String,
}

#[derive(Serialize)]
struct Merged {
    kept: Side,
    merged: Side,
    /// Tags of the duplicate the kept record now carries too.
    moved_tags: usize,
    /// Pictures that moved (Articles only).
    moved_images: usize,
    /// True when the duplicate was already merged into the kept record.
    replayed: bool,
}

/// A refusal raised inside a transaction, so the transaction is aborted.
#[derive(Debug)]
struct Refused(&'static str);

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for Refused {}

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    let permit = |permission| middleware::from_fn_with_state((auth.clone(), permission), authorize);
    Router::new()
        .route(
            "/v1/articles:merge",
            post(articles)
                .layer(DefaultBodyLimit::max(1024))
                .layer(permit(ARTICLE_MERGE)),
        )
        .route(
            "/v1/partners:merge",
            post(partners)
                .layer(DefaultBodyLimit::max(1024))
                .layer(permit(PARTNER_MERGE)),
        )
}

fn command(body: Result<Json<Merge>, JsonRejection>) -> Result<Merge, Box<Response>> {
    let Json(command) =
        body.map_err(|error| Box::new(problem(error.status(), "Invalid JSON request")))?;
    if command.duplicate_id == command.kept_id
        || command.duplicate_id.is_nil()
        || command.kept_id.is_nil()
    {
        return Err(Box::new(problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Name two different records",
        )));
    }
    Ok(command)
}

fn side(row: &Document, code: &str) -> Option<Side> {
    Some(Side {
        id: Uuid::try_parse(row.get_str("_id").ok()?).ok()?,
        code: row.get_str(code).ok()?.to_owned(),
        name: row.get_str("name").ok()?.to_owned(),
    })
}

/// The duplicate's tags the kept record does not carry yet, as many as it still holds.
async fn move_tags(
    tags: &RecordTags,
    scope: Scope,
    duplicate: Uuid,
    kept: Uuid,
) -> Result<usize, Box<Response>> {
    let ids = [duplicate.to_string(), kept.to_string()];
    let mut found = tags
        .of(scope.tenant, scope.organization, ids.iter().cloned())
        .await
        .map_err(|error| Box::new(unavailable("merge_tags", error)))?;
    let from = found.remove(&ids[0]).unwrap_or_default();
    let have = found.remove(&ids[1]).unwrap_or_default();
    let combined = nabs_record_tags::changed(&have, &from, &[]);
    let add: Vec<String> = combined
        .into_iter()
        .skip(have.len())
        .take(MAX_TAGS.saturating_sub(have.len()))
        .collect();
    if add.is_empty() {
        return Ok(0);
    }
    let change = TagChange {
        ids: vec![ids[1].clone()],
        add,
        remove: Vec::new(),
    }
    .validate()
    .map_err(|detail| Box::new(problem(StatusCode::UNPROCESSABLE_ENTITY, detail)))?;
    let count = change.add.len();
    tags.apply(scope.tenant, scope.organization, &change)
        .await
        .map_err(|refusal| Box::new(refusal.into_response()))?;
    Ok(count)
}

/// The duplicate's commercial roles the kept partner does not have yet.
fn missing_roles(duplicate: &Document, kept: &Document) -> Vec<Bson> {
    let roles = |row: &Document| row.get_array("roles").cloned().unwrap_or_default();
    let have = roles(kept);
    let mut missing = roles(duplicate);
    missing.retain(|role| !have.contains(role));
    missing
}

fn lifecycle(row: &Document) -> &str {
    row.get_document("management")
        .and_then(|management| management.get_str("lifecycle"))
        .unwrap_or("active")
}

async fn approved(store: &Store, scope: Scope, replaced: Uuid, replacement: Uuid) -> bool {
    let mut pair = Store::scope_selector(scope);
    pair.insert("replaced_article_id", replaced.to_string());
    pair.insert("replacement_article_id", replacement.to_string());
    pair.insert("status", "approved");
    matches!(
        store
            .database()
            .collection::<Document>("article_substitutions")
            .find_one(pair)
            .await,
        Ok(Some(_))
    )
}

async fn merge_articles(
    store: &Store,
    scope: Scope,
    duplicate: &Side,
    kept: &Side,
    session: &mut ClientSession,
) -> mongodb::error::Result<usize> {
    let refused = |detail| mongodb::error::Error::custom(Refused(detail));
    let reason = format!("Duplicate of {}, merged", kept.code);
    if let Err(detail) =
        article_substitution::approve_in(store, scope, duplicate.id, kept.id, reason, session)
            .await?
    {
        return Err(refused(detail));
    }
    let reason = format!("Merged into {}", kept.code);
    match article_management::retire_in(store, scope, duplicate.id, reason, session).await? {
        article_management::Outcome::Done(_) => {}
        article_management::Outcome::Missing => return Err(refused("Article not found")),
        article_management::Outcome::Stale => {
            return Err(refused("The Article changed meanwhile; try again"));
        }
        article_management::Outcome::Rejected(detail) => return Err(refused(detail)),
    }
    article_images::move_in(store, scope, duplicate.id, kept.id, session).await
}

async fn articles(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    body: Result<Json<Merge>, JsonRejection>,
) -> Response {
    let command = match command(body) {
        Ok(command) => command,
        Err(response) => return *response,
    };
    let run = async {
        let mut rows = Vec::new();
        for id in [command.duplicate_id, command.kept_id] {
            let row = store
                .articles()
                .clone_with_type::<Document>()
                .find_one(Store::scoped_id(scope, id))
                .projection(doc! { "sku": 1, "name": 1, "management.lifecycle": 1 })
                .await
                .map_err(|error| unavailable("merge_articles", error))?;
            let Some(row) = row else {
                return Err(problem(StatusCode::NOT_FOUND, "Article not found"));
            };
            rows.push(row);
        }
        let (Some(duplicate), Some(kept)) = (side(&rows[0], "sku"), side(&rows[1], "sku")) else {
            return Err(problem(StatusCode::NOT_FOUND, "Article not found"));
        };
        let merged = |moved_tags, moved_images, replayed| Merged {
            kept: kept.clone(),
            merged: duplicate.clone(),
            moved_tags,
            moved_images,
            replayed,
        };
        if lifecycle(&rows[0]) == "obsolete" {
            if approved(&store, scope, duplicate.id, kept.id).await {
                return Ok(merged(0, 0, true));
            }
            return Err(problem(
                StatusCode::CONFLICT,
                "The duplicate is already obsolete",
            ));
        }
        if matches!(lifecycle(&rows[1]), "obsolete" | "blocked") {
            return Err(problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Keep an Article that is not obsolete or blocked",
            ));
        }
        let moved_tags = move_tags(store.article_tags(), scope, duplicate.id, kept.id)
            .await
            .map_err(|response| *response)?;
        let mut session = store
            .database()
            .client()
            .start_session()
            .await
            .map_err(|error| unavailable("merge_articles", error))?;
        let moved_images = session
            .start_transaction()
            .and_run(
                (&store, &duplicate, &kept),
                move |session, (store, duplicate, kept)| {
                    Box::pin(merge_articles(store, scope, duplicate, kept, session))
                },
            )
            .await;
        match moved_images {
            Ok(moved_images) => Ok(merged(moved_tags, moved_images, false)),
            Err(error) => match error.get_custom::<Refused>() {
                Some(Refused(detail)) => Err(problem(StatusCode::UNPROCESSABLE_ENTITY, detail)),
                None => Err(unavailable("merge_articles", error)),
            },
        }
    };
    match timeout(DEADLINE, run).await {
        Ok(Ok(merged)) => Json(merged).into_response(),
        Ok(Err(response)) => response,
        Err(error) => unavailable("merge_articles", mongodb::error::Error::custom(error)),
    }
}

async fn partners(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    body: Result<Json<Merge>, JsonRejection>,
) -> Response {
    let command = match command(body) {
        Ok(command) => command,
        Err(response) => return *response,
    };
    let collection = store.database().collection::<Document>("partners");
    let run = async {
        let mut rows = Vec::new();
        for id in [command.duplicate_id, command.kept_id] {
            let row = collection
                .find_one(Store::scoped_id(scope, id))
                .projection(doc! {
                    "code": 1, "name": 1, "roles": 1, "revision": 1, "merged_into": 1,
                    "contacts": 1, "profile.contact": 1,
                })
                .await
                .map_err(|error| unavailable("merge_partners", error))?;
            let Some(row) = row else {
                return Err(problem(StatusCode::NOT_FOUND, "Partner not found"));
            };
            rows.push(row);
        }
        let (Some(duplicate), Some(kept)) = (side(&rows[0], "code"), side(&rows[1], "code")) else {
            return Err(problem(StatusCode::NOT_FOUND, "Partner not found"));
        };
        let merged = |moved_tags, replayed| Merged {
            kept: kept.clone(),
            merged: duplicate.clone(),
            moved_tags,
            moved_images: 0,
            replayed,
        };
        let into = |row: &Document| {
            row.get_document("merged_into")
                .ok()
                .and_then(|into| into.get_str("id").ok())
                .map(str::to_owned)
        };
        match into(&rows[0]) {
            Some(id) if id == kept.id.to_string() => return Ok(merged(0, true)),
            Some(_) => {
                return Err(problem(
                    StatusCode::CONFLICT,
                    "The duplicate was already merged into another partner",
                ));
            }
            None => {}
        }
        if into(&rows[1]).is_some() {
            return Err(problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Keep a partner that was not merged itself",
            ));
        }
        let revision = rows[0]
            .get_i32("revision")
            .map(i64::from)
            .or_else(|_| rows[0].get_i64("revision"))
            .unwrap_or_default();
        let moved_tags = move_tags(store.partner_tags(), scope, duplicate.id, kept.id)
            .await
            .map_err(|response| *response)?;
        let roles = missing_roles(&rows[0], &rows[1]);
        // Who one talks to at the duplicate is who one talks to at the partner kept.
        let contacts = contacts::joined(contacts::stored(&rows[1]), contacts::stored(&rows[0]));
        if !roles.is_empty() || contacts.is_some() {
            let mut fields = doc! { "updated_by": scope.actor.to_string() };
            if let Some(contacts) = contacts {
                let contacts = bson::to_bson(&contacts).map_err(|error| {
                    unavailable("merge_partners", mongodb::error::Error::custom(error))
                })?;
                fields.insert("contacts", contacts);
            }
            let mut filter = Store::scoped_id(scope, kept.id);
            filter.insert("merged_into", doc! { "$exists": false });
            let updated = collection
                .update_one(
                    filter,
                    doc! {
                        "$addToSet": { "roles": { "$each": roles } },
                        "$set": fields,
                        "$inc": { "revision": 1 },
                    },
                )
                .await
                .map_err(|error| unavailable("merge_partners", error))?;
            if updated.matched_count == 0 {
                return Err(problem(
                    StatusCode::CONFLICT,
                    "The partner changed meanwhile; try again",
                ));
            }
        }
        // Purchasing takes the supplier from the Article: nobody orders from the duplicate again.
        let supplier = "commercial.preferred_supplier.partner_id";
        let mut filter = Store::scope_selector(scope);
        filter.insert(supplier, duplicate.id.to_string());
        store
            .articles()
            .update_many(
                filter,
                doc! { "$set": { supplier: kept.id.to_string() }, "$inc": { "revision": 1 } },
            )
            .await
            .map_err(|error| unavailable("merge_partners", error))?;
        let mut filter = Store::scoped_id(scope, duplicate.id);
        filter.insert("revision", revision);
        filter.insert("merged_into", doc! { "$exists": false });
        let updated = collection
            .update_one(
                filter,
                doc! {
                    "$set": {
                        "merged_into": {
                            "id": kept.id.to_string(),
                            "code": &kept.code,
                            "name": &kept.name,
                            "at": article_management::now(),
                            "by": scope.actor.to_string(),
                        },
                        "updated_by": scope.actor.to_string(),
                    },
                    "$inc": { "revision": 1 },
                },
            )
            .await
            .map_err(|error| unavailable("merge_partners", error))?;
        if updated.matched_count == 0 {
            return Err(problem(
                StatusCode::CONFLICT,
                "The partner changed meanwhile; try again",
            ));
        }
        Ok(merged(moved_tags, false))
    };
    match timeout(DEADLINE, run).await {
        Ok(Ok(merged)) => Json(merged).into_response(),
        Ok(Err(response)) => response,
        Err(error) => unavailable("merge_partners", mongodb::error::Error::custom(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_merge_names_two_different_records() {
        let same = Uuid::from_u128(1);
        let body = Ok(Json(Merge {
            duplicate_id: same,
            kept_id: same,
        }));
        assert_eq!(
            command(body).err().map(|response| response.status()),
            Some(StatusCode::UNPROCESSABLE_ENTITY)
        );
        let body = Ok(Json(Merge {
            duplicate_id: Uuid::from_u128(1),
            kept_id: Uuid::from_u128(2),
        }));
        assert!(command(body).is_ok());
    }

    #[test]
    fn a_partner_side_reads_code_and_name() {
        let row = doc! { "_id": Uuid::from_u128(3).to_string(), "code": "K-1", "name": "Muster" };
        let side = side(&row, "code").unwrap();
        assert_eq!((side.code.as_str(), side.name.as_str()), ("K-1", "Muster"));
        assert_eq!(lifecycle(&doc! {}), "active");
    }

    #[test]
    fn the_kept_partner_misses_only_roles_it_does_not_have() {
        let customer = doc! { "roles": ["customer"] };
        let both = doc! { "roles": ["customer", "supplier"] };
        assert_eq!(missing_roles(&both, &customer), [Bson::from("supplier")]);
        assert!(missing_roles(&customer, &both).is_empty());
    }
}
