//! Partner rows of a spreadsheet import, matched by partner code. A row changes a partner
//! through the same commands as the API: roles are only added, the billing address and the
//! name and payment terms are replaced, and whom the row names becomes the main contact. Columns
//! left empty change nothing. A partner
//! merged into another one is not changed: nobody would see it.
use super::{
    Address, Addresses, Change, Partner, Profile, ProfileDetails, RegisterPartner, Role,
    UpdateDetails, change_partner, collection,
    contacts::{self, Contact},
    text, valid_code, valid_profile_details, valid_vat_id,
};
use crate::{
    countries,
    domain::Scope,
    imports::{Report, Row, Status, repeated, whole},
    store::{InsertError, Store},
};
use axum::http::StatusCode;
use mongodb::bson::doc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const COLUMNS: &[&str] = &[
    "code",
    "name",
    "roles",
    "contact",
    "email",
    "phone",
    "street",
    "postal_code",
    "city",
    "country",
    "payment_days",
    "currency",
    "language",
    "vat_id",
];
const PROFILE: &[&str] = &[
    "street",
    "postal_code",
    "city",
    "country",
    "payment_days",
    "currency",
    "language",
    "vat_id",
];

#[derive(Debug, PartialEq)]
struct Wanted {
    code: String,
    name: String,
    roles: Vec<Role>,
    profile: Option<Profile>,
    /// Everyone to talk to there, when the row names a contact, an address or a number.
    contacts: Option<Vec<Contact>>,
}

/// What a plain address list leaves out for a new partner; everything can be changed later.
fn usual(column: &str) -> Option<&'static str> {
    match column {
        "country" => Some("DE"),
        "payment_days" => Some("30"),
        "currency" => Some("EUR"),
        "language" => Some("de"),
        _ => None,
    }
}

fn roles(value: &str) -> Option<Vec<Role>> {
    let value = value.to_lowercase();
    let mut roles = Vec::new();
    for word in value.split([',', ';', '+', '/', '&', ' ']) {
        let role = match word {
            "" | "and" | "und" => continue,
            "both" | "beide" => {
                roles.extend([Role::Customer, Role::Supplier]);
                continue;
            }
            "customer" | "kunde" => Role::Customer,
            "supplier" | "lieferant" => Role::Supplier,
            _ => return None,
        };
        roles.push(role);
    }
    let mut unique = Vec::new();
    for role in roles {
        if !unique.contains(&role) {
            unique.push(role);
        }
    }
    (!unique.is_empty()).then_some(unique)
}

fn key(row: &Row) -> String {
    row.get("code").unwrap_or_default().to_uppercase()
}

/// What a partner has in a profile column.
fn stored(partner: &Partner, column: &str) -> Option<String> {
    let profile = partner.details.profile.as_ref();
    let address = profile
        .map(|stored| &stored.address)
        .or(partner.addresses.as_ref().map(|stored| &stored.billing));
    match column {
        "street" => Some(address?.street.clone()),
        "postal_code" => Some(address?.postal_code.clone()),
        "city" => Some(address?.city.clone()),
        "country" => Some(address?.country.clone()),
        "payment_days" => Some(profile?.payment_days.to_string()),
        "currency" => Some(profile?.currency.clone()),
        "language" => Some(profile?.language.clone()),
        "vat_id" => profile?.vat_id.clone(),
        _ => None,
    }
}

/// The people to talk to at a partner, the main contact first.
fn people(partner: Option<&Partner>) -> Vec<Contact> {
    partner.map_or_else(Vec::new, |partner| {
        let profile = partner.details.profile.as_ref();
        contacts::listed(
            &partner.contacts,
            profile.and_then(|profile| profile.contact.as_deref()),
        )
    })
}

