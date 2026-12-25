//! Changed or created roles and the role assignments, per company, in Registry's database.
use super::model::{Member, StoredRole};
use crate::store::bounded;
use futures_util::TryStreamExt;
use mongodb::{
    Collection, Database,
    bson::{Document, doc},
    options::{Acknowledgment, CollectionOptions, ReadConcern, WriteConcern},
};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use uuid::Uuid;

const ROLES: &str = "access_roles_v1";
const MEMBERS: &str = "access_members_v1";
const CLIENTS: &str = "access_clients_v1";
const INVITATIONS: &str = "access_invitations_v1";

#[derive(Debug)]
pub(crate) struct Unavailable;

#[derive(Clone)]
pub(crate) struct Store {
    roles: Collection<RoleRecord>,
    members: Collection<MemberRecord>,
    clients: Collection<ClientRecord>,
    invitations: Collection<InvitationRecord>,
}

/// The one open link with which a person sets the own password; a new link replaces it.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InvitationRecord {
    #[serde(rename = "_id")]
    pub(crate) subject: String,
    /// SHA-256 of the token: the token itself is in the link only.
    pub(crate) token_hash: String,
    /// Unix seconds.
    pub(crate) expires_at: i64,
}

/// An API access of one company: a Keycloak client whose service account is the subject.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClientRecord {
    /// The service account, which is the subject and actor of the client's tokens.
    #[serde(rename = "_id")]
    pub(crate) subject: String,
    pub(crate) tenant_id: String,
    pub(crate) organization_id: String,
    /// Keycloak's id of the client.
    pub(crate) keycloak_id: String,
    pub(crate) client_id: String,
    pub(crate) name: String,
    pub(crate) roles: BTreeSet<String>,
    pub(crate) created_at: String,
    pub(crate) created_by: String,
    #[serde(default)]
    pub(crate) rotated_at: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RoleKey {
    tenant_id: String,
    organization_id: String,
    role_id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RoleRecord {
    #[serde(rename = "_id")]
    key: RoleKey,
    name: String,
    permissions: BTreeSet<String>,
    known: BTreeSet<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct MemberKey {
    tenant_id: String,
    organization_id: String,
    subject: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct MemberRecord {
    #[serde(rename = "_id")]
    key: MemberKey,
    roles: BTreeSet<String>,
    enabled: bool,
}

/// A company: tenant and organization.
pub(crate) type Company = (Uuid, Uuid);

fn unavailable(_: mongodb::error::Error) -> Unavailable {
    // Driver errors may contain connection or document details.
    tracing::warn!(
        event = "access_store_unavailable",
        "Access store operation failed"
    );
    Unavailable
}

fn company_filter(scope: Scope) -> Document {
    doc! {
        "_id.tenantId": scope.tenant.to_string(),
        "_id.organizationId": scope.organization.to_string(),
    }
}

fn company(tenant: &str, organization: &str) -> Option<Company> {
    Some((
        Uuid::try_parse(tenant).ok()?,
        Uuid::try_parse(organization).ok()?,
    ))
}

impl RoleRecord {
    fn role(self) -> (Option<Company>, StoredRole) {
        (
            company(&self.key.tenant_id, &self.key.organization_id),
            StoredRole {
                id: self.key.role_id,
                name: self.name,
                permissions: self.permissions,
                known: self.known,
            },
        )
    }
}

impl MemberRecord {
    fn member(self) -> Option<(Company, Member)> {
        Some((
            company(&self.key.tenant_id, &self.key.organization_id)?,
            Member {
                subject: Uuid::try_parse(&self.key.subject).ok()?,
                roles: self.roles,
                enabled: self.enabled,
            },
        ))
    }
}

impl Store {
    pub(crate) fn new(database: &Database) -> Self {
        let options = || {
            CollectionOptions::builder()
                .read_concern(ReadConcern::majority())
                .write_concern(
                    WriteConcern::builder()
                        .w(Acknowledgment::Majority)
                        .w_timeout(crate::store::DB_LIMIT)
                        .build(),
                )
                .build()
        };
        Self {
            roles: database.collection_with_options(ROLES, options()),
            members: database.collection_with_options(MEMBERS, options()),
            clients: database.collection_with_options(CLIENTS, options()),
            invitations: database.collection_with_options(INVITATIONS, options()),
        }
    }

    pub(crate) async fn roles(&self, scope: Scope) -> Result<Vec<StoredRole>, Unavailable> {
        let cursor = bounded(self.roles.find(company_filter(scope)))
            .await
            .map_err(unavailable)?;
        let records: Vec<RoleRecord> = bounded(cursor.try_collect()).await.map_err(unavailable)?;
        Ok(records.into_iter().map(|record| record.role().1).collect())
    }

    pub(crate) async fn members(&self, scope: Scope) -> Result<Vec<Member>, Unavailable> {
        let cursor = bounded(self.members.find(company_filter(scope)))
            .await
            .map_err(unavailable)?;
        let records: Vec<MemberRecord> =
            bounded(cursor.try_collect()).await.map_err(unavailable)?;
        Ok(records
            .into_iter()
            .filter_map(|record| record.member().map(|(_, member)| member))
            .collect())
    }

    /// Every stored role and member, with its company.
    pub(crate) async fn everything(
        &self,
    ) -> Result<(Vec<(Company, StoredRole)>, Vec<(Company, Member)>), Unavailable> {
        let cursor = bounded(self.roles.find(doc! {}))
            .await
            .map_err(unavailable)?;
        let roles: Vec<RoleRecord> = bounded(cursor.try_collect()).await.map_err(unavailable)?;
        let cursor = bounded(self.members.find(doc! {}))
            .await
            .map_err(unavailable)?;
        let members: Vec<MemberRecord> =
            bounded(cursor.try_collect()).await.map_err(unavailable)?;
        Ok((
            roles
                .into_iter()
                .filter_map(|record| match record.role() {
                    (Some(company), role) => Some((company, role)),
                    (None, _) => None,
                })
                .collect(),
            members
                .into_iter()
                .filter_map(MemberRecord::member)
                .collect(),
        ))
    }

    pub(crate) async fn put_role(
        &self,
        scope: Scope,
        role: &StoredRole,
    ) -> Result<(), Unavailable> {
        let record = RoleRecord {
            key: RoleKey {
                tenant_id: scope.tenant.to_string(),
                organization_id: scope.organization.to_string(),
                role_id: role.id.clone(),
            },
            name: role.name.clone(),
            permissions: role.permissions.clone(),
            known: role.known.clone(),
        };
        let filter = doc! { "_id": {
            "tenantId": &record.key.tenant_id,
            "organizationId": &record.key.organization_id,
            "roleId": &record.key.role_id,
        } };
        bounded(self.roles.replace_one(filter, &record).upsert(true))
            .await
            .map_err(unavailable)?;
        Ok(())
    }

    pub(crate) async fn delete_role(&self, scope: Scope, id: &str) -> Result<(), Unavailable> {
        let filter = doc! { "_id": {
            "tenantId": scope.tenant.to_string(),
            "organizationId": scope.organization.to_string(),
            "roleId": id,
        } };
        bounded(self.roles.delete_one(filter))
            .await
            .map_err(unavailable)?;
        Ok(())
    }

    pub(crate) async fn put_member(
        &self,
        scope: Scope,
        member: &Member,
    ) -> Result<(), Unavailable> {
        let record = MemberRecord {
            key: MemberKey {
                tenant_id: scope.tenant.to_string(),
                organization_id: scope.organization.to_string(),
                subject: member.subject.to_string(),
            },
            roles: member.roles.clone(),
            enabled: member.enabled,
        };
        bounded(
            self.members
                .replace_one(member_filter(scope, member.subject), &record)
                .upsert(true),
        )
        .await
        .map_err(unavailable)?;
        Ok(())
    }

    pub(crate) async fn put_invitation(
        &self,
        invitation: &InvitationRecord,
    ) -> Result<(), Unavailable> {
        bounded(
            self.invitations
                .replace_one(doc! { "_id": &invitation.subject }, invitation)
                .upsert(true),
        )
        .await
        .map_err(unavailable)?;
        Ok(())
    }

    pub(crate) async fn invitation(
        &self,
        token_hash: &str,
    ) -> Result<Option<InvitationRecord>, Unavailable> {
        bounded(self.invitations.find_one(doc! { "tokenHash": token_hash }))
            .await
            .map_err(unavailable)
    }

    /// Until when each open link works or worked, by person.
    pub(crate) async fn invitations(&self) -> Result<HashMap<String, i64>, Unavailable> {
        let cursor = bounded(self.invitations.find(doc! {}))
            .await
            .map_err(unavailable)?;
        let records: Vec<InvitationRecord> =
            bounded(cursor.try_collect()).await.map_err(unavailable)?;
        Ok(records
            .into_iter()
            .map(|open| (open.subject, open.expires_at))
            .collect())
    }

    /// Take the link back unless a newer one replaced it.
    pub(crate) async fn end_invitation(
        &self,
        invitation: &InvitationRecord,
    ) -> Result<(), Unavailable> {
        bounded(
            self.invitations.delete_one(
                doc! { "_id": &invitation.subject, "tokenHash": &invitation.token_hash },
            ),
        )
        .await
        .map_err(unavailable)?;
        Ok(())
    }

    /// Remove a person from every company.
    pub(crate) async fn delete_member(&self, subject: Uuid) -> Result<(), Unavailable> {
        bounded(
            self.members
                .delete_many(doc! { "_id.subject": subject.to_string() }),
        )
        .await
        .map_err(unavailable)?;
        Ok(())
    }

    /// Mirror the account status into every company of the person.
    pub(crate) async fn set_enabled(
        &self,
        subject: Uuid,
        enabled: bool,
    ) -> Result<(), Unavailable> {
        bounded(self.members.update_many(
            doc! { "_id.subject": subject.to_string() },
            doc! { "$set": { "enabled": enabled } },
        ))
        .await
        .map_err(unavailable)?;
        Ok(())
    }
}

impl Store {
    /// The API accesses of a company, or of every company.
    pub(crate) async fn clients(
        &self,
        scope: Option<Scope>,
    ) -> Result<Vec<ClientRecord>, Unavailable> {
        let filter = scope.map_or_else(Document::new, |scope| {
            doc! {
                "tenantId": scope.tenant.to_string(),
                "organizationId": scope.organization.to_string(),
            }
        });
        let cursor = bounded(self.clients.find(filter))
            .await
            .map_err(unavailable)?;
        bounded(cursor.try_collect()).await.map_err(unavailable)
    }

    pub(crate) async fn put_client(&self, client: &ClientRecord) -> Result<(), Unavailable> {
        bounded(
            self.clients
                .replace_one(doc! { "_id": &client.subject }, client)
                .upsert(true),
        )
        .await
        .map_err(unavailable)?;
        Ok(())
    }

    pub(crate) async fn delete_client(&self, subject: &str) -> Result<(), Unavailable> {
        bounded(self.clients.delete_one(doc! { "_id": subject }))
            .await
            .map_err(unavailable)?;
        Ok(())
    }
}

fn member_filter(scope: Scope, subject: Uuid) -> Document {
    doc! { "_id": {
        "tenantId": scope.tenant.to_string(),
        "organizationId": scope.organization.to_string(),
        "subject": subject.to_string(),
    } }
}
