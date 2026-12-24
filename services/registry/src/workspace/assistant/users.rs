//! Deterministic account changes. Only the access API looks up or changes accounts.
use super::{
    Answer, Kind, Outcome, Prepared, Step,
    process::{Language, Run},
};
use crate::{
    access::{ReviewedRoles, UserView, model},
    workspace::{Grants, Workspace, owner::Delivered},
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderValue, Method, Request, StatusCode, header},
};
use nabs_identity::{ORGANIZATION_HEADER, Scope, TENANT_HEADER};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use tower::ServiceExt;

const USERS: &str = "/v1/admin/users";
const ROLES: &str = "/v1/admin/roles";
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

// Use the very same routes, including authorization and the last-admin check,
// without a second network listener or a service credential.
pub(in crate::workspace) async fn request(
    workspace: &Workspace,
    scope: Scope,
    bearer: &HeaderValue,
    path: &str,
    change: Option<&Prepared>,
) -> Result<Delivered, StatusCode> {
    let router = workspace.access.clone().ok_or(UNAVAILABLE)?;
    ask(router, scope, bearer, path, change).await
}

/// The same for any of Registry's own routes.
pub(in crate::workspace) async fn ask(
    router: Router,
    scope: Scope,
    bearer: &HeaderValue,
    path: &str,
    change: Option<&Prepared>,
) -> Result<Delivered, StatusCode> {
    let mut request = Request::builder()
        .uri(path)
        .header(header::AUTHORIZATION, bearer)
        .header(TENANT_HEADER, scope.tenant.to_string())
        .header(ORGANIZATION_HEADER, scope.organization.to_string());
    let body = if let Some(command) = change {
        if command.kind == Kind::SetUserRoles {
            let before = serde_json::from_value(command.details["previous_roles"].clone())
                .map_err(|_| UNAVAILABLE)?;
            request = request.extension(ReviewedRoles(before));
        }
        request = request
            .method(command.kind.method())
            .header(header::CONTENT_TYPE, "application/json");
        Body::from(command.body.to_string())
    } else {
        request = request.method(Method::GET);
        Body::empty()
    };
    let response = router
        .oneshot(request.body(body).map_err(|_| UNAVAILABLE)?)
        .await
        .unwrap_or_else(|never| match never {});
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .map_err(|_| UNAVAILABLE)?;
    Ok(Delivered {
        status,
        body: serde_json::from_slice(&bytes).map_err(|_| UNAVAILABLE)?,
    })
}

#[derive(PartialEq)]
enum Action {
    Add,
    Grant,
    Replace,
}

pub(in crate::workspace) struct Change<'a> {
    action: Action,
    person: &'a str,
    roles: &'a str,
    language: Language,
}

pub(in crate::workspace) fn recognize(text: &str) -> Option<Change<'_>> {
    let text = text.trim_end_matches(['.', '?']);
    for (prefix, separator, action, language) in [
        ("add ", " as ", Action::Add, Language::English),
        ("grant ", " to ", Action::Grant, Language::English),
        ("set roles for ", " to ", Action::Replace, Language::English),
        (
            "change roles for ",
            " to ",
            Action::Replace,
            Language::English,
        ),
        ("füge ", " als ", Action::Add, Language::German),
        ("gib ", " die rolle ", Action::Grant, Language::German),
        (
            "ändere die rollen von ",
            " auf ",
            Action::Replace,
            Language::German,
        ),
    ] {
        let Some(rest) = text
            .get(prefix.len()..)
            .filter(|_| text[..prefix.len()].to_lowercase() == prefix)
        else {
            continue;
        };
        let rest = rest.strip_suffix(" hinzu").unwrap_or(rest);
        let Some((at, _)) = rest.match_indices(' ').find(|(i, _)| {
            rest[*i..]
                .get(..separator.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(separator))
        }) else {
            continue;
        };
        let (left, right) = (rest[..at].trim(), rest[at + separator.len()..].trim());
        let (person, roles) = if prefix == "grant " {
            (right, left)
        } else {
            (left, right)
        };
        return Some(Change {
            action,
            person,
            roles,
            language,
        });
    }
    None
}

#[derive(Deserialize)]
struct Role {
    id: String,
    name: String,
}

fn resolve(input: &str, roles: &[Role]) -> Option<BTreeSet<String>> {
    let lower = input
        .to_lowercase()
        .replace(" and ", ",")
        .replace(" und ", ",");
    lower
        .split(',')
        .map(|word| {
            let word = word
                .trim()
                .trim_start_matches("a ")
                .trim_start_matches("the role ");
            let alias = match word {
                "buyer" | "einkäufer" | "einkauf" => "purchasing",
                "lager" => "warehouse",
                "vertrieb" => "sales",
                "admin" => "administrator",
                _ => word,
            };
            let mut matches = roles.iter().filter(|r| {
                !word.is_empty() && (r.id == alias || r.id == word || r.name.to_lowercase() == word)
            });
            let role = matches.next()?;
            matches.next().is_none().then(|| role.id.clone())
        })
        .collect()
}

