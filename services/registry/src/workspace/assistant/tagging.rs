//! Tags on many records at once, as a proposal a person confirms: "Tagge die Servoantriebe mit
//! #Antrieb", "Tagge SM-48 und SM-60 mit #Antrieb", "Tag suppliers Muster with #A-supplier".
//!
//! The records are found with the owner's own search (a plural finds the singular), the tag is
//! checked against the company's vocabulary, and the proposal is Master Data's `:tag` command
//! for exactly the records found. Nothing is written until the person confirms.
use super::{
    actions::{Command, Kind, Prepared},
    process::{Language, Run, text},
    register::Role,
    tools::{Outcome, Tool},
};
use crate::workspace::owner::Owner;
use axum::http::StatusCode;
use serde_json::{Value, json};

/// Records one proposal tags; Master Data takes 100, the search finds fewer.
const MAX_RECORDS: usize = 20;
const MAX_CODES: usize = 20;

/// Which records a tagging request names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Subject {
    /// Exact SKUs or partner codes.
    Codes(Vec<String>),
    /// Words to search for: "Servoantriebe".
    Search(String),
}

const FORMS: &[(&str, &[&str], Language)] = &[
    ("tagge ", &[" mit ", " als "], Language::German),
    ("markiere ", &[" mit ", " als "], Language::German),
    ("tag ", &[" with ", " as "], Language::English),
];

const PARTNER_WORDS: &[(&str, Role)] = &[
    ("kunden ", Role::Customer),
    ("kunde ", Role::Customer),
    ("customers ", Role::Customer),
    ("customer ", Role::Customer),
    ("lieferanten ", Role::Supplier),
    ("lieferant ", Role::Supplier),
    ("suppliers ", Role::Supplier),
    ("supplier ", Role::Supplier),
];

const FILLERS: &[&str] = &["die ", "den ", "das ", "alle ", "the ", "all "];

fn code_like(word: &str) -> bool {
    (2..=32).contains(&word.len())
        && word.bytes().any(|b| b.is_ascii_digit())
        && word
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
}

/// "Tagge die Servoantriebe mit #Antrieb": (role for partners, subject, tag).
pub(super) fn recognize(original: &str, lower: &str) -> Option<(Command, Language)> {
    let (prefix, markers, language) = FORMS
        .iter()
        .find(|(prefix, _, _)| lower.starts_with(prefix))?;
    let (at, marker) = markers
        .iter()
        .filter_map(|marker| lower.rfind(marker).map(|at| (at, *marker)))
        .max_by_key(|(at, _)| *at)?;
    let tag = original
        .get(at + marker.len()..)?
        .trim()
        .trim_end_matches(['.', '!']);
    let tag = nabs_tag(tag)?;
    let mut subject = original.get(prefix.len()..at)?.trim();
    let mut role = None;
    for _ in 0..2 {
        let lowered = subject.to_lowercase();
        if let Some(filler) = FILLERS.iter().find(|filler| lowered.starts_with(*filler)) {
            subject = subject[filler.len()..].trim_start();
        }
        let lowered = subject.to_lowercase();
        if role.is_none()
            && let Some((word, found)) = PARTNER_WORDS
                .iter()
                .find(|(word, _)| lowered.starts_with(word))
        {
            role = Some(*found);
            subject = subject[word.len()..].trim_start();
        }
    }
    if subject.is_empty() || subject.chars().count() > 120 || subject.chars().any(char::is_control)
    {
        return None;
    }
    let words: Vec<&str> = subject
        .split([',', ' '])
        .map(str::trim)
        .filter(|word| !word.is_empty() && !matches!(*word, "und" | "and" | "&"))
        .collect();
    let subject = if words.iter().all(|word| code_like(word)) && words.len() <= MAX_CODES {
        Subject::Codes(words.iter().map(|word| (*word).to_owned()).collect())
    } else {
        Subject::Search(subject.to_owned())
    };
    Some((Command::Tagging { role, subject, tag }, *language))
}

