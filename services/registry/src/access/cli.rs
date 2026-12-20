//! `registry access ...`: the same operations as the HTTP API for the operator's command
//! line (`nabsctl user` and `nabsctl role` run it inside the Registry container).
//!
//! ```text
//! registry access users list   --tenant T --organization O
//! registry access users add    --tenant T --organization O --email E --first-name F --last-name L [--role ID]... [--password-stdin]
//! registry access users remove --tenant T --organization O --email E
//! registry access users assign --tenant T --organization O --email E [--role ID]...
//! registry access roles list   --tenant T --organization O
//! registry access roles apply  --tenant T --organization O --name N [--permission ID]...
//! registry access permissions list --tenant T --organization O
//! ```
//! `--password-stdin` reads the account's password from the first line of standard input and
//! keeps it (no change at the first sign-in), for accounts an operator file defines.
//! `users assign` gives an existing user exactly these roles in this company, for example in a
//! second company of the same installation.
//! `roles apply` creates the role with this name, or gives the existing one exactly these
//! permissions; an unchanged role stays as it is.
//! The result is one JSON document on standard output; a refusal is a problem document on
//! standard error and exit status 1.
use super::{Access, NewUser, Refusal, RoleChange, problem};
use axum::http::StatusCode;
use nabs_identity::Scope;
use serde_json::{Value, json};
use std::{collections::HashMap, io, sync::Arc};
use uuid::Uuid;

pub(crate) const USAGE: &str = "usage: registry access users list|add|remove|assign | roles list|apply \
| permissions list --tenant UUID --organization UUID [--email E --first-name F --last-name L \
--role ID... --password-stdin] [--name N --permission ID...]";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    ListUsers,
    /// The roles, and whether the password comes from standard input.
    AddUser(Vec<String>, bool),
    RemoveUser,
    /// The roles an existing user gets in this company.
    AssignUser(Vec<String>),
    ListRoles,
    /// The role's permissions.
    ApplyRole(Vec<String>),
    ListPermissions,
}

#[derive(Debug)]
pub(crate) struct Invocation {
    pub(crate) command: Command,
    pub(crate) scope: Scope,
    options: HashMap<String, String>,
}

/// Parse the words after `registry access`.
pub(crate) fn parse(words: &[String]) -> Option<Invocation> {
    let (noun, verb, rest) = match words {
        [noun, verb, rest @ ..] => (noun.as_str(), verb.as_str(), rest),
        _ => return None,
    };
    let password_stdin = rest.iter().any(|word| word == "--password-stdin");
    let rest: Vec<String> = rest
        .iter()
        .filter(|word| *word != "--password-stdin")
        .cloned()
        .collect();
    let mut options = HashMap::new();
    let mut roles = Vec::new();
    let mut permissions = Vec::new();
    let mut pairs = rest.chunks(2);
    for pair in pairs.by_ref() {
        let [name, value] = pair else { return None };
        let name = name.strip_prefix("--")?;
        if !matches!(
            name,
            "tenant"
                | "organization"
                | "email"
                | "first-name"
                | "last-name"
                | "role"
                | "name"
                | "permission"
        ) {
            return None;
        }
        if name == "role" {
            roles.push(value.clone());
        } else if name == "permission" {
            permissions.push(value.clone());
        } else if options.insert(name.to_owned(), value.clone()).is_some() {
            return None;
        }
    }
    let command = match (noun, verb) {
        ("users", "list") => Command::ListUsers,
        ("users", "add") => Command::AddUser(roles, password_stdin),
        ("users", "remove") => Command::RemoveUser,
        ("users", "assign") => Command::AssignUser(roles),
        ("roles", "list") => Command::ListRoles,
        ("roles", "apply") => Command::ApplyRole(permissions),
        ("permissions", "list") => Command::ListPermissions,
        _ => return None,
    };
    if password_stdin && !matches!(command, Command::AddUser(..)) {
        return None;
    }
    let uuid = |name: &str| {
        options
            .get(name)
            .and_then(|value| Uuid::try_parse(value).ok())
    };
    let scope = Scope {
        tenant: uuid("tenant")?,
        organization: uuid("organization")?,
        // The operator at the host, not a person of the company.
        actor: Uuid::nil(),
    };
    let needs: &[&str] = match command {
        Command::AddUser(..) => &["email", "first-name", "last-name"],
        Command::RemoveUser | Command::AssignUser(_) => &["email"],
        Command::ApplyRole(_) => &["name"],
        Command::ListUsers | Command::ListRoles | Command::ListPermissions => &[],
    };
    needs
        .iter()
        .all(|name| options.contains_key(*name))
        .then_some(Invocation {
            command,
            scope,
            options,
        })
}