/// The partner as a row wants it. An empty cell keeps what the matched partner has.
fn wanted(row: &Row, current: Option<&Partner>) -> Result<Wanted, Vec<String>> {
    let mut errors = Vec::new();
    let code = key(row);
    if !valid_code(&code) {
        errors.push("code: 1-32 letters, digits or hyphens".to_owned());
    }
    let name = row.get("name").unwrap_or_default().to_owned();
    if !text(&name) {
        errors.push("name: 1-120 characters".to_owned());
    }
    let roles = roles(row.get("roles").unwrap_or_default()).unwrap_or_else(|| {
        errors.push("roles: customer, supplier or both".to_owned());
        Vec::new()
    });
    let kept = |column: &str| current.and_then(|partner| stored(partner, column));
    let changes = PROFILE.iter().any(|column| {
        row.get(column)
            .is_some_and(|given| kept(column).as_deref() != Some(given))
    });
    let known = |column: &str| {
        (row.get(column).map(str::to_owned))
            .or_else(|| kept(column))
            .or_else(|| usual(column).map(str::to_owned))
    };
    let missing: Vec<&str> = PROFILE
        .iter()
        .copied()
        .filter(|column| known(column).is_none() && *column != "vat_id")
        .collect();
    let talk_to = people(current);
    let person = ["contact", "email", "phone"].map(|column| row.get(column));
    let contacts = person.iter().any(Option::is_some).then(|| {
        let german = known("language").is_some_and(|language| language.eq_ignore_ascii_case("de"));
        let office = if german { "Zentrale" } else { "Office" };
        contacts::imported(&talk_to, person, office).unwrap_or_else(|| {
            errors.push(
                "contact: a name, a valid e-mail address and a phone number up to 40 characters"
                    .to_owned(),
            );
            Vec::new()
        })
    });
    let profile = if !changes {
        None
    } else if !missing.is_empty() {
        errors.push(format!(
            "Fill in all of street, postal code and city or none; missing {}",
            missing.join(", ")
        ));
        None
    } else {
        let cell = |column| known(column).unwrap_or_default();
        let address = Address {
            street: cell("street"),
            postal_code: cell("postal_code"),
            city: cell("city"),
            country: countries::code(&cell("country")),
        };
        if !address.is_valid() {
            errors.push(
                "Address: street, postal code and city up to 120 characters, country as two letters (DE)"
                    .to_owned(),
            );
        }
        let payment_days = whole(&cell("payment_days"), 0..=365).unwrap_or_else(|| {
            errors.push("payment_days: whole days 0-365".to_owned());
            0
        });
        let profile = Profile {
            contact: (contacts.as_ref().unwrap_or(&talk_to).first()).map(Contact::line),
            delivery_address: address.clone(),
            address,
            payment_days,
            currency: cell("currency").to_uppercase(),
            language: cell("language").to_lowercase(),
            vat_id: known("vat_id").map(|id| id.to_uppercase().replace([' ', '.', '-'], "")),
            cash_discount: None,
        };
        if !profile.vat_id.as_deref().is_none_or(valid_vat_id) {
            errors.push("vat_id: country and number, like ATU12345678".to_owned());
        }
        if !valid_profile_details(
            profile.contact.as_deref(),
            profile.payment_days,
            &profile.currency,
            &profile.language,
        ) {
            errors.push(
                "contact up to 120 characters, currency as three letters (EUR), language as two (de)"
                    .to_owned(),
            );
        }
        Some(profile)
    };
    if errors.is_empty() {
        Ok(Wanted {
            code,
            name,
            roles,
            profile,
            contacts,
        })
    } else {
        Err(errors)
    }
}

/// What a row would change on the partner it matches, in the order the commands run.
fn changes(current: &Partner, wanted: &Wanted) -> Vec<String> {
    let mut changes = Vec::new();
    if wanted
        .roles
        .iter()
        .any(|role| !current.details.roles.contains(role))
    {
        changes.push("roles".to_owned());
    }
    if let Some(profile) = &wanted.profile {
        let billing = current
            .details
            .profile
            .as_ref()
            .map(|stored| &stored.address)
            .or(current.addresses.as_ref().map(|stored| &stored.billing));
        if billing != Some(&profile.address) {
            changes.push("address".to_owned());
        }
    }
    if current.details.name != wanted.name {
        changes.push("name".to_owned());
    }
    if (wanted.contacts.as_ref()).is_some_and(|contacts| *contacts != people(Some(current))) {
        changes.push("contact".to_owned());
    }
    if let Some(profile) = &wanted.profile {
        let stored = current.details.profile.as_ref();
        for (field, same) in [
            (
                "payment_days",
                stored.is_some_and(|s| s.payment_days == profile.payment_days),
            ),
            (
                "currency",
                stored.is_some_and(|s| s.currency == profile.currency),
            ),
            (
                "language",
                stored.is_some_and(|s| s.language == profile.language),
            ),
            (
                "vat_id",
                stored.and_then(|s| s.vat_id.as_ref()) == profile.vat_id.as_ref(),
            ),
        ] {
            if !same {
                changes.push(field.to_owned());
            }
        }
    }
    changes
}

