use crate::{
    company_profile::valid_vat_id,
    domain::Scope,
    http::{problem, unavailable},
    store::Store,
};
use axum::{
    Extension, Json,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{self, Document, doc},
    error::{ErrorKind, WriteFailure},
    options::IndexOptions,
};
use nabs_values::Decimal;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::time::timeout;
use uuid::Uuid;

pub(crate) mod contacts;
pub(crate) mod import;
pub(crate) mod next_code;
mod search;
pub(crate) use search::search;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    Customer,
    Supplier,
}

impl Role {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Customer => "customer",
            Self::Supplier => "supplier",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegisterPartner {
    pub(crate) code: String,
    pub(crate) name: String,
    pub(crate) roles: Vec<Role>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) profile: Option<Profile>,
}

/// Without contact the partner has no contact person; omitted terms get the company's defaults
/// ([`DEFAULT_PAYMENT_DAYS`], [`DEFAULT_CURRENCY`], the language of the billing country).
#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Profile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) contact: Option<String>,
    pub(crate) address: Address,
    pub(crate) delivery_address: Address,
    #[serde(default = "default_payment_days")]
    pub(crate) payment_days: u16,
    #[serde(default = "default_currency")]
    pub(crate) currency: String,
    /// Empty only between reading a command and [`Profile::complete`].
    #[serde(default)]
    pub(crate) language: String,
    /// The VAT ID a tax-free delivery or a reverse charge within the EU needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) vat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cash_discount: Option<CashDiscount>,
}

/// Percent off an invoice paid within some days (Skonto).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CashDiscount {
    percent: Decimal,
    days: u16,
}

impl CashDiscount {
    fn is_valid(&self, payment_days: u16) -> bool {
        self.percent.is_positive()
            && self.percent.scale() <= 2
            && Decimal::new(100, 0).is_ok_and(|all| self.percent < all)
            && (1..=payment_days).contains(&self.days)
    }
}

/// Payment terms a partner gets unless agreed otherwise.
pub(crate) const DEFAULT_PAYMENT_DAYS: u16 = 30;
/// The currency Sales and Procurement trade in.
pub(crate) const DEFAULT_CURRENCY: &str = "EUR";

fn default_payment_days() -> u16 {
    DEFAULT_PAYMENT_DAYS
}

fn default_currency() -> String {
    DEFAULT_CURRENCY.to_owned()
}

