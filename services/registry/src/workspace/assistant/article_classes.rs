//! New article classes with the attributes they need, confirmed as one. Master Data says which
//! attributes the company already has; the missing ones come with the class.
use super::{
    Kind, Prepared,
    process::{Run, text},
    tools::InvalidArguments,
};
use crate::workspace::owner::Owner;
use axum::http::{Method, StatusCode};
use serde_json::{Map, Value, json};

const PATH: &str = "/v1/classification/classes";
/// As many as Master Data takes at once, and as many as one class or choice holds.
const MAX_CLASSES: usize = 8;
const MAX_ATTRIBUTES: usize = 16;

pub(super) fn properties() -> Value {
    let name =
        |of: &str| json!({"type": "string", "minLength": 1, "maxLength": 120, "description": of});
    json!({"classes": {
        "type": "array", "minItems": 1, "maxItems": MAX_CLASSES,
        "items": {
            "type": "object",
            "properties": {
                "name": name("What the articles have in common, such as Antriebsmotor"),
                "attributes": {
                    "type": "array", "minItems": 1, "maxItems": MAX_ATTRIBUTES,
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": name("Such as Nennspannung"),
                            "type": {
                                "type": "string",
                                "enum": ["text", "whole_number", "number", "yes_no", "choice"],
                                "description": "number needs unit, choice needs choices",
                            },
                            "unit": {
                                "type": "string", "minLength": 1, "maxLength": 40,
                                "description": "Of a number: MM, M, KG, V, KW, L, MIN, H, PCT or a unit of the company",
                            },
                            "choices": {
                                "type": "array", "minItems": 1, "maxItems": MAX_ATTRIBUTES,
                                "items": name("One value to choose"),
                            },
                            "required": {
                                "type": "boolean",
                                "description": "Every article of the class needs a value",
                            },
                        },
                        "required": ["name", "type"],
                        "additionalProperties": false,
                    },
                },
            },
            "required": ["name", "attributes"],
            "additionalProperties": false,
        },
    }})
}

fn list<'a>(from: &'a Value, most: usize) -> Result<&'a Vec<Value>, InvalidArguments> {
    from.as_array()
        .filter(|items| (1..=most).contains(&items.len()))
        .ok_or(InvalidArguments)
}

fn name(from: &Value) -> Result<&str, InvalidArguments> {
    from.as_str()
        .map(str::trim)
        .filter(|name| {
            (1..=120).contains(&name.chars().count()) && !name.chars().any(char::is_control)
        })
        .ok_or(InvalidArguments)
}

/// The request to Master Data for what a model names.
pub(super) fn validate(arguments: &Map<String, Value>) -> Result<Value, InvalidArguments> {
    let classes = arguments.get("classes").ok_or(InvalidArguments)?;
    let classes = list(classes, MAX_CLASSES)?
        .iter()
        .map(|class| {
            let attributes = list(&class["attributes"], MAX_ATTRIBUTES)?
                .iter()
                .map(|attribute| {
                    let constraint = match attribute["type"].as_str() {
                        Some("text") => json!({"type": "text"}),
                        Some("whole_number") => json!({"type": "integer"}),
                        Some("yes_no") => json!({"type": "boolean"}),
                        Some("number") => {
                            json!({"type": "decimal", "unit": name(&attribute["unit"])?})
                        }
                        Some("choice") => {
                            let choices = list(&attribute["choices"], MAX_ATTRIBUTES)?;
                            let choices: Vec<&str> =
                                choices.iter().map(name).collect::<Result<_, _>>()?;
                            json!({"type": "enum", "allowed_values": choices})
                        }
                        _ => return Err(InvalidArguments),
                    };
                    Ok(json!({
                        "name": name(&attribute["name"])?,
                        "constraint": constraint,
                        "required": attribute["required"].as_bool().unwrap_or(false),
                    }))
                })
                .collect::<Result<Vec<_>, InvalidArguments>>()?;
            Ok(json!({"name": name(&class["name"])?, "attributes": attributes}))
        })
        .collect::<Result<Vec<_>, InvalidArguments>>()?;
    Ok(json!({"classes": classes}))
}

/// What a value looks like, in both languages.
fn kind(constraint: &Value) -> (String, String) {
    let same = |said: &str| (said.to_owned(), said.to_owned());
    match constraint["type"].as_str() {
        Some("integer") => ("whole number".into(), "ganze Zahl".into()),
        Some("boolean") => ("yes or no".into(), "Ja oder Nein".into()),
        Some("decimal") => same(text(&constraint["unit"]).unwrap_or_default()),
        Some("enum" | "multi_select") => {
            let key = ["allowed_values", "allowed_ids"];
            let values = key.iter().filter_map(|key| constraint[key].as_array());
            let values: Vec<&str> = values.flatten().filter_map(text).collect();
            same(&values.join(" / "))
        }
        _ => same("Text"),
    }
}

