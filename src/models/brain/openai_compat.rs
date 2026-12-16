//! Chat Completions framing shared by DeepSeek, Cerebras and compatible servers.
use serde_json::{Value, json};

use super::{ModelError, chat::Reply, transport::invalid_response};

pub(super) fn absorb(reply: &mut Reply, record: &Value) -> Result<bool, ModelError> {
    let choices = record["choices"].as_array().ok_or_else(invalid_response)?;
    let Some(choice) = choices.first() else {
        return Ok(false);
    }; // usage-only chunk
    let delta = choice.get("delta").unwrap_or(&choice["message"]);
    if let Some(text) = delta["content"].as_str() {
        reply.text.push_str(text);
    }
    if let Some(raw) = delta["reasoning_content"].as_str() {
        reply.reasoning.get_or_insert_default().push_str(raw);
    }
    if let Some(calls) = delta["tool_calls"].as_array() {
        for (position, part) in calls.iter().enumerate() {
            let index = part["index"].as_u64().unwrap_or(position as u64);
            let call = reply.calls.entry(index).or_default();
            if let Some(id) = part["id"].as_str() {
                call.id = id.to_owned();
            }
            let function = &part["function"];
            if let Some(name) = function["name"].as_str() {
                call.name.push_str(name);
            }
            if let Some(arguments) = function["arguments"].as_str() {
                call.arguments.push_str(arguments);
            }
        }
    }
    match choice["finish_reason"].as_str() {
        Some("stop" | "tool_calls") => Ok(true),
        None => Ok(choice["message"].is_object()),
        _ => Err(ModelError::Protocol("Incomplete chat completion".into())),
    }
}

pub(super) fn assistant(reply: &Reply) -> Value {
    let mut message = json!({"role":"assistant","content":reply.text});
    if !reply.calls.is_empty() {
        message["tool_calls"] = Value::Array(
            reply
                .calls
                .values()
                .map(|call| {
                    json!({"id":call.id,"type":"function",
                "function":{"name":call.name,"arguments":call.arguments}})
                })
                .collect(),
        );
    }
    message
}
