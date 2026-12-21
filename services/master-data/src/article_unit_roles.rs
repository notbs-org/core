//! Article-scoped unit configuration; legacy pack rules are immutable inputs.
use crate::article_commercial::{Kind, service_unit};
use crate::{
    article_pack_rules::{
        self, PurchaseBinding, article_id, object, purchase_binding, valid_positive_decimal,
    },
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
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

const DB_TIMEOUT: Duration = Duration::from_secs(2);
const SERVICE_UNITS: &str =
    "A service is counted in hours (H) or as a flat rate (LS), without other units";
const SCHEMA_VERSION: i32 = 1;
const SCALE: u8 = 6;
const DECIMAL_FACTOR: i128 = 1_000_000;
const MAX_QUANTITY: i128 = 10_i128.pow(24) - 1;

/// Omitted increments and factors are 1.
fn one() -> String {
    "1".into()
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct StockUnit {
    unit: String,
    #[serde(default = "one")]
    increment: String,
}

impl StockUnit {
    fn inherited(&self) -> TradeUnit {
        TradeUnit {
            unit: self.unit.clone(),
            increment: self.increment.clone(),
            stock_per_unit: "1".into(),
        }
    }

    fn accepts(&self, trade: &TradeUnit) -> bool {
        valid_code(&trade.unit)
            && trade.unit != self.unit
            && exact_stock(&trade.increment, &trade.stock_per_unit, &self.increment).is_some()
    }
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct TradeUnit {
    unit: String,
    #[serde(default = "one")]
    increment: String,
    #[serde(default = "one")]
    stock_per_unit: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PurchaseOverride {
    pack_rule_revision: i32,
    #[serde(default = "one")]
    increment: String,
}

#[derive(Deserialize)]
struct PurchaseInput(#[serde(deserialize_with = "object")] PurchaseOverride);

#[derive(Deserialize)]
struct SalesInput(#[serde(deserialize_with = "object")] TradeUnit);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revise {
    expected_revision: i32,
    #[serde(deserialize_with = "object")]
    stock: StockUnit,
    purchase: Option<PurchaseInput>,
    sales: Option<SalesInput>,
}

#[derive(Deserialize)]
pub(crate) struct ReviseBody(#[serde(deserialize_with = "object")] Revise);

#[derive(Serialize, Deserialize)]
struct PackReference {
    #[serde(with = "uuid::serde::hyphenated")]
    rule_id: Uuid,
    revision: i32,
}

#[derive(Serialize, Deserialize)]
struct Roles {
    #[serde(with = "uuid::serde::hyphenated")]
    article_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    revision: i32,
    stock: StockUnit,
    purchase: TradeUnit,
    sales: TradeUnit,
    #[serde(skip_serializing_if = "Option::is_none")]
    purchase_pack_rule: Option<PackReference>,
}

/// Units given when an Article is registered: the stock unit and, optionally, a different
/// purchase unit (written as the Article's first pack rule) and sales unit.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegisterUnits {
    #[serde(deserialize_with = "object")]
    stock: StockUnit,
    purchase: Option<InitialPurchaseInput>,
    sales: Option<SalesInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InitialPurchase {
    unit: String,
    #[serde(default = "one")]
    increment: String,
    stock_per_unit: String,
}

#[derive(Deserialize)]
struct InitialPurchaseInput(#[serde(deserialize_with = "object")] InitialPurchase);

#[derive(Deserialize)]
pub(crate) struct RegisterUnitsBody(#[serde(deserialize_with = "object")] pub(crate) RegisterUnits);

/// The first unit roles (and pack rule) of a new Article, written with its registration.
pub(crate) struct InitialUnits {
    pack_rule: Option<article_pack_rules::Record>,
    roles: Record,
}

fn scale(increment: &str) -> u8 {
    increment.split_once('.').map_or(0, |(_, fraction)| {
        u8::try_from(fraction.len()).unwrap_or(u8::MAX)
    })
}

impl RegisterUnits {
    /// The unit codes that must be known in scope.
    pub(crate) fn codes(&self) -> Vec<&str> {
        let mut codes = vec![self.stock.unit.as_str()];
        codes.extend(self.purchase.as_ref().map(|p| p.0.unit.as_str()));
        codes.extend(self.sales.as_ref().map(|s| s.0.unit.as_str()));
        codes
    }

    pub(crate) fn has_purchase(&self) -> bool {
        self.purchase.is_some()
    }

    /// Validates with the same rules as a unit role revision.
    pub(crate) fn resolve(self, scope: Scope, id: Uuid) -> Result<InitialUnits, &'static str> {
        if !valid_code(&self.stock.unit) || !valid_positive_decimal(&self.stock.increment, SCALE) {
            return Err("Invalid stock unit or increment");
        }
        let (pack_rule, purchase, binding) = match self.purchase {
            Some(InitialPurchaseInput(input)) => {
                if !valid_positive_decimal(&input.increment, SCALE) {
                    return Err("Invalid purchase increment");
                }
                let (record, binding) = article_pack_rules::initial(
                    scope,
                    id,
                    input.unit,
                    scale(&input.increment),
                    self.stock.unit.clone(),
                    input.stock_per_unit,
                    scale(&self.stock.increment),
                )?;
                let purchase = PurchaseInput(PurchaseOverride {
                    pack_rule_revision: 1,
                    increment: input.increment,
                });
                (Some(record), Some(purchase), Some(binding))
            }
            None => (None, None, None),
        };
        let revise = Revise {
            expected_revision: 0,
            stock: self.stock,
            purchase,
            sales: self.sales,
        };
        let roles = revise.resolve(scope, id, 1, binding)?;
        Ok(InitialUnits {
            pack_rule,
            roles: Record {
                roles,
                schema_version: SCHEMA_VERSION,
                recorded_by: scope.actor,
                recorded_at: DateTime::now(),
            },
        })
    }
}

/// Writes the initial units inside the caller's registration transaction.
pub(crate) async fn insert_in(
    database: &Database,
    units: &InitialUnits,
    session: &mut mongodb::ClientSession,
) -> mongodb::error::Result<()> {
    if let Some(rule) = &units.pack_rule {
        article_pack_rules::insert_in(database, rule, session).await?;
    }
    collection(database)
        .insert_one(&units.roles)
        .session(session)
        .await
        .map(|_| ())
}

#[derive(Serialize, Deserialize)]
struct Record {
    roles: Roles,
    schema_version: i32,
    #[serde(with = "uuid::serde::hyphenated")]
    recorded_by: Uuid,
    recorded_at: DateTime,
}

fn scaled(value: &str) -> Option<i128> {
    if !valid_positive_decimal(value, SCALE) {
        return None;
    }
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let whole = whole.parse::<i128>().ok()? * DECIMAL_FACTOR;
    if fraction.is_empty() {
        return Some(whole);
    }
    let fraction_value = fraction.parse::<i128>().ok()?;
    let padding = SCALE.checked_sub(u8::try_from(fraction.len()).ok()?)?;
    Some(whole + fraction_value * 10_i128.pow(u32::from(padding)))
}

/// Returns stock in millionths. A representable product must fit before
/// division, even though arbitrary inputs can overflow the intermediate.
fn exact_stock(quantity: &str, stock_per_unit: &str, stock_increment: &str) -> Option<i128> {
    let product = scaled(quantity)?.checked_mul(scaled(stock_per_unit)?)?;
    let step = scaled(stock_increment)? * DECIMAL_FACTOR;
    if product > MAX_QUANTITY * DECIMAL_FACTOR || product % step != 0 {
        return None;
    }
    Some(product / DECIMAL_FACTOR)
}

impl Revise {
    fn resolve(
        self,
        scope: Scope,
        id: Uuid,
        revision: i32,
        binding: Option<PurchaseBinding>,
    ) -> Result<Roles, &'static str> {
        let stock = self.stock;
        if !valid_code(&stock.unit) || !valid_positive_decimal(&stock.increment, SCALE) {
            return Err("Invalid stock unit or increment");
        }

        let (purchase, purchase_pack_rule) = if let Some(PurchaseInput(input)) = self.purchase {
            let binding = binding.ok_or("Pack rule revision not found for this Article")?;
            if binding.stock_unit != stock.unit
                || !valid_positive_decimal(&input.increment, binding.purchase_scale)
            {
                return Err("Purchase override does not match the pack rule units or scale");
            }
            let purchase = TradeUnit {
                unit: binding.purchase_unit,
                increment: input.increment,
                stock_per_unit: binding.stock_per_unit,
            };
            if !stock.accepts(&purchase) {
                return Err("Purchase conversion is not representable in the stock increment");
            }
            let reference = PackReference {
                rule_id: binding.rule_id,
                revision: input.pack_rule_revision,
            };
            (purchase, Some(reference))
        } else {
            (stock.inherited(), None)
        };
        let sales = if let Some(SalesInput(sales)) = self.sales {
            if !stock.accepts(&sales) {
                return Err("Sales conversion is not representable in the stock increment");
            }
            sales
        } else {
            stock.inherited()
        };
        if purchase.unit == sales.unit && purchase != sales {
            return Err("Purchase and sales rules for the same unit must agree");
        }
        Ok(Roles {
            article_id: id,
            tenant_id: scope.tenant,
            organization_id: scope.organization,
            revision,
            stock,
            purchase,
            sales,
            purchase_pack_rule,
        })
    }
}

fn collection(database: &Database) -> Collection<Record> {
    database.collection_with_options(
        "article_unit_role_revisions",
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
                    "roles.tenant_id": 1, "roles.organization_id": 1, "roles.article_id": 1,
                    "roles.revision": -1,
                })
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .max_time(DB_TIMEOUT)
        .await?;
    Ok(())
}

async fn latest(store: &Store, scope: Scope, id: Uuid) -> mongodb::error::Result<Option<Record>> {
    let record = collection(store.database())
        .find_one(article_selector(scope, id))
        .sort(doc! { "roles.revision": -1 })
        .max_time(DB_TIMEOUT)
        .await?;
    if record
        .as_ref()
        .is_some_and(|row| row.schema_version != SCHEMA_VERSION)
    {
        return Err(mongodb::error::Error::custom(
            "Unsupported Article unit roles schema",
        ));
    }
    Ok(record)
}

fn article_selector(scope: Scope, id: Uuid) -> mongodb::bson::Document {
    doc! {
        "roles.tenant_id": scope.tenant.to_string(),
        "roles.organization_id": scope.organization.to_string(),
        "roles.article_id": id.to_string(),
    }
}

/// The stock unit of the Article's current unit roles, if it has any.
pub(crate) async fn stock_unit(
    store: &Store,
    scope: Scope,
    id: Uuid,
) -> mongodb::error::Result<Option<String>> {
    Ok(latest(store, scope, id)
        .await?
        .map(|record| record.roles.stock.unit))
}

/// A service is counted in hours or as a flat rate, without other units.
fn service_roles(roles: &Roles) -> bool {
    service_unit(&roles.stock.unit)
        && roles.purchase_pack_rule.is_none()
        && roles.sales.unit == roles.stock.unit
}

pub(crate) async fn find(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Response {
    let Some(id) = article_id(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid Article ID");
    };
    match latest(&store, scope, id).await {
        Ok(Some(saved)) => Json(saved.roles).into_response(),
        Ok(None) => problem(StatusCode::NOT_FOUND, "Article unit roles not found"),
        Err(error) => unavailable("find_article_unit_roles", error),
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
    if command.expected_revision < 0 {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid expected revision",
        );
    }
    let service = match store.get(scope, id).await {
        Ok(Some(article)) => article
            .commercial
            .is_some_and(|commercial| commercial.facts.kind == Kind::Service),
        Ok(None) => return problem(StatusCode::NOT_FOUND, "Article not found"),
        Err(error) => return unavailable("resolve_unit_roles_article", error),
    };
    let conflict = || problem(StatusCode::CONFLICT, "Article unit role revision conflict");
    match latest(&store, scope, id).await {
        Ok(current)
            if command.expected_revision
                == current.as_ref().map_or(0, |row| row.roles.revision) => {}
        Ok(_) => return conflict(),
        Err(error) => return unavailable("read_article_unit_roles", error),
    }
    let Some(revision) = command.expected_revision.checked_add(1) else {
        return conflict();
    };
    let binding = if let Some(PurchaseInput(input)) = &command.purchase {
        if input.pack_rule_revision < 1 {
            return problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid pack rule revision",
            );
        }
        match purchase_binding(&store, scope, id, input.pack_rule_revision).await {
            Ok(binding) => binding,
            Err(error) => return unavailable("resolve_unit_roles_pack_rule", error),
        }
    } else {
        None
    };
    let roles = match command.resolve(scope, id, revision, binding) {
        Ok(roles) => roles,
        Err(detail) => return problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
    };
    if service && !service_roles(&roles) {
        return problem(StatusCode::UNPROCESSABLE_ENTITY, SERVICE_UNITS);
    }
    for code in [&roles.stock.unit, &roles.purchase.unit, &roles.sales.unit] {
        match store.unit_code_exists(scope, code).await {
            Ok(true) => {}
            Ok(false) => {
                return problem(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Unit not registered in scope",
                );
            }
            Err(error) => return unavailable("resolve_unit_roles_unit", error),
        }
    }
    let record = Record {
        roles,
        schema_version: SCHEMA_VERSION,
        recorded_by: scope.actor,
        recorded_at: DateTime::now(),
    };
    // The unique scoped revision arbitrates races between identical or different commands.
    match collection(store.database())
        .insert_one(&record)
        .await
        .map_err(Store::classify_insert)
    {
        Ok(_) => (StatusCode::CREATED, Json(record.roles)).into_response(),
        Err(InsertError::Conflict) => conflict(),
        Err(InsertError::Database(error)) => unavailable("append_article_unit_roles", error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn initial(json: serde_json::Value) -> Result<InitialUnits, &'static str> {
        let RegisterUnitsBody(units) = serde_json::from_value(json).unwrap();
        let scope = Scope {
            tenant: Uuid::new_v4(),
            organization: Uuid::new_v4(),
            actor: Uuid::new_v4(),
        };
        units.resolve(scope, Uuid::new_v4())
    }

    #[test]
    fn registration_units_write_the_first_pack_rule_and_roles() {
        let units = initial(serde_json::json!({
            "stock": {"unit": "EA"},
            "purchase": {"unit": "CASE", "stock_per_unit": "12"},
            "sales": {"unit": "PACK", "stock_per_unit": "6"},
        }))
        .unwrap();
        let roles = serde_json::to_value(&units.roles.roles).unwrap();
        assert_eq!(roles["revision"], 1);
        assert_eq!(
            roles["purchase"],
            serde_json::json!({"unit": "CASE", "increment": "1", "stock_per_unit": "12"})
        );
        assert_eq!(
            roles["sales"],
            serde_json::json!({"unit": "PACK", "increment": "1", "stock_per_unit": "6"})
        );
        let rule = serde_json::to_value(units.pack_rule.unwrap()).unwrap();
        assert_eq!(
            roles["purchase_pack_rule"]["rule_id"],
            rule["rule"]["rule_id"]
        );

        let plain =
            initial(serde_json::json!({"stock": {"unit": "KG", "increment": "0.001"}})).unwrap();
        assert!(plain.pack_rule.is_none());
        assert!(plain.roles.roles.purchase == plain.roles.roles.stock.inherited());

        for rejected in [
            serde_json::json!({"stock": {"unit": "EA"}, "purchase": {"unit": "EA", "stock_per_unit": "1"}}),
            serde_json::json!({"stock": {"unit": "EA"}, "purchase": {"unit": "CASE", "stock_per_unit": "0.5"}}),
            serde_json::json!({"stock": {"unit": "EA"}, "sales": {"unit": "BAG", "stock_per_unit": "0.5"}}),
            serde_json::json!({"stock": {"unit": "ea"}}),
        ] {
            assert!(initial(rejected.clone()).is_err(), "{rejected}");
        }
    }

    #[test]
    fn exact_conversions_respect_the_configured_stock_increment() {
        assert_eq!(exact_stock("2", "12", "1"), Some(24_000_000));
        assert_eq!(exact_stock("1", "0.125", "0.001"), Some(125_000));
        assert_eq!(exact_stock("0.5", "0.25", "0.001"), Some(125_000));
        assert_eq!(exact_stock("0.5", "1", "1"), None);
        assert_eq!(exact_stock("0.125", "1", "0.005"), Some(125_000));
        assert_eq!(exact_stock("0.125", "1", "0.002"), None);
        assert_eq!(exact_stock("0.000001", "0.000001", "0.000001"), None);
        assert_eq!(
            exact_stock("999999999999999999.999999", "1", "0.000001"),
            Some(MAX_QUANTITY)
        );
        assert_eq!(exact_stock("999999999999999999.999999", "2", "1"), None);
        assert_eq!(
            exact_stock(
                "999999999999999999.999999",
                "999999999999999999.999999",
                "1"
            ),
            None
        );
        for invalid in [
            "0",
            "-1",
            "1.0",
            "1e2",
            ".125",
            "0.0000001",
            "1000000000000000000",
        ] {
            assert_eq!(exact_stock("1", "1", invalid), None, "{invalid}");
        }
    }
}
