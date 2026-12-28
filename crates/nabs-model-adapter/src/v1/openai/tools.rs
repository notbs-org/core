//! Tool calls in a conversation. An endpoint gets the tools, the calls and their results in the
//! fields the protocol has for them. One that refuses those gets the same as text, in the form
//! open models are trained on. What comes back is read in every form models write it.
use serde_json::{Map, Value, json};

use crate::v1::{ChatMessage, ChatRole, Reply, ToolCall, ToolOffer};

/// How a call is written where the endpoint knows no tools.
const AS_TEXT: &str = r#"To use a tool, reply only with
<tool_call>{"name": "...", "arguments": {...}}</tool_call>
You then get its result.

The tools (? marks what may be left out)"#;

/// The messages and the tools in the protocol's own fields.
pub(super) fn native(
    messages: &[ChatMessage<'_>],
    tools: &[ToolOffer],
) -> (Vec<Value>, Vec<Value>) {
    let mut written = Vec::new();
    let mut open: Vec<String> = Vec::new();
    let mut number = 0;
    for message in messages {
        // Results answer the calls before them, one each and in their order.
        for (id, result) in open.drain(..).zip(message.results) {
            written.push(json!({"role": "tool", "tool_call_id": id, "content": result}));
        }
        if message.calls.is_empty() {
            if !message.content.is_empty() || message.results.is_empty() {
                written.push(json!({"role": role(message.role), "content": message.content}));
            }
            continue;
        }
        let calls: Vec<Value> = message
            .calls
            .iter()
            .map(|call| {
                number += 1;
                // Nine letters and digits: some models take no other ID.
                let id = format!("call{number:05}");
                let arguments = json!(call.arguments.as_ref().unwrap_or(&Map::new())).to_string();
                open.push(id.clone());
                // A call nobody could read has no name, and endpoints refuse an empty one.
                let name = if call.name.is_empty() {
                    "unreadable"
                } else {
                    &call.name
                };
                json!({"id": id, "type": "function",
                       "function": {"name": name, "arguments": arguments}})
            })
            .collect();
        written.push(json!({
            "role": role(message.role), "content": message.content, "tool_calls": calls,
        }));
    }
    let tools = tools
        .iter()
        .map(|tool| {
            json!({"type": "function", "function": {
                "name": tool.name, "description": tool.description, "parameters": tool.parameters,
            }})
        })
        .collect();
    (written, tools)
}

/// The same conversation as text only.
pub(super) fn as_text(messages: &[ChatMessage<'_>], tools: &[ToolOffer]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            let mut parts: Vec<String> = message
                .results
                .iter()
                .map(|result| format!("<tool_response>\n{result}\n</tool_response>"))
                .collect();
            if !message.content.is_empty() {
                parts.push(message.content.to_owned());
            }
            parts.extend(message.calls.iter().map(|call| {
                let call = json!({"name": call.name, "arguments": call.arguments});
                format!("<tool_call>{call}</tool_call>")
            }));
            if message.role == ChatRole::System && !tools.is_empty() {
                parts.push(String::new());
                parts.push(AS_TEXT.to_owned());
                parts.extend(tools.iter().map(line));
            }
            json!({"role": role(message.role), "content": parts.join("\n")})
        })
        .collect()
}

const fn role(role: ChatRole) -> &'static str {
    match role {
        ChatRole::System => "system",
        ChatRole::User => "user",
        ChatRole::Assistant => "assistant",
    }
}

/// One tool as a line: `name(argument: kind, other?: a|b "what it is"): purpose`.
fn line(tool: &ToolOffer) -> String {
    let schema = &tool.parameters;
    let required = |name: &str| {
        schema["required"]
            .as_array()
            .is_some_and(|names| names.iter().any(|required| required == name))
    };
    let arguments: Vec<String> = schema["properties"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, schema)| {
            let mark = if required(name) { "" } else { "?" };
            let what = schema["description"]
                .as_str()
                .map(|what| format!(" \"{what}\""))
                .unwrap_or_default();
            format!("{name}{mark}: {}{what}", kind(schema))
        })
        .collect();
    format!(
        "- {}({}): {}",
        tool.name,
        arguments.join(", "),
        tool.description
    )
}

fn kind(schema: &Value) -> String {
    if let Some(choices) = schema["enum"].as_array() {
        let choices: Vec<&str> = choices.iter().filter_map(Value::as_str).collect();
        return choices.join("|");
    }
    match schema["type"].as_str() {
        Some("array") => {
            let items = &schema["items"];
            match items["properties"].as_object() {
                Some(properties) => {
                    let of: Vec<String> = properties
                        .iter()
                        .map(|(name, schema)| format!("{name}: {}", kind(schema)))
                        .collect();
                    format!("[{{{}}}]", of.join(", "))
                }
                None => format!("[{}]", kind(items)),
            }
        }
        Some("string") if schema["format"] == "date" => "YYYY-MM-DD".into(),
        Some("string") => "text".into(),
        Some("integer") => "whole number".into(),
        Some("boolean") => "true|false".into(),
        _ => "value".into(),
    }
}

