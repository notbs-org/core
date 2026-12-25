//! Users and roles of each company, managed in the Workspace.
//!
//! Keycloak keeps the accounts (name, e-mail, password, enabled). Registry keeps the roles
//! and who has which role, per company. After every change Registry writes the effective
//! principals to the file the identity policy names as `principals_file`; every owner reads
//! that file again within a second, so a change applies without restarts or new tokens.
//! An unchanged predefined role always equals the release's definition; a changed or new
//! role lists the permissions it has not been saved with as new. No change may take the
//! right to manage users and roles from the last enabled person who has it.
pub(crate) mod catalog;
pub(crate) mod cli;
pub(crate) mod keycloak;
pub(crate) mod model;
mod store;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use catalog::Catalog;
use keycloak::{Account, Failure, Keycloak};
use model::{Company, Member, RoleView, StoredRole};
use nabs_identity::{Auth, Denial, Scope};
use nabs_owner_http::problem::Problem;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env, io,
    net::SocketAddr,
    path::{Path as FilePath, PathBuf},
    sync::Arc,
    time::Duration,
};
use store::Store;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

/// Manage users and roles, and read them.
const STOCK_JOURNAL: &str = "inventory.warehouse-stock.journal.read";
pub(crate) const MANAGE: &str = "registry.users.manage";
/// Owners read the principals file again at most once a second (nabs-identity); this
/// bound includes Registry's write and leaves room for slow disks.
pub(crate) const TAKES_EFFECT_WITHIN_SECONDS: u64 = 5;
const PROBLEM: &str = "https://notbs.org/problems/access";
/// How long an invitation link works.
const INVITATION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const REFRESH: Duration = Duration::from_secs(30);
const KEYCLOAK: &str = "NABS_REGISTRY_KEYCLOAK";
const KEYCLOAK_CLIENT: &str = "NABS_REGISTRY_KEYCLOAK_CLIENT";
const KEYCLOAK_SECRET: &str = "NABS_REGISTRY_KEYCLOAK_SECRET";

pub(crate) struct Access {
    auth: Auth,
    store: Store,
    keycloak: Keycloak,
    catalog: &'static Catalog,
    principals_file: PathBuf,
    /// The realm's issuer, without a trailing slash.
    issuer: String,
    /// Where API accesses ask for tokens.
    token_url: String,
    /// Subjects and companies of the policy's principals that may manage users: the first
    /// administrators of a company that has no members yet.
    first_administrators: Vec<(Uuid, Uuid, Uuid)>,
    /// One change at a time, so that the lockout check sees the state it changes.
    changes: tokio::sync::Mutex<()>,
    written: std::sync::Mutex<Option<Vec<u8>>>,
}

#[derive(Deserialize)]
struct Policy {
    issuer: String,
    #[serde(default)]
    principals_file: Option<PathBuf>,
    #[serde(default)]
    principals: HashMap<String, PolicyPrincipal>,
}

#[derive(Deserialize)]
struct PolicyPrincipal {
    #[serde(default)]
    grants: Vec<PolicyGrant>,
}

#[derive(Deserialize)]
struct PolicyGrant {
    tenant_id: Uuid,
    organization_id: Uuid,
    permissions: Vec<String>,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::other(message)
}