/// A tag as owners keep it: without the leading #, 1 to 40 characters, no comma.
pub(super) fn nabs_tag(text: &str) -> Option<String> {
    let tag = text.trim().trim_start_matches('#').trim();
    let tag = tag.split_whitespace().collect::<Vec<_>>().join(" ");
    ((1..=40).contains(&tag.chars().count())
        && !tag.contains(['#', ','])
        && !tag.chars().any(char::is_control))
    .then_some(tag)
}

/// The company's list of tags; none when it cannot be read.
pub(super) async fn vocabulary(run: &Run<'_>) -> Option<Vec<String>> {
    let list = run
        .owners
        .get(Owner::MasterData, "/v1/tags", run.scope, run.bearer)
        .await
        .ok()
        .flatten()?;
    let items = list["items"].as_array().into_iter().flatten();
    Some(
        items
            .filter_map(|item| text(&item["name"]).map(str::to_owned))
            .collect(),
    )
}

/// The tag as the company's list spells it.
pub(super) fn known<'a>(vocabulary: &'a [String], tag: &str) -> Option<&'a String> {
    vocabulary
        .iter()
        .find(|name| name.to_lowercase() == tag.to_lowercase())
}

/// (id, code, name) of each found record.
async fn found(
    run: &mut Run<'_>,
    role: Option<Role>,
    subject: &Subject,
) -> Result<(Vec<(String, String, String)>, bool), StatusCode> {
    let code_key = if role.is_some() { "code" } else { "sku" };
    let mut rows = Vec::new();
    let mut truncated = false;
    let reads: Vec<(Tool, Value)> = match (subject, role) {
        (Subject::Codes(codes), None) => codes
            .iter()
            .map(|code| (Tool::ArticleBySku, json!({"sku": code})))
            .collect(),
        (Subject::Codes(codes), Some(role)) => codes
            .iter()
            .map(|code| {
                (
                    Tool::PartnerSearch,
                    json!({"role": role.as_str(), "query": code}),
                )
            })
            .collect(),
        (Subject::Search(words), None) => vec![(Tool::ArticleSearch, json!({"query": words}))],
        (Subject::Search(words), Some(role)) => vec![(
            Tool::PartnerSearch,
            json!({"role": role.as_str(), "query": words}),
        )],
    };
    for (tool, arguments) in reads {
        let wanted = arguments["sku"].as_str().map(str::to_owned).or_else(|| {
            matches!(subject, Subject::Codes(_))
                .then(|| arguments["query"].as_str().map(str::to_owned))
                .flatten()
        });
        let (outcome, data) = run.read(tool, arguments).await?;
        match outcome {
            Outcome::Found => {}
            Outcome::Forbidden => {
                run.refused(if role.is_some() {
                    ("these partners", "Diese Partner")
                } else {
                    ("these articles", "Diese Artikel")
                });
                return Ok((Vec::new(), false));
            }
            _ => continue,
        }
        let matches: Vec<&Value> = match data["matches"].as_array() {
            Some(matches) => matches.iter().collect(),
            None => vec![&data],
        };
        truncated |= data["truncated"].as_bool() == Some(true);
        for row in matches {
            let id = text(&row["id"])
                .or_else(|| text(&row["article_id"]))
                .or_else(|| text(&row["partner_id"]));
            let (Some(id), Some(code), Some(name)) = (id, text(&row[code_key]), text(&row["name"]))
            else {
                continue;
            };
            // An exact code names one record, not everything that starts like it.
            if wanted
                .as_deref()
                .is_some_and(|wanted| !code.eq_ignore_ascii_case(wanted))
            {
                continue;
            }
            if !rows.iter().any(|(known, _, _)| known == id) && rows.len() < MAX_RECORDS {
                rows.push((id.to_owned(), code.to_owned(), name.to_owned()));
            }
        }
    }
    Ok((rows, truncated))
}