/// The document language for a partner in this country: German where it is an official
/// language, English elsewhere.
pub(crate) fn default_language(country: &str) -> String {
    match country {
        "DE" | "AT" | "CH" | "LI" | "LU" => "de",
        _ => "en",
    }
    .to_owned()
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Address {
    pub(crate) street: String,
    pub(crate) postal_code: String,
    pub(crate) city: String,
    pub(crate) country: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Addresses {
    billing: Address,
    delivery: Address,
}

pub(crate) fn text(value: &str) -> bool {
    (1..=120).contains(&value.chars().count())
        && !value.trim().is_empty()
        && !value.chars().any(char::is_control)
}

fn valid_code(value: &str) -> bool {
    (1..=32).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
}

impl Address {
    pub(crate) fn is_valid(&self) -> bool {
        text(&self.street)
            && text(&self.postal_code)
            && text(&self.city)
            && self.country.len() == 2
            && self.country.bytes().all(|c| c.is_ascii_uppercase())
    }
}

impl Profile {
    /// Fills an omitted language from the billing country.
    fn complete(&mut self) {
        if self.language.is_empty() {
            self.language = default_language(&self.address.country);
        }
    }

    fn is_valid(&self) -> bool {
        self.address.is_valid()
            && self.delivery_address.is_valid()
            && valid_profile_details(
                self.contact.as_deref(),
                self.payment_days,
                &self.currency,
                &self.language,
            )
            && self.vat_id.as_deref().is_none_or(valid_vat_id)
            && (self.cash_discount.as_ref()).is_none_or(|own| own.is_valid(self.payment_days))
    }
}

fn valid_profile_details(
    contact: Option<&str>,
    payment_days: u16,
    currency: &str,
    language: &str,
) -> bool {
    contact.is_none_or(text)
        && payment_days <= 365
        && currency.len() == 3
        && currency.bytes().all(|c| c.is_ascii_uppercase())
        && language.len() == 2
        && language.bytes().all(|c| c.is_ascii_lowercase())
}

#[derive(Deserialize, Serialize)]
struct Partner {
    #[serde(rename = "_id", with = "uuid::serde::hyphenated")]
    id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    tenant_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    organization_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    created_by: Uuid,
    schema_version: u32,
    revision: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    addresses: Option<Addresses>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    search_keys_v1: Option<Vec<String>>,
    /// Set when a person merged this duplicate into another partner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    merged_into: Option<MergedInto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    contacts: Vec<contacts::Contact>,
    #[serde(flatten)]
    details: RegisterPartner,
}

/// The partner a duplicate was merged into, as it was named then.
#[derive(Clone, Deserialize, Serialize)]
struct MergedInto {
    id: String,
    code: String,
    name: String,
    at: String,
    by: String,
}

/// A partner merged into this one.
#[derive(Serialize)]
struct MergedPartner {
    id: String,
    code: String,
    name: String,
}

#[derive(Serialize)]
struct PartnerView {
    id: Uuid,
    tenant_id: Uuid,
    organization_id: Uuid,
    created_by: Uuid,
    schema_version: u32,
    revision: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    addresses: Option<Addresses>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_by: Option<String>,
    /// Present on reads; command responses leave it out.
    #[serde(skip_serializing_if = "nabs_record_tags::untagged")]
    tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    merged_into: Option<MergedInto>,
    /// On a single partner's read: the duplicates merged into it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    merged: Vec<MergedPartner>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    contacts: Vec<contacts::Contact>,
    #[serde(flatten)]
    details: RegisterPartner,
}

impl Partner {
    fn new(scope: Scope, mut details: RegisterPartner) -> Result<Self, &'static str> {
        if !valid_code(&details.code) {
            return Err("Partner code must have 1-32 uppercase ASCII letters, digits or hyphens");
        }
        if !text(&details.name) {
            return Err(
                "Partner name must have 1-120 characters, without controls, and cannot be blank",
            );
        }
        match details.roles.as_slice() {
            [_] => {}
            [first, second] if first != second => {}
            _ => return Err("Choose customer, supplier, or both without duplicates"),
        }
        if let Some(profile) = details.profile.as_mut() {
            profile.complete();
        }
        if details
            .profile
            .as_ref()
            .is_some_and(|profile| !profile.is_valid())
        {
            return Err("Invalid partner contact, address, payment terms, currency or language");
        }
        Ok(Self {
            id: Uuid::new_v4(),
            tenant_id: scope.tenant,
            organization_id: scope.organization,
            created_by: scope.actor,
            revision: 1,
            schema_version: 1,
            addresses: None,
            updated_by: None,
            search_keys_v1: Some(search::index_keys(&details.code, &details.name)),
            merged_into: None,
            contacts: Vec::new(),
            details,
        })
    }

    fn view(self) -> PartnerView {
        let addresses = self
            .details
            .profile
            .as_ref()
            .map(|profile| Addresses {
                billing: profile.address.clone(),
                delivery: profile.delivery_address.clone(),
            })
            .or(self.addresses);
        let printed = self.details.profile.as_ref();
        let contacts = contacts::listed(
            &self.contacts,
            printed.and_then(|profile| profile.contact.as_deref()),
        );
        PartnerView {
            id: self.id,
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
            created_by: self.created_by,
            schema_version: self.schema_version,
            revision: self.revision,
            addresses,
            updated_by: self.updated_by,
            tags: None,
            merged_into: self.merged_into,
            merged: Vec::new(),
            contacts,
            details: self.details,
        }
    }
}

fn collection(database: &Database) -> Collection<Partner> {
    database.collection("partners")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PartnersQuery {
    role: Option<Role>,
    query: Option<String>,
    #[serde(default)]
    sort: PartnerSort,
    after: Option<String>,
    after_name: Option<String>,
    limit: Option<u8>,
    /// Only partners carrying this tag (any case).
    tag: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PartnerSort {
    #[default]
    Code,
    Name,
}

#[derive(Serialize)]
struct PartnersPage {
    items: Vec<PartnerView>,
    next_after: Option<String>,
}

pub(crate) async fn list(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Query(query): Query<PartnersQuery>,
) -> Response {
    let limit = query.limit.unwrap_or(25);
    if !(1..=50).contains(&limit) {
        return problem(StatusCode::BAD_REQUEST, "Limit must be between 1 and 50");
    }
    let mut filter = doc! {
        "tenant_id": scope.tenant.to_string(),
        "organization_id": scope.organization.to_string(),
        "merged_into": { "$exists": false },
    };
    if let Some(role) = query.role {
        filter.insert("roles", role.as_str());
    }
    if let Some(tag) = &query.tag {
        match store
            .partner_tags()
            .tagged(scope.tenant, scope.organization, tag)
            .await
        {
            Ok(ids) => filter.insert("_id", doc! { "$in": ids }),
            Err(error) => return unavailable("list_partners", error),
        };
    }
    if let Some(term) = query.query {
        if !text(&term) {
            return problem(StatusCode::BAD_REQUEST, "Invalid partner search query");
        }
        let matches = search::lanes(term.trim())
            .into_iter()
            .map(|lane| doc! {search::KEY_FIELD: lane})
            .chain(
                search::scanned(term.trim())
                    .map(|(field, pattern)| doc! {field: {"$regex": pattern, "$options": "i"}}),
            )
            .collect::<Vec<_>>();
        filter.insert("$and", vec![doc! {"$or": matches}]);
    }
    let order = match (&query.sort, query.after, query.after_name) {
        (PartnerSort::Code, Some(code), None) if valid_code(&code) => {
            filter.insert("code", doc! {"$gt": code});
            doc! {"code": 1}
        }
        (PartnerSort::Name, Some(code), Some(name)) if valid_code(&code) && text(&name) => {
            filter.insert(
                "$or",
                vec![
                    doc! {"name": {"$gt": &name}},
                    doc! {"name": name, "code": {"$gt": code}},
                ],
            );
            doc! {"name": 1, "code": 1}
        }
        (PartnerSort::Code, None, None) => doc! {"code": 1},
        (PartnerSort::Name, None, None) => doc! {"name": 1, "code": 1},
        _ => return problem(StatusCode::BAD_REQUEST, "Invalid partner page cursor"),
    };
    let limit = usize::from(limit);
    let result = timeout(Duration::from_secs(5), async {
        let mut cursor = collection(store.database())
            .find(filter)
            .sort(order)
            .collation(search::binary_collation())
            .max_time(search::MAX_TIME)
            .limit(limit as i64 + 1)
            .await?;
        let mut items = Vec::with_capacity(limit);
        let mut next_after = None;
        while cursor.advance().await? {
            if items.len() == limit {
                next_after = items
                    .last()
                    .map(|item: &PartnerView| item.details.code.clone());
                break;
            }
            items.push(cursor.deserialize_current()?.view());
        }
        let mut tags = store
            .partner_tags()
            .of(
                scope.tenant,
                scope.organization,
                items.iter().map(|item| item.id.to_string()),
            )
            .await?;
        for item in &mut items {
            item.tags = Some(tags.remove(&item.id.to_string()).unwrap_or_default());
        }
        Ok::<_, mongodb::error::Error>(PartnersPage { items, next_after })
    })
    .await
    .map_err(mongodb::error::Error::custom)
    .flatten();
    match result {
        Ok(page) => Json(page).into_response(),
        Err(error) => unavailable("list_partners", error),
    }
}

/// The ids among `ids` of partners in the scope.
pub(crate) async fn existing(
    database: &Database,
    scope: Scope,
    ids: Vec<String>,
) -> mongodb::error::Result<Vec<String>> {
    let mut filter = Store::scope_selector(scope);
    filter.insert("_id", doc! { "$in": ids });
    let mut cursor = collection(database)
        .clone_with_type::<Document>()
        .find(filter)
        .projection(doc! { "_id": 1 })
        .max_time(Duration::from_secs(2))
        .await?;
    let mut found = Vec::new();
    while cursor.advance().await? {
        if let Ok(id) = cursor.deserialize_current()?.get_str("_id") {
            found.push(id.to_owned());
        }
    }
    Ok(found)
}

/// The codes of these partners.
pub(crate) async fn codes(
    store: &Store,
    scope: Scope,
    ids: &[Uuid],
) -> mongodb::error::Result<std::collections::BTreeMap<Uuid, String>> {
    let mut found = std::collections::BTreeMap::new();
    if ids.is_empty() {
        return Ok(found);
    }
    let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
    let mut filter = Store::scope_selector(scope);
    filter.insert("_id", doc! { "$in": ids });
    let mut cursor = collection(store.database()).find(filter).await?;
    while cursor.advance().await? {
        let partner = cursor.deserialize_current()?;
        found.insert(partner.id, partner.details.code);
    }
    Ok(found)
}

pub(crate) async fn supplier_exists(
    store: &Store,
    scope: Scope,
    id: Uuid,
    session: &mut ClientSession,
) -> mongodb::error::Result<bool> {
    let mut filter = Store::scoped_id(scope, id);
    filter.insert("roles", Role::Supplier.as_str());
    Ok(collection(store.database())
        .find_one(filter)
        .session(session)
        .await?
        .is_some())
}

/// Whether the partner exists in this scope and has the supplier role.
pub(crate) async fn is_supplier(
    store: &Store,
    scope: Scope,
    id: Uuid,
) -> mongodb::error::Result<bool> {
    let mut filter = Store::scoped_id(scope, id);
    filter.insert("roles", Role::Supplier.as_str());
    Ok(collection(store.database())
        .clone_with_type::<Document>()
        .find_one(filter)
        .projection(doc! { "_id": 1 })
        .max_time(Duration::from_secs(2))
        .await?
        .is_some())
}

pub(crate) async fn ensure_index(database: &Database) -> mongodb::error::Result<()> {
    collection(database)
        .create_index(
            IndexModel::builder()
                .keys(doc! {"tenant_id": 1, "organization_id": 1, "code": 1})
                .options(
                    IndexOptions::builder()
                        .name("partner_scope_code_v1".to_owned())
                        .unique(true)
                        .build(),
                )
                .build(),
        )
        .await?;
    collection(database)
        .create_index(
            IndexModel::builder()
                .keys(doc! {"tenant_id": 1, "organization_id": 1, "name": 1, "code": 1})
                .options(
                    IndexOptions::builder()
                        .name("partner_scope_name_code_v1".to_owned())
                        .collation(search::binary_collation())
                        .build(),
                )
                .build(),
        )
        .await?;
    search::prepare(database).await
}

pub(crate) async fn register(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    body: Result<Json<RegisterPartner>, JsonRejection>,
) -> Response {
    let Json(command) = match body {
        Ok(body) => body,
        Err(rejection) => return problem(rejection.status(), "Invalid JSON request"),
    };
    let partner = match Partner::new(scope, command) {
        Ok(partner) => partner,
        Err(detail) => return problem(StatusCode::UNPROCESSABLE_ENTITY, detail),
    };
    match collection(store.database()).insert_one(&partner).await {
        Ok(_) => (
            StatusCode::CREATED,
            [(header::LOCATION, format!("/v1/partners/{}", partner.id))],
            Json(partner.view()),
        )
            .into_response(),
        Err(error) => match error.kind.as_ref() {
            ErrorKind::Write(WriteFailure::WriteError(e)) if e.code == 11000 => {
                problem(StatusCode::CONFLICT, "Partner code already registered")
            }
            _ => unavailable("register_partner", error),
        },
    }
}

pub(crate) async fn find(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid partner ID");
    };
    match collection(store.database())
        .find_one(Store::scoped_id(scope, id))
        .await
    {
        Ok(Some(partner)) => {
            let mut view = partner.view();
            match store
                .partner_tags()
                .one(scope.tenant, scope.organization, &id.to_string())
                .await
            {
                Ok(tags) => view.tags = Some(tags),
                Err(error) => return unavailable("find_partner", error),
            }
            match merged_into(store.database(), scope, id).await {
                Ok(merged) => view.merged = merged,
                Err(error) => return unavailable("find_partner", error),
            }
            Json(view).into_response()
        }
        Ok(None) => problem(StatusCode::NOT_FOUND, "Partner not found"),
        Err(error) => unavailable("find_partner", error),
    }
}

/// The duplicates merged into a partner, by code (at most 50).
async fn merged_into(
    database: &Database,
    scope: Scope,
    id: Uuid,
) -> mongodb::error::Result<Vec<MergedPartner>> {
    let mut filter = Store::scope_selector(scope);
    filter.insert("merged_into.id", id.to_string());
    let mut cursor = collection(database)
        .clone_with_type::<Document>()
        .find(filter)
        .projection(doc! { "code": 1, "name": 1 })
        .sort(doc! { "code": 1 })
        .limit(50)
        .max_time(Duration::from_secs(2))
        .await?;
    let mut merged = Vec::new();
    while cursor.advance().await? {
        let row = cursor.deserialize_current()?;
        if let (Ok(id), Ok(code), Ok(name)) =
            (row.get_str("_id"), row.get_str("code"), row.get_str("name"))
        {
            merged.push(MergedPartner {
                id: id.to_owned(),
                code: code.to_owned(),
                name: name.to_owned(),
            });
        }
    }
    Ok(merged)
}

pub(crate) async fn check_document_attachment(
    state: State<Store>,
    scope: Extension<Scope>,
    id: Path<String>,
) -> Response {
    let response = find(state, scope, id).await;
    if response.status() == StatusCode::OK {
        StatusCode::NO_CONTENT.into_response()
    } else {
        response
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetAddresses {
    expected_revision: u32,
    addresses: Addresses,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssignRole {
    expected_revision: u32,
    role: Role,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateDetails {
    expected_revision: u32,
    name: String,
    profile_details: Option<ProfileDetails>,
}

/// Omitted fields get the same defaults as at registration.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileDetails {
    #[serde(default)]
    contact: Option<String>,
    #[serde(default = "default_payment_days")]
    payment_days: u16,
    #[serde(default = "default_currency")]
    currency: String,
    #[serde(default)]
    language: Option<String>,
    /// Absent keeps the stored VAT ID, so a client that does not know the field cannot clear
    /// it; `null` clears it.
    #[serde(default, deserialize_with = "present")]
    vat_id: Option<Option<String>>,
    /// Kept and cleared like the VAT ID.
    #[serde(default, deserialize_with = "present")]
    cash_discount: Option<Option<CashDiscount>>,
}

fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(input).map(Some)
}

enum Change {
    Addresses(Addresses),
    Role(Role),
    Details(UpdateDetails),
    /// Everyone to talk to there, the main contact first.
    Contacts(Vec<contacts::Contact>),
}

pub(crate) async fn update_details(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    body: Result<Json<UpdateDetails>, JsonRejection>,
) -> Response {
    let Json(command) = match body {
        Ok(body) => body,
        Err(rejection) => return problem(rejection.status(), "Invalid JSON request"),
    };
    if !text(&command.name)
        || command.profile_details.as_ref().is_some_and(|profile| {
            !valid_profile_details(
                profile.contact.as_deref(),
                profile.payment_days,
                &profile.currency,
                profile.language.as_deref().unwrap_or("de"),
            ) || !profile
                .vat_id
                .iter()
                .flatten()
                .all(|vat_id: &String| valid_vat_id(vat_id))
                || !(profile.cash_discount.iter().flatten())
                    .all(|own| own.is_valid(profile.payment_days))
        })
    {
        return problem(StatusCode::UNPROCESSABLE_ENTITY, "Invalid partner details");
    }
    change_partner(
        &store,
        scope,
        &id,
        command.expected_revision,
        Change::Details(command),
    )
    .await
}

pub(crate) async fn set_addresses(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    body: Result<Json<SetAddresses>, JsonRejection>,
) -> Response {
    let Json(command) = match body {
        Ok(body) => body,
        Err(rejection) => return problem(rejection.status(), "Invalid JSON request"),
    };
    if !command.addresses.billing.is_valid() || !command.addresses.delivery.is_valid() {
        return problem(StatusCode::UNPROCESSABLE_ENTITY, "Invalid partner address");
    }
    change_partner(
        &store,
        scope,
        &id,
        command.expected_revision,
        Change::Addresses(command.addresses),
    )
    .await
}

pub(crate) async fn assign_role(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    body: Result<Json<AssignRole>, JsonRejection>,
) -> Response {
    let Json(command) = match body {
        Ok(body) => body,
        Err(rejection) => return problem(rejection.status(), "Invalid JSON request"),
    };
    change_partner(
        &store,
        scope,
        &id,
        command.expected_revision,
        Change::Role(command.role),
    )
    .await
}

impl Change {
    fn update(self, current: &Partner, actor: Uuid) -> Result<Document, bson::ser::Error> {
        let mut fields = doc! { "updated_by": actor.to_string() };
        let mut update = doc! { "$inc": { "revision": 1 } };
        match self {
            Self::Addresses(addresses) if current.details.profile.is_some() => {
                // Keep one source of truth for legacy profiles and their v1 consumers.
                fields.insert("profile.address", bson::to_document(&addresses.billing)?);
                fields.insert(
                    "profile.delivery_address",
                    bson::to_document(&addresses.delivery)?,
                );
            }
            Self::Addresses(addresses) => {
                fields.insert("addresses", bson::to_document(&addresses)?);
            }
            Self::Role(role) => {
                update.insert("$addToSet", doc! { "roles": role.as_str() });
            }
            Self::Contacts(contacts) => {
                if current.details.profile.is_some() {
                    match contacts.first() {
                        Some(main) => {
                            fields.insert("profile.contact", main.line());
                        }
                        None => {
                            update.insert("$unset", doc! { "profile.contact": "" });
                        }
                    }
                }
                fields.insert("contacts", bson::to_bson(&contacts)?);
            }
            Self::Details(details) => {
                fields.insert(
                    search::KEY_FIELD,
                    search::index_keys(&current.details.code, &details.name),
                );
                fields.insert("name", details.name);
                match (details.profile_details, &current.addresses) {
                    (Some(profile), _) if let Some(stored) = &current.details.profile => {
                        let mut cleared = doc! {};
                        match profile.contact {
                            Some(contact) => {
                                fields.insert("profile.contact", contact);
                            }
                            None => {
                                cleared.insert("profile.contact", "");
                            }
                        }
                        match profile.vat_id {
                            Some(Some(vat_id)) => {
                                fields.insert("profile.vat_id", vat_id);
                            }
                            Some(None) => {
                                cleared.insert("profile.vat_id", "");
                            }
                            None => {}
                        }
                        match profile.cash_discount {
                            Some(Some(own)) => {
                                fields.insert("profile.cash_discount", bson::to_document(&own)?);
                            }
                            Some(None) => {
                                cleared.insert("profile.cash_discount", "");
                            }
                            None => {}
                        }
                        if !cleared.is_empty() {
                            update.insert("$unset", cleared);
                        }
                        fields.insert("profile.payment_days", i32::from(profile.payment_days));
                        fields.insert("profile.currency", profile.currency);
                        fields.insert(
                            "profile.language",
                            profile
                                .language
                                .unwrap_or_else(|| default_language(&stored.address.country)),
                        );
                    }
                    // The first contact and payment terms turn the addresses into a profile.
                    (Some(profile), Some(addresses)) => {
                        let profile = Profile {
                            contact: (profile.contact)
                                .or_else(|| Some(current.contacts.first()?.line())),
                            address: addresses.billing.clone(),
                            delivery_address: addresses.delivery.clone(),
                            payment_days: profile.payment_days,
                            currency: profile.currency,
                            language: profile
                                .language
                                .unwrap_or_else(|| default_language(&addresses.billing.country)),
                            vat_id: profile.vat_id.flatten(),
                            cash_discount: profile.cash_discount.flatten(),
                        };
                        fields.insert("profile", bson::to_document(&profile)?);
                        update.insert("$unset", doc! { "addresses": "" });
                    }
                    _ => {}
                }
            }
        }
        update.insert("$set", fields);
        Ok(update)
    }
}

async fn change_partner(
    store: &Store,
    scope: Scope,
    id: &str,
    expected_revision: u32,
    change: Change,
) -> Response {
    let Ok(id) = Uuid::parse_str(id) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid partner ID");
    };
    if expected_revision == 0 || expected_revision == u32::MAX {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid expected revision",
        );
    }
    let target = collection(store.database());
    let mut filter = Store::scoped_id(scope, id);
    let current = match target.find_one(filter.clone()).await {
        Ok(Some(partner)) => partner,
        Ok(None) => return problem(StatusCode::NOT_FOUND, "Partner not found"),
        Err(error) => return unavailable("read_partner_for_change", error),
    };
    if current.revision != expected_revision {
        return problem(StatusCode::CONFLICT, "Partner revision no longer matches");
    }
    match &change {
        Change::Role(role) if current.details.roles.contains(role) => {
            return problem(StatusCode::CONFLICT, "Partner role already assigned");
        }
        Change::Details(details)
            if details.profile_details.is_some()
                && current.details.profile.is_none()
                && current.addresses.is_none() =>
        {
            return problem(
                StatusCode::CONFLICT,
                "Set the partner addresses before its contact and payment terms",
            );
        }
        _ => {}
    }
    let update = match change.update(&current, scope.actor) {
        Ok(update) => update,
        Err(_) => {
            return problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Cannot encode partner change",
            );
        }
    };
    filter.insert("revision", i64::from(expected_revision));
    match target.update_one(filter, update).await {
        Ok(result) if result.matched_count == 1 => StatusCode::NO_CONTENT.into_response(),
        Ok(_) => problem(StatusCode::CONFLICT, "Partner revision no longer matches"),
        Err(error) => unavailable("change_partner", error),
    }
}
