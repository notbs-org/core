use crate::{
    domain::Scope,
    http::{problem, unavailable},
    store::{InsertError, Store},
};
use axum::{
    Extension, Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use nabs_values::{STANDARD_UNITS, StandardUnit};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegisterUnit {
    code: String,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Unit {
    #[serde(rename = "_id")]
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    created_by: Uuid,
    schema_version: u32,
    revision: u32,
    code: String,
}

impl Unit {
    fn register(scope: Scope, command: RegisterUnit) -> Result<Self, &'static str> {
        let code = command.code;
        if !valid_code(&code) {
            return Err(
                "Unit code must start with an uppercase ASCII letter and contain 1-16 uppercase letters, digits or hyphens",
            );
        }
        Ok(Self {
            id: Uuid::new_v4(),
            tenant_id: scope.tenant,
            organization_id: scope.organization,
            created_by: scope.actor,
            schema_version: 1,
            revision: 1,
            code,
        })
    }

    fn view(self) -> UnitView {
        UnitView {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            created_by: self.created_by,
            schema_version: self.schema_version,
            revision: self.revision,
            code: self.code,
        }
    }
}

pub(crate) fn valid_code(code: &str) -> bool {
    (1..=16).contains(&code.len())
        && code.as_bytes()[0].is_ascii_uppercase()
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
}

#[derive(Serialize)]
struct UnitView {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    created_by: Uuid,
    schema_version: u32,
    revision: u32,
    code: String,
}

pub(crate) async fn register(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    body: Result<Json<RegisterUnit>, JsonRejection>,
) -> Response {
    let Json(command) = match body {
        Ok(body) => body,
        Err(rejection) => return problem(rejection.status(), "Invalid JSON request"),
    };
    let unit = match Unit::register(scope, command) {
        Ok(unit) => unit,
        Err(detail) => return problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
    };
    match store.insert_unit(&unit).await {
        Ok(()) => (
            StatusCode::CREATED,
            [(header::LOCATION, format!("/v1/units/{}", unit.id))],
            Json(unit.view()),
        )
            .into_response(),
        Err(InsertError::Conflict) => problem(StatusCode::CONFLICT, "Unit code already registered"),
        Err(InsertError::Database(error)) => unavailable("register_unit", error),
    }
}

#[derive(Serialize)]
struct CatalogEntry {
    code: String,
    name: String,
    standard: bool,
}

/// The standard units first, then the units registered in scope, named in the
/// `Accept-Language` language (German or English; unregistered names are the code).
pub(crate) async fn list(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
) -> Response {
    let language = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split([',', ';']).next())
        .unwrap_or_default()
        .trim();
    let registered = match store.registered_unit_codes(scope, 500).await {
        Ok(codes) => codes,
        Err(error) => return unavailable("list_units", error),
    };
    let mut units: Vec<CatalogEntry> = STANDARD_UNITS
        .iter()
        .map(|unit| CatalogEntry {
            code: unit.code.to_owned(),
            name: unit.name(language).to_owned(),
            standard: true,
        })
        .collect();
    units.extend(
        registered
            .into_iter()
            .filter(|code| StandardUnit::find(code).is_none())
            .map(|code| CatalogEntry {
                name: code.clone(),
                code,
                standard: false,
            }),
    );
    (
        [(header::VARY, "Accept-Language")],
        Json(serde_json::json!({ "units": units })),
    )
        .into_response()
}

pub(crate) async fn find(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid unit ID");
    };
    match store.get_unit(scope, id).await {
        Ok(Some(unit)) => Json(unit.view()).into_response(),
        Ok(None) => problem(StatusCode::NOT_FOUND, "Unit not found"),
        Err(error) => unavailable("find_unit", error),
    }
}