pub(super) async fn prepare(
    run: &mut Run<'_>,
    role: Option<Role>,
    subject: Subject,
    tag: String,
) -> Result<(), StatusCode> {
    let (rows, truncated) = found(run, role, &subject).await?;
    let said = match &subject {
        Subject::Codes(codes) => codes.join(", "),
        Subject::Search(words) => words.clone(),
    };
    if rows.is_empty() {
        run.say(
            format!("I found nothing for \"{said}\" to tag."),
            format!("Zu „{said}“ habe ich nichts zum Taggen gefunden."),
        );
        return Ok(());
    }
    let vocabulary = vocabulary(run).await;
    let known = vocabulary
        .as_ref()
        .and_then(|vocabulary| known(vocabulary, &tag))
        .cloned();
    let tag = known.clone().unwrap_or(tag);
    let list = rows
        .iter()
        .map(|(_, code, name)| format!("{code} ({name})"))
        .collect::<Vec<_>>()
        .join(", ");
    let count = rows.len();
    run.say(
        format!("Tag {count} with \"{tag}\": {list}."),
        format!("{count} mit „{tag}“ taggen: {list}."),
    );
    if vocabulary.is_some() && known.is_none() {
        run.say(
            format!("\"{tag}\" is a new tag; it is not in the company's list yet."),
            format!("„{tag}“ ist ein neuer Tag; in der Liste der Firma steht er noch nicht."),
        );
    }
    if truncated {
        run.say(
            "The search found more; check the list and tag the rest in the list page.".to_owned(),
            "Die Suche hat mehr gefunden; prüf die Liste und tagge den Rest in der Liste."
                .to_owned(),
        );
    }
    let (path, resource) = match role {
        Some(_) => ("/v1/partners:tag", "partner"),
        None => ("/v1/articles:tag", "article"),
    };
    let ids: Vec<&String> = rows.iter().map(|(id, _, _)| id).collect();
    run.prepared = Some(Prepared {
        kind: Kind::RecordTagging,
        path: path.to_owned(),
        body: json!({"ids": ids, "add": [tag]}),
        summary: String::new(),
        details: json!({
            "tag": tag,
            "new_tag": vocabulary.is_some() && known.is_none(),
            "resource": resource,
            "records": rows
                .iter()
                .map(|(id, code, name)| json!({"id": id, "code": code, "name": name}))
                .collect::<Vec<_>>(),
        }),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recognized(text: &str) -> Option<Command> {
        recognize(text, &text.to_lowercase()).map(|(command, _)| command)
    }

    #[test]
    fn recognizes_what_to_tag_and_with_which_tag() {
        assert_eq!(
            recognized("Tagge die Servoantriebe mit #Antrieb"),
            Some(Command::Tagging {
                role: None,
                subject: Subject::Search("Servoantriebe".into()),
                tag: "Antrieb".into(),
            })
        );
        assert_eq!(
            recognized("Tagge SM-48 und SM-60 mit #Antrieb"),
            Some(Command::Tagging {
                role: None,
                subject: Subject::Codes(vec!["SM-48".into(), "SM-60".into()]),
                tag: "Antrieb".into(),
            })
        );
        assert_eq!(
            recognized("tag suppliers Muster with A supplier"),
            Some(Command::Tagging {
                role: Some(Role::Supplier),
                subject: Subject::Search("Muster".into()),
                tag: "A supplier".into(),
            })
        );
        assert_eq!(
            recognized("Tagge alle Kunden Muster als #Stammkunde."),
            Some(Command::Tagging {
                role: Some(Role::Customer),
                subject: Subject::Search("Muster".into()),
                tag: "Stammkunde".into(),
            })
        );
        assert_eq!(recognized("Tagge mit #Antrieb"), None);
        assert_eq!(recognized("Tagge SM-48 mit #a,b"), None);
    }
}