fn refused(status: StatusCode) -> String {
    match status {
        StatusCode::CONFLICT => "The partner changed meanwhile; import the file again".to_owned(),
        StatusCode::SERVICE_UNAVAILABLE => "Master Data could not save this row".to_owned(),
        _ => format!("Master Data refused the change ({})", status.as_u16()),
    }
}

async fn update(
    store: &Store,
    scope: Scope,
    current: &Partner,
    wanted: Wanted,
    changes: &[String],
) -> Result<(), String> {
    let id = current.id.to_string();
    let mut revision = current.revision;
    let send = async |revision: &mut u32, change: Change| {
        let status = change_partner(store, scope, &id, *revision, change)
            .await
            .status();
        if status == StatusCode::NO_CONTENT {
            *revision += 1;
            Ok(())
        } else {
            Err(refused(status))
        }
    };
    for role in &wanted.roles {
        if !current.details.roles.contains(role) {
            send(&mut revision, Change::Role(*role)).await?;
        }
    }
    let changed = |field: &str| changes.iter().any(|change| change == field);
    if let Some(profile) = &wanted.profile
        && changed("address")
    {
        let delivery = current
            .details
            .profile
            .as_ref()
            .map(|stored| stored.delivery_address.clone())
            .or(current
                .addresses
                .as_ref()
                .map(|stored| stored.delivery.clone()))
            .unwrap_or_else(|| profile.address.clone());
        let addresses = Addresses {
            billing: profile.address.clone(),
            delivery,
        };
        send(&mut revision, Change::Addresses(addresses)).await?;
    }
    if ["name", "payment_days", "currency", "language", "vat_id"]
        .iter()
        .any(|field| changed(field))
    {
        let details = UpdateDetails {
            expected_revision: revision,
            name: wanted.name,
            profile_details: wanted.profile.map(|profile| ProfileDetails {
                contact: profile.contact,
                payment_days: profile.payment_days,
                currency: profile.currency,
                language: Some(profile.language),
                vat_id: Some(profile.vat_id),
                // The file does not name it; what is agreed stays.
                cash_discount: None,
            }),
        };
        send(&mut revision, Change::Details(details)).await?;
    }
    if let Some(contacts) = wanted.contacts
        && changed("contact")
    {
        send(&mut revision, Change::Contacts(contacts)).await?;
    }
    Ok(())
}

async fn register(store: &Store, scope: Scope, wanted: Wanted) -> Result<(), String> {
    let mut partner = Partner::new(
        scope,
        RegisterPartner {
            code: wanted.code,
            name: wanted.name,
            roles: wanted.roles,
            profile: wanted.profile,
        },
    )
    .map_err(str::to_owned)?;
    partner.contacts = wanted.contacts.unwrap_or_default();
    match collection(store.database())
        .insert_one(&partner)
        .await
        .map_err(Store::classify_insert)
    {
        Ok(_) => Ok(()),
        Err(InsertError::Conflict) => {
            Err("The code was registered meanwhile; import the file again".to_owned())
        }
        Err(InsertError::Database(_)) => Err("Master Data could not save this row".to_owned()),
    }
}

/// The ids of the partners with these codes that are suppliers of the scope. The code of a
/// merged duplicate stands for the partner it was merged into.
pub(crate) async fn suppliers(
    store: &Store,
    scope: Scope,
    codes: &[String],
) -> mongodb::error::Result<BTreeMap<String, uuid::Uuid>> {
    let mut found = BTreeMap::new();
    if codes.is_empty() {
        return Ok(found);
    }
    let mut filter = Store::scope_selector(scope);
    filter.insert("code", doc! {"$in": codes});
    filter.insert("roles", Role::Supplier.as_str());
    let mut cursor = collection(store.database()).find(filter).await?;
    while cursor.advance().await? {
        let partner = cursor.deserialize_current()?;
        let kept = partner.merged_into.and_then(|kept| kept.id.parse().ok());
        found.insert(partner.details.code, kept.unwrap_or(partner.id));
    }
    Ok(found)
}

/// A supplier as a check names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Named {
    pub(crate) code: String,
    pub(crate) name: String,
}

