//! The company profile of an organization: the sender's name, address, contact lines, tax and
//! register details, bank account, footer text, accent color and logo that every business
//! document prints as its letterhead.
//!
//! There is one profile per tenant and organization. Every write carries the expected revision
//! (0 for the first one). The logo is a Documents version that is read once, with the caller's
//! own credentials, when the profile names it; Master Data keeps it normalized as an RGBA PNG, so
//! one profile revision always prints the same logo.
use crate::{
    domain::Scope,
    http::{authorize, problem, unavailable},
    image_format,
    partners::{Address, text},
    store::Store,
};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{self, get},
};
use futures_util::TryStreamExt;
use mongodb::{
    Collection, Database, IndexModel,
    bson::{self, doc, spec::BinarySubtype},
    options::IndexOptions,
};
use nabs_identity::Auth;
use nabs_owner_http::{Method, Request, Scope as OwnerScope, hyper_transport::Peer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, env, io, sync::Arc, time::Duration};
use time::OffsetDateTime;
use uuid::Uuid;

const READ: &str = "master-data.company-profile.read";
const WRITE: &str = "master-data.company-profile.write";
const DOCUMENTS_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LOGO_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONTACT_LINES: usize = 4;

pub(crate) fn routes(auth: &Auth) -> Router<Store> {
    let read = || middleware::from_fn_with_state((auth.clone(), READ), authorize);
    let write = || middleware::from_fn_with_state((auth.clone(), WRITE), authorize);
    Router::new()
        .route(
            "/v1/company-profile",
            get(find).layer(read()).put(
                routing::put(put)
                    .layer(DefaultBodyLimit::max(16 * 1024))
                    .layer(write()),
            ),
        )
        .route("/v1/company-profile/logo", get(logo).layer(read()))
        // The owner routes Documents asks before it shows or attaches a logo document.
        .route("/v1/company-profile/{id}", get(find_by_id).layer(read()))
        .route(
            "/v1/company-profile/{id}/document-attach-check",
            get(attach_check).layer(write()).layer(read()),
        )
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Bank {
    bank_name: String,
    /// Stored without spaces, in upper case.
    iban: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bic: Option<String>,
}

/// What a person sets, apart from the logo.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Details {
    legal_name: String,
    address: Address,
    #[serde(default)]
    contact_lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vat_id: Option<String>,
    /// The number the tax office gave the company. An invoice names it or the VAT ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tax_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    register_entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bank: Option<Bank>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    footer_text: Option<String>,
    /// `#RRGGBB`, used for the title and rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accent_color: Option<String>,
    /// The sales prices of the articles include VAT. Purchase prices are always net.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    prices_include_vat: bool,
    /// The company bills without VAT (§ 19 UStG); its invoices name the exemption.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    small_business: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LogoReference {
    #[serde(with = "uuid::serde::hyphenated")]
    document_id: Uuid,
    version: i64,
}

/// The PUT body: the details, the logo reference and the expected revision side by side.
struct PutProfile {
    expected_revision: u32,
    logo: Option<LogoReference>,
    details: Details,
}