/// The realm named by an issuer such as `https://host/realms/nabs`.
fn realm(issuer: &str) -> Option<&str> {
    let (_, realm) = issuer.rsplit_once("/realms/")?;
    (!realm.is_empty()
        && realm
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    .then_some(realm)
}

impl Access {
    /// User management is on when the policy names a principals file and the Keycloak client
    /// is configured; with neither, it is off. Half a configuration is an error.
    pub(crate) fn load(
        auth: Auth,
        policy_path: &str,
        database: &mongodb::Database,
    ) -> io::Result<Option<Arc<Self>>> {
        let text = std::fs::read(policy_path).map_err(|_| invalid("Unreadable identity policy"))?;
        let policy: Policy =
            serde_json::from_slice(&text).map_err(|_| invalid("Invalid identity policy"))?;
        let keycloak = [KEYCLOAK, KEYCLOAK_CLIENT, KEYCLOAK_SECRET].map(|name| env::var(name).ok());
        let (file, [Some(address), Some(client), Some(secret)]) =
            (&policy.principals_file, &keycloak)
        else {
            if policy.principals_file.is_none() && keycloak.iter().all(Option::is_none) {
                return Ok(None);
            }
            return Err(invalid(
                "User management needs principals_file in the identity policy and the Keycloak client settings",
            ));
        };
        let Some(file) = file else {
            return Err(invalid(
                "User management needs principals_file in the identity policy",
            ));
        };
        let address: SocketAddr = address
            .parse()
            .ok()
            .filter(|address: &SocketAddr| address.ip().is_loopback())
            .ok_or_else(|| invalid("NABS_REGISTRY_KEYCLOAK must be a loopback address and port"))?;
        let realm = realm(&policy.issuer).ok_or_else(|| invalid("Unsupported issuer realm"))?;
        if client.is_empty() || secret.trim().is_empty() {
            return Err(invalid("Empty Keycloak client settings"));
        }
        let first_administrators = policy
            .principals
            .iter()
            .filter_map(|(subject, principal)| Some((Uuid::try_parse(subject).ok()?, principal)))
            .flat_map(|(subject, principal)| {
                principal
                    .grants
                    .iter()
                    .filter(|grant| grant.permissions.iter().any(|p| p == MANAGE))
                    .map(move |grant| (subject, grant.tenant_id, grant.organization_id))
            })
            .collect();
        Ok(Some(Arc::new(Self {
            auth,
            store: Store::new(database),
            keycloak: Keycloak::new(address, realm, client, secret.trim()),
            catalog: Catalog::release(),
            principals_file: file.clone(),
            issuer: policy.issuer.trim_end_matches('/').to_owned(),
            token_url: format!(
                "{}/protocol/openid-connect/token",
                policy.issuer.trim_end_matches('/')
            ),
            first_administrators,
            changes: tokio::sync::Mutex::new(()),
            written: std::sync::Mutex::new(None),
        })))
    }

    pub(crate) fn keycloak(&self) -> &Keycloak {
        &self.keycloak
    }

    pub(crate) fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Give the first administrators their role in companies without members, then write the
    /// principals file and keep it current (also after `registry access` commands).
    pub(crate) async fn start(self: &Arc<Self>) -> io::Result<()> {
        self.seed()
            .await
            .map_err(|_| invalid("Access store unavailable"))?;
        self.publish().await?;
        let access = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(REFRESH);
            loop {
                interval.tick().await;
                if access.publish().await.is_err() {
                    tracing::warn!(
                        event = "access_principals_not_written",
                        "Principals file not written"
                    );
                }
            }
        });
        Ok(())
    }

    async fn seed(&self) -> Result<(), store::Unavailable> {
        let _change = self.changes.lock().await;
        for &(subject, tenant, organization) in &self.first_administrators {
            let scope = Scope {
                tenant,
                organization,
                actor: subject,
            };
            if self.store.members(scope).await?.is_empty() {
                self.store
                    .put_member(
                        scope,
                        &Member {
                            subject,
                            roles: BTreeSet::from(["administrator".to_owned()]),
                            enabled: true,
                        },
                    )
                    .await?;
                tracing::info!(event = "access_first_administrator", %subject, "First administrator assigned");
            }
        }
        Ok(())
    }

    /// Write the effective principals of every company if they changed: a temporary file in
    /// the same directory, then a rename, so that owners never read a partial file.
    pub(crate) async fn publish(&self) -> io::Result<()> {
        let (roles, members) = self
            .store
            .everything()
            .await
            .map_err(|_| invalid("Access store unavailable"))?;
        let clients = self
            .store
            .clients(None)
            .await
            .map_err(|_| invalid("Access store unavailable"))?;
        type Parts = (Vec<StoredRole>, Vec<Member>, Vec<Member>);
        let mut companies: BTreeMap<(Uuid, Uuid), Parts> = BTreeMap::new();
        for (company, role) in roles {
            companies.entry(company).or_default().0.push(role);
        }
        for (company, member) in members {
            companies.entry(company).or_default().1.push(member);
        }
        for client in clients {
            if let (Ok(tenant), Ok(organization), Ok(subject)) = (
                Uuid::try_parse(&client.tenant_id),
                Uuid::try_parse(&client.organization_id),
                Uuid::try_parse(&client.subject),
            ) {
                companies
                    .entry((tenant, organization))
                    .or_default()
                    .2
                    .push(Member {
                        subject,
                        roles: client.roles,
                        enabled: true,
                    });
            }
        }
        let companies: Vec<Company> = companies
            .into_iter()
            .map(
                |((tenant, organization), (roles, members, clients))| Company {
                    tenant,
                    organization,
                    roles: model::roles(self.catalog, &roles),
                    members,
                    clients,
                },
            )
            .collect();
        let principals = model::principals(&companies);
        if principals["principals"]
            .as_object()
            .is_none_or(serde_json::Map::is_empty)
        {
            // Nobody has a role yet (no first administrator in the policy): leave the
            // policy's principals in charge rather than lock everyone out.
            tracing::warn!(
                event = "access_no_members",
                "No user has a role yet; the identity policy's principals stay in effect"
            );
            return Ok(());
        }
        let mut data = serde_json::to_vec_pretty(&principals)
            .map_err(|_| invalid("Cannot encode principals"))?;
        data.push(b'\n');
        let mut written = self
            .written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if written.as_deref() == Some(data.as_slice()) {
            return Ok(());
        }
        replace(&self.principals_file, &data)?;
        *written = Some(data);
        Ok(())
    }

    async fn state(
        &self,
        scope: Scope,
    ) -> Result<(Vec<StoredRole>, Vec<RoleView>, Vec<Member>), Refusal> {
        let stored = self.store.roles(scope).await.map_err(|_| unavailable())?;
        let views = model::roles(self.catalog, &stored);
        let members = self.store.members(scope).await.map_err(|_| unavailable())?;
        Ok((stored, views, members))
    }

    fn checked(
        &self,
        before: (&[RoleView], &[Member]),
        after: (&[RoleView], &[Member]),
    ) -> Result<(), Refusal> {
        if model::locks_out(before, after) {
            return Err(problem(
                StatusCode::CONFLICT,
                "Last user administrator",
                "At least one active user must keep the right to manage users and roles.",
            ));
        }
        Ok(())
    }

    async fn published(&self) -> Result<(), Refusal> {
        self.publish().await.map_err(|_| {
            tracing::warn!(
                event = "access_principals_not_written",
                "Principals file not written"
            );
            unavailable()
        })
    }

    fn known_roles(views: &[RoleView], roles: &[String]) -> Result<BTreeSet<String>, Refusal> {
        let roles: BTreeSet<String> = roles.iter().cloned().collect();
        if roles.len() > 32
            || roles
                .iter()
                .any(|id| !views.iter().any(|role| &role.id == id))
        {
            return Err(problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Unknown role",
                "Every role must be one of this company's roles.",
            ));
        }
        Ok(roles)
    }

    fn known_permissions(&self, permissions: &[String]) -> Result<BTreeSet<String>, Refusal> {
        let permissions: BTreeSet<String> = permissions.iter().cloned().collect();
        if !permissions.is_subset(self.catalog.ids()) {
            return Err(problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Unknown permission",
                "Every permission must be one of GET /v1/admin/permissions.",
            ));
        }
        Ok(permissions)
    }

    // --- Operations shared by the HTTP API and `registry access` -------------------------

    pub(crate) async fn users(&self, scope: Scope) -> Result<Vec<UserView>, Refusal> {
        let accounts = self.keycloak.accounts().await.map_err(keycloak_failure)?;
        let members = self.store.members(scope).await.map_err(|_| unavailable())?;
        let last = self.keycloak.last_sign_ins().await;
        let invited = self.store.invitations().await.map_err(|_| unavailable())?;
        let mut users: Vec<UserView> = accounts
            .into_iter()
            .map(|account| {
                let roles = members
                    .iter()
                    .find(|member| member.subject == account.id)
                    .map(|member| member.roles.clone())
                    .unwrap_or_default();
                let last_sign_in = last.get(&account.id).copied();
                let invited_until = invited.get(&account.id.to_string()).copied();
                UserView::new(account, roles, last_sign_in, invited_until)
            })
            .collect();
        users.sort_by_key(|user| {
            (
                user.last_name.clone().unwrap_or_default().to_lowercase(),
                user.first_name.clone().unwrap_or_default().to_lowercase(),
                user.username.clone(),
            )
        });
        Ok(users)
    }

    /// The company's people and its API accesses by name.
    async fn people(&self, scope: Scope) -> Result<Vec<PersonView>, Refusal> {
        let accounts = self.keycloak.accounts().await.map_err(keycloak_failure)?;
        let members = self.store.members(scope).await.map_err(|_| unavailable())?;
        let clients = self
            .store
            .clients(Some(scope))
            .await
            .map_err(|_| unavailable())?;
        let people = accounts
            .into_iter()
            .filter(|account| members.iter().any(|member| member.subject == account.id))
            .map(|account| {
                let names = [account.first_name, account.last_name];
                let name = names.into_iter().flatten().collect::<Vec<_>>().join(" ");
                PersonView {
                    id: account.id.to_string(),
                    name: if name.trim().is_empty() {
                        account.username
                    } else {
                        name
                    },
                }
            });
        let programs = clients.into_iter().map(|client| PersonView {
            id: client.subject,
            name: client.name,
        });
        Ok(people.chain(programs).collect())
    }

    pub(crate) async fn add_user(&self, scope: Scope, request: NewUser) -> Result<Value, Refusal> {
        // Names are optional: blank means none, and lists show the e-mail address instead.
        let name = |value: &Option<String>| match value.as_deref().map(str::trim) {
            None | Some("") => Ok(None),
            Some(value) => model::person_name(value).map(Some).ok_or(()),
        };
        let (Ok(first_name), Ok(last_name), Some(email)) = (
            name(&request.first_name),
            name(&request.last_name),
            model::email(&request.email),
        ) else {
            return Err(problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid user",
                "A valid e-mail address is required; first and last name have at most 100 characters.",
            ));
        };
        let _change = self.changes.lock().await;
        let (_, views, _) = self.state(scope).await?;
        let roles = Self::known_roles(&views, &request.roles)?;
        if request
            .password
            .as_ref()
            .is_some_and(|password| !(12..=128).contains(&password.chars().count()))
        {
            return Err(problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid password",
                "A password needs 12 to 128 characters.",
            ));
        }
        let id = self
            .keycloak
            .create(
                first_name.as_deref(),
                last_name.as_deref(),
                &email,
                request.password.as_deref(),
            )
            .await
            .map_err(|failure| match failure {
                Failure::Conflict => problem(
                    StatusCode::CONFLICT,
                    "User exists",
                    "A user with this e-mail address already exists.",
                ),
                failure => keycloak_failure(failure),
            })?;
        let member = Member {
            subject: id,
            roles,
            enabled: true,
        };
        if self.store.put_member(scope, &member).await.is_err() {
            // Do not leave an account behind that the list cannot explain.
            let _ = self.keycloak.delete(id).await;
            return Err(unavailable());
        }
        self.published().await?;
        audit("user_added", scope, id);
        let account = self.keycloak.account(id).await.map_err(keycloak_failure)?;
        let mut answer = json!({
            "user": UserView::new(account, member.roles, None, None),
            "takes_effect_within_seconds": TAKES_EFFECT_WITHIN_SECONDS,
        });
        if request.password.is_none() {
            answer["invitation"] = self.invite(id).await?;
        }
        Ok(answer)
    }

    pub(crate) async fn set_roles(
        &self,
        scope: Scope,
        id: Uuid,
        roles: &[String],
        expected: Option<&BTreeSet<String>>,
    ) -> Result<Value, Refusal> {
        let _change = self.changes.lock().await;
        let account = self.keycloak.account(id).await.map_err(keycloak_failure)?;
        let (_, views, members) = self.state(scope).await?;
        if let Some(expected) = expected {
            let current = members.iter().find(|m| m.subject == id);
            if !current.map_or_else(|| expected.is_empty(), |m| &m.roles == expected) {
                return Err(problem(
                    StatusCode::CONFLICT,
                    "Roles changed",
                    "Review the current roles and ask again.",
                ));
            }
        }
        let roles = Self::known_roles(&views, roles)?;
        let member = Member {
            subject: id,
            roles,
            enabled: members
                .iter()
                .find(|member| member.subject == id)
                .map_or(account.enabled, |member| member.enabled),
        };
        let after = replaced(&members, Some(member.clone()), id);
        self.checked((&views, &members), (&views, &after))?;
        self.store
            .put_member(scope, &member)
            .await
            .map_err(|_| unavailable())?;
        self.published().await?;
        audit("user_roles_changed", scope, id);
        Ok(json!(UserView::new(account, member.roles, None, None)))
    }

    pub(crate) async fn set_enabled(
        &self,
        scope: Scope,
        id: Uuid,
        enabled: bool,
    ) -> Result<(), Refusal> {
        let _change = self.changes.lock().await;
        self.keycloak.account(id).await.map_err(keycloak_failure)?;
        let (_, views, members) = self.state(scope).await?;
        let after: Vec<Member> = members
            .iter()
            .cloned()
            .map(|mut member| {
                if member.subject == id {
                    member.enabled = enabled;
                }
                member
            })
            .collect();
        self.checked((&views, &members), (&views, &after))?;
        // Take the grants away first, then close the account; enabling goes the other way.
        if !enabled {
            self.store
                .set_enabled(id, false)
                .await
                .map_err(|_| unavailable())?;
            self.published().await?;
        }
        self.keycloak
            .set_enabled(id, enabled)
            .await
            .map_err(keycloak_failure)?;
        if enabled {
            self.store
                .set_enabled(id, true)
                .await
                .map_err(|_| unavailable())?;
            self.published().await?;
        }
        audit(
            if enabled {
                "user_enabled"
            } else {
                "user_disabled"
            },
            scope,
            id,
        );
        Ok(())
    }

    /// A new link with which the person sets a password. The old password and open sessions
    /// end now, so that a lost password is no way in.
    pub(crate) async fn reset_password(&self, scope: Scope, id: Uuid) -> Result<Value, Refusal> {
        self.keycloak.account(id).await.map_err(keycloak_failure)?;
        let unknown = format!("{}-Nabs", invitation_token());
        self.keycloak
            .set_password(id, &unknown)
            .await
            .map_err(keycloak_failure)?;
        let invitation = self.invite(id).await?;
        audit("user_password_reset", scope, id);
        Ok(json!({ "invitation": invitation }))
    }

    /// The one link for this person; it replaces an earlier one.
    async fn invite(&self, id: Uuid) -> Result<Value, Refusal> {
        let token = invitation_token();
        let expires = OffsetDateTime::now_utc() + INVITATION;
        self.store
            .put_invitation(&store::InvitationRecord {
                subject: id.to_string(),
                token_hash: token_hash(&token),
                expires_at: expires.unix_timestamp(),
            })
            .await
            .map_err(|_| unavailable())?;
        let expires = expires.replace_nanosecond(0).unwrap_or(expires);
        Ok(json!({
            "token": token,
            "expires_at": expires.format(&Rfc3339).map_err(|_| unavailable())?,
        }))
    }

    /// The open invitation with this token and its account.
    async fn invited(&self, token: &str) -> Result<(store::InvitationRecord, Account), Refusal> {
        let invitation = self
            .store
            .invitation(&token_hash(token))
            .await
            .map_err(|_| unavailable())?
            .filter(|open| open.expires_at > OffsetDateTime::now_utc().unix_timestamp())
            .ok_or_else(invitation_over)?;
        let id = Uuid::try_parse(&invitation.subject).map_err(|_| invitation_over())?;
        match self.keycloak.account(id).await {
            Ok(account) if account.enabled => Ok((invitation, account)),
            Ok(_) | Err(Failure::NotFound) => Err(invitation_over()),
            Err(failure) => Err(keycloak_failure(failure)),
        }
    }

    /// The person sets the own password; the link then ends.
    async fn accept(&self, token: &str, password: &str) -> Result<(), Refusal> {
        let (invitation, account) = self.invited(token).await?;
        if !(12..=128).contains(&password.chars().count()) {
            return Err(password_refused());
        }
        self.keycloak
            .set_password(account.id, password)
            .await
            .map_err(keycloak_failure)?;
        self.store
            .end_invitation(&invitation)
            .await
            .map_err(|_| unavailable())?;
        tracing::info!(
            event = "user_password_set",
            subject = %account.id,
            "Access changed"
        );
        Ok(())
    }

    pub(crate) async fn remove_user(&self, scope: Scope, id: Uuid) -> Result<(), Refusal> {
        let _change = self.changes.lock().await;
        self.keycloak.account(id).await.map_err(keycloak_failure)?;
        let (_, views, members) = self.state(scope).await?;
        let after = replaced(&members, None, id);
        self.checked((&views, &members), (&views, &after))?;
        self.store
            .delete_member(id)
            .await
            .map_err(|_| unavailable())?;
        self.published().await?;
        self.keycloak.delete(id).await.map_err(keycloak_failure)?;
        audit("user_removed", scope, id);
        Ok(())
    }

    pub(crate) async fn user_by_email(&self, email: &str) -> Result<Uuid, Refusal> {
        let email = model::email(email).ok_or_else(|| {
            problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid user",
                "Invalid e-mail address.",
            )
        })?;
        match self.keycloak.find_by_email(&email).await {
            Ok(Some(account)) => Ok(account.id),
            Ok(None) => Err(not_found()),
            Err(failure) => Err(keycloak_failure(failure)),
        }
    }

    /// The company's members with their roles, without accounts (no Keycloak read).
    pub(crate) async fn members(&self, scope: Scope) -> Result<Vec<Member>, Refusal> {
        self.store.members(scope).await.map_err(|_| unavailable())
    }

    pub(crate) async fn roles(&self, scope: Scope) -> Result<Vec<RoleView>, Refusal> {
        Ok(self.state(scope).await?.1)
    }

    async fn create_role(&self, scope: Scope, request: RoleChange) -> Result<RoleView, Refusal> {
        let name = model::role_name(&request.name).ok_or_else(invalid_role)?;
        let permissions = self.known_permissions(&request.permissions)?;
        let _change = self.changes.lock().await;
        let (_, views, _) = self.state(scope).await?;
        if views.len() >= 100 {
            return Err(problem(
                StatusCode::CONFLICT,
                "Too many roles",
                "A company has at most 100 roles.",
            ));
        }
        unique_name(self.catalog, &views, &name, None)?;
        let role = StoredRole {
            id: Uuid::new_v4().to_string(),
            name,
            permissions,
            known: self.catalog.ids().clone(),
        };
        self.store
            .put_role(scope, &role)
            .await
            .map_err(|_| unavailable())?;
        audit("role_created", scope, scope.actor);
        model::roles(self.catalog, std::slice::from_ref(&role))
            .into_iter()
            .find(|view| view.id == role.id)
            .ok_or_else(unavailable)
    }

    /// Create the role with this name, or give the existing one these permissions; a role that
    /// already has exactly them stays unchanged (for `registry access roles apply`).
    pub(crate) async fn apply_role(
        &self,
        scope: Scope,
        request: RoleChange,
    ) -> Result<Value, Refusal> {
        let name = model::role_name(&request.name).ok_or_else(invalid_role)?;
        let wanted = self.known_permissions(&request.permissions)?;
        let existing = self
            .roles(scope)
            .await?
            .into_iter()
            .find(|role| role.name.to_lowercase() == name.to_lowercase());
        let (role, outcome) = match existing {
            Some(role) if role.permissions == wanted => (role, "unchanged"),
            Some(role) => (self.change_role(scope, &role.id, request).await?, "changed"),
            None => (self.create_role(scope, request).await?, "created"),
        };
        Ok(json!({ "role": role, "outcome": outcome }))
    }

    async fn change_role(
        &self,
        scope: Scope,
        id: &str,
        request: RoleChange,
    ) -> Result<RoleView, Refusal> {
        let name = model::role_name(&request.name).ok_or_else(invalid_role)?;
        let permissions = self.known_permissions(&request.permissions)?;
        let _change = self.changes.lock().await;
        let (mut stored, views, members) = self.state(scope).await?;
        if !views.iter().any(|role| role.id == id) {
            return Err(not_found());
        }
        unique_name(self.catalog, &views, &name, Some(id))?;
        // Saving acknowledges every permission of this release, ticked or not.
        let role = StoredRole {
            id: id.to_owned(),
            name,
            permissions,
            known: self.catalog.ids().clone(),
        };
        stored.retain(|existing| existing.id != id);
        stored.push(role.clone());
        let after = model::roles(self.catalog, &stored);
        self.checked((&views, &members), (&after, &members))?;
        self.store
            .put_role(scope, &role)
            .await
            .map_err(|_| unavailable())?;
        self.published().await?;
        audit("role_changed", scope, scope.actor);
        after
            .into_iter()
            .find(|view| view.id == id)
            .ok_or_else(unavailable)
    }

    async fn delete_role(&self, scope: Scope, id: &str) -> Result<(), Refusal> {
        let _change = self.changes.lock().await;
        let (_, views, members) = self.state(scope).await?;
        let Some(role) = views.iter().find(|role| role.id == id) else {
            return Err(not_found());
        };
        if role.predefined {
            return Err(problem(
                StatusCode::CONFLICT,
                "Predefined role",
                "Predefined roles can be changed but not deleted.",
            ));
        }
        let clients = self
            .store
            .clients(Some(scope))
            .await
            .map_err(|_| unavailable())?;
        if members.iter().any(|member| member.roles.contains(id))
            || clients.iter().any(|client| client.roles.contains(id))
        {
            return Err(problem(
                StatusCode::CONFLICT,
                "Role in use",
                "Take this role away from every user and API access before deleting it.",
            ));
        }
        self.store
            .delete_role(scope, id)
            .await
            .map_err(|_| unavailable())?;
        audit("role_deleted", scope, scope.actor);
        Ok(())
    }

    /// What people read on the sign-in page, for example the company's name. It belongs to the
    /// installation, because nobody has chosen a company there yet.
    async fn sign_in_text(&self) -> Result<Value, Refusal> {
        let text = self.keycloak.sign_in_text().await;
        Ok(json!({ "text": text.map_err(keycloak_failure)? }))
    }

    async fn set_sign_in_text(&self, scope: Scope, text: &str) -> Result<Value, Refusal> {
        let text = model::sign_in_text(text).ok_or_else(|| {
            problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid text",
                "The text on the sign-in page has at most 200 characters.",
            )
        })?;
        let _change = self.changes.lock().await;
        self.keycloak
            .set_sign_in_text(&text)
            .await
            .map_err(keycloak_failure)?;
        audit("sign_in_text_changed", scope, scope.actor);
        Ok(json!({ "text": text }))
    }

    // --- API accesses for other systems -------------------------------------------------

    pub(crate) async fn api_accesses(&self, scope: Scope) -> Result<Vec<ApiAccessView>, Refusal> {
        let mut clients = self
            .store
            .clients(Some(scope))
            .await
            .map_err(|_| unavailable())?;
        clients.sort_by_key(|client| (client.name.to_lowercase(), client.client_id.clone()));
        Ok(clients.into_iter().map(ApiAccessView::from).collect())
    }

    async fn api_access(&self, scope: Scope, id: &str) -> Result<store::ClientRecord, Refusal> {
        self.store
            .clients(Some(scope))
            .await
            .map_err(|_| unavailable())?
            .into_iter()
            .find(|client| client.subject == id)
            .ok_or_else(not_found)
    }

    /// Create the Keycloak client with the roles; the secret is answered only this once.
    async fn add_api_access(&self, scope: Scope, request: NewApiAccess) -> Result<Value, Refusal> {
        let name = model::role_name(&request.name).ok_or_else(|| {
            problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid API access",
                "An API access needs a name of 1 to 60 characters.",
            )
        })?;
        let _change = self.changes.lock().await;
        let (_, views, _) = self.state(scope).await?;
        let roles = Self::known_roles(&views, &request.roles)?;
        if roles.is_empty() {
            return Err(problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Role needed",
                "Give the API access at least one role.",
            ));
        }
        let existing = self
            .store
            .clients(Some(scope))
            .await
            .map_err(|_| unavailable())?;
        if existing.len() >= 50 {
            return Err(problem(
                StatusCode::CONFLICT,
                "Too many API accesses",
                "A company has at most 50 API accesses.",
            ));
        }
        if existing
            .iter()
            .any(|client| client.name.to_lowercase() == name.to_lowercase())
        {
            return Err(problem(
                StatusCode::CONFLICT,
                "Name taken",
                "Another API access already has this name.",
            ));
        }
        let client_id = format!("api-{}", &Uuid::new_v4().simple().to_string()[..12]);
        let (keycloak_id, subject) = self
            .keycloak
            .create_client(&keycloak::NewClient {
                client_id: &client_id,
                name: &name,
            })
            .await
            .map_err(keycloak_failure)?;
        let removed = |refusal: Refusal| async move {
            let _ = self.keycloak.delete_client(keycloak_id).await;
            refusal
        };
        let secret = match self.keycloak.client_secret(keycloak_id).await {
            Ok(secret) => secret,
            Err(failure) => return Err(removed(keycloak_failure(failure)).await),
        };
        let record = store::ClientRecord {
            subject: subject.to_string(),
            tenant_id: scope.tenant.to_string(),
            organization_id: scope.organization.to_string(),
            keycloak_id: keycloak_id.to_string(),
            client_id,
            name,
            roles,
            created_at: now(),
            created_by: scope.actor.to_string(),
            rotated_at: None,
        };
        if self.store.put_client(&record).await.is_err() {
            return Err(removed(unavailable()).await);
        }
        self.published().await?;
        audit_client("api_access_created", scope, &record);
        Ok(json!({
            "api_access": ApiAccessView::from(record),
            "client_secret": secret,
            "token_url": self.token_url,
            "takes_effect_within_seconds": TAKES_EFFECT_WITHIN_SECONDS,
        }))
    }

    /// A new secret; the old one stops working at once.
    async fn rotate_api_access(&self, scope: Scope, id: &str) -> Result<Value, Refusal> {
        let _change = self.changes.lock().await;
        let mut record = self.api_access(scope, id).await?;
        let keycloak_id = Uuid::try_parse(&record.keycloak_id).map_err(|_| unavailable())?;
        let secret = self
            .keycloak
            .rotate_secret(keycloak_id)
            .await
            .map_err(keycloak_failure)?;
        record.rotated_at = Some(now());
        self.store
            .put_client(&record)
            .await
            .map_err(|_| unavailable())?;
        audit_client("api_access_rotated", scope, &record);
        Ok(json!({
            "api_access": ApiAccessView::from(record),
            "client_secret": secret,
            "token_url": self.token_url,
        }))
    }

    /// Take the grants away first, then delete the client.
    async fn remove_api_access(&self, scope: Scope, id: &str) -> Result<(), Refusal> {
        let _change = self.changes.lock().await;
        let record = self.api_access(scope, id).await?;
        self.store
            .delete_client(&record.subject)
            .await
            .map_err(|_| unavailable())?;
        self.published().await?;
        if let Ok(keycloak_id) = Uuid::try_parse(&record.keycloak_id) {
            match self.keycloak.delete_client(keycloak_id).await {
                Ok(()) | Err(Failure::NotFound) => {}
                Err(failure) => return Err(keycloak_failure(failure)),
            }
        }
        audit_client("api_access_deleted", scope, &record);
        Ok(())
    }

    /// The permissions by area, labelled in German when `german`.
    pub(crate) fn permissions(&self, german: bool) -> Value {
        let label = |en: &str, de: &str| if german { de.to_owned() } else { en.to_owned() };
        json!({
            "areas": self.catalog.areas.iter().map(|area| json!({
                "id": area.id,
                "label": label(&area.label, &area.de),
                "permissions": self.catalog.permissions.iter()
                    .filter(|permission| permission.area == area.id)
                    .map(|permission| json!({
                        "id": permission.id,
                        "label": label(&permission.label, &permission.de),
                    }))
                    .collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "takes_effect_within_seconds": TAKES_EFFECT_WITHIN_SECONDS,
        })
    }

    /// A role as a person sees it: an unchanged predefined role named in German when `german`.
    /// A name an administrator saved stays as saved.
    fn shown(&self, mut role: RoleView, german: bool) -> RoleView {
        if german
            && role.predefined
            && !role.modified
            && let Some(predefined) = self.catalog.predefined(&role.id)
        {
            role.name = predefined.de.clone();
        }
        role
    }
}

/// Whether the request prefers German: the first `de` or `en` language of `Accept-Language`.
/// Without either, English.
pub(crate) fn german(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
        .into_iter()
        .flat_map(|value| value.split(','))
        .map(|tag| {
            let tag = tag.split(';').next().unwrap_or("").trim();
            tag.split('-').next().unwrap_or("").to_ascii_lowercase()
        })
        .find(|primary| primary == "de" || primary == "en")
        .is_some_and(|primary| primary == "de")
}

fn replaced(members: &[Member], member: Option<Member>, id: Uuid) -> Vec<Member> {
    members
        .iter()
        .filter(|existing| existing.subject != id)
        .cloned()
        .chain(member)
        .collect()
}

/// A name no other role has, in English or, for an unchanged predefined role, in German.
fn unique_name(
    catalog: &Catalog,
    views: &[RoleView],
    name: &str,
    except: Option<&str>,
) -> Result<(), Refusal> {
    let name = name.to_lowercase();
    let taken = views.iter().any(|role| {
        let german = catalog
            .predefined(&role.id)
            .filter(|_| !role.modified)
            .map(|predefined| predefined.de.to_lowercase());
        Some(role.id.as_str()) != except
            && (role.name.to_lowercase() == name || german.as_deref() == Some(name.as_str()))
    });
    if taken {
        return Err(problem(
            StatusCode::CONFLICT,
            "Role name taken",
            "Another role already has this name.",
        ));
    }
    Ok(())
}

/// The secret part of an invitation link: 244 random bits.
fn invitation_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn token_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn replace(path: &FilePath, data: &[u8]) -> io::Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path
        .parent()
        .ok_or_else(|| invalid("Principals file without directory"))?;
    let pending = dir.join(format!(".principals-{}.tmp", Uuid::new_v4().simple()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o644);
    let result = (|| {
        let mut file = options.open(&pending)?;
        file.write_all(data)?;
        file.sync_all()?;
        std::fs::rename(&pending, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&pending);
    }
    result
}

fn audit(event: &'static str, scope: Scope, subject: Uuid) {
    tracing::info!(
        event,
        tenant = %scope.tenant,
        organization = %scope.organization,
        actor = %scope.actor,
        %subject,
        "Access changed"
    );
}

fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

fn audit_client(event: &'static str, scope: Scope, client: &store::ClientRecord) {
    tracing::info!(
        event,
        tenant = %scope.tenant,
        organization = %scope.organization,
        actor = %scope.actor,
        subject = %client.subject,
        client_id = %client.client_id,
        client_name = %client.name,
        "API access changed"
    );
}

/// An API access as the administrator sees it; never its secret.
#[derive(Debug, Serialize)]
pub(crate) struct ApiAccessView {
    /// The subject of its tokens, which services record as the actor.
    id: String,
    client_id: String,
    name: String,
    roles: BTreeSet<String>,
    created_at: String,
    rotated_at: Option<String>,
}

impl From<store::ClientRecord> for ApiAccessView {
    fn from(record: store::ClientRecord) -> Self {
        Self {
            id: record.subject,
            client_id: record.client_id,
            name: record.name,
            roles: record.roles,
            created_at: record.created_at,
            rotated_at: record.rotated_at,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewApiAccess {
    name: String,
    #[serde(default)]
    roles: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct UserView {
    pub(crate) id: Uuid,
    pub(crate) username: String,
    pub(crate) first_name: Option<String>,
    pub(crate) last_name: Option<String>,
    pub(crate) email: Option<String>,
    pub(crate) enabled: bool,
    pub(crate) roles: BTreeSet<String>,
    pub(crate) last_sign_in: Option<String>,
    /// Until when the open link to set a password works or worked; nothing once it was used.
    pub(crate) invited_until: Option<String>,
}

impl UserView {
    fn new(
        account: Account,
        roles: BTreeSet<String>,
        last_sign_in_ms: Option<i64>,
        invited_until: Option<i64>,
    ) -> Self {
        Self {
            id: account.id,
            username: account.username,
            first_name: account.first_name,
            last_name: account.last_name,
            email: account.email,
            enabled: account.enabled,
            roles,
            last_sign_in: last_sign_in_ms.and_then(|ms| {
                OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
                    .ok()?
                    .format(&Rfc3339)
                    .ok()
            }),
            invited_until: invited_until.and_then(|at| {
                OffsetDateTime::from_unix_timestamp(at)
                    .ok()?
                    .format(&Rfc3339)
                    .ok()
            }),
        }
    }
}

/// Who booked something, for lists that keep only the person's ID.
#[derive(Serialize)]
struct PersonView {
    id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignInText {
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvitationToken {
    token: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Acceptance {
    token: String,
    password: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewUser {
    #[serde(default)]
    pub(crate) first_name: Option<String>,
    #[serde(default)]
    pub(crate) last_name: Option<String>,
    pub(crate) email: String,
    #[serde(default)]
    pub(crate) roles: Vec<String>,
    /// Only `registry access users add --password-stdin`; otherwise the person sets it.
    #[serde(skip)]
    pub(crate) password: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RoleChange {
    pub(crate) name: String,
    pub(crate) permissions: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Roles {
    roles: Vec<String>,
}

/// A pending role proposal must not overwrite an intervening edit.
#[derive(Clone)]
pub(crate) struct ReviewedRoles(pub(crate) BTreeSet<String>);

// --- HTTP ----------------------------------------------------------------------------------

/// Why a request was refused; answered as `problem+json`.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub(crate) status: StatusCode,
    pub(crate) title: &'static str,
    pub(crate) detail: &'static str,
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        Problem::new(self.status)
            .with_type(PROBLEM, self.title)
            .with_detail(self.detail)
            .into_response()
    }
}

pub(crate) fn problem(status: StatusCode, title: &'static str, detail: &'static str) -> Refusal {
    Refusal {
        status,
        title,
        detail,
    }
}

fn invitation_over() -> Refusal {
    problem(
        StatusCode::NOT_FOUND,
        "Link no longer valid",
        "This link was used, replaced or has expired. Ask your administrator for a new one.",
    )
}

fn password_refused() -> Refusal {
    problem(
        StatusCode::UNPROCESSABLE_ENTITY,
        "Invalid password",
        "A password needs 12 to 128 characters and must not be the e-mail address.",
    )
}

fn unavailable() -> Refusal {
    problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "User management unavailable",
        "Users and roles cannot be read or changed right now. Try again shortly.",
    )
}

fn not_found() -> Refusal {
    problem(
        StatusCode::NOT_FOUND,
        "Not found",
        "There is no such user or role.",
    )
}

fn invalid_role() -> Refusal {
    problem(
        StatusCode::UNPROCESSABLE_ENTITY,
        "Invalid role",
        "A role needs a name of 1 to 60 characters.",
    )
}

fn keycloak_failure(failure: Failure) -> Refusal {
    match failure {
        Failure::NotFound => not_found(),
        Failure::Conflict => problem(
            StatusCode::CONFLICT,
            "Conflict",
            "Keycloak refused the change.",
        ),
        Failure::Password => password_refused(),
        Failure::Unavailable => unavailable(),
    }
}

fn denied(denial: Denial) -> Refusal {
    let status = crate::denial_status(denial);
    let (title, detail) = match denial {
        Denial::Unauthenticated => ("Not signed in", "A valid access token is required."),
        Denial::InvalidScope => (
            "Invalid company",
            "Select a company with the scope headers.",
        ),
        Denial::Forbidden => (
            "Not allowed",
            "Managing users and roles needs registry.users.manage.",
        ),
    };
    problem(status, title, detail)
}

type Shared = Arc<Access>;

fn authorized(access: &Access, headers: &HeaderMap) -> Result<Scope, Refusal> {
    access.auth.authorize(headers, MANAGE).map_err(denied)
}

async fn body<T: DeserializeOwned>(request: Request) -> Result<T, Refusal> {
    let Json(body) = tokio::time::timeout(
        Duration::from_secs(5),
        Json::<T>::from_request(request, &()),
    )
    .await
    .map_err(|_| {
        problem(
            StatusCode::REQUEST_TIMEOUT,
            "Request timeout",
            "The request body did not arrive in time.",
        )
    })?
    .map_err(|_| {
        problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid request",
            "The request body does not match the API.",
        )
    })?;
    Ok(body)
}

fn result(outcome: Result<Response, Refusal>) -> Response {
    let mut response = outcome.unwrap_or_else(IntoResponse::into_response);
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

fn subject(id: &str) -> Result<Uuid, Refusal> {
    Uuid::try_parse(id).map_err(|_| not_found())
}

pub(crate) fn routes(access: Option<Shared>) -> Router {
    let Some(access) = access else {
        return Router::new();
    };
    Router::new()
        // Without a sign-in: the token in the link is the right.
        .route(
            "/v1/registry/invitations:read",
            post(|State(access): State<Shared>, request: Request| async move {
                result(async {
                    let wanted = body::<InvitationToken>(request).await?;
                    let (_, account) = access.invited(&wanted.token).await?;
                    Ok(Json(json!({
                        "email": account.email.unwrap_or(account.username),
                        "first_name": account.first_name,
                    })).into_response())
                }.await)
            }),
        )
        .route(
            "/v1/registry/invitations:accept",
            post(|State(access): State<Shared>, request: Request| async move {
                result(async {
                    let wanted = body::<Acceptance>(request).await?;
                    access.accept(&wanted.token, &wanted.password).await?;
                    Ok(StatusCode::NO_CONTENT.into_response())
                }.await)
            }),
        )
        // Who may read the stock journal may read who booked.
        .route(
            "/v1/registry/people",
            get(|State(access): State<Shared>, headers: HeaderMap| async move {
                result(async {
                    let scope = access.auth.authorize(&headers, STOCK_JOURNAL).map_err(|denial| {
                        problem(
                            crate::denial_status(denial),
                            "Not allowed",
                            "Reading who booked needs inventory.warehouse-stock.journal.read.",
                        )
                    })?;
                    Ok(Json(json!({ "people": access.people(scope).await? })).into_response())
                }.await)
            }),
        )
        .route(
            "/v1/admin/permissions",
            get(|State(access): State<Shared>, headers: HeaderMap| async move {
                result(authorized(&access, &headers).map(|_| Json(access.permissions(german(&headers))).into_response()))
            }),
        )
        .route(
            "/v1/admin/roles",
            get(|State(access): State<Shared>, headers: HeaderMap| async move {
                result(async {
                    let scope = authorized(&access, &headers)?;
                    let german = german(&headers);
                    let roles: Vec<RoleView> = access.roles(scope).await?.into_iter()
                        .map(|role| access.shown(role, german)).collect();
                    Ok(Json(json!({ "roles": roles })).into_response())
                }.await)
            })
            .post(|State(access): State<Shared>, request: Request| async move {
                result(async {
                    let scope = authorized(&access, request.headers())?;
                    let german = german(request.headers());
                    let change = body::<RoleChange>(request).await?;
                    let role = access.create_role(scope, change).await?;
                    Ok((StatusCode::CREATED, Json(access.shown(role, german))).into_response())
                }.await)
            }),
        )
        .route(
            "/v1/admin/roles/{id}",
            put(|State(access): State<Shared>, Path(id): Path<String>, request: Request| async move {
                result(async {
                    let scope = authorized(&access, request.headers())?;
                    let german = german(request.headers());
                    let change = body::<RoleChange>(request).await?;
                    let role = access.change_role(scope, &id, change).await?;
                    Ok(Json(access.shown(role, german)).into_response())
                }.await)
            })
            .delete(|State(access): State<Shared>, Path(id): Path<String>, headers: HeaderMap| async move {
                result(async {
                    let scope = authorized(&access, &headers)?;
                    access.delete_role(scope, &id).await?;
                    Ok(StatusCode::NO_CONTENT.into_response())
                }.await)
            }),
        )
        .route(
            "/v1/admin/users",
            get(|State(access): State<Shared>, headers: HeaderMap| async move {
                result(async {
                    let scope = authorized(&access, &headers)?;
                    Ok(Json(json!({
                        "users": access.users(scope).await?,
                        "takes_effect_within_seconds": TAKES_EFFECT_WITHIN_SECONDS,
                    })).into_response())
                }.await)
            })
            .post(|State(access): State<Shared>, request: Request| async move {
                result(async {
                    let scope = authorized(&access, request.headers())?;
                    let user = body::<NewUser>(request).await?;
                    Ok((StatusCode::CREATED, Json(access.add_user(scope, user).await?)).into_response())
                }.await)
            }),
        )
        .route(
            "/v1/admin/users/{id}",
            axum::routing::delete(|State(access): State<Shared>, Path(id): Path<String>, headers: HeaderMap| async move {
                result(async {
                    let scope = authorized(&access, &headers)?;
                    access.remove_user(scope, subject(&id)?).await?;
                    Ok(StatusCode::NO_CONTENT.into_response())
                }.await)
            }),
        )
        .route(
            "/v1/admin/users/{id}/roles",
            put(|State(access): State<Shared>, Path(id): Path<String>, request: Request| async move {
                result(async {
                    let scope = authorized(&access, request.headers())?;
                    let id = subject(&id)?;
                    let expected = request.extensions().get::<ReviewedRoles>().cloned();
                    let Roles { roles } = body::<Roles>(request).await?;
                    Ok(Json(access.set_roles(scope, id, &roles, expected.as_ref().map(|r| &r.0)).await?).into_response())
                }.await)
            }),
        )
        .route(
            "/v1/admin/users/{id}/disable",
            post(|State(access): State<Shared>, Path(id): Path<String>, headers: HeaderMap| async move {
                result(async {
                    let scope = authorized(&access, &headers)?;
                    access.set_enabled(scope, subject(&id)?, false).await?;
                    Ok(StatusCode::NO_CONTENT.into_response())
                }.await)
            }),
        )
        .route(
            "/v1/admin/users/{id}/enable",
            post(|State(access): State<Shared>, Path(id): Path<String>, headers: HeaderMap| async move {
                result(async {
                    let scope = authorized(&access, &headers)?;
                    access.set_enabled(scope, subject(&id)?, true).await?;
                    Ok(StatusCode::NO_CONTENT.into_response())
                }.await)
            }),
        )
        .route(
            "/v1/admin/users/{id}/password-reset",
            post(|State(access): State<Shared>, Path(id): Path<String>, headers: HeaderMap| async move {
                result(async {
                    let scope = authorized(&access, &headers)?;
                    Ok(Json(access.reset_password(scope, subject(&id)?).await?).into_response())
                }.await)
            }),
        )
        .route(
            "/v1/admin/api-accesses",
            get(|State(access): State<Shared>, headers: HeaderMap| async move {
                result(async {
                    let scope = authorized(&access, &headers)?;
                    Ok(Json(json!({
                        "api_accesses": access.api_accesses(scope).await?,
                        "token_url": access.token_url,
                        "takes_effect_within_seconds": TAKES_EFFECT_WITHIN_SECONDS,
                    })).into_response())
                }.await)
            })
            .post(|State(access): State<Shared>, request: Request| async move {
                result(async {
                    let scope = authorized(&access, request.headers())?;
                    let wanted = body::<NewApiAccess>(request).await?;
                    Ok((StatusCode::CREATED, Json(access.add_api_access(scope, wanted).await?)).into_response())
                }.await)
            }),
        )
        .route(
            "/v1/admin/api-accesses/{id}",
            axum::routing::delete(|State(access): State<Shared>, Path(id): Path<String>, headers: HeaderMap| async move {
                result(async {
                    let scope = authorized(&access, &headers)?;
                    access.remove_api_access(scope, &subject(&id)?.to_string()).await?;
                    Ok(StatusCode::NO_CONTENT.into_response())
                }.await)
            }),
        )
        .route(
            "/v1/admin/api-accesses/{id}/secret",
            post(|State(access): State<Shared>, Path(id): Path<String>, headers: HeaderMap| async move {
                result(async {
                    let scope = authorized(&access, &headers)?;
                    Ok(Json(access.rotate_api_access(scope, &subject(&id)?.to_string()).await?).into_response())
                }.await)
            }),
        )
        .route(
            "/v1/registry/sign-in-text",
            get(|State(access): State<Shared>, headers: HeaderMap| async move {
                result(async {
                    authorized(&access, &headers)?;
                    Ok(Json(access.sign_in_text().await?).into_response())
                }.await)
            })
            .put(|State(access): State<Shared>, request: Request| async move {
                result(async {
                    let scope = authorized(&access, request.headers())?;
                    let wanted = body::<SignInText>(request).await?;
                    Ok(Json(access.set_sign_in_text(scope, &wanted.text).await?).into_response())
                }.await)
            }),
        )
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(access)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invitation_tokens_are_long_random_and_stored_hashed() {
        let one = invitation_token();
        assert_eq!(one.len(), 64);
        assert_ne!(one, invitation_token());
        assert_eq!(token_hash(&one).len(), 64);
        assert_ne!(token_hash(&one), one);
    }

    #[test]
    fn realm_comes_from_the_issuer() {
        assert_eq!(realm("https://nabs.example.com/realms/nabs"), Some("nabs"));
        assert_eq!(realm("https://nabs.example.com/realms/"), None);
        assert_eq!(realm("https://nabs.example.com/realms/a/b"), None);
        assert_eq!(realm("https://nabs.example.com/"), None);
    }

    #[test]
    fn principals_file_is_replaced_whole() {
        let dir = std::env::temp_dir().join(format!("registry-access-{}", Uuid::new_v4().simple()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("principals.json");
        replace(&file, b"{\"principals\":{}}\n").unwrap();
        replace(&file, b"{\"principals\":{\"a\":1}}\n").unwrap();
        assert_eq!(
            std::fs::read(&file).unwrap(),
            b"{\"principals\":{\"a\":1}}\n"
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
