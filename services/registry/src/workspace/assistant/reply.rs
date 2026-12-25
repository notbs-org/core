//! Validate before starting a read. Correction hints use only fixed text and the
//! authorized catalogue, never the model's output or an owner's error body.
use super::super::working_time;
use super::{
    Invocation, MAX_ANSWER_BYTES, Offered, Reply, SeenIds, Tool, parse_reply, process::Language,
    tools, typed,
};
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::{collections::HashSet, fmt};

const MAX_ASK_BYTES: usize = 400;

/// After a read that failed while earlier results stand.
pub(super) const FAILED_READ: &str = "The last tool call failed. Do not repeat it. Answer from tool_results if they are enough, or call another tool. Days are YYYY-MM-DD.";

pub(super) enum Checked<'a> {
    Read(Invocation),
    Typed(&'a Offered, Value),
    Final(String, Vec<u8>),
    Propose(String, Map<String, Value>),
    /// A question back to the person.
    Ask(String),
    Unsupported,
}

pub(super) enum Invalid {
    Shape,
    Arguments(String),
    Evidence,
    Unavailable,
}

impl Invalid {
    pub(super) fn hint(&self) -> Option<String> {
        Some(match self {
            Self::Shape => r#"Invalid action or JSON fields. For a tool use {"action":"call_tool","tool":"<listed name>","arguments":{}} with the required arguments. No extra or duplicate keys."#.into(),
            Self::Arguments(detail) => detail.clone(),
            Self::Evidence => "A final answer needs short non-empty text and distinct evidence numbers from tool_results. If there are no results, call a tool first.".into(),
            Self::Unavailable => return None,
        })
    }

    pub(super) fn message(&self, language: Language) -> &'static str {
        match (self, language) {
            (Self::Evidence, Language::German) => {
                "Ich konnte die Antwort nicht mit den gelesenen Daten belegen. Bitte grenze die Frage ein."
            }
            (Self::Evidence, _) => {
                "I could not verify the answer against the records. Please narrow the question."
            }
            (Self::Arguments(_), Language::German) => {
                "Ich konnte die Suchkriterien nicht anwenden. Bitte nenne den Suchbegriff, die Anzahl oder die Sortierung einzeln."
            }
            (Self::Arguments(_), _) => {
                "I could not apply the search criteria. Please try one filter or sort order at a time."
            }
            (_, Language::German) => {
                "Ich konnte keine passende Abfrage ausführen. Bitte nenne den gesuchten Datensatz oder die gewünschte Liste."
            }
            _ => "I could not run a matching query. Please specify the record or list you need.",
        }
    }
}

pub(super) fn check<'a>(
    text: &str,
    offered: &[Tool],
    typed: &'a [Offered],
    seen: &SeenIds,
    steps: usize,
) -> Result<Checked<'a>, Invalid> {
    match parse_reply(text).ok_or(Invalid::Shape)? {
        Reply::CallTool { tool, arguments } => {
            if let Some(owner) = typed::find(typed, &tool) {
                if arguments.keys().any(|key| {
                    key.ends_with("_id") && !owner.spec.parameters.iter().any(|p| &p.name == key)
                }) {
                    return Err(Invalid::Unavailable);
                }
                let value = Value::Object(arguments);
                let checked = owner.spec.arguments(&value).map_err(|detail| {
                    let bad = owner.spec.parameters.iter().find(|p| {
                        value.get(&p.name).map_or(p.required, |v| p.check(v).is_err())
                    });
                    let field = bad.map_or("arguments", |p| p.name.as_str());
                    Invalid::Arguments(format!("{tool}.{field}: {detail}. Use the listed names, choices and limits. Omit unused filters."))
                })?;
                if value.as_object() != Some(&checked) {
                    return Err(Invalid::Arguments(format!(
                        "{tool}: omit null fields, trim text and remove duplicates."
                    )));
                }
                let wrong = owner.spec.parameters.iter().find(|p| {
                    p.description.contains("YYYY-MM-DD")
                        && checked
                            .get(&p.name)
                            .and_then(Value::as_str)
                            .is_some_and(|day| working_time::date(day).is_none())
                });
                if let Some(wrong) = wrong {
                    return Err(Invalid::Arguments(format!(
                        "{tool}.{}: not a calendar day. Write it as YYYY-MM-DD.",
                        wrong.name
                    )));
                }
                return Ok(Checked::Typed(owner, value));
            }
            let Some(read) = Tool::from_name(&tool).filter(|read| offered.contains(read)) else {
                return Err(Invalid::Arguments(
                    "There is no such tool. Use only a listed tool.".into(),
                ));
            };
            tools::validate(&tool, &arguments, offered, seen)
                .map(Checked::Read)
                .map_err(|_| {
                    if arguments.keys().any(|key| key.ends_with("_id")) {
                        // Often a business number in place of the ID.
                        Invalid::Arguments(
                            "An ID may only come from tool_results. Read the record by its number or name first, then use its ID."
                                .into(),
                        )
                    } else {
                        Invalid::Arguments(format!(
                            "Invalid arguments. Expected: {}",
                            read.description()
                        ))
                    }
                })
        }
        Reply::Final { answer, evidence } => {
            if answer.trim().is_empty()
                || answer.len() > MAX_ANSWER_BYTES
                || answer.chars().any(|c| c.is_control() && c != '\n')
                || evidence.is_empty()
                || evidence.len() > steps
                || evidence.iter().enumerate().any(|(i, step)| {
                    *step == 0 || usize::from(*step) > steps || evidence[..i].contains(step)
                })
            {
                return Err(Invalid::Evidence);
            }
            Ok(Checked::Final(answer.trim().to_owned(), evidence))
        }
        Reply::Ask { question } => {
            let question = question.trim();
            if question.is_empty()
                || question.len() > MAX_ASK_BYTES
                || question.chars().any(char::is_control)
            {
                return Err(Invalid::Shape);
            }
            Ok(Checked::Ask(question.to_owned()))
        }
        Reply::Propose { command, arguments } => Ok(Checked::Propose(command, arguments)),
        Reply::Unsupported {} => Ok(Checked::Unsupported),
    }
}

/// Check keys before deserializing into maps, including objects inside proposal lines.
pub(super) fn unique(text: &str) -> bool {
    serde_json::from_str::<Unique>(text).is_ok()
}

struct Unique;

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Unique)
    }
}

impl<'de> Visitor<'de> for Unique {
    type Value = Self;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON without duplicate keys")
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self, M::Error> {
        let mut keys = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(de::Error::custom("duplicate key"));
            }
            map.next_value::<Self>()?;
        }
        Ok(self)
    }
    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self, S::Error> {
        while seq.next_element::<Self>()?.is_some() {}
        Ok(self)
    }
    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }
}
