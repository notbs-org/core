//! Roles, role assignments and the effective principals, without I/O.
use super::{MANAGE, catalog::Catalog};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// A role an administrator changed or created. Unchanged predefined roles are not stored:
/// they always follow the release.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct StoredRole {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) permissions: BTreeSet<String>,
    /// The catalog when the role was last saved; later catalog permissions are new to it.
    pub(crate) known: BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct RoleView {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) predefined: bool,
    /// A predefined role an administrator changed; it no longer follows the release.
    pub(crate) modified: bool,
    pub(crate) permissions: BTreeSet<String>,
    /// Permissions of this release the role has not been saved with yet.
    pub(crate) new_permissions: BTreeSet<String>,
}

/// The roles of one company: predefined first in release order, then the others by name.
pub(crate) fn roles(catalog: &Catalog, stored: &[StoredRole]) -> Vec<RoleView> {
    let view = |role: &StoredRole, predefined: bool| RoleView {
        id: role.id.clone(),
        name: role.name.clone(),
        predefined,
        modified: predefined,
        permissions: role
            .permissions
            .intersection(catalog.ids())
            .cloned()
            .collect(),
        new_permissions: catalog.ids().difference(&role.known).cloned().collect(),
    };
    let mut views: Vec<RoleView> = catalog
        .roles
        .iter()
        .map(
            |predefined| match stored.iter().find(|r| r.id == predefined.id) {
                Some(changed) => view(changed, true),
                None => RoleView {
                    id: predefined.id.clone(),
                    name: predefined.name.clone(),
                    predefined: true,
                    modified: false,
                    permissions: predefined.permissions.clone(),
                    new_permissions: BTreeSet::new(),
                },
            },
        )
        .collect();
    let mut custom: Vec<RoleView> = stored
        .iter()
        .filter(|role| catalog.predefined(&role.id).is_none())
        .map(|role| view(role, false))
        .collect();
    custom.sort_by_key(|role| (role.name.to_lowercase(), role.id.clone()));
    views.extend(custom);
    views
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Member {
    pub(crate) subject: Uuid,
    pub(crate) roles: BTreeSet<String>,
    pub(crate) enabled: bool,
}

pub(crate) fn effective(roles: &[RoleView], member: &Member) -> BTreeSet<String> {
    if !member.enabled {
        return BTreeSet::new();
    }
    roles
        .iter()
        .filter(|role| member.roles.contains(&role.id))
        .flat_map(|role| role.permissions.iter().cloned())
        .collect()
}

/// Whether at least one enabled member can still manage users and roles.
pub(crate) fn has_manager(roles: &[RoleView], members: &[Member]) -> bool {
    members
        .iter()
        .any(|member| effective(roles, member).contains(MANAGE))
}

/// A change must not take the last user administrator's right away.
pub(crate) fn locks_out(before: (&[RoleView], &[Member]), after: (&[RoleView], &[Member])) -> bool {
    has_manager(before.0, before.1) && !has_manager(after.0, after.1)
}

/// One company's roles and members.
pub(crate) struct Company {
    pub(crate) tenant: Uuid,
    pub(crate) organization: Uuid,
    pub(crate) roles: Vec<RoleView>,
    pub(crate) members: Vec<Member>,
    /// API accesses: like members, but never with user management or platform permissions.
    pub(crate) clients: Vec<Member>,
}

/// What an API access may do with its roles: everything but managing users and the platform.
pub(crate) fn client_permissions(roles: &[RoleView], client: &Member) -> BTreeSet<String> {
    effective(roles, client)
        .into_iter()
        .filter(|permission| permission != MANAGE && !permission.starts_with("platform."))
        .collect()
}

/// The managed principals file that every owner reads: each enabled member with a role,
/// its grants per company and its platform permissions.
pub(crate) fn principals(companies: &[Company]) -> Value {
    let mut grants: BTreeMap<Uuid, (Vec<Value>, BTreeSet<String>)> = BTreeMap::new();
    for company in companies {
        let members = company
            .members
            .iter()
            .map(|member| (member, effective(&company.roles, member)));
        let clients = company
            .clients
            .iter()
            .map(|client| (client, client_permissions(&company.roles, client)));
        for (member, permissions) in members.chain(clients) {
            if permissions.is_empty() {
                continue;
            }
            let (scoped, platform): (BTreeSet<String>, BTreeSet<String>) = permissions
                .into_iter()
                .partition(|permission| !permission.starts_with("platform."));
            let entry = grants.entry(member.subject).or_default();
            if !scoped.is_empty() {
                entry.0.push(json!({
                    "tenant_id": company.tenant,
                    "organization_id": company.organization,
                    "permissions": scoped,
                }));
            }
            entry.1.extend(platform);
        }
    }
    let principals: Map<String, Value> = grants
        .into_iter()
        .map(|(subject, (scoped, platform))| {
            (
                subject.to_string(),
                json!({"actor_id": subject, "grants": scoped, "platform_permissions": platform}),
            )
        })
        .collect();
    json!({ "principals": principals })
}

/// Check a role name: 1 to 60 characters, trimmed, no control characters.
pub(crate) fn role_name(name: &str) -> Option<String> {
    let name = name.trim();
    (!name.is_empty() && name.chars().count() <= 60 && !name.chars().any(char::is_control))
        .then(|| name.to_owned())
}

/// Check a person's name part: 1 to 100 characters, trimmed, no control characters.
pub(crate) fn person_name(name: &str) -> Option<String> {
    let name = name.trim();
    (!name.is_empty() && name.chars().count() <= 100 && !name.chars().any(char::is_control))
        .then(|| name.to_owned())
}

/// The text on the sign-in page: up to 200 characters in lines; empty takes it away.
pub(crate) fn sign_in_text(text: &str) -> Option<String> {
    let text = text.replace("\r\n", "\n");
    let text = text.trim();
    (text.chars().count() <= 200 && !text.chars().any(|c| c.is_control() && c != '\n'))
        .then(|| text.to_owned())
}

/// A plausible e-mail address, lower-cased; Keycloak and the mailbox do the rest.
pub(crate) fn email(email: &str) -> Option<String> {
    let email = email.trim().to_lowercase();
    let (local, domain) = email.split_once('@')?;
    (!local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && email.len() <= 254
        && !domain.contains('@')
        && !email.chars().any(|c| c.is_whitespace() || c.is_control()))
    .then_some(email)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn member(subject: u128, roles: &[&str], enabled: bool) -> Member {
        Member {
            subject: Uuid::from_u128(subject),
            roles: set(roles),
            enabled,
        }
    }

    #[test]
    fn unchanged_predefined_roles_follow_the_release() {
        let catalog = Catalog::release();
        let views = roles(catalog, &[]);
        let administrator = &views[0];
        assert_eq!(administrator.id, "administrator");
        assert!(administrator.predefined && !administrator.modified);
        assert_eq!(&administrator.permissions, catalog.ids());
        assert!(views.iter().all(|role| role.new_permissions.is_empty()));
    }

    #[test]
    fn changed_and_custom_roles_list_permissions_they_have_not_seen() {
        let catalog = Catalog::release();
        let mut known = catalog.ids().clone();
        known.remove("sales.order.cancel");
        let stored = [
            StoredRole {
                id: "sales".into(),
                name: "Sales".into(),
                permissions: set(&["sales.order.read", "retired.permission"]),
                known: known.clone(),
            },
            StoredRole {
                id: "b-custom".into(),
                name: "buyer".into(),
                permissions: set(&["procurement.purchase-order.issue"]),
                known: catalog.ids().clone(),
            },
            StoredRole {
                id: "a-custom".into(),
                name: "Auditor".into(),
                permissions: BTreeSet::new(),
                known,
            },
        ];
        let views = roles(catalog, &stored);
        let ids: Vec<&str> = views.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "administrator",
                "sales",
                "calculation",
                "engineering",
                "purchasing",
                "warehouse",
                "workshop",
                "a-custom",
                "b-custom"
            ]
        );
        let sales = &views[1];
        assert!(sales.predefined && sales.modified);
        // Permissions the catalog no longer has are dropped.
        assert_eq!(sales.permissions, set(&["sales.order.read"]));
        assert_eq!(sales.new_permissions, set(&["sales.order.cancel"]));
        assert!(!views[7].predefined && !views[7].modified);
        assert_eq!(views[7].new_permissions, set(&["sales.order.cancel"]));
        assert!(views[8].new_permissions.is_empty());
    }

    #[test]
    fn the_last_user_administrator_cannot_be_locked_out() {
        let views = roles(Catalog::release(), &[]);
        let admin = member(1, &["administrator"], true);
        let clerk = member(2, &["sales"], true);
        let before = [admin.clone(), clerk.clone()];
        let check = |after: &[Member]| locks_out((&views, &before), (&views, after));
        // Disabling, removing or demoting the only administrator.
        assert!(check(&[
            member(1, &["administrator"], false),
            clerk.clone()
        ]));
        assert!(check(std::slice::from_ref(&clerk)));
        assert!(check(&[member(1, &["sales"], true), clerk.clone()]));
        // Another enabled administrator keeps the right.
        assert!(!check(&[
            member(1, &[], true),
            member(2, &["administrator"], true)
        ]));
        // Taking the right out of the administrator role itself.
        let mut weakened = views.clone();
        weakened[0].permissions.remove(MANAGE);
        assert!(locks_out((&views, &before), (&weakened, &before)));
        // A company without any user administrator yet is not blocked.
        assert!(!locks_out(
            (&views, std::slice::from_ref(&clerk)),
            (&views, &[])
        ));
    }

    #[test]
    fn principals_split_platform_permissions_and_skip_disabled_members() {
        let catalog = Catalog::release();
        let views = roles(catalog, &[]);
        let company = Company {
            tenant: Uuid::from_u128(10),
            organization: Uuid::from_u128(11),
            roles: views,
            members: vec![
                member(1, &["administrator"], true),
                member(2, &["warehouse"], true),
                member(3, &["sales"], false),
                member(4, &[], true),
            ],
            clients: vec![member(5, &["administrator"], true)],
        };
        let file = principals(&[company]);
        let principals = file["principals"].as_object().unwrap();
        assert_eq!(principals.len(), 3);
        // An API access never manages users or the platform, whatever its roles say.
        let client = &principals[&Uuid::from_u128(5).to_string()];
        assert_eq!(client["platform_permissions"], json!([]));
        let granted = client["grants"][0]["permissions"].as_array().unwrap();
        assert!(granted.contains(&json!("sales.quotation.read")));
        assert!(!granted.contains(&json!(MANAGE)));
        let admin = &principals[&Uuid::from_u128(1).to_string()];
        assert_eq!(admin["actor_id"], json!(Uuid::from_u128(1)));
        assert!(
            admin["platform_permissions"]
                .as_array()
                .unwrap()
                .contains(&json!("platform.service.restart"))
        );
        let warehouse = &principals[&Uuid::from_u128(2).to_string()];
        assert_eq!(warehouse["platform_permissions"], json!([]));
        assert_eq!(
            warehouse["grants"][0]["tenant_id"],
            json!(Uuid::from_u128(10))
        );
        let permissions = warehouse["grants"][0]["permissions"].as_array().unwrap();
        assert!(permissions.contains(&json!("inventory.purchase-receipt.post")));
        assert!(
            !permissions
                .iter()
                .any(|p| p.as_str().unwrap().starts_with("platform."))
        );
    }

    #[test]
    fn names_and_addresses_are_checked() {
        assert_eq!(
            email(" Max.Muster@Example.COM "),
            Some("max.muster@example.com".into())
        );
        for invalid in [
            "",
            "max",
            "max@",
            "@example.com",
            "max@example",
            "max @example.com",
            "a@b@c.de",
        ] {
            assert_eq!(email(invalid), None, "{invalid}");
        }
        assert_eq!(role_name("  Buyer "), Some("Buyer".into()));
        assert_eq!(role_name(" "), None);
        assert_eq!(role_name(&"x".repeat(61)), None);
        assert_eq!(person_name("Max\n"), Some("Max".into()));
        assert_eq!(person_name("Ma\u{7}x"), None);
        assert_eq!(
            sign_in_text(" Musterwerk\r\nWerk Nord "),
            Some("Musterwerk\nWerk Nord".into())
        );
        assert_eq!(sign_in_text(" "), Some(String::new()));
        assert_eq!(sign_in_text(&"x".repeat(201)), None);
        assert_eq!(sign_in_text("a\tb"), None);
    }
}