fn prepare_change(
    change: Change<'_>,
    roles: &[Role],
    users: &[UserView],
) -> Result<Prepared, (&'static str, &'static str)> {
    let mut selected = resolve(change.roles, roles).ok_or((
        "Which roles do you mean? Use their exact names.",
        "Welche Rollen meinst du? Bitte nenne die genauen Namen.",
    ))?;
    let (kind, path, person, mut body, previous) = if change.action == Action::Add {
        // "First Last (mail)" or just the mail address: names are optional.
        let person = change.person.trim();
        let (name, email) = match person.strip_suffix(')').and_then(|s| s.rsplit_once('(')) {
            Some((name, email)) => (name.trim(), model::email(email)),
            None => ("", model::email(person)),
        };
        let email = email.ok_or((
            "What is the person’s email address? Add it in parentheses after their name.",
            "Wie lautet die E-Mail-Adresse? Ergänze sie in Klammern nach dem Namen.",
        ))?;
        let (first, last) = match name.split_once(' ') {
            _ if name.is_empty() => (None, None),
            Some((first, last)) => (model::person_name(first), model::person_name(last)),
            None => (model::person_name(name), None),
        };
        if users.iter().any(|u| {
            u.email
                .as_ref()
                .is_some_and(|e| e.eq_ignore_ascii_case(&email))
                || u.username.eq_ignore_ascii_case(&email)
        }) {
            return Err((
                "This account already exists. Which roles should it have?",
                "Dieses Konto existiert bereits. Welche Rollen soll es haben?",
            ));
        }
        (
            Kind::AddUser,
            USERS.to_owned(),
            if name.is_empty() {
                email.clone()
            } else {
                format!("{name} ({email})")
            },
            json!({"first_name":first,"last_name":last,"email":email}),
            BTreeSet::new(),
        )
    } else {
        let wanted = change.person.to_lowercase();
        let mut matches = users.iter().filter(|u| {
            !wanted.is_empty()
                && (u.username.to_lowercase() == wanted
                    || u.email.as_ref().is_some_and(|e| e.to_lowercase() == wanted)
                    || format!(
                        "{} {}",
                        u.first_name.as_deref().unwrap_or_default(),
                        u.last_name.as_deref().unwrap_or_default()
                    )
                    .trim()
                    .to_lowercase()
                        == wanted)
        });
        let clarify = (
            "Which account do you mean? Please use its email address.",
            "Welches Konto meinst du? Bitte nenne die E-Mail-Adresse.",
        );
        let user = matches.next().ok_or(clarify)?;
        if matches.next().is_some() {
            return Err(clarify);
        }
        if change.action == Action::Grant {
            selected.extend(user.roles.iter().cloned());
        }
        if selected == user.roles {
            return Err((
                "These roles are already assigned.",
                "Diese Rollen sind bereits zugewiesen.",
            ));
        }
        (
            Kind::SetUserRoles,
            format!("{USERS}/{}/roles", user.id),
            user.email.clone().unwrap_or_else(|| user.username.clone()),
            json!({}),
            user.roles.clone(),
        )
    };
    body["roles"] = json!(selected);
    let names = selected
        .iter()
        .map(|id| {
            roles
                .iter()
                .find(|r| r.id == *id)
                .map_or(id.as_str(), |r| r.name.as_str())
        })
        .collect::<Vec<_>>()
        .join(", ");
    let summary = match (kind, change.language) {
        (Kind::AddUser, Language::English) => format!("Add {person} with these roles: {names}."),
        (Kind::AddUser, Language::German) => {
            format!("{person} mit diesen Rollen anlegen: {names}.")
        }
        (_, Language::English) => {
            format!("Set the complete list of roles for {person} to: {names}.")
        }
        (_, Language::German) => format!("Alle Rollen für {person} festlegen auf: {names}."),
    };
    Ok(Prepared {
        kind,
        path,
        summary,
        body,
        details: json!({"previous_roles":previous,"person":person,"roles":selected}),
    })
}

pub(in crate::workspace) async fn prepare(
    change: Change<'_>,
    workspace: &Workspace,
    grants: &Grants,
    bearer: &HeaderValue,
) -> Result<Answer, StatusCode> {
    let mut run = Run::new(
        &workspace.owners,
        &grants.catalog,
        &grants.denied,
        grants.scope,
        bearer,
        change.language,
    );
    let mut read = async |path, key| {
        let mut response = request(workspace, grants.scope, bearer, path, None).await?;
        if !response.status.is_success() {
            return Err(response.status);
        }
        run.steps.push(Step {
            step: run.steps.len() as u8 + 1,
            tool: format!("read_{key}"),
            arguments: json!({}),
            evidence: path.to_owned(),
            outcome: Outcome::Found,
            data: Value::Null,
            data_truncated: false,
            sources: vec![],
        });
        Ok(response.body[key].take())
    };
    let roles: Vec<Role> =
        serde_json::from_value(read(ROLES, "roles").await?).map_err(|_| UNAVAILABLE)?;
    let users: Vec<UserView> =
        serde_json::from_value(read(USERS, "users").await?).map_err(|_| UNAVAILABLE)?;
    match prepare_change(change, &roles, &users) {
        Ok(prepared) => {
            run.sentences.push(prepared.summary.clone());
            run.prepared = Some(prepared);
        }
        Err((en, de)) => run.say(en.into(), de.into()),
    }
    Ok(run.finish())
}
