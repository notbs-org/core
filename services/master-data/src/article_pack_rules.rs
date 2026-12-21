//! Scoped, append-only fixed purchase-to-stock rules for individual Articles.
use crate::{
    domain::Scope,
    http::{problem, unavailable},
    store::{InsertError, Store},
    units::valid_code,
};
use axum::{
    Extension, Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use mongodb::{
    Collection, Database, IndexModel,
    bson::{DateTime, doc},
    options::{Acknowledgment, CollectionOptions, IndexOptions, ReadConcern, WriteConcern},
};
use serde::{Deserialize, Deserializer, Serialize, de};
use std::{fmt, marker::PhantomData, time::Duration};
use uuid::Uuid;

const DB_TIMEOUT: Duration = Duration::from_secs(2);
const SCHEMA_VERSION: i32 = 1;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Quantity {
    value: String,
    unit: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Revise {
    expected_revision: i32,
    purchase_unit: String,
    purchase_scale: u8,
    #[serde(deserialize_with = "object")]
    stock_per_purchase: Quantity,
    stock_scale: u8,
}

// serde's derived structs otherwise accept positional JSON arrays.
pub(crate) fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<T, D::Error> {
    struct Object<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(de::value::MapAccessDeserializer::new(map))
        }
    }

    input.deserialize_map(Object(PhantomData))
}

