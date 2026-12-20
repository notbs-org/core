mod keycloak;

use crate::{
    http,
    session::{self, Session},
    store::Store,
};
use axum::{
    Extension, Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderMap, HeaderValue, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{StreamExt, stream::FuturesOrdered};
use keycloak::{Keycloak, Unavailable};
use nabs_identity::{Auth, Scope};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env,
    fs::File,
    io::{self, Read},
    ops::Bound::{Excluded, Unbounded},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::sync::Semaphore;
use uuid::Uuid;

const DIRECTORY_READ: &str = "master-data.identity-directory.read";
const MAX_CANDIDATES: usize = 50;
const MAX_PARALLEL_LOOKUPS: usize = 4;
const PAGE_DEADLINE: Duration = Duration::from_secs(8);
const MAX_POLICY_BYTES: u64 = 16 * 1024 * 1024;
const CLIENT_ID: &str = "MASTER_DATA_KEYCLOAK_DIRECTORY_CLIENT_ID";
const SECRET_FILE: &str = "MASTER_DATA_KEYCLOAK_DIRECTORY_SECRET_FILE";

#[derive(Clone)]
struct Directory {
    session: Session,
    users: Option<Users>,
}

pub(crate) fn routes(auth: &Auth, session: Session, users: Option<Users>) -> Router<Store> {
    Router::new()
        .route("/v1/admin/identity/organizations", get(organizations))
        .route("/v1/admin/identity/users", get(users_page))
        .layer(middleware::from_fn_with_state(
            (auth.clone(), DIRECTORY_READ),
            http::authorize,
        ))
        .with_state(Directory { session, users })
}

// This is the serialized grant view of the pinned SDK principal.
#[derive(Deserialize)]
struct Grant {
    tenant_id: Uuid,
    organization_id: Uuid,
    permissions: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Grants {
    grants: Vec<Grant>,
}

#[derive(Deserialize)]
struct Policy {
    issuer: String,
    principals: HashMap<String, Binding>,
}

#[derive(Deserialize)]
struct Binding {
    actor_id: Uuid,
    grants: Vec<Grant>,
}

type Members = BTreeMap<Uuid, Member>;
type Memberships = HashMap<(Uuid, Uuid), Members>;

struct Member {
    subject: Option<Uuid>,
    permissions: BTreeSet<String>,
}

impl Policy {
    fn memberships(self) -> Memberships {
        let mut memberships = Memberships::new();
        for (subject, binding) in self.principals {
            // Only a canonical Keycloak local ID can be used as an Admin API path.
            let subject = Uuid::try_parse(&subject)
                .ok()
                .filter(|id| id.to_string() == subject);
            // Merge repeated grants for the same subject before considering aliases.
            let mut scopes = HashMap::<_, BTreeSet<_>>::new();
            for grant in binding.grants {
                scopes
                    .entry((grant.tenant_id, grant.organization_id))
                    .or_default()
                    .extend(grant.permissions);
            }
            for (scope, permissions) in scopes {
                memberships
                    .entry(scope)
                    .or_default()
                    .entry(binding.actor_id)
                    .and_modify(|member| {
                        // Multiple subjects for one actor do not establish one account status.
                        member.subject = None;
                        member.permissions.extend(permissions.iter().cloned());
                    })
                    .or_insert(Member {
                        subject,
                        permissions,
                    });
            }
        }
        memberships
    }
}

#[derive(Clone)]
pub(crate) struct Users(Arc<UserSource>);

struct UserSource {
    keycloak: Keycloak,
    memberships: Memberships,
    pages: Semaphore,
}

pub(crate) fn load_identity(
    policy_path: &str,
    jwks_path: &str,
) -> io::Result<(Auth, Option<Users>)> {
    let (client_id, secret_path) = match (env::var_os(CLIENT_ID), env::var_os(SECRET_FILE)) {
        (None, None) => return Auth::load(policy_path, jwks_path).map(|auth| (auth, None)),
        (Some(id), Some(secret_path)) => (id, secret_path),
        _ => {
            return Err(io::Error::other(
                "Incomplete Keycloak directory configuration",
            ));
        }
    };
    let invalid_config = || io::Error::other("Invalid Keycloak directory client configuration");
    let client_id = client_id
        .to_str()
        .filter(|id| valid_client_value(id))
        .ok_or_else(invalid_config)?;
    let secret = read_bounded(Path::new(&secret_path), 4096).map_err(|_| invalid_config())?;
    let secret = std::str::from_utf8(&secret)
        .ok()
        .map(str::trim)
        .filter(|secret| valid_client_value(secret))
        .ok_or_else(invalid_config)?;

    let invalid_policy =
        || io::Error::other("Could not load a stable identity policy for the directory");
    let policy_file = Path::new(policy_path);
    let snapshot = read_bounded(policy_file, MAX_POLICY_BYTES).map_err(|_| invalid_policy())?;
    let auth = Auth::load(policy_path, jwks_path)?;
    if read_bounded(policy_file, MAX_POLICY_BYTES).map_err(|_| invalid_policy())? != snapshot {
        return Err(invalid_policy());
    }
    let policy: Policy = serde_json::from_slice(&snapshot).map_err(|_| invalid_policy())?;
    let keycloak = Keycloak::new(&policy.issuer, client_id, secret)?;
    let users = Users(Arc::new(UserSource {
        keycloak,
        memberships: policy.memberships(),
        pages: Semaphore::new(4),
    }));
    Ok((auth, Some(users)))
}

fn read_bounded(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(io::Error::other(
            "Identity directory input exceeds its size limit",
        ));
    }
    Ok(bytes)
}

fn valid_client_value(value: &str) -> bool {
    !value.is_empty() && value.len() <= 4096 && !value.chars().any(char::is_control)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PageQuery {
    limit: Option<usize>,
    after: Option<Uuid>,
    q: Option<String>,
}

impl PageQuery {
    fn normalize(input: Result<Query<Self>, QueryRejection>) -> Option<Self> {
        let Query(mut query) = input.ok()?;
        if !(1..=50).contains(&query.limit()) {
            return None;
        }
        if let Some(text) = &mut query.q {
            let trimmed = text.trim();
            if trimmed.is_empty()
                || text.chars().count() > 120
                || text.chars().any(char::is_control)
            {
                return None;
            }
            *text = trimmed.to_lowercase();
        }
        Some(query)
    }

    fn limit(&self) -> usize {
        self.limit.unwrap_or(20)
    }

    fn matches(&self, id: Uuid, names: &[Option<&str>]) -> bool {
        self.q.as_ref().is_none_or(|query| {
            id.to_string().contains(query)
                || names
                    .iter()
                    .flatten()
                    .any(|name| name.to_lowercase().contains(query))
        })
    }
}

#[derive(Serialize)]
struct Page<T> {
    items: Vec<T>,
    next_after: Option<Uuid>,
}

#[derive(Serialize)]
struct Organization<'a> {
    tenant_id: Uuid,
    organization_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    tenant_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    organization_name: Option<&'a str>,
}

async fn organizations(
    State(directory): State<Directory>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    input: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    let Some(query) = PageQuery::normalize(input) else {
        return invalid_query();
    };
    let principal = match directory.session.authenticate(&headers) {
        Ok(principal) => principal,
        Err(denial) => return denial.scoped_http_status().into_response(),
    };
    let Ok(grants) = serde_json::to_value(&*principal).and_then(serde_json::from_value::<Grants>)
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let ids: BTreeSet<_> = grants
        .grants
        .into_iter()
        .filter_map(|grant| {
            (grant.tenant_id == scope.tenant && grant.permissions.contains(DIRECTORY_READ))
                .then_some(grant.organization_id)
        })
        .collect();
    let mut items: Vec<_> = ids
        .into_iter()
        .filter(|id| query.after.is_none_or(|after| *id > after))
        .filter_map(|organization_id| {
            let (tenant_name, organization_name) = directory
                .session
                .scope_labels(scope.tenant, organization_id);
            query
                .matches(organization_id, &[organization_name, tenant_name])
                .then_some(Organization {
                    tenant_id: scope.tenant,
                    organization_id,
                    tenant_name,
                    organization_name,
                })
        })
        .take(query.limit() + 1)
        .collect();
    let next_after = if items.len() > query.limit() {
        items.pop();
        items.last().map(|item| item.organization_id)
    } else {
        None
    };
    Json(Page { items, next_after }).into_response()
}

fn invalid_query() -> Response {
    http::problem(StatusCode::BAD_REQUEST, "Invalid identity directory query").into_response()
}

#[derive(Serialize)]
struct User<'a> {
    actor_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    account_status: AccountStatus,
    permissions: &'a BTreeSet<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum AccountStatus {
    Enabled,
    Disabled,
    NotFound,
    Unknown,
}