/// Run one command; the answer or the problem document, and whether it succeeded.
pub(crate) async fn run(access: &Arc<Access>, invocation: Invocation) -> (Value, bool) {
    let scope = invocation.scope;
    let option = |name: &str| invocation.options.get(name).cloned().unwrap_or_default();
    let outcome: Result<Value, Refusal> = async {
        match invocation.command {
            Command::ListUsers => Ok(json!({ "users": access.users(scope).await? })),
            Command::ListRoles => Ok(json!({ "roles": access.roles(scope).await? })),
            Command::AddUser(roles, password_stdin) => {
                let password = if password_stdin {
                    Some(read_password()?)
                } else {
                    None
                };
                access
                    .add_user(
                        scope,
                        NewUser {
                            first_name: Some(option("first-name")),
                            last_name: Some(option("last-name")),
                            email: option("email"),
                            roles,
                            password,
                        },
                    )
                    .await
            }
            Command::ApplyRole(permissions) => {
                let change = RoleChange {
                    name: option("name"),
                    permissions,
                };
                access.apply_role(scope, change).await
            }
            Command::ListPermissions => Ok(access.permissions(false)),
            Command::RemoveUser => {
                let id = access.user_by_email(&option("email")).await?;
                access.remove_user(scope, id).await?;
                Ok(json!({ "removed": id }))
            }
            Command::AssignUser(roles) => {
                let id = access.user_by_email(&option("email")).await?;
                Ok(json!({ "user": access.set_roles(scope, id, &roles, None).await? }))
            }
        }
    }
    .await;
    match outcome {
        Ok(value) => (value, true),
        Err(refusal) => (
            json!({
                "status": refusal.status.as_u16(),
                "title": refusal.title,
                "detail": refusal.detail,
            }),
            false,
        ),
    }
}

/// The first line of standard input, without its line break.
fn read_password() -> Result<String, Refusal> {
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|_| no_password())?;
    let password = line.trim_end_matches(['\r', '\n']).to_owned();
    if password.is_empty() {
        return Err(no_password());
    }
    Ok(password)
}

fn no_password() -> Refusal {
    problem(
        StatusCode::UNPROCESSABLE_ENTITY,
        "Invalid user",
        "--password-stdin needs the password on the first line of standard input.",
    )
}

/// Print the result: JSON on standard output, or the problem on standard error.
pub(crate) fn print(value: &Value, success: bool) -> io::Result<()> {
    use std::io::Write;
    let text = serde_json::to_string(value).map_err(io::Error::other)?;
    if success {
        writeln!(io::stdout().lock(), "{text}")
    } else {
        writeln!(io::stderr().lock(), "{text}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split(' ').map(str::to_owned).collect()
    }

    const SCOPE: &str = "--tenant 00000000-0000-0000-0000-000000000001 --organization 00000000-0000-0000-0000-000000000002";

    #[test]
    fn parses_the_documented_commands() {
        let add = parse(&words(&format!(
            "users add {SCOPE} --email max@example.com --first-name Max --last-name Muster --role purchasing --role sales"
        )))
        .unwrap();
        assert_eq!(
            add.command,
            Command::AddUser(vec!["purchasing".into(), "sales".into()], false)
        );
        let known = parse(&words(&format!(
            "users add {SCOPE} --password-stdin --email demo@example.com --first-name Demo --last-name User"
        )))
        .unwrap();
        assert_eq!(known.command, Command::AddUser(Vec::new(), true));
        let apply = parse(&words(&format!(
            "roles apply {SCOPE} --name Reader --permission sales.quotation.read --permission sales.order.read"
        )))
        .unwrap();
        assert_eq!(
            apply.command,
            Command::ApplyRole(vec![
                "sales.quotation.read".into(),
                "sales.order.read".into()
            ])
        );
        assert_eq!(
            parse(&words(&format!("permissions list {SCOPE}")))
                .unwrap()
                .command,
            Command::ListPermissions
        );
        assert_eq!(add.scope.tenant, Uuid::from_u128(1));
        assert_eq!(add.scope.organization, Uuid::from_u128(2));
        assert!(add.scope.actor.is_nil());
        assert_eq!(
            parse(&words(&format!("users list {SCOPE}")))
                .unwrap()
                .command,
            Command::ListUsers
        );
        assert_eq!(
            parse(&words(&format!("roles list {SCOPE}")))
                .unwrap()
                .command,
            Command::ListRoles
        );
        assert_eq!(
            parse(&words(&format!(
                "users remove {SCOPE} --email max@example.com"
            )))
            .unwrap()
            .command,
            Command::RemoveUser
        );
        assert_eq!(
            parse(&words(&format!(
                "users assign {SCOPE} --email max@example.com --role sales"
            )))
            .unwrap()
            .command,
            Command::AssignUser(vec!["sales".into()])
        );
    }

    #[test]
    fn rejects_incomplete_or_unknown_input() {
        for text in [
            "users list".to_owned(),
            format!("users add {SCOPE} --email max@example.com"),
            format!("users remove {SCOPE}"),
            format!("users assign {SCOPE} --role sales"),
            format!("users assign {SCOPE} --password-stdin --email max@example.com"),
            format!("users list {SCOPE} --password secret"),
            format!("users list {SCOPE} --tenant"),
            format!("roles add {SCOPE}"),
            format!("roles apply {SCOPE}"),
            format!("users list {SCOPE} --password-stdin"),
            format!("users list {SCOPE} --email a@b.de --email c@d.de"),
            "users list --tenant x --organization y".to_owned(),
        ] {
            assert!(parse(&words(&text)).is_none(), "{text}");
        }
    }
}