#[derive(Deserialize)]
pub(crate) struct ReviseBody(#[serde(deserialize_with = "object")] Revise);

#[derive(Serialize, Deserialize)]
struct Rule {
    #[serde(with = "uuid::serde::hyphenated")]
    rule_id: Uuid,
    revision: i32,
    #[serde(with = "uuid::serde::hyphenated")]
    article_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    purchase_unit: String,
    purchase_scale: u8,
    stock_per_purchase: Quantity,
    stock_scale: u8,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Record {
    rule: Rule,
    schema_version: i32,
    #[serde(with = "uuid::serde::hyphenated")]
    recorded_by: Uuid,
    recorded_at: DateTime,
}

fn collection(database: &Database) -> Collection<Record> {
    database.collection_with_options(
        "article_purchase_pack_rule_revisions",
        CollectionOptions::builder()
            .read_concern(ReadConcern::majority())
            .write_concern(
                WriteConcern::builder()
                    .w(Acknowledgment::Majority)
                    .w_timeout(DB_TIMEOUT)
                    .build(),
            )
            .build(),
    )
}

pub(crate) async fn ensure_index(database: &Database) -> mongodb::error::Result<()> {
    collection(database)
        .create_index(
            IndexModel::builder()
                .keys(doc! {
                    "rule.tenant_id": 1, "rule.organization_id": 1, "rule.article_id": 1,
                    "rule.revision": -1,
                })
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .max_time(DB_TIMEOUT)
        .await?;
    Ok(())
}

async fn read(
    store: &Store,
    scope: Scope,
    id: Uuid,
    revision: Option<i32>,
) -> mongodb::error::Result<Option<Record>> {
    let mut selector = doc! {
        "rule.tenant_id": scope.tenant.to_string(),
        "rule.organization_id": scope.organization.to_string(),
        "rule.article_id": id.to_string(),
    };
    if let Some(revision) = revision {
        selector.insert("rule.revision", revision);
    }
    let record = collection(store.database())
        .find_one(selector)
        .sort(doc! { "rule.revision": -1 })
        .max_time(DB_TIMEOUT)
        .await?;
    if record
        .as_ref()
        .is_some_and(|row| row.schema_version != SCHEMA_VERSION)
    {
        return Err(mongodb::error::Error::custom(
            "Unsupported Article pack rule schema",
        ));
    }
    Ok(record)
}

pub(crate) async fn purchase_binding(
    store: &Store,
    scope: Scope,
    id: Uuid,
    revision: i32,
) -> mongodb::error::Result<Option<PurchaseBinding>> {
    Ok(read(store, scope, id, Some(revision))
        .await?
        .map(|record| PurchaseBinding {
            rule_id: record.rule.rule_id,
            purchase_unit: record.rule.purchase_unit,
            purchase_scale: record.rule.purchase_scale,
            stock_unit: record.rule.stock_per_purchase.unit,
            stock_per_unit: record.rule.stock_per_purchase.value,
        }))
}

pub(crate) struct PurchaseBinding {
    pub(crate) rule_id: Uuid,
    pub(crate) purchase_unit: String,
    pub(crate) purchase_scale: u8,
    pub(crate) stock_unit: String,
    pub(crate) stock_per_unit: String,
}

/// The first pack rule of a newly registered Article, validated like a revision.
pub(crate) fn initial(
    scope: Scope,
    article_id: Uuid,
    purchase_unit: String,
    purchase_scale: u8,
    stock_unit: String,
    stock_per_purchase: String,
    stock_scale: u8,
) -> Result<(Record, PurchaseBinding), &'static str> {
    let command = Revise {
        expected_revision: 0,
        purchase_unit,
        purchase_scale,
        stock_per_purchase: Quantity {
            value: stock_per_purchase,
            unit: stock_unit,
        },
        stock_scale,
    };
    if !command.valid() {
        return Err("Purchase conversion is not representable in the stock increment");
    }
    let rule = Rule {
        rule_id: Uuid::new_v4(),
        revision: 1,
        article_id,
        tenant_id: scope.tenant,
        organization_id: scope.organization,
        purchase_unit: command.purchase_unit,
        purchase_scale: command.purchase_scale,
        stock_per_purchase: command.stock_per_purchase,
        stock_scale: command.stock_scale,
    };
    let binding = PurchaseBinding {
        rule_id: rule.rule_id,
        purchase_unit: rule.purchase_unit.clone(),
        purchase_scale: rule.purchase_scale,
        stock_unit: rule.stock_per_purchase.unit.clone(),
        stock_per_unit: rule.stock_per_purchase.value.clone(),
    };
    let record = Record {
        rule,
        schema_version: SCHEMA_VERSION,
        recorded_by: scope.actor,
        recorded_at: DateTime::now(),
    };
    Ok((record, binding))
}

/// Appends a pack rule revision inside the caller's transaction.
pub(crate) async fn insert_in(
    database: &Database,
    record: &Record,
    session: &mut mongodb::ClientSession,
) -> mongodb::error::Result<()> {
    collection(database)
        .insert_one(record)
        .session(session)
        .await
        .map(|_| ())
}

pub(crate) fn valid_positive_decimal(value: &str, scale: u8) -> bool {
    let (whole, fraction) = match value.split_once('.') {
        Some((whole, fraction))
            if !fraction.is_empty()
                && !fraction.ends_with('0')
                && fraction.len() <= usize::from(scale) =>
        {
            (whole, fraction)
        }
        Some(_) => return false,
        None => (value, ""),
    };
    (1..=18).contains(&whole.len())
        && (whole == "0" || !whole.starts_with('0'))
        && whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
        && value != "0"
}

impl Revise {
    fn valid(&self) -> bool {
        let stock = &self.stock_per_purchase;
        self.expected_revision >= 0
            && self.purchase_scale <= 6
            && self.stock_scale <= 6
            && valid_code(&self.purchase_unit)
            && valid_code(&stock.unit)
            && valid_positive_decimal(&stock.value, self.stock_scale)
            && (self.purchase_unit != stock.unit
                || (stock.value == "1" && self.purchase_scale == self.stock_scale))
    }
}

pub(crate) fn article_id(value: &str) -> Option<Uuid> {
    Uuid::try_parse(value).ok().filter(|id| !id.is_nil())
}

pub(crate) async fn find(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Response {
    let Some(id) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    match read(&store, scope, id, None).await {
        Ok(Some(saved)) => Json(saved.rule).into_response(),
        Ok(None) => problem(StatusCode::NOT_FOUND, "Article pack rule not found"),
        Err(error) => unavailable("find_article_pack_rule", error),
    }
}

pub(crate) async fn revise(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    body: Result<Json<ReviseBody>, JsonRejection>,
) -> Response {
    let Some(id) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    let Json(ReviseBody(command)) = match body {
        Ok(parsed) => parsed,
        Err(error) => return problem(error.status(), "Invalid JSON request"),
    };
    if !command.valid() {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid Article pack rule",
        );
    }

    match store.get(scope, id).await {
        Ok(Some(_)) => {}
        Ok(None) => return problem(StatusCode::NOT_FOUND, "Article not found"),
        Err(error) => return unavailable("resolve_pack_rule_article", error),
    }
    for code in [&command.purchase_unit, &command.stock_per_purchase.unit] {
        match store.unit_code_exists(scope, code).await {
            Ok(true) => {}
            Ok(false) => {
                return problem(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Unit not registered in scope",
                );
            }
            Err(error) => return unavailable("resolve_pack_rule_unit", error),
        }
    }
    let current = match read(&store, scope, id, None).await {
        Ok(current) => current,
        Err(error) => return unavailable("read_article_pack_rule", error),
    };
    let conflict = || problem(StatusCode::CONFLICT, "Article pack rule revision conflict");
    if command.expected_revision != current.as_ref().map_or(0, |row| row.rule.revision) {
        return conflict();
    }
    let Some(revision) = command.expected_revision.checked_add(1) else {
        return conflict();
    };
    let record = Record {
        rule: Rule {
            rule_id: current.map_or_else(Uuid::new_v4, |row| row.rule.rule_id),
            revision,
            article_id: id,
            tenant_id: scope.tenant,
            organization_id: scope.organization,
            purchase_unit: command.purchase_unit,
            purchase_scale: command.purchase_scale,
            stock_per_purchase: command.stock_per_purchase,
            stock_scale: command.stock_scale,
        },
        schema_version: SCHEMA_VERSION,
        recorded_by: scope.actor,
        recorded_at: DateTime::now(),
    };
    // The unique scoped revision index arbitrates concurrent writers.
    match collection(store.database())
        .insert_one(&record)
        .await
        .map_err(Store::classify_insert)
    {
        Ok(_) => (StatusCode::CREATED, Json(record.rule)).into_response(),
        Err(InsertError::Conflict) => conflict(),
        Err(InsertError::Database(error)) => unavailable("append_article_pack_rule", error),
    }
}
