//! `GET /v1/partners:next-code?role=customer` proposes the next customer or supplier number: one
//! after the highest of the numbering most partners of that role have. Nothing is reserved; who
//! registers it first has it.
use super::{Role, collection, valid_code};
use crate::{
    http::{problem, unavailable},
    next_sku::after,
    store::Store,
};
use axum::{
    Extension, Json,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use mongodb::bson::{Document, doc};
use nabs_identity::Scope;
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Wanted {
    role: Role,
}

/// Counts the partners of the role by what their codes begin with; codes that end in no number
/// count together, without a prefix. The highest number is that of all partners, because a code
/// is taken whatever the role.
fn numberings(scope: Scope, role: Role) -> Vec<Document> {
    let captured = |index: i32| doc! {"$arrayElemAt": ["$found.captures", index]};
    vec![
        doc! {"$match": {
            "tenant_id": scope.tenant.to_string(),
            "organization_id": scope.organization.to_string(),
        }},
        doc! {"$project": {
            "_id": 0,
            "mine": {"$cond": [{"$in": [role.as_str(), "$roles"]}, 1, 0]},
            "found": {"$regexFind": {"input": "$code", "regex": "^(|.*[^0-9])([0-9]{1,15})$"}},
        }},
        doc! {"$project": {
            "mine": 1,
            "prefix": {"$ifNull": [captured(0), null]},
            "digits": {"$ifNull": [captured(1), "0"]},
        }},
        doc! {"$group": {
            "_id": "$prefix",
            "used": {"$sum": "$mine"},
            "highest": {"$max": {
                "number": {"$toLong": "$digits"},
                "width": {"$strLenBytes": "$digits"},
            }},
        }},
        doc! {"$sort": {"used": -1, "_id": -1}},
        doc! {"$limit": 1},
    ]
}

/// The code after the highest of this numbering; none when most codes end in no number.
fn next(numbering: &Document) -> Option<String> {
    let prefix = numbering.get_str("_id").ok()?;
    if numbering.get_i32("used").ok()? == 0 {
        return None;
    }
    let highest = numbering.get_document("highest").ok()?;
    let width = usize::try_from(highest.get_i32("width").ok()?).ok()?;
    after(prefix, Some((highest.get_i64("number").ok()?, width))).filter(|code| valid_code(code))
}

pub(crate) async fn propose(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    query: Result<Query<Wanted>, QueryRejection>,
) -> Response {
    let Ok(Query(Wanted { role })) = query else {
        return problem(
            StatusCode::BAD_REQUEST,
            "Provide the role, customer or supplier",
        );
    };
    let found = async {
        let mut rows = collection(store.database())
            .aggregate(numberings(scope, role))
            .max_time(Duration::from_secs(2))
            .await?;
        if rows.advance().await? {
            return rows.deserialize_current().map(Some);
        }
        Ok(None)
    };
    match found.await {
        Ok(found) => Json(json!({"code": found.as_ref().and_then(next)})).into_response(),
        Err(error) => unavailable("next_partner_code", error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::Bson;

    #[test]
    fn a_numbering_continues_and_names_do_not() {
        let numbering = |prefix: Bson, used: i32, number: i64, width: i32| {
            next(&doc! {
                "_id": prefix, "used": used, "highest": {"number": number, "width": width}
            })
        };
        let prefix = |text: &str| Bson::from(text);
        assert_eq!(
            numbering(prefix("K-"), 3, 10_006, 5).as_deref(),
            Some("K-10007")
        );
        assert_eq!(numbering(prefix(""), 1, 99, 3).as_deref(), Some("100"));
        assert_eq!(numbering(Bson::Null, 3, 0, 1), None);
        // Only suppliers have codes yet.
        assert_eq!(numbering(prefix("L-"), 0, 4, 3), None);
    }
}
