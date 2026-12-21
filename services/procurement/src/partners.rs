//! Verify supplier choices through the owning API, never through another service's database.
use crate::{Scope, master_data, order_purchasing::store::PostalAddress, wire::canonical_id};
use axum::http::HeaderValue;
use futures_util::{StreamExt, TryStreamExt, stream};
use nabs_partner_catalog::{Role, partner_path};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use tokio::time::timeout;
use uuid::Uuid;

const PARALLEL_LOOKUPS: usize = 8;
pub(super) use master_data::Failure;

/// A supplier as a purchase order names it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Supplier {
    #[serde(with = "canonical_id")]
    pub id: Uuid,
    pub code: String,
    pub name: String,
}

#[derive(Deserialize)]
struct Partner {
    #[serde(with = "canonical_id")]
    id: Uuid,
    #[serde(with = "canonical_id")]
    tenant_id: Uuid,
    #[serde(with = "canonical_id")]
    organization_id: Uuid,
    code: String,
    name: String,
    roles: Vec<Role>,
}

fn decode_supplier(body: &[u8], id: Uuid, scope: Scope) -> Result<Supplier, Failure> {
    let partner: Partner = serde_json::from_slice(body).map_err(|_| Failure::Unavailable)?;
    if (partner.id, partner.tenant_id, partner.organization_id)
        != (id, scope.tenant_id, scope.organization_id)
    {
        return Err(Failure::Invalid);
    }
    match partner.roles.as_slice() {
        [Role::Supplier] | [Role::Supplier, Role::Customer] | [Role::Customer, Role::Supplier] => {}
        [Role::Customer] => return Err(Failure::Invalid),
        _ => return Err(Failure::Unavailable),
    }
    if !(1..=32).contains(&partner.code.len())
        || !partner
            .code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
        || !(1..=120).contains(&partner.name.chars().count())
        || partner.name.trim().is_empty()
        || partner.name.chars().any(char::is_control)
    {
        return Err(Failure::Unavailable);
    }
    Ok(Supplier {
        id,
        code: partner.code,
        name: partner.name,
    })
}

pub(super) async fn resolve(
    bearer: &HeaderValue,
    scope: Scope,
    ids: impl Iterator<Item = Uuid>,
) -> Result<HashMap<Uuid, Supplier>, Failure> {
    let unique: HashSet<_> = ids.collect();
    timeout(
        master_data::OWNER_DEADLINE,
        stream::iter(unique)
            .map(|id| async move {
                let supplier = get(bearer, scope, id).await?;
                Ok((id, supplier))
            })
            .buffer_unordered(PARALLEL_LOOKUPS)
            .try_collect(),
    )
    .await
    .map_err(|_| Failure::Unavailable)?
}

/// One supplier of this company, or `None` if the partner is gone or is not a supplier.
pub(super) async fn lookup(
    bearer: &HeaderValue,
    scope: Scope,
    id: Uuid,
) -> Result<Option<Supplier>, Failure> {
    match get(bearer, scope, id).await {
        Ok(supplier) => Ok(Some(supplier)),
        Err(Failure::Invalid) => Ok(None),
        Err(failure) => Err(failure),
    }
}

#[derive(Deserialize)]
struct Postal {
    #[serde(default)]
    profile: Option<PostalProfile>,
}

#[derive(Deserialize)]
struct PostalProfile {
    #[serde(default)]
    contact: Option<String>,
    #[serde(default)]
    language: Option<String>,
    address: PostalLines,
}

#[derive(Deserialize)]
struct PostalLines {
    street: String,
    postal_code: String,
    city: String,
    country: String,
}

fn decode_address(body: &[u8], id: Uuid, scope: Scope) -> Result<Option<PostalAddress>, Failure> {
    decode_supplier(body, id, scope)?;
    let postal: Postal = serde_json::from_slice(body).map_err(|_| Failure::Unavailable)?;
    Ok(postal.profile.map(|profile| PostalAddress {
        contact: profile.contact,
        street: profile.address.street,
        postal_code: profile.address.postal_code,
        city: profile.address.city,
        country: profile.address.country,
        language: profile.language,
    }))
}

