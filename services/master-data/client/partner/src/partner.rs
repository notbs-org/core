use crate::{BROWSE_PATH, Role, Scope, ValidationError, valid_code, valid_text};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub fn partner_path(id: Uuid) -> String {
    format!("{BROWSE_PATH}/{id}")
}

/// Public v1 record returned by list, detail and registration.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Partner {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub organization_id: Uuid,
    pub created_by: Uuid,
    pub schema_version: u32,
    pub revision: u32,
    pub code: String,
    pub name: String,
    pub roles: Vec<Role>,
    pub profile: Option<Profile>,
    pub addresses: Option<Addresses>,
    pub updated_by: Option<Uuid>,
}

impl Partner {
    pub(crate) fn scope(&self) -> Scope {
        Scope {
            tenant_id: self.tenant_id,
            organization_id: self.organization_id,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Address {
    pub street: String,
    pub postal_code: String,
    pub city: String,
    pub country: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Addresses {
    pub billing: Address,
    pub delivery: Address,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProfileDetails {
    /// The contact person, when the partner names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact: Option<String>,
    pub payment_days: u16,
    pub currency: String,
    pub language: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cash_discount: Option<CashDiscount>,
}

/// Percent off an invoice paid within some days; `percent` is a decimal as text.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CashDiscount {
    pub percent: String,
    pub days: u16,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Profile {
    #[serde(flatten)]
    pub details: ProfileDetails,
    pub address: Address,
    pub delivery_address: Address,
}

impl Address {
    fn validate(&self) -> Result<(), ValidationError> {
        if [&self.street, &self.postal_code, &self.city]
            .iter()
            .all(|value| valid_text(value))
            && self.country.len() == 2
            && self.country.bytes().all(|byte| byte.is_ascii_uppercase())
        {
            Ok(())
        } else {
            Err(ValidationError::Address)
        }
    }
}

impl ProfileDetails {
    fn validate(&self) -> Result<(), ValidationError> {
        if self.contact.as_deref().is_none_or(valid_text)
            && self.payment_days <= 365
            && self.currency.len() == 3
            && self.currency.bytes().all(|byte| byte.is_ascii_uppercase())
            && self.language.len() == 2
            && self.language.bytes().all(|byte| byte.is_ascii_lowercase())
        {
            Ok(())
        } else {
            Err(ValidationError::ProfileDetails)
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct RegisterPartner {
    code: String,
    name: String,
    roles: Vec<Role>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<Profile>,
}

impl RegisterPartner {
    pub fn new(
        code: String,
        name: String,
        roles: Vec<Role>,
        profile: Option<Profile>,
    ) -> Result<Self, ValidationError> {
        if !valid_code(&code) {
            return Err(ValidationError::Code);
        }
        if !valid_text(&name) {
            return Err(ValidationError::Name);
        }
        match roles.as_slice() {
            [_] => {}
            [first, second] if first != second => {}
            _ => return Err(ValidationError::Roles),
        }
        if let Some(profile) = &profile {
            profile.details.validate()?;
            profile.address.validate()?;
            profile.delivery_address.validate()?;
        }
        Ok(Self {
            code,
            name,
            roles,
            profile,
        })
    }
}

/// Supported writes to an existing partner. Submit against the revision read
/// before editing. The owner decides if a role or profile change is allowed.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Edit {
    Details {
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        profile_details: Option<ProfileDetails>,
    },
    Addresses {
        addresses: Addresses,
    },
    AssignRole {
        role: Role,
    },
}

/// A write built from the partner's last read revision.
#[derive(Clone, Debug, Serialize)]
pub struct EditPartner {
    #[serde(skip)]
    pub(crate) scope: Scope,
    #[serde(skip)]
    id: Uuid,
    expected_revision: u32,
    #[serde(flatten)]
    edit: Edit,
}

impl EditPartner {
    pub fn new(partner: &Partner, edit: Edit) -> Result<Self, ValidationError> {
        if !(1..u32::MAX).contains(&partner.revision) {
            return Err(ValidationError::Revision);
        }
        match &edit {
            Edit::Details {
                name,
                profile_details,
            } => {
                if !valid_text(name) {
                    return Err(ValidationError::Name);
                }
                if let Some(details) = profile_details {
                    details.validate()?;
                }
            }
            Edit::Addresses { addresses } => {
                addresses.billing.validate()?;
                addresses.delivery.validate()?;
            }
            Edit::AssignRole { .. } => {}
        }
        Ok(Self {
            scope: partner.scope(),
            id: partner.id,
            expected_revision: partner.revision,
            edit,
        })
    }

    pub fn path(&self) -> String {
        let operation = match self.edit {
            Edit::Details { .. } => "update-details",
            Edit::Addresses { .. } => "set-addresses",
            Edit::AssignRole { .. } => "assign-role",
        };
        format!("{}/{operation}", partner_path(self.id))
    }
}