/// The partners with these IDs, by ID.
pub(crate) async fn named(
    store: &Store,
    scope: Scope,
    ids: &BTreeSet<uuid::Uuid>,
) -> mongodb::error::Result<BTreeMap<uuid::Uuid, Named>> {
    let mut found = BTreeMap::new();
    if ids.is_empty() {
        return Ok(found);
    }
    let mut filter = Store::scope_selector(scope);
    let ids: Vec<String> = ids.iter().map(ToString::to_string).collect();
    filter.insert("_id", doc! {"$in": ids});
    let mut cursor = collection(store.database()).find(filter).await?;
    while cursor.advance().await? {
        let partner = cursor.deserialize_current()?;
        let details = partner.details;
        let (code, name) = (details.code, details.name);
        found.insert(partner.id, Named { code, name });
    }
    Ok(found)
}

/// Check (and with `write`, apply) every row against the partners of the scope.
pub(crate) async fn run(
    store: &Store,
    scope: Scope,
    rows: &[Row],
    write: bool,
) -> mongodb::error::Result<Vec<Report>> {
    let keys: Vec<(u32, String)> = rows.iter().map(|row| (row.row, key(row))).collect();
    let repeats = repeated(&keys);
    let codes: Vec<&String> = keys.iter().map(|(_, code)| code).collect();
    let mut filter = Store::scope_selector(scope);
    filter.insert("code", doc! {"$in": codes});
    let mut existing = BTreeMap::new();
    let mut cursor = collection(store.database()).find(filter).await?;
    while cursor.advance().await? {
        let partner = cursor.deserialize_current()?;
        existing.insert(partner.details.code.clone(), partner);
    }
    let mut reports = Vec::with_capacity(rows.len());
    for (row, (number, code)) in rows.iter().zip(keys) {
        if let Some(repeat) = repeats.get(&number) {
            reports.push(Report::error(number, &code, vec![repeat.clone()]));
            continue;
        }
        if let Some(kept) = existing.get(&code).and_then(|p| p.merged_into.as_ref()) {
            let error = format!("Merged into {}; change that partner", kept.code);
            reports.push(Report::error(number, &code, vec![error]));
            continue;
        }
        let wanted = match wanted(row, existing.get(&code)) {
            Ok(wanted) => wanted,
            Err(errors) => {
                reports.push(Report::error(number, &code, errors));
                continue;
            }
        };
        let (status, changes, outcome) = match existing.get(&code) {
            None if write => (
                Status::Created,
                Vec::new(),
                register(store, scope, wanted).await,
            ),
            None => (Status::New, Vec::new(), Ok(())),
            Some(current) => {
                let changes = changes(current, &wanted);
                if changes.is_empty() {
                    (Status::Unchanged, changes, Ok(()))
                } else if write {
                    let outcome = update(store, scope, current, wanted, &changes).await;
                    (Status::Updated, changes, outcome)
                } else {
                    (Status::Changed, changes, Ok(()))
                }
            }
        };
        reports.push(match outcome {
            Ok(()) => Report {
                row: number,
                key: code,
                status,
                changes,
                class: None,
                attributes: Vec::new(),
                sales_price: None,
                purchase: None,
                tags: Vec::new(),
                errors: Vec::new(),
            },
            Err(error) => Report::error(number, &code, vec![error]),
        });
    }
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn row(cells: &[(&str, &str)]) -> Row {
        Row {
            row: 2,
            cells: cells
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        }
    }

    fn full() -> Vec<(&'static str, &'static str)> {
        vec![
            ("code", "k-10001"),
            ("name", "Synthetic Works GmbH"),
            ("roles", "customer"),
            ("contact", "Purchasing <buy@example.com>"),
            ("street", "Musterweg 1"),
            ("postal_code", "70173"),
            ("city", "Stuttgart"),
            ("country", "Deutschland"),
            ("payment_days", "30"),
            ("currency", "eur"),
            ("language", "DE"),
        ]
    }

    #[test]
    fn a_plain_address_is_enough_for_a_new_partner() {
        let short: Vec<_> = full()
            .into_iter()
            .filter(|(column, _)| usual(column).is_none() && *column != "contact")
            .collect();
        let profile = wanted(&row(&short), None).unwrap().profile.unwrap();
        assert_eq!((profile.payment_days, profile.contact), (30, None));
        assert_eq!(profile.address.country, "DE");
        let without_town: Vec<_> = short.into_iter().filter(|(c, _)| *c != "city").collect();
        let errors = wanted(&row(&without_town), None).unwrap_err();
        assert!(errors[0].ends_with("missing city"), "{errors:?}");
    }

    #[test]
    fn reads_roles_as_people_write_them() {
        use Role::{Customer, Supplier};
        assert_eq!(roles("customer"), Some(vec![Customer]));
        assert_eq!(roles("Supplier, customer"), Some(vec![Supplier, Customer]));
        assert_eq!(roles("both"), Some(vec![Customer, Supplier]));
        assert_eq!(roles("Kunde und Lieferant"), Some(vec![Customer, Supplier]));
        assert_eq!(roles("customer+customer"), Some(vec![Customer]));
        assert_eq!(roles("vendor"), None);
        assert_eq!(roles(""), None);
    }

    #[test]
    fn a_full_row_becomes_a_partner_with_a_normalized_profile() {
        let wanted = wanted(&row(&full()), None).unwrap();
        assert_eq!(wanted.code, "K-10001");
        let profile = wanted.profile.unwrap();
        assert_eq!(profile.address.country, "DE");
        assert_eq!(
            (profile.currency.as_str(), profile.language.as_str()),
            ("EUR", "de")
        );
        assert!(profile.delivery_address == profile.address);
        let short = wanted_of(&[("code", "K-1"), ("name", "Short"), ("roles", "supplier")]);
        assert!(short.unwrap().profile.is_none());
    }

    fn wanted_of(cells: &[(&str, &str)]) -> Result<Wanted, Vec<String>> {
        wanted(&row(cells), None)
    }

    #[test]
    fn a_contact_needs_no_address() {
        let supplier = [
            ("code", "L-1"),
            ("name", "Synthetic"),
            ("roles", "supplier"),
        ];
        let with = |cell| wanted_of(&[&supplier[..], &[cell]].concat());
        let wanted = with(("email", "buy@example.com")).unwrap();
        assert!(wanted.profile.is_none());
        assert_eq!(wanted.contacts.unwrap()[0].line(), "buy@example.com");
        assert_eq!(
            with(("phone", "0711 1")).unwrap().contacts.unwrap()[0].name,
            "Zentrale"
        );
        assert!(with(("email", "buy at example")).unwrap_err()[0].starts_with("contact: "));
        assert!(wanted_of(&supplier).unwrap().contacts.is_none());
    }

    #[test]
    fn every_problem_of_a_row_is_named() {
        let errors =
            wanted_of(&[("code", "K 1"), ("roles", "vendor"), ("city", "Ulm")]).unwrap_err();
        assert_eq!(errors.len(), 4, "{errors:?}");
        let mut cells = full();
        cells.retain(|(key, _)| *key != "payment_days");
        cells.push(("payment_days", "400"));
        assert_eq!(wanted_of(&cells).unwrap_err().len(), 1);
    }

    #[test]
    fn an_unchanged_row_changes_nothing_and_roles_are_only_added() {
        let wanted = wanted(&row(&full()), None).unwrap();
        let scope = Scope {
            tenant: Uuid::from_u128(1),
            organization: Uuid::from_u128(2),
            actor: Uuid::from_u128(3),
        };
        let mut current = Partner::new(
            scope,
            RegisterPartner {
                code: wanted.code.clone(),
                name: wanted.name.clone(),
                roles: vec![Role::Customer, Role::Supplier],
                profile: wanted.profile.as_ref().map(|profile| Profile {
                    contact: profile.contact.clone(),
                    address: profile.address.clone(),
                    delivery_address: profile.address.clone(),
                    payment_days: profile.payment_days,
                    currency: profile.currency.clone(),
                    language: profile.language.clone(),
                    vat_id: None,
                    cash_discount: None,
                }),
            },
        )
        .unwrap();
        assert!(changes(&current, &wanted).is_empty());
        current.details.name = "Old name".into();
        current.details.roles = vec![Role::Supplier];
        if let Some(profile) = current.details.profile.as_mut() {
            profile.payment_days = 14;
            profile.address.city = "Ulm".into();
        }
        assert_eq!(
            changes(&current, &wanted),
            ["roles", "address", "name", "payment_days"]
        );
    }
}