/// The postal address a purchase order to this supplier is printed with; `None` when the
/// supplier has no profile. A partner that is gone or no supplier is `Invalid`.
pub(super) async fn address(
    bearer: &HeaderValue,
    scope: Scope,
    id: Uuid,
) -> Result<Option<PostalAddress>, Failure> {
    let bytes = timeout(
        master_data::OWNER_DEADLINE,
        master_data::get(bearer, scope, partner_path(id), None),
    )
    .await
    .map_err(|_| Failure::Unavailable)??
    .ok_or(Failure::Invalid)?;
    decode_address(&bytes, id, scope)
}

async fn get(bearer: &HeaderValue, scope: Scope, id: Uuid) -> Result<Supplier, Failure> {
    let bytes = master_data::get(bearer, scope, partner_path(id), None)
        .await?
        .ok_or(Failure::Invalid)?;
    decode_supplier(&bytes, id, scope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn snapshots_only_the_scoped_supplier_and_checks_published_roles() {
        let id = Uuid::new_v4();
        let scope = Scope {
            tenant_id: Uuid::new_v4(),
            organization_id: Uuid::new_v4(),
        };
        let mut partner = json!({
            "id": id,
            "tenant_id": scope.tenant_id,
            "organization_id": scope.organization_id,
            "code": "SUP-1",
            "name": "Industrial Components",
            "roles": ["supplier"],
            "profile": {"contact":"Not retained"},
        });
        let decode = |partner: &serde_json::Value| {
            decode_supplier(&serde_json::to_vec(partner).unwrap(), id, scope)
        };
        let supplier = json!({"id": id, "code": "SUP-1", "name": "Industrial Components"});
        assert_eq!(
            serde_json::to_value(decode(&partner).unwrap()).unwrap(),
            supplier
        );
        partner["roles"] = json!(["customer", "supplier"]);
        assert!(decode(&partner).is_ok());
        for key in ["id", "tenant_id", "organization_id"] {
            let mut foreign = partner.clone();
            foreign[key] = json!(Uuid::new_v4());
            assert_eq!(decode(&foreign), Err(Failure::Invalid));
        }
        partner["roles"] = json!(["customer"]);
        assert_eq!(decode(&partner), Err(Failure::Invalid));
        for roles in [
            json!(["Supplier"]),
            json!(["supplier", "supplier"]),
            json!([]),
            json!(null),
        ] {
            partner["roles"] = roles;
            assert_eq!(decode(&partner), Err(Failure::Unavailable));
        }
    }

    #[test]
    fn a_supplier_address_comes_from_its_profile() {
        let id = Uuid::new_v4();
        let scope = Scope {
            tenant_id: Uuid::new_v4(),
            organization_id: Uuid::new_v4(),
        };
        let mut partner = json!({
            "id": id, "tenant_id": scope.tenant_id, "organization_id": scope.organization_id,
            "code": "SUP-1", "name": "Industrial Components", "roles": ["supplier"],
        });
        let decode = |partner: &serde_json::Value| {
            decode_address(&serde_json::to_vec(partner).unwrap(), id, scope)
        };
        assert_eq!(decode(&partner), Ok(None));
        partner["profile"] = json!({
            "contact": "Erika Muster", "payment_days": 30, "currency": "EUR", "language": "de",
            "address": {"street": "Lieferweg 1", "postal_code": "12345", "city": "Musterstadt",
                        "country": "DE"},
            "delivery_address": {"street": "Lager 2", "postal_code": "12345",
                                 "city": "Musterstadt", "country": "DE"},
        });
        let address = decode(&partner).unwrap().unwrap();
        assert_eq!(
            (
                address.contact.as_deref(),
                address.street.as_str(),
                address.language.as_deref()
            ),
            (Some("Erika Muster"), "Lieferweg 1", Some("de"))
        );
        partner["roles"] = json!(["customer"]);
        assert_eq!(decode(&partner), Err(Failure::Invalid));
    }
}