/// What the model said and which tools it calls. A call in the protocol's fields counts first;
/// otherwise one written in the text, or left in what the model thought aloud.
pub(super) fn reply(message: &Value, tools: &[ToolOffer]) -> Reply {
    let text = |key| message.get(key).and_then(Value::as_str).unwrap_or_default();
    // Thinking aloud is no part of the reply.
    let said = text("content");
    let said = said.rsplit("</think>").next().unwrap_or(said).trim();
    let calls: Vec<ToolCall> = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|call| call.get("function"))
        .chain(message.get("function_call").filter(|call| !call.is_null()))
        .map(call)
        .collect();
    if !calls.is_empty() {
        return Reply {
            text: String::new(),
            calls,
            cut: false,
        };
    }
    let thought = ["reasoning_content", "reasoning"]
        .map(text)
        .into_iter()
        .find_map(|thought| Some(&thought[thought.rfind("<tool_call>")?..]));
    let written = if said.is_empty() {
        thought.unwrap_or_default()
    } else {
        said
    };
    let calls = if tools.is_empty() {
        Vec::new()
    } else {
        written_calls(written, tools)
    };
    Reply {
        text: if calls.is_empty() {
            said.to_owned()
        } else {
            String::new()
        },
        calls,
        cut: false,
    }
}

fn written_calls(text: &str, tools: &[ToolOffer]) -> Vec<ToolCall> {
    for tag in ["<tool_call>", "<function="] {
        let calls: Vec<ToolCall> = text
            .split(tag)
            .skip(1)
            .map(|rest| {
                let rest = rest.split("</tool_call>").next().unwrap_or(rest).trim();
                if tag == "<function=" {
                    return tagged(rest, tools);
                }
                match rest.strip_prefix("<function=") {
                    Some(function) => tagged(function, tools),
                    None => bare(rest).into_iter().next().unwrap_or_else(unreadable),
                }
            })
            .collect();
        if !calls.is_empty() {
            return calls;
        }
    }
    // Some models leave the tags out, and some endpoints take them away.
    let start = if text.starts_with(['{', '[', '`']) {
        Some(0)
    } else {
        text.find("{\"name\":")
    };
    start.map(|start| bare(&text[start..])).unwrap_or_default()
}

/// Calls as JSON objects one after the other or in a list, up to where the JSON ends.
fn bare(text: &str) -> Vec<ToolCall> {
    let text = text.trim_start_matches("```json").trim_matches('`').trim();
    serde_json::Deserializer::from_str(text)
        .into_iter::<Value>()
        .map_while(Result::ok)
        .flat_map(|value| match value {
            Value::Array(list) => list,
            one => vec![one],
        })
        .filter(|value| value["name"].is_string())
        .map(|value| call(&value))
        .collect()
}

fn call(call: &Value) -> ToolCall {
    ToolCall {
        name: call["name"].as_str().unwrap_or_default().to_owned(),
        arguments: match &call["arguments"] {
            Value::Object(arguments) => Some(arguments.clone()),
            Value::String(text) if text.trim().is_empty() => Some(Map::new()),
            Value::String(text) => serde_json::from_str(text).ok(),
            Value::Null => Some(Map::new()),
            _ => None,
        },
    }
}

fn unreadable() -> ToolCall {
    ToolCall {
        name: String::new(),
        arguments: None,
    }
}

/// `name><parameter=key>value</parameter></function>`, as newer open models write it.
fn tagged(text: &str, tools: &[ToolOffer]) -> ToolCall {
    let read = || {
        let (name, body) = text.split_once('>')?;
        let schema = &tools.iter().find(|tool| tool.name == name)?.parameters;
        let mut arguments = Map::new();
        for part in body.split("<parameter=").skip(1) {
            let (key, value) = part.split_once('>')?;
            let value = value.split("</parameter>").next()?.trim();
            let value = if schema["properties"][key]["type"] == "string" {
                value.into()
            } else {
                serde_json::from_str(value).unwrap_or_else(|_| value.into())
            };
            arguments.insert(key.to_owned(), value);
        }
        Some(ToolCall {
            name: name.to_owned(),
            arguments: Some(arguments),
        })
    };
    read().unwrap_or_else(unreadable)
}