pub(super) async fn prepare(run: &mut Run<'_>, mut request: Value) -> Result<(), StatusCode> {
    let path = format!("{PATH}:check");
    let checked = run
        .owners
        .send(
            Owner::MasterData,
            Method::POST,
            &path,
            &request,
            run.scope,
            run.bearer,
        )
        .await?;
    match checked.status {
        StatusCode::OK => {}
        StatusCode::UNPROCESSABLE_ENTITY => {
            let detail = text(&checked.body["detail"]).unwrap_or_default();
            run.say(
                format!("Not prepared: {detail}."),
                format!("Nicht vorbereitet: {detail}."),
            );
            return Ok(());
        }
        status @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => return Err(status),
        _ => return Err(StatusCode::SERVICE_UNAVAILABLE),
    }
    let classes = checked.body["classes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut hindered = false;
    for class in &classes {
        let called = text(&class["name"]).unwrap_or_default();
        match class["status"].as_str() {
            Some("known") => run.say(
                format!("The class \"{called}\" is already there."),
                format!("Die Klasse „{called}“ gibt es schon."),
            ),
            Some("differs") => {
                hindered = true;
                run.say(
                    format!("There already is a class \"{called}\" with other attributes; use it or choose another name."),
                    format!("Eine Klasse „{called}“ gibt es schon, mit anderen Attributen; nimm sie oder wähl einen anderen Namen."),
                );
            }
            _ => {}
        }
        for attribute in class["attributes"].as_array().into_iter().flatten() {
            let called = text(&attribute["name"]).unwrap_or_default();
            let (english, german) = kind(&attribute["constraint"]);
            match attribute["status"].as_str() {
                Some("differs") => {
                    hindered = true;
                    run.say(
                        format!("The attribute \"{called}\" is already there as: {english}. Use it like that or choose another name."),
                        format!("Das Attribut „{called}“ gibt es schon als: {german}. Nimm es so oder wähl einen anderen Namen."),
                    );
                }
                Some("unknown_unit") => {
                    hindered = true;
                    run.say(
                        format!("The unit {english} of \"{called}\" is not among the company's units; create it in the master data first or choose another."),
                        format!("Die Einheit {german} von „{called}“ gibt es in der Firma nicht; leg sie erst in den Stammdaten an oder nimm eine andere."),
                    );
                }
                _ => {}
            }
        }
    }
    let new: Vec<&Value> = classes.iter().filter(|c| c["status"] == "new").collect();
    if hindered || new.is_empty() {
        return Ok(());
    }
    if let Some(wanted) = request["classes"].as_array_mut() {
        let mut statuses = classes.iter().map(|class| class["status"] == "new");
        wanted.retain(|_| statuses.next().unwrap_or(true));
    }
    let mut english = Vec::new();
    let mut german = Vec::new();
    let mut created: Vec<&str> = Vec::new();
    for class in &new {
        let mut said = (Vec::new(), Vec::new());
        for attribute in class["attributes"].as_array().into_iter().flatten() {
            let called = text(&attribute["name"]).unwrap_or_default();
            let (en, de) = kind(&attribute["constraint"]);
            said.0.push(format!("{called} ({en})"));
            said.1.push(format!("{called} ({de})"));
            if attribute["status"] == "new" && !created.contains(&called) {
                created.push(called);
            }
        }
        let called = text(&class["name"]).unwrap_or_default();
        english.push(format!("{called} with {}", said.0.join(", ")));
        german.push(format!("{called} mit {}", said.1.join(", ")));
    }
    let (one, eine) = if new.len() == 1 {
        ("article class", "Artikelklasse")
    } else {
        ("article classes", "Artikelklassen")
    };
    run.say(
        format!("Create the {one} {}.", english.join("; ")),
        format!("{eine} anlegen: {}.", german.join("; ")),
    );
    if !created.is_empty() {
        let list = created.join(", ");
        run.say(
            format!("New attributes: {list}. An attribute cannot be changed later."),
            format!("Neue Attribute: {list}. Ein Attribut lässt sich später nicht mehr ändern."),
        );
    }
    let details = json!({"classes": new});
    run.prepared = Some(Prepared {
        kind: Kind::ArticleClasses,
        path: PATH.to_owned(),
        body: request,
        summary: String::new(),
        details,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_needs_its_unit_and_a_choice_its_values() {
        let one = |attribute: Value| {
            let arguments = json!({"classes": [{"name": " Wartung ", "attributes": [attribute]}]});
            validate(arguments.as_object().unwrap())
        };
        assert_eq!(
            one(json!({"name": "Dauer", "type": "number", "unit": "H", "required": true})),
            Ok(json!({"classes": [{"name": "Wartung", "attributes": [
                {"name": "Dauer", "constraint": {"type": "decimal", "unit": "H"},
                 "required": true}]}]}))
        );
        for attribute in [
            json!({"name": "Dauer", "type": "number"}),
            json!({"name": "Ort", "type": "choice"}),
            json!({"name": "Ort", "type": "colour"}),
            json!({"type": "text"}),
        ] {
            assert!(one(attribute).is_err());
        }
    }
}