impl PutProfile {
    fn parse(body: &[u8]) -> Option<Self> {
        let Value::Object(mut fields) = serde_json::from_slice(body).ok()? else {
            return None;
        };
        let expected_revision = serde_json::from_value(fields.remove("expected_revision")?).ok()?;
        let logo = match fields.remove("logo") {
            None | Some(Value::Null) => None,
            Some(logo) => Some(serde_json::from_value(logo).ok()?),
        };
        let details = serde_json::from_value(Value::Object(fields)).ok()?;
        Some(Self {
            expected_revision,
            logo,
            details,
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct StoredLogo {
    #[serde(flatten)]
    reference: LogoReference,
    width: u32,
    height: u32,
    sha256: String,
    png: bson::Binary,
}

#[derive(Deserialize, Serialize)]
struct Profile {
    #[serde(rename = "_id", with = "uuid::serde::hyphenated")]
    id: Uuid,
    tenant_id: String,
    organization_id: String,
    revision: u32,
    details: Details,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    logo: Option<StoredLogo>,
    updated_at: String,
    updated_by: String,
}

#[derive(Serialize)]
struct LogoView {
    #[serde(flatten)]
    reference: LogoReference,
    media_type: &'static str,
    width: u32,
    height: u32,
    sha256: String,
}

#[derive(Serialize)]
struct ProfileView {
    id: Uuid,
    revision: u32,
    #[serde(flatten)]
    details: Details,
    logo: Option<LogoView>,
    updated_at: String,
    updated_by: String,
}

impl Profile {
    fn view(&self) -> ProfileView {
        ProfileView {
            id: self.id,
            revision: self.revision,
            details: self.details.clone(),
            logo: self.logo.as_ref().map(|logo| LogoView {
                reference: logo.reference,
                media_type: "image/png",
                width: logo.width,
                height: logo.height,
                sha256: logo.sha256.clone(),
            }),
            updated_at: self.updated_at.clone(),
            updated_by: self.updated_by.clone(),
        }
    }
}

fn optional_text(value: Option<&String>, max: usize) -> bool {
    value.is_none_or(|value| text(value) && value.chars().count() <= max)
}

fn upper_alphanumeric(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// `DE123456789`: a country prefix and 2-13 letters or digits.
pub(crate) fn valid_vat_id(value: &str) -> bool {
    (4..=15).contains(&value.len())
        && value.bytes().take(2).all(|b| b.is_ascii_uppercase())
        && upper_alphanumeric(value)
}

/// An IBAN with a valid ISO 7064 check (mod 97).
fn valid_iban(value: &str) -> bool {
    let bytes = value.as_bytes();
    if !(15..=34).contains(&bytes.len())
        || !bytes[..2].iter().all(u8::is_ascii_uppercase)
        || !bytes[2..4].iter().all(u8::is_ascii_digit)
        || !upper_alphanumeric(value)
    {
        return false;
    }
    let remainder = bytes[4..]
        .iter()
        .chain(&bytes[..4])
        .fold(0_u32, |remainder, &b| {
            let digit = u32::from(if b.is_ascii_digit() {
                b - b'0'
            } else {
                b - b'A' + 10
            });
            let shift = if digit < 10 { 10 } else { 100 };
            (remainder * shift + digit) % 97
        });
    remainder == 1
}

fn valid_bic(value: &str) -> bool {
    matches!(value.len(), 8 | 11)
        && value.bytes().take(6).all(|b| b.is_ascii_uppercase())
        && upper_alphanumeric(value)
}

fn valid_color(value: &str) -> bool {
    value.len() == 7
        && value.starts_with('#')
        && value.bytes().skip(1).all(|b| b.is_ascii_hexdigit())
}

impl Details {
    /// Trims and normalizes the IBAN; rejects what does not print well.
    fn normalized(mut self) -> Result<Self, &'static str> {
        if !text(&self.legal_name) || !self.address.is_valid() {
            return Err("A company profile needs a legal name and a valid address");
        }
        if self.small_business && self.prices_include_vat {
            return Err("A small business bills without VAT, so its prices cannot include it");
        }
        if self.contact_lines.len() > MAX_CONTACT_LINES
            || !self.contact_lines.iter().all(|line| text(line))
        {
            return Err("Use up to 4 contact lines of 1-120 characters");
        }
        if self.vat_id.as_deref().is_some_and(|id| !valid_vat_id(id)) {
            return Err("The VAT ID must look like DE123456789");
        }
        if !optional_text(self.tax_number.as_ref(), 30) {
            return Err("The tax number must be a single line of at most 30 characters");
        }
        if !optional_text(self.register_entry.as_ref(), 120)
            || !optional_text(self.footer_text.as_ref(), 160)
        {
            return Err("Register entry and footer text must be short single lines");
        }
        if let Some(bank) = &mut self.bank {
            bank.iban = bank.iban.replace(' ', "").to_ascii_uppercase();
            if !text(&bank.bank_name)
                || !valid_iban(&bank.iban)
                || bank.bic.as_deref().is_some_and(|bic| !valid_bic(bic))
            {
                return Err("The bank needs a name, a valid IBAN and an 8 or 11 character BIC");
            }
        }
        if self
            .accent_color
            .as_deref()
            .is_some_and(|c| !valid_color(c))
        {
            return Err("The accent color must be #RRGGBB");
        }
        Ok(self)
    }
}

fn collection(database: &Database) -> Collection<Profile> {
    database.collection("company_profiles")
}

pub(crate) async fn ensure_index(database: &Database) -> mongodb::error::Result<()> {
    collection(database)
        .create_index(
            IndexModel::builder()
                .keys(doc! {"tenant_id": 1, "organization_id": 1})
                .options(
                    IndexOptions::builder()
                        .name("company_profile_scope_v1".to_owned())
                        .unique(true)
                        .build(),
                )
                .build(),
        )
        .await
        .map(drop)
}

async fn current(store: &Store, scope: Scope) -> mongodb::error::Result<Option<Profile>> {
    collection(store.database())
        .find_one(Store::scope_selector(scope))
        .max_time(Duration::from_secs(2))
        .await
}

/// Whether the sales prices of this company's articles include VAT.
pub(crate) async fn prices_include_vat(
    store: &Store,
    scope: Scope,
) -> mongodb::error::Result<bool> {
    Ok(collection(store.database())
        .clone_with_type::<bson::Document>()
        .find_one(Store::scope_selector(scope))
        .projection(doc! {"_id": 0, "details.prices_include_vat": 1})
        .max_time(Duration::from_secs(2))
        .await?
        .and_then(|profile| {
            profile
                .get_document("details")
                .ok()?
                .get_bool("prices_include_vat")
                .ok()
        })
        .unwrap_or(false))
}

/// Most grants one session lookup names; a principal with more sees the rest unnamed.
const MAX_NAMED_SCOPES: usize = 64;

/// The legal names of the company profiles set up for these scopes, keyed by
/// `(tenant, organization)`. The session uses them as company labels.
pub(crate) async fn legal_names(
    store: &Store,
    scopes: &[(Uuid, Uuid)],
) -> mongodb::error::Result<HashMap<(Uuid, Uuid), String>> {
    #[derive(Deserialize)]
    struct Named {
        legal_name: String,
    }
    #[derive(Deserialize)]
    struct Row {
        tenant_id: String,
        organization_id: String,
        details: Named,
    }
    let mut names = HashMap::new();
    if scopes.is_empty() {
        return Ok(names);
    }
    let selectors: Vec<_> = scopes
        .iter()
        .take(MAX_NAMED_SCOPES)
        .map(|&(tenant, organization)| {
            doc! {"tenant_id": tenant.to_string(), "organization_id": organization.to_string()}
        })
        .collect();
    let mut rows = store
        .database()
        .collection::<Row>("company_profiles")
        .find(doc! {"$or": selectors})
        .projection(doc! {"_id": 0, "tenant_id": 1, "organization_id": 1, "details.legal_name": 1})
        .max_time(Duration::from_secs(1))
        .await?;
    while let Some(row) = rows.try_next().await? {
        if let (Ok(tenant), Ok(organization)) = (
            Uuid::parse_str(&row.tenant_id),
            Uuid::parse_str(&row.organization_id),
        ) {
            names.insert((tenant, organization), row.details.legal_name);
        }
    }
    Ok(names)
}

async fn find(State(store): State<Store>, Extension(scope): Extension<Scope>) -> Response {
    match current(&store, scope).await {
        Ok(Some(profile)) => Json(profile.view()).into_response(),
        Ok(None) => problem(StatusCode::NOT_FOUND, "No company profile is set up"),
        Err(error) => unavailable("find_company_profile", error),
    }
}

async fn find_by_id(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid company profile ID");
    };
    match current(&store, scope).await {
        Ok(Some(profile)) if profile.id == id => Json(profile.view()).into_response(),
        Ok(_) => problem(StatusCode::NOT_FOUND, "Company profile not found"),
        Err(error) => unavailable("find_company_profile", error),
    }
}

async fn attach_check(state: State<Store>, scope: Extension<Scope>, id: Path<String>) -> Response {
    let response = find_by_id(state, scope, id).await;
    if response.status() == StatusCode::OK {
        StatusCode::NO_CONTENT.into_response()
    } else {
        response
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogoQuery {
    revision: u32,
}

/// The normalized logo of the current profile revision, as PNG.
async fn logo(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Query(query): Query<LogoQuery>,
) -> Response {
    match current(&store, scope).await {
        Ok(Some(profile)) if profile.revision != query.revision => problem(
            StatusCode::CONFLICT,
            "The company profile has a newer revision",
        ),
        Ok(Some(Profile {
            logo: Some(logo), ..
        })) => (
            [(header::CONTENT_TYPE, HeaderValue::from_static("image/png"))],
            logo.png.bytes,
        )
            .into_response(),
        Ok(_) => problem(StatusCode::NOT_FOUND, "The company profile has no logo"),
        Err(error) => unavailable("find_company_logo", error),
    }
}

async fn put(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(command) = PutProfile::parse(&body) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid JSON request");
    };
    let details = match command.details.normalized() {
        Ok(details) => details,
        Err(detail) => return problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
    };
    if command
        .logo
        .is_some_and(|logo| logo.document_id.is_nil() || logo.version < 1)
    {
        return problem(StatusCode::UNPROCESSABLE_ENTITY, "Invalid logo reference");
    }
    let existing = match current(&store, scope).await {
        Ok(existing) => existing,
        Err(error) => return unavailable("read_company_profile", error),
    };
    if existing.as_ref().map_or(0, |profile| profile.revision) != command.expected_revision {
        return problem(
            StatusCode::CONFLICT,
            "Company profile revision no longer matches",
        );
    }
    let kept = existing
        .as_ref()
        .and_then(|profile| profile.logo.clone())
        .filter(|logo| Some(logo.reference) == command.logo);
    let logo = match (command.logo, kept) {
        (None, _) => None,
        (Some(_), Some(kept)) => Some(kept),
        (Some(reference), None) => match fetch_logo(&store, &headers, scope, reference).await {
            Ok(logo) => Some(logo),
            Err((status, detail)) => return problem(status, detail),
        },
    };
    let Ok(updated_at) =
        OffsetDateTime::now_utc().format(&time::format_description::well_known::Rfc3339)
    else {
        return problem(StatusCode::SERVICE_UNAVAILABLE, "Clock unavailable");
    };
    let profile = Profile {
        id: existing
            .as_ref()
            .map_or_else(Uuid::new_v4, |profile| profile.id),
        tenant_id: scope.tenant.to_string(),
        organization_id: scope.organization.to_string(),
        revision: command.expected_revision + 1,
        details,
        logo,
        updated_at,
        updated_by: scope.actor.to_string(),
    };
    let target = collection(store.database());
    let written = if existing.is_none() {
        target.insert_one(&profile).await.map(|_| true).or_else(
            |error| match Store::classify_insert(error) {
                crate::store::InsertError::Conflict => Ok(false),
                crate::store::InsertError::Database(error) => Err(error),
            },
        )
    } else {
        let mut filter = Store::scope_selector(scope);
        filter.insert("revision", i64::from(command.expected_revision));
        target
            .replace_one(filter, &profile)
            .await
            .map(|result| result.matched_count == 1)
    };
    match written {
        Ok(true) => Json(profile.view()).into_response(),
        Ok(false) => problem(
            StatusCode::CONFLICT,
            "Company profile revision no longer matches",
        ),
        Err(error) => unavailable("write_company_profile", error),
    }
}

/// Why a logo could not be read: the status and detail of the problem response.
type Failure = (StatusCode, &'static str);

async fn fetch_logo(
    store: &Store,
    headers: &HeaderMap,
    scope: Scope,
    reference: LogoReference,
) -> Result<StoredLogo, Failure> {
    let documents = store.documents().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "Logos cannot be read: Documents is not configured",
    ))?;
    let bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or((StatusCode::UNAUTHORIZED, "A bearer token is required"))?;
    let bytes = documents.download(bearer, scope, reference).await?;
    let logo = image_format::logo(bytes)
        .await
        .map_err(|invalid| match invalid {
            image_format::Invalid::Busy => {
                (StatusCode::SERVICE_UNAVAILABLE, "Image processing is busy")
            }
            image_format::Invalid::Svg(detail) => (StatusCode::UNPROCESSABLE_ENTITY, detail),
            _ => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "The logo must be a PNG, JPEG or SVG image",
            ),
        })?;
    let sha256 = Sha256::digest(&logo.png)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(StoredLogo {
        reference,
        width: logo.width,
        height: logo.height,
        sha256,
        png: bson::Binary {
            subtype: BinarySubtype::Generic,
            bytes: logo.png,
        },
    })
}

/// Reads logo bytes from Documents through a short-lived download grant, as the caller.
pub(crate) struct Documents {
    peer: Peer,
}

const DOCUMENTS_SETTING: &str = "MASTER_DATA_DOCUMENTS_AUTHORITY";

impl Documents {
    pub(crate) fn from_env() -> io::Result<Option<Arc<Self>>> {
        let invalid = || io::Error::other(format!("{DOCUMENTS_SETTING} must be host:port"));
        match env::var(DOCUMENTS_SETTING) {
            Ok(authority) => Peer::new(&authority, &authority, DOCUMENTS_TIMEOUT)
                .map(|peer| Some(Arc::new(Self { peer })))
                .map_err(|_| invalid()),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(_) => Err(invalid()),
        }
    }

    async fn post(
        &self,
        bearer: &HeaderValue,
        scope: Scope,
        path: String,
        body: Value,
        max_bytes: usize,
    ) -> Result<Vec<u8>, Failure> {
        let scope = OwnerScope {
            tenant_id: scope.tenant,
            organization_id: scope.organization,
        };
        let request = Request {
            method: Method::Post,
            path,
            query: None,
            body: Some(body),
        };
        let reply = self
            .peer
            .send(bearer, scope, request, max_bytes, &[200, 201])
            .await
            .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "Documents is unavailable"))?;
        match reply.response.status {
            200 | 201 => Ok(reply.response.body),
            401 | 403 => Err((
                StatusCode::FORBIDDEN,
                "The logo document cannot be read with your permissions",
            )),
            404 => Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                "The logo document version was not found",
            )),
            _ => Err((StatusCode::SERVICE_UNAVAILABLE, "Documents is unavailable")),
        }
    }

    async fn download(
        &self,
        bearer: &HeaderValue,
        scope: Scope,
        reference: LogoReference,
    ) -> Result<Vec<u8>, Failure> {
        #[derive(Deserialize)]
        struct Grant {
            grant: String,
            redeem_path: String,
        }
        let path = format!(
            "/v1/documents/{}/versions/{}/download-grants",
            reference.document_id, reference.version
        );
        let grant = self.post(bearer, scope, path, json!({}), 4096).await?;
        let grant: Grant = serde_json::from_slice(&grant)
            .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "Documents is unavailable"))?;
        if !grant.redeem_path.starts_with("/v1/documents/downloads/") {
            return Err((StatusCode::SERVICE_UNAVAILABLE, "Documents is unavailable"));
        }
        let body = json!({ "grant": grant.grant });
        // A larger file fails the bounded read and is reported as unavailable.
        self.post(bearer, scope, grant.redeem_path, body, MAX_LOGO_BYTES)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn details() -> Value {
        json!({
            "legal_name": "Synthetische Maschinenbau GmbH",
            "address": {"street": "Beispielweg 12", "postal_code": "70173",
                        "city": "Stuttgart", "country": "DE"},
            "contact_lines": ["Phone +49 711 000000-0", "info@example.com"],
            "vat_id": "DE000000000",
            "register_entry": "Amtsgericht Stuttgart HRB 000000",
            "bank": {"bank_name": "Synthetic Bank", "iban": "de89 3704 0044 0532 0130 00",
                     "bic": "COBADEFFXXX"},
            "footer_text": "Managing director: Erika Example",
            "accent_color": "#1F4E79",
        })
    }

    fn parse(body: Value) -> Result<PutProfile, ()> {
        PutProfile::parse(body.to_string().as_bytes()).ok_or(())
    }

    #[test]
    fn a_put_body_carries_the_revision_logo_and_normalized_details() {
        let mut body = details();
        body["expected_revision"] = json!(0);
        body["logo"] = json!({"document_id": Uuid::from_u128(7), "version": 2});
        let command = parse(body.clone()).unwrap();
        assert_eq!(command.expected_revision, 0);
        assert_eq!(command.logo.unwrap().version, 2);
        let details = command.details.normalized().unwrap();
        assert_eq!(details.bank.unwrap().iban, "DE89370400440532013000");

        let mut unknown = body.clone();
        unknown["fax"] = json!("+49");
        assert!(parse(unknown).is_err(), "unknown fields are rejected");
        let mut missing = body;
        missing.as_object_mut().unwrap().remove("expected_revision");
        assert!(parse(missing).is_err());
    }

    #[test]
    fn rejects_what_would_print_wrong() {
        for (field, value) in [
            ("legal_name", json!(" ")),
            ("vat_id", json!("123456789")),
            ("accent_color", json!("blue")),
            ("footer_text", json!("x".repeat(161))),
            ("contact_lines", json!(["a", "b", "c", "d", "e"])),
            (
                "bank",
                json!({"bank_name": "Synthetic Bank", "iban": "DE89370400440532013001"}),
            ),
            (
                "bank",
                json!({"bank_name": "Synthetic Bank", "iban": "DE89370400440532013000", "bic": "COBA"}),
            ),
        ] {
            let mut body = details();
            body[field] = value;
            body["expected_revision"] = json!(1);
            let command = parse(body).unwrap();
            assert!(command.details.normalized().is_err(), "{field}");
        }
        let mut minimal = details();
        for field in [
            "contact_lines",
            "vat_id",
            "register_entry",
            "bank",
            "footer_text",
            "accent_color",
        ] {
            minimal.as_object_mut().unwrap().remove(field);
        }
        minimal["expected_revision"] = json!(0);
        assert!(parse(minimal).unwrap().details.normalized().is_ok());
    }

    #[test]
    fn prices_are_net_unless_the_profile_says_otherwise() {
        let net: Details = serde_json::from_value(details()).unwrap();
        assert!(!net.prices_include_vat);
        assert_eq!(
            serde_json::to_value(net).unwrap().get("prices_include_vat"),
            None
        );
        let mut body = details();
        body["prices_include_vat"] = json!(true);
        let gross: Details = serde_json::from_value(body.clone()).unwrap();
        assert!(gross.normalized().unwrap().prices_include_vat);
        body["small_business"] = json!(true);
        let both: Details = serde_json::from_value(body.clone()).unwrap();
        assert!(both.normalized().is_err());
        body["prices_include_vat"] = json!(false);
        let small: Details = serde_json::from_value(body.clone()).unwrap();
        assert!(small.normalized().unwrap().small_business);
    }

    #[test]
    fn checks_the_iban_check_digits() {
        assert!(valid_iban("DE89370400440532013000"));
        assert!(valid_iban("GB82WEST12345698765432"));
        assert!(!valid_iban("DE88370400440532013000"));
        assert!(!valid_iban("DE89"));
    }
}
