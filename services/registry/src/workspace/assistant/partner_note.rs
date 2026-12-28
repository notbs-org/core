//! "Remind me in two weeks to ask Atlas about the offer": a note on a customer or supplier,
//! with the day to come back to it. The person confirms it like everything else.
use super::{
    actions::{Kind, Prepared, pick, unresolved},
    process::{Run, de_date},
    tools::InvalidArguments,
};
use crate::workspace::{
    owner::Owner,
    partner_notes::{reminder, words},
};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Said {
    partner: String,
    text: String,
    remind_on: Option<String>,
}

pub(super) fn validate(arguments: &Map<String, Value>) -> Result<Said, InvalidArguments> {
    const KEYS: [&str; 3] = ["partner", "text", "remind_on"];
    if arguments.keys().any(|key| !KEYS.contains(&key.as_str())) {
        return Err(InvalidArguments);
    }
    let text = |key: &str| arguments.get(key).and_then(Value::as_str);
    Ok(Said {
        partner: text("partner")
            .map(|name| name.trim().to_owned())
            .filter(|name| (1..=120).contains(&name.chars().count()))
            .ok_or(InvalidArguments)?,
        text: text("text").and_then(words).ok_or(InvalidArguments)?,
        remind_on: match arguments.get("remind_on") {
            None | Some(Value::Null) => None,
            Some(Value::String(day)) => {
                Some(reminder(day, OffsetDateTime::now_utc()).ok_or(InvalidArguments)?)
            }
            Some(_) => return Err(InvalidArguments),
        },
    })
}

pub(super) async fn prepare(run: &mut Run<'_>, said: Said) -> Result<(), StatusCode> {
    let query: String = form_urlencoded::byte_serialize(said.partner.as_bytes()).collect();
    let path = format!("/v1/partners?query={query}&limit=10");
    let page = (run.owners)
        .get(Owner::MasterData, &path, run.scope, run.bearer)
        .await?
        .unwrap_or_default();
    let matches = page["items"].as_array().cloned().unwrap_or_default();
    let Some(found) = pick(&matches, &said.partner, "code") else {
        unresolved(run, &matches, &said.partner, "partner");
        return Ok(());
    };
    let (Some(id), Some(name)) = (found["id"].as_str(), found["name"].as_str()) else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let text = &said.text;
    match &said.remind_on {
        Some(day) => run.say(
            format!("Note on {name}, reminder on {day}: {text}"),
            format!("Notiz zu {name}, Wiedervorlage am {}: {text}", de_date(day)),
        ),
        None => run.say(
            format!("Note on {name}: {text}"),
            format!("Notiz zu {name}: {text}"),
        ),
    }
    run.prepared = Some(Prepared {
        kind: Kind::PartnerNote,
        path: format!("/v1/workspace/partners/{id}/notes"),
        body: json!({"id": Uuid::new_v4(), "text": text, "remind_on": said.remind_on}),
        summary: String::new(),
        details: json!({
            "partner": {"id": id, "name": name, "code": found["code"]}, "text": text, "remind_on": said.remind_on}),
    });
    Ok(())
}
