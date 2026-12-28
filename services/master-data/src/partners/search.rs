use super::{Role, collection, text, valid_code};
use crate::{
    article_search::{normalize_name, tokenize},
    domain::Scope,
    http::{problem, unavailable},
    store::Store,
};
use axum::{
    Extension, Json,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use mongodb::{
    Database, IndexModel,
    bson::{Bson, doc},
    options::{Collation, Hint, IndexOptions},
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{collections::BTreeSet, time::Duration};
use tokio::time::timeout;
use uuid::Uuid;

pub(super) const KEY_FIELD: &str = "search_keys_v1";
const INDEX: &str = "partner_search_keys_scope_code_v1";
pub(super) const MAX_TIME: Duration = Duration::from_secs(2);
const MAX_RESULTS: u8 = 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    query: String,
    role: Option<Role>,
    #[serde(default = "default_limit")]
    limit: u8,
}

const fn default_limit() -> u8 {
    10
}

#[derive(Deserialize, Serialize)]
struct Summary {
    #[serde(rename(deserialize = "_id"), with = "uuid::serde::hyphenated")]
    id: Uuid,
    code: String,
    name: String,
    roles: Vec<Role>,
}

#[derive(Serialize)]
struct Results {
    matches: Vec<Summary>,
    truncated: bool,
}

fn key(kind: char, value: &str) -> String {
    format!("{kind}:{value}")
}

pub(super) fn index_keys(code: &str, name: &str) -> Vec<String> {
    let mut keys = BTreeSet::from([key('c', code), key('n', &normalize_name(name.trim()))]);
    keys.extend(
        code.char_indices()
            .skip(2)
            .map(|(byte, _)| key('p', &code[..byte])),
    );
    for token in tokenize(name) {
        keys.insert(key('t', &token));
        keys.extend(
            token
                .char_indices()
                .skip(2)
                .map(|(byte, _)| key('t', &token[..byte])),
        );
    }
    keys.into_iter().collect()
}

pub(super) fn lanes(query: &str) -> Vec<Bson> {
    let code = query.to_ascii_uppercase();
    let mut lanes = Vec::with_capacity(4);
    if valid_code(&code) {
        lanes.push(key('c', &code).into());
    }
    lanes.push(key('n', &normalize_name(query)).into());
    if valid_code(&code) && code.len() >= 2 {
        lanes.push(key('p', &code).into());
    }
    let terms: BTreeSet<_> = tokenize(query).iter().map(|term| key('t', term)).collect();
    if !terms.is_empty() {
        lanes.push(doc! { "$all": terms.into_iter().collect::<Vec<_>>() }.into());
    }
    lanes
}

pub(super) fn binary_collation() -> Collation {
    Collation::builder().locale("simple").build()
}

pub(super) async fn prepare(database: &Database) -> mongodb::error::Result<()> {
    let partners = collection(database);
    partners
        .create_index(
            IndexModel::builder()
                .keys(doc! { KEY_FIELD: 1, "tenant_id": 1, "organization_id": 1, "code": 1 })
                .options(
                    IndexOptions::builder()
                        .name(INDEX.to_owned())
                        .collation(binary_collation())
                        .build(),
                )
                .build(),
        )
        .await?;
    // Populate derived keys for existing v1 records before accepting traffic.
    // Older v1 records can lack keys; newer writes maintain them with the name.
    loop {
        let mut cursor = partners
            .find(doc! { KEY_FIELD: Bson::Null })
            .collation(binary_collation())
            .hint(Hint::Name(INDEX.to_owned()))
            .max_time(MAX_TIME)
            .limit(100)
            .await?;
        if !cursor.advance().await? {
            return Ok(());
        }
        loop {
            let partner = cursor.deserialize_current()?;
            partners
                .update_one(
                    doc! {
                        "_id": partner.id.to_string(),
                        "tenant_id": partner.tenant_id.to_string(),
                        "organization_id": partner.organization_id.to_string(),
                        KEY_FIELD: Bson::Null,
                    },
                    doc! { "$set": { KEY_FIELD: index_keys(&partner.details.code, &partner.details.name) } },
                )
                .await?;
            if !cursor.advance().await? {
                break;
            }
        }
    }
}

/// The field and pattern of a query that no key covers: the end of a code or a mail address.
pub(super) fn scanned(query: &str) -> Option<(&'static str, String)> {
    if (2..=31).contains(&query.len()) && query.bytes().all(|b| b.is_ascii_digit()) {
        return Some(("code", format!("-{query}$")));
    }
    let (name, domain) = query.split_once('@')?;
    let sign = |c: char| c.is_ascii_alphanumeric() || "._%+-".contains(c);
    if name.is_empty() || !domain.contains('.') || !(name.chars().chain(domain.chars())).all(sign) {
        return None;
    }
    let address = query.replace('.', "\\.").replace('+', "\\+");
    // Not a part of a longer address.
    Some((
        "profile.contact",
        format!("(^|[^a-z0-9._%+-]){address}($|[^a-z0-9.-]|\\.($|[^a-z0-9]))"),
    ))
}

async fn lookup(
    database: &Database,
    scope: Scope,
    request: Request,
) -> mongodb::error::Result<Results> {
    let partners = collection(database).clone_with_type::<Summary>();
    let mut filter = doc! {
        "tenant_id": scope.tenant.to_string(),
        "organization_id": scope.organization.to_string(),
        "merged_into": { "$exists": false },
    };
    if let Some(role) = request.role {
        filter.insert("roles", role.as_str());
    }
    let limit = usize::from(request.limit);
    let mut matches = Vec::with_capacity(limit);
    let mut seen = BTreeSet::new();
    // Walk independent ranked lanes so broad prefixes can never displace a whole-code
    // hit. At most limit + 1 rows per lane suffice, even when earlier lanes overlap:
    // there can be at most limit already-seen IDs.
    for lane in lanes(request.query.trim()) {
        filter.insert(KEY_FIELD, lane);
        let mut cursor = partners
            .find(filter.clone())
            .projection(doc! { "_id": 1, "code": 1, "name": 1, "roles": 1 })
            .sort(doc! { "code": 1 })
            .collation(binary_collation())
            .hint(Hint::Name(INDEX.to_owned()))
            .max_time(MAX_TIME)
            .limit(i64::from(request.limit) + 1)
            .await?;
        while cursor.advance().await? {
            let row = cursor.deserialize_current()?;
            if seen.insert(row.id) {
                if matches.len() == limit {
                    return Ok(Results {
                        matches,
                        truncated: true,
                    });
                }
                matches.push(row);
            }
        }
    }
    // A number without its prefix, "10001", finds "K-10001": the code's part after its last
    // hyphen. A mail address finds the partner one of whose contacts has it. Partner lists per
    // company are small; the scope's code index bounds the scan.
    if let Some((field, pattern)) = scanned(request.query.trim()) {
        filter.remove(KEY_FIELD);
        filter.insert(field, doc! { "$regex": &pattern, "$options": "i" });
        if field == "profile.contact" {
            let named = filter.remove(field);
            filter.insert(
                "$or",
                [
                    doc! { field: named },
                    doc! { "contacts.email": { "$regex": &pattern, "$options": "i" } },
                ]
                .to_vec(),
            );
        }
        let mut cursor = partners
            .find(filter)
            .projection(doc! { "_id": 1, "code": 1, "name": 1, "roles": 1 })
            .sort(doc! { "code": 1 })
            .max_time(MAX_TIME)
            .limit(i64::from(request.limit) + 1)
            .await?;
        while cursor.advance().await? {
            let row = cursor.deserialize_current()?;
            if seen.insert(row.id) {
                if matches.len() == limit {
                    return Ok(Results {
                        matches,
                        truncated: true,
                    });
                }
                matches.push(row);
            }
        }
    }
    Ok(Results {
        matches,
        truncated: false,
    })
}

pub(crate) async fn search(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    body: Result<Json<Box<RawValue>>, JsonRejection>,
) -> Response {
    let input = match body {
        Ok(Json(value)) if value.get().starts_with('{') => {
            serde_json::from_str::<Request>(value.get()).ok()
        }
        Err(error)
            if matches!(
                error.status(),
                StatusCode::PAYLOAD_TOO_LARGE | StatusCode::UNSUPPORTED_MEDIA_TYPE
            ) =>
        {
            return problem(error.status(), "Invalid partner search request");
        }
        _ => None,
    };
    let Some(input) = input else {
        return problem(StatusCode::BAD_REQUEST, "Invalid partner search request");
    };
    if !text(&input.query) || !(1..=MAX_RESULTS).contains(&input.limit) {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid partner search query or limit",
        );
    }
    match timeout(
        Duration::from_secs(5),
        lookup(store.database(), scope, input),
    )
    .await
    {
        Ok(Ok(results)) => Json(results).into_response(),
        Ok(Err(error)) => unavailable("search_partners", error),
        Err(error) => unavailable("search_partners", mongodb::error::Error::custom(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::scanned;

    #[test]
    fn only_a_code_end_or_a_whole_address_is_scanned_for() {
        assert_eq!(scanned("10001"), Some(("code", "-10001$".into())));
        let (field, pattern) = scanned("eva.k+shop@example.com").unwrap();
        assert_eq!(field, "profile.contact");
        assert!(pattern.contains(r"eva\.k\+shop@example\.com"));
        for query in [
            "Zarwenko",
            "1",
            "@example.com",
            "a@b",
            "a.*(@example.com",
            "a b@example.com",
        ] {
            assert_eq!(scanned(query), None, "{query}");
        }
    }
}