async fn users_page(
    State(directory): State<Directory>,
    Extension(scope): Extension<Scope>,
    input: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    let Some(source) = directory.users else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(query) = PageQuery::normalize(input) else {
        return invalid_query();
    };
    let Ok(_permit) = source.0.pages.try_acquire() else {
        return http::problem(StatusCode::TOO_MANY_REQUESTS, "Identity directory is busy")
            .into_response();
    };
    let Some(members) = source
        .0
        .memberships
        .get(&(scope.tenant, scope.organization))
    else {
        return Json(Page::<User<'_>> {
            items: Vec::new(),
            next_after: None,
        })
        .into_response();
    };
    match tokio::time::timeout(
        PAGE_DEADLINE,
        source.0.page(&directory.session, members, query),
    )
    .await
    {
        Ok(Ok(page)) => Json(page).into_response(),
        _ => http::problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Identity directory owner unavailable",
        )
        .into_response(),
    }
}

impl UserSource {
    async fn page<'a>(
        &self,
        session: &Session,
        members: &'a Members,
        query: PageQuery,
    ) -> Result<Page<User<'a>>, Unavailable> {
        let scan_limit = if query.q.is_some() {
            MAX_CANDIDATES
        } else {
            query.limit()
        };
        let mut candidates = members.range((query.after.map_or(Unbounded, Excluded), Unbounded));
        let batch: Vec<_> = candidates.by_ref().take(scan_limit).collect();
        let mut remaining = batch.len();
        let has_next_batch = candidates.next().is_some();
        let bearer = if batch.iter().any(|(_, member)| member.subject.is_some()) {
            Some(self.keycloak.authenticate().await?)
        } else {
            None
        };
        let mut batch = batch.into_iter();
        let mut accounts = FuturesOrdered::new();
        for (&actor_id, member) in batch.by_ref().take(MAX_PARALLEL_LOOKUPS) {
            accounts.push_back(self.user(session, actor_id, member, bearer.as_ref()));
        }
        let mut items = Vec::new();
        let mut last_scanned = None;
        while let Some(user) = accounts.next().await {
            let user = user?;
            remaining -= 1;
            last_scanned = Some(user.actor_id);
            if query.matches(user.actor_id, &[user.display_name.as_deref()]) {
                items.push(user);
                if items.len() == query.limit() {
                    break;
                }
            }
            if let Some((&actor_id, member)) = batch.next() {
                accounts.push_back(self.user(session, actor_id, member, bearer.as_ref()));
            }
        }
        let next_after = if remaining > 0 || has_next_batch {
            last_scanned
        } else {
            None
        };
        Ok(Page { items, next_after })
    }

    async fn user<'a>(
        &self,
        session: &Session,
        actor_id: Uuid,
        member: &'a Member,
        bearer: Option<&HeaderValue>,
    ) -> Result<User<'a>, Unavailable> {
        let (account_status, owner_name) = match member.subject.zip(bearer) {
            Some((subject, bearer)) => {
                match self.keycloak.account(subject, bearer.clone()).await? {
                    Some(account) => {
                        let name = [account.first_name, account.last_name]
                            .iter()
                            .flatten()
                            .map(|part| part.trim())
                            .filter(|part| !part.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                        let status = if account.enabled {
                            AccountStatus::Enabled
                        } else {
                            AccountStatus::Disabled
                        };
                        (status, session::display_name(&name).map(str::to_owned))
                    }
                    None => (AccountStatus::NotFound, None),
                }
            }
            None => (AccountStatus::Unknown, None),
        };
        Ok(User {
            actor_id,
            display_name: session
                .actor_label(actor_id)
                .map(str::to_owned)
                .or(owner_name),
            account_status,
            permissions: &member.permissions,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn membership_index_isolates_scopes_and_does_not_resolve_subject_aliases() {
        let tenant_id = Uuid::from_u128(1);
        let company = Uuid::from_u128(2);
        let other_company = Uuid::from_u128(3);
        let actor_id = Uuid::from_u128(4);
        let subject = Uuid::from_u128(5);
        let grant = |organization_id, permission: &str| Grant {
            tenant_id,
            organization_id,
            permissions: BTreeSet::from([permission.to_owned()]),
        };
        let policy = Policy {
            issuer: "https://issuer.example.invalid/realms/test".into(),
            principals: HashMap::from([
                (
                    subject.to_string(),
                    Binding {
                        actor_id,
                        grants: vec![
                            grant(company, "read"),
                            grant(company, "read"),
                            grant(other_company, "write"),
                        ],
                    },
                ),
                (
                    "aliased-subject".into(),
                    Binding {
                        actor_id,
                        grants: vec![grant(company, "export")],
                    },
                ),
            ]),
        };
        let memberships = policy.memberships();
        let ambiguous = &memberships[&(tenant_id, company)][&actor_id];
        assert_eq!(ambiguous.subject, None);
        assert_eq!(
            ambiguous.permissions,
            BTreeSet::from(["export".into(), "read".into()])
        );
        let separate = &memberships[&(tenant_id, other_company)][&actor_id];
        assert_eq!(separate.subject, Some(subject));
        assert_eq!(separate.permissions, BTreeSet::from(["write".into()]));
        assert_eq!(memberships.len(), 2);
    }
}
