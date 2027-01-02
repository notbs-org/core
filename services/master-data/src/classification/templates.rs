//! Ready-made article classes to start from, such as a power supply or a screw. Each is one file in
//! `templates/`; nothing here knows a class. `templates/README.md` explains how to add one. A company
//! creates what it picked with `POST /v1/classification/classes`, and from then on it is its own.
use super::localization::Locale;
use axum::{
    Json,
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::LazyLock};

const FIELDS: &str = include_str!("../../templates/fields.json");
const ATTRIBUTES: &str = include_str!("../../templates/attributes.json");
/// A new file gets its line here.
const FILES: [(&str, &str); 38] = [
    (
        "actuator-drive",
        include_str!("../../templates/actuator-drive.json"),
    ),
    ("blower", include_str!("../../templates/blower.json")),
    ("cable", include_str!("../../templates/cable.json")),
    (
        "circuit-breaker",
        include_str!("../../templates/circuit-breaker.json"),
    ),
    ("connector", include_str!("../../templates/connector.json")),
    ("contactor", include_str!("../../templates/contactor.json")),
    (
        "control-device",
        include_str!("../../templates/control-device.json"),
    ),
    (
        "electric-motor",
        include_str!("../../templates/electric-motor.json"),
    ),
    (
        "fibre-laser",
        include_str!("../../templates/fibre-laser.json"),
    ),
    (
        "fieldbus-coupler",
        include_str!("../../templates/fieldbus-coupler.json"),
    ),
    ("filter", include_str!("../../templates/filter.json")),
    (
        "frequency-converter",
        include_str!("../../templates/frequency-converter.json"),
    ),
    ("gearbox", include_str!("../../templates/gearbox.json")),
    (
        "guided-relay",
        include_str!("../../templates/guided-relay.json"),
    ),
    (
        "industrial-camera",
        include_str!("../../templates/industrial-camera.json"),
    ),
    (
        "industrial-pc",
        include_str!("../../templates/industrial-pc.json"),
    ),
    (
        "industrial-switch",
        include_str!("../../templates/industrial-switch.json"),
    ),
    ("io-module", include_str!("../../templates/io-module.json")),
    (
        "linear-guide",
        include_str!("../../templates/linear-guide.json"),
    ),
    ("load-cell", include_str!("../../templates/load-cell.json")),
    (
        "motor-protection-switch",
        include_str!("../../templates/motor-protection-switch.json"),
    ),
    (
        "nut-washer",
        include_str!("../../templates/nut-washer.json"),
    ),
    ("o-ring", include_str!("../../templates/o-ring.json")),
    (
        "pneumatic-cylinder",
        include_str!("../../templates/pneumatic-cylinder.json"),
    ),
    (
        "power-supply",
        include_str!("../../templates/power-supply.json"),
    ),
    ("pump", include_str!("../../templates/pump.json")),
    (
        "rolling-bearing",
        include_str!("../../templates/rolling-bearing.json"),
    ),
    (
        "safety-relay",
        include_str!("../../templates/safety-relay.json"),
    ),
    (
        "safety-switch",
        include_str!("../../templates/safety-switch.json"),
    ),
    ("scan-head", include_str!("../../templates/scan-head.json")),
    ("screw", include_str!("../../templates/screw.json")),
    (
        "semi-finished",
        include_str!("../../templates/semi-finished.json"),
    ),
    (
        "servo-drive",
        include_str!("../../templates/servo-drive.json"),
    ),
    (
        "solenoid-valve",
        include_str!("../../templates/solenoid-valve.json"),
    ),
    (
        "switching-sensor",
        include_str!("../../templates/switching-sensor.json"),
    ),
    (
        "terminal-accessory",
        include_str!("../../templates/terminal-accessory.json"),
    ),
    (
        "terminal-block",
        include_str!("../../templates/terminal-block.json"),
    ),
    (
        "transmitter",
        include_str!("../../templates/transmitter.json"),
    ),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Name {
    de: String,
    en: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Class {
    field: String,
    de: String,
    en: String,
    attributes: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Attribute {
    de: String,
    en: String,
    #[serde(rename = "type")]
    kind: Kind,
    unit: Option<String>,
    choices: Option<Choices>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Text,
    WholeNumber,
    Number,
    YesNo,
    Choice,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Choices {
    Same(Vec<String>),
    Each { de: Vec<String>, en: Vec<String> },
}

#[derive(Serialize)]
struct Template {
    key: &'static str,
    /// Where such articles belong, such as Electrical.
    field: String,
    name: String,
    /// As `POST /v1/classification/classes` takes them.
    attributes: Vec<Value>,
}

static GERMAN: LazyLock<Vec<Template>> = LazyLock::new(|| all(Locale::De));
static ENGLISH: LazyLock<Vec<Template>> = LazyLock::new(|| all(Locale::En));

fn all(locale: Locale) -> Vec<Template> {
    // A test reads every file; a broken one never gets here.
    read(locale).unwrap_or_default()
}

fn read(locale: Locale) -> Result<Vec<Template>, String> {
    let say = |de: &str, en: &str| match locale {
        Locale::De => de.to_owned(),
        Locale::En => en.to_owned(),
    };
    let fields: BTreeMap<String, Name> = parse("fields", FIELDS)?;
    let attributes: BTreeMap<String, Attribute> = parse("attributes", ATTRIBUTES)?;
    let constraint = |key: &str, attribute: &Attribute| {
        Ok(
            match (attribute.kind, &attribute.unit, &attribute.choices) {
                (Kind::Text, None, None) => json!({"type": "text"}),
                (Kind::WholeNumber, None, None) => json!({"type": "integer"}),
                (Kind::YesNo, None, None) => json!({"type": "boolean"}),
                (Kind::Number, Some(unit), None) => json!({"type": "decimal", "unit": unit}),
                (Kind::Choice, None, Some(choices)) => {
                    let values = match (choices, locale) {
                        (Choices::Same(values), _) => values,
                        (Choices::Each { de, .. }, Locale::De) => de,
                        (Choices::Each { en, .. }, Locale::En) => en,
                    };
                    json!({"type": "enum", "allowed_values": values})
                }
                _ => {
                    return Err(format!(
                        "{key}: only a number has a unit, only a choice has choices"
                    ));
                }
            },
        )
    };
    let mut templates = FILES
        .iter()
        .map(|(key, file)| {
            let class: Class = parse(key, file)?;
            let field = (fields.get(&class.field))
                .ok_or_else(|| format!("{key}: no field {} in fields.json", class.field))?;
            let attributes = (class.attributes.iter())
                .map(|name| {
                    let attribute = (attributes.get(name))
                        .ok_or_else(|| format!("{key}: no {name} in attributes.json"))?;
                    Ok(json!({
                        "name": say(&attribute.de, &attribute.en),
                        "constraint": constraint(name, attribute)?,
                        "required": false,
                    }))
                })
                .collect::<Result<_, String>>()?;
            Ok(Template {
                key,
                field: say(&field.de, &field.en),
                name: say(&class.de, &class.en),
                attributes,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    templates.sort_by_cached_key(|template| {
        (template.field.to_lowercase(), template.name.to_lowercase())
    });
    Ok(templates)
}

fn parse<'a, T: Deserialize<'a>>(name: &str, file: &'a str) -> Result<T, String> {
    serde_json::from_str(file).map_err(|error| format!("{name}.json: {error}"))
}

/// By field and name, in the language asked for.
pub(super) async fn list(headers: HeaderMap) -> Response {
    let german = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().to_lowercase().starts_with("de"));
    let templates: &[Template] = if german { &GERMAN } else { &ENGLISH };
    (
        [(header::VARY, "Accept-Language")],
        Json(json!({ "templates": templates })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classification::model;
    use std::collections::BTreeSet;

    #[test]
    fn every_template_can_be_created() {
        for locale in [Locale::De, Locale::En] {
            let templates = read(locale).unwrap();
            assert_eq!(templates.len(), FILES.len());
            let mut names = BTreeSet::new();
            for template in &templates {
                let key = template.key;
                assert!(
                    names.insert(template.name.to_lowercase()),
                    "{key}: name twice"
                );
                assert!(
                    (1..=16).contains(&template.attributes.len()),
                    "{key}: 1 to 16 attributes"
                );
                let mut own = BTreeSet::new();
                for attribute in &template.attributes {
                    let name = attribute["name"].as_str().unwrap();
                    assert!(own.insert(name.to_lowercase()), "{key}: {name} twice");
                    let attribute =
                        model::Attribute::named(name.into(), attribute["constraint"].clone())
                            .unwrap();
                    assert_eq!(attribute.validate(), Ok(()), "{key}: {name}");
                    if let Some(unit) = attribute.unit() {
                        assert!(
                            nabs_values::StandardUnit::find(unit).is_some(),
                            "{key}: unit {unit}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn an_attribute_is_called_once_and_used() {
        let attributes: BTreeMap<String, Attribute> = parse("attributes", ATTRIBUTES).unwrap();
        let names: BTreeSet<_> = (attributes.values())
            .flat_map(|attribute| {
                [
                    format!("de {}", attribute.de),
                    format!("en {}", attribute.en),
                ]
            })
            .collect();
        assert_eq!(
            names.len(),
            2 * attributes.len(),
            "two attributes share a name"
        );
        let used: BTreeSet<String> = (FILES.iter())
            .flat_map(|(key, file)| parse::<Class>(key, file).unwrap().attributes)
            .collect();
        assert_eq!(used, attributes.into_keys().collect());
    }

    #[test]
    fn every_file_has_its_line() {
        let files: BTreeSet<String> =
            std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/templates"))
                .unwrap()
                .filter_map(|file| {
                    let name = file.unwrap().file_name().into_string().unwrap();
                    Some(name.strip_suffix(".json")?.to_owned())
                })
                .filter(|name| !["attributes", "fields"].contains(&name.as_str()))
                .collect();
        let lines: BTreeSet<String> = FILES.iter().map(|(key, _)| (*key).to_owned()).collect();
        assert_eq!(files, lines);
    }
}
