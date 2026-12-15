use base64::Engine;
use serde_json::{json, Value};

use crate::{
    model::{
        ContentPart, ModelRequest, ModelSpec, ProjectedContent, ProjectedMessage, PromptSpec,
        ProviderReplayState, Role, ToolCallContent, ToolDefinition, ToolResultContent,
    },
    Error, Result,
};

use super::replay;

#[derive(Clone, Copy, Debug)]
pub(super) enum Protocol {
    Chat,
    Responses,
    Messages,
}

pub(super) struct ParsedRequest {
    pub public_model_id: String,
    pub request: ModelRequest,
    pub stream: bool,
}

pub(super) fn parse(protocol: Protocol, body: &Value) -> Result<ParsedRequest> {
    let public_model_id = required_string(body, "model")?.to_owned();
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let mut prompt = PromptSpec {
        instructions: String::new(),
        tools: Vec::new(),
    };
    let mut history = Vec::new();
    let mut model = ModelSpec::new(&public_model_id);
    match protocol {
        Protocol::Chat => {
            parse_chat_messages(body.get("messages"), &mut prompt, &mut history)?;
            parse_tools(body.get("tools"), protocol, &mut prompt)?;
            model.max_output_tokens = body
                .get("max_completion_tokens")
                .or_else(|| body.get("max_tokens"))
                .and_then(Value::as_u64);
        }
        Protocol::Responses => {
            prompt.instructions = body
                .get("instructions")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            match body.get("input") {
                Some(Value::String(text)) => history.push(text_message(0, Role::User, text)),
                Some(input) => parse_responses_input(input, &mut prompt, &mut history)?,
                None => return Err(Error::Protocol("input is required".into())),
            }
            parse_tools(body.get("tools"), protocol, &mut prompt)?;
            model.max_output_tokens = body.get("max_output_tokens").and_then(Value::as_u64);
        }
        Protocol::Messages => {
            prompt.instructions = text_content(body.get("system")).unwrap_or_default();
            parse_anthropic_messages(body.get("messages"), &mut history)?;
            parse_tools(body.get("tools"), protocol, &mut prompt)?;
            model.max_output_tokens = body.get("max_tokens").and_then(Value::as_u64);
        }
    }
    if history.is_empty() {
        return Err(Error::Protocol(
            "at least one input message is required".into(),
        ));
    }
    Ok(ParsedRequest {
        public_model_id,
        request: ModelRequest {
            prompt,
            model,
            history,
        },
        stream,
    })
}

fn required_string<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| Error::Protocol(format!("{field} is required")))
}

fn text_message(index: usize, role: Role, text: &str) -> ProjectedMessage {
    ProjectedMessage {
        message_id: format!("external:{index}"),
        role,
        content: ProjectedContent::Parts(vec![ContentPart::Text { text: text.into() }]),
    }
}

fn text_content(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => Some(
            parts
                .iter()
                .filter_map(|part| {
                    part.as_str()
                        .or_else(|| part.get("text").and_then(Value::as_str))
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

fn parse_parts(value: Option<&Value>) -> Result<Vec<ContentPart>> {
    let value = value.ok_or_else(|| Error::Protocol("message content is required".into()))?;
    if let Some(text) = value.as_str() {
        return Ok(vec![ContentPart::Text { text: text.into() }]);
    }
    let array = value
        .as_array()
        .ok_or_else(|| Error::Protocol("message content must be text or an array".into()))?;
    array
        .iter()
        .map(|part| {
            let kind = part.get("type").and_then(Value::as_str).unwrap_or("text");
            match kind {
                "text" | "input_text" | "output_text" => Ok(ContentPart::Text {
                    text: required_string(part, "text")?.into(),
                }),
                "image_url" | "input_image" | "image" => {
                    let url = part
                        .pointer("/image_url/url")
                        .or_else(|| part.get("image_url"))
                        .or_else(|| part.pointer("/source/data"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| Error::Protocol("image data URL is required".into()))?;
                    let data_url = if url.starts_with("data:") {
                        url.to_owned()
                    } else if let Some(mime) =
                        part.pointer("/source/media_type").and_then(Value::as_str)
                    {
                        format!("data:{mime};base64,{url}")
                    } else {
                        return Err(Error::Protocol(
                            "only base64 image data URLs are supported".into(),
                        ));
                    };
                    let (prefix, encoded) = data_url
                        .split_once(',')
                        .ok_or_else(|| Error::Protocol("invalid image data URL".into()))?;
                    let mime_type = prefix
                        .strip_prefix("data:")
                        .and_then(|prefix| prefix.strip_suffix(";base64"))
                        .ok_or_else(|| Error::Protocol("invalid image data URL".into()))?;
                    let data = base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .map_err(|_| Error::Protocol("invalid base64 image".into()))?;
                    Ok(ContentPart::Image {
                        mime_type: mime_type.into(),
                        data,
                    })
                }
                _ => Err(Error::Protocol(format!("unsupported content type: {kind}"))),
            }
        })
        .collect()
}

fn parse_tool_result_content(value: Option<&Value>) -> Result<(String, Vec<ContentPart>)> {
    let Some(value) = value else {
        return Ok((String::new(), Vec::new()));
    };
    if let Some(array) = value.as_array() {
        let has_image = array.iter().any(|part| {
            matches!(
                part.get("type").and_then(Value::as_str),
                Some("image" | "image_url" | "input_image")
            )
        });
        if has_image {
            let parts = parse_parts(Some(value))?;
            let joined = parts
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.as_str()),
                    ContentPart::Image { .. } | ContentPart::Document { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            return Ok((joined, parts));
        }
    }
    Ok((text_content(Some(value)).unwrap_or_default(), Vec::new()))
}

fn append_instructions(prompt: &mut PromptSpec, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if !prompt.instructions.is_empty() {
        prompt.instructions.push('\n');
    }
    prompt.instructions.push_str(trimmed);
}

fn parse_chat_messages(
    value: Option<&Value>,
    prompt: &mut PromptSpec,
    history: &mut Vec<ProjectedMessage>,
) -> Result<()> {
    let messages = value
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Protocol("messages must be an array".into()))?;
    for (index, message) in messages.iter().enumerate() {
        let role = required_string(message, "role")?;
        match role {
            "system" | "developer" => {
                let text = text_content(message.get("content"))
                    .ok_or_else(|| Error::Protocol("system content must be text".into()))?;
                if history.is_empty() {
                    if !prompt.instructions.is_empty() {
                        prompt.instructions.push('\n');
                    }
                    prompt.instructions.push_str(&text);
                } else {
                    history.push(ProjectedMessage {
                        message_id: format!("external:{index}"),
                        role: Role::User,
                        content: ProjectedContent::Parts(vec![ContentPart::Text { text }]),
                    });
                }
            }
            "user" => history.push(ProjectedMessage {
                message_id: format!("external:{index}"),
                role: Role::User,
                content: ProjectedContent::Parts(parse_parts(message.get("content"))?),
            }),
            "assistant" => {
                let text = text_content(message.get("content")).unwrap_or_default();
                let thinking = message
                    .get("reasoning_content")
                    .or_else(|| message.get("reasoning"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let replay_state = (!thinking.is_empty()).then(|| ProviderReplayState {
                    provider_kind: "openai_chat".into(),
                    value: json!({ "reasoning_content": thinking }),
                });
                let calls = message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map(|calls| {
                        calls
                            .iter()
                            .enumerate()
                            .map(|(index, call)| {
                                let function = call.get("function").ok_or_else(|| {
                                    Error::Protocol("tool function is required".into())
                                })?;
                                let arguments = required_string(function, "arguments")?;
                                Ok(ToolCallContent {
                                    index,
                                    call_id: required_string(call, "id")?.into(),
                                    name: required_string(function, "name")?.into(),
                                    arguments: serde_json::from_str(arguments)?,
                                })
                            })
                            .collect::<Result<Vec<_>>>()
                    })
                    .transpose()?
                    .unwrap_or_default();
                history.push(ProjectedMessage {
                    message_id: format!("external:{index}"),
                    role: Role::Assistant,
                    content: ProjectedContent::Assistant {
                        text,
                        thinking,
                        replay_state,
                        calls,
                    },
                });
            }
            "tool" => history.push(ProjectedMessage {
                message_id: format!("external:{index}"),
                role: Role::Tool,
                content: ProjectedContent::ToolResult(ToolResultContent {
                    call_id: required_string(message, "tool_call_id")?.into(),
                    name: message
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| {
                            tool_name(
                                history,
                                message
                                    .get("tool_call_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default(),
                            )
                        })
                        .unwrap_or_else(|| "tool".into()),
                    content: text_content(message.get("content")).unwrap_or_default(),
                    is_error: false,
                    image: None,
                    provider_parts: Vec::new(),
                }),
            }),
            _ => return Err(Error::Protocol(format!("unsupported role: {role}"))),
        }
    }
    Ok(())
}

#[derive(Default)]
struct PendingResponsesAssistant {
    text: String,
    thinking: String,
    cross_replay: Option<ProviderReplayState>,
    openai_reasoning_items: Vec<Value>,
    calls: Vec<ToolCallContent>,
}

impl PendingResponsesAssistant {
    fn is_empty(&self) -> bool {
        self.text.is_empty()
            && self.thinking.is_empty()
            && self.cross_replay.is_none()
            && self.openai_reasoning_items.is_empty()
            && self.calls.is_empty()
    }

    fn flush(&mut self, history: &mut Vec<ProjectedMessage>) {
        if self.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.text);
        let thinking = std::mem::take(&mut self.thinking);
        let calls = std::mem::take(&mut self.calls);
        let openai_items = std::mem::take(&mut self.openai_reasoning_items);
        let replay_state = self.cross_replay.take().or_else(|| {
            (!openai_items.is_empty()).then(|| ProviderReplayState {
                provider_kind: "openai_responses".into(),
                value: json!({
                    "external_passthrough": true,
                    "items": openai_items,
                }),
            })
        });
        let message_id = format!("external:{}", history.len());
        if thinking.is_empty() && replay_state.is_none() && calls.is_empty() {
            history.push(ProjectedMessage {
                message_id,
                role: Role::Assistant,
                content: ProjectedContent::Parts(vec![ContentPart::Text { text }]),
            });
        } else {
            history.push(ProjectedMessage {
                message_id,
                role: Role::Assistant,
                content: ProjectedContent::Assistant {
                    text,
                    thinking,
                    replay_state,
                    calls,
                },
            });
        }
    }
}

fn parse_responses_input(
    value: &Value,
    prompt: &mut PromptSpec,
    history: &mut Vec<ProjectedMessage>,
) -> Result<()> {
    let items = value
        .as_array()
        .ok_or_else(|| Error::Protocol("input must be text or an array".into()))?;
    let mut pending = PendingResponsesAssistant::default();
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                let summary = replay::extract_responses_summary_text(item);
                if !summary.is_empty() {
                    if !pending.thinking.is_empty() {
                        pending.thinking.push('\n');
                    }
                    pending.thinking.push_str(&summary);
                }
                let encrypted = item.get("encrypted_content").and_then(Value::as_str);
                if let Some(decoded) = encrypted.and_then(replay::decode_token) {
                    merge_replay_state(&mut pending.cross_replay, decoded);
                } else if !encrypted.is_some_and(replay::is_replay_token) {
                    if let Some(projected) = replay::sanitize_openai_reasoning_item(item) {
                        pending.openai_reasoning_items.push(projected);
                    }
                }
            }
            Some("function_call") => {
                let index = pending.calls.len();
                let raw_args = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let arguments = if raw_args.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(raw_args)?
                };
                pending.calls.push(ToolCallContent {
                    index,
                    call_id: required_string(item, "call_id")?.into(),
                    name: required_string(item, "name")?.into(),
                    arguments,
                });
            }
            Some("function_call_output") => {
                pending.flush(history);
                let call_id = required_string(item, "call_id")?;
                let (content, provider_parts) = parse_tool_result_content(item.get("output"))?;
                history.push(ProjectedMessage {
                    message_id: format!("external:{}", history.len()),
                    role: Role::Tool,
                    content: ProjectedContent::ToolResult(ToolResultContent {
                        call_id: call_id.into(),
                        name: tool_name(history, call_id).unwrap_or_else(|| "tool".into()),
                        content,
                        is_error: false,
                        image: None,
                        provider_parts,
                    }),
                });
            }
            Some("message") | None => {
                let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
                match role {
                    "system" | "developer" => {
                        pending.flush(history);
                        if history.is_empty() {
                            let text = text_content(item.get("content")).ok_or_else(|| {
                                Error::Protocol("system content must be text".into())
                            })?;
                            append_instructions(prompt, &text);
                        } else {
                            history.push(ProjectedMessage {
                                message_id: format!("external:{}", history.len()),
                                role: Role::User,
                                content: ProjectedContent::Parts(parse_parts(item.get("content"))?),
                            });
                        }
                    }
                    "user" => {
                        pending.flush(history);
                        history.push(ProjectedMessage {
                            message_id: format!("external:{}", history.len()),
                            role: Role::User,
                            content: ProjectedContent::Parts(parse_parts(item.get("content"))?),
                        });
                    }
                    "assistant" => {
                        let parts = parse_parts(item.get("content"))?;
                        for part in parts {
                            if let ContentPart::Text { text } = part {
                                pending.text.push_str(&text);
                            }
                        }
                    }
                    _ => return Err(Error::Protocol(format!("unsupported role: {role}"))),
                }
            }
            Some(other) => {
                return Err(Error::Protocol(format!(
                    "unsupported input item type: {other}"
                )));
            }
        }
    }
    pending.flush(history);
    Ok(())
}

fn parse_anthropic_messages(
    value: Option<&Value>,
    history: &mut Vec<ProjectedMessage>,
) -> Result<()> {
    let messages = value
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Protocol("messages must be an array".into()))?;
    for (index, message) in messages.iter().enumerate() {
        let role = required_string(message, "role")?;
        let content = message
            .get("content")
            .ok_or_else(|| Error::Protocol("content is required".into()))?;
        if let Some(blocks) = content.as_array() {
            let mut text_parts = Vec::new();
            let mut thinking = String::new();
            let mut cross_replay = None;
            let mut anthropic_blocks = Vec::new();
            let mut calls = Vec::new();
            for (block_index, block) in blocks.iter().enumerate() {
                match block.get("type").and_then(Value::as_str) {
                    Some("thinking") => {
                        if let Some(text) = block.get("thinking").and_then(Value::as_str) {
                            thinking.push_str(text);
                        }
                        if let Some(sig) = block.get("signature").and_then(Value::as_str) {
                            if let Some(decoded) = replay::decode_token(sig) {
                                merge_replay_state(&mut cross_replay, decoded);
                            } else if !replay::is_replay_token(sig) {
                                anthropic_blocks.push(block.clone());
                            }
                        }
                    }
                    Some("redacted_thinking") => {
                        if let Some(data) = block.get("data").and_then(Value::as_str) {
                            if let Some(decoded) = replay::decode_token(data) {
                                merge_replay_state(&mut cross_replay, decoded);
                            } else if !replay::is_replay_token(data) {
                                anthropic_blocks.push(block.clone());
                            }
                        }
                    }
                    Some("tool_use") => calls.push(ToolCallContent {
                        index: calls.len(),
                        call_id: required_string(block, "id")?.into(),
                        name: required_string(block, "name")?.into(),
                        arguments: block
                            .get("input")
                            .cloned()
                            .unwrap_or(Value::Object(Default::default())),
                    }),
                    Some("tool_result") => {
                        if role != "user" {
                            return Err(Error::Protocol(
                                "tool_result must be in a user message".into(),
                            ));
                        }
                        if !text_parts.is_empty() {
                            history.push(ProjectedMessage {
                                message_id: format!("external:{index}:{block_index}:text"),
                                role: Role::User,
                                content: ProjectedContent::Parts(std::mem::take(&mut text_parts)),
                            });
                        }
                        let call_id = required_string(block, "tool_use_id")?;
                        let (result_text, provider_parts) =
                            parse_tool_result_content(block.get("content"))?;
                        history.push(ProjectedMessage {
                            message_id: format!("external:{index}:{block_index}:tool"),
                            role: Role::Tool,
                            content: ProjectedContent::ToolResult(ToolResultContent {
                                call_id: call_id.into(),
                                name: tool_name(history, call_id).unwrap_or_else(|| "tool".into()),
                                content: result_text,
                                is_error: block
                                    .get("is_error")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                                image: None,
                                provider_parts,
                            }),
                        });
                    }
                    _ => text_parts.extend(parse_parts(Some(&Value::Array(vec![block.clone()])))?),
                }
            }
            if role == "assistant" {
                let text = text_parts
                    .iter()
                    .filter_map(|part| {
                        if let ContentPart::Text { text } = part {
                            Some(text.as_str())
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("");
                let replay_state = cross_replay.or_else(|| {
                    (!anthropic_blocks.is_empty()).then(|| ProviderReplayState {
                        provider_kind: "anthropic".into(),
                        value: json!({ "blocks": anthropic_blocks }),
                    })
                });
                history.push(ProjectedMessage {
                    message_id: format!("external:{index}"),
                    role: Role::Assistant,
                    content: ProjectedContent::Assistant {
                        text,
                        thinking,
                        replay_state,
                        calls,
                    },
                });
            } else if !text_parts.is_empty() {
                history.push(ProjectedMessage {
                    message_id: format!("external:{index}"),
                    role: Role::User,
                    content: ProjectedContent::Parts(text_parts),
                });
            }
        } else {
            let role = match role {
                "user" => Role::User,
                "assistant" => Role::Assistant,
                _ => return Err(Error::Protocol(format!("unsupported role: {role}"))),
            };
            history.push(ProjectedMessage {
                message_id: format!("external:{index}"),
                role,
                content: ProjectedContent::Parts(parse_parts(Some(content))?),
            });
        }
    }
    Ok(())
}

fn parse_tools(value: Option<&Value>, protocol: Protocol, prompt: &mut PromptSpec) -> Result<()> {
    let Some(value) = value else {
        return Ok(());
    };
    let tools = value
        .as_array()
        .ok_or_else(|| Error::Protocol("tools must be an array".into()))?;
    for tool in tools {
        let function = if matches!(protocol, Protocol::Chat) {
            tool.get("function").unwrap_or(tool)
        } else {
            tool
        };
        prompt.tools.push(ToolDefinition {
            name: required_string(function, "name")?.into(),
            description: function
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
            parameters: function
                .get("parameters")
                .or_else(|| function.get("input_schema"))
                .cloned()
                .unwrap_or(serde_json::json!({"type":"object","properties":{}})),
            metadata: crate::model::ToolMetadata {
                strict: function
                    .get("strict")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                ..Default::default()
            },
        });
    }
    Ok(())
}

fn merge_replay_state(slot: &mut Option<ProviderReplayState>, next: ProviderReplayState) {
    *slot = Some(match slot.take() {
        Some(existing) => existing.merged_with(next),
        None => next,
    });
}

fn tool_name(history: &[ProjectedMessage], call_id: &str) -> Option<String> {
    history
        .iter()
        .rev()
        .find_map(|message| match &message.content {
            ProjectedContent::Assistant { calls, .. } => calls
                .iter()
                .find(|call| call.call_id == call_id)
                .map(|call| call.name.clone()),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_preserves_reasoning_content_into_replay_state() {
        let body = json!({
            "model": "ds",
            "messages": [
                { "role": "user", "content": "hi" },
                {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "step by step",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "read", "arguments": "{\"path\":\"a.txt\"}" }
                    }]
                },
                { "role": "tool", "tool_call_id": "call_1", "content": "ok" }
            ]
        });
        let parsed = parse(Protocol::Chat, &body).unwrap();
        match &parsed.request.history[1].content {
            ProjectedContent::Assistant {
                thinking,
                replay_state,
                calls,
                ..
            } => {
                assert_eq!(thinking, "step by step");
                assert_eq!(calls.len(), 1);
                let state = replay_state.as_ref().unwrap();
                assert_eq!(state.provider_kind, "openai_chat");
                assert_eq!(state.value["reasoning_content"], "step by step");
            }
            other => panic!("unexpected content: {other:?}"),
        }
    }

    #[test]
    fn responses_round_trips_cross_protocol_replay_token_and_raw_items() {
        let orig_state = ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: json!({
                "owner": { "upstream": "https://api.openai.com", "model": "gpt-5" },
                "items": [{ "id": "rs_orig", "encrypted_content": "cipher", "summary": [] }]
            }),
        };
        let encoded = replay::encode_token(&orig_state);
        let body = json!({
            "model": "gpt-5",
            "input": [
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "go" }] },
                {
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [{ "type": "summary_text", "text": "plan" }],
                    "encrypted_content": encoded
                },
                { "type": "function_call", "call_id": "call_1", "name": "read", "arguments": "{}" },
                { "type": "function_call_output", "call_id": "call_1", "output": "done" }
            ]
        });
        let parsed = parse(Protocol::Responses, &body).unwrap();
        match &parsed.request.history[1].content {
            ProjectedContent::Assistant {
                thinking,
                replay_state,
                calls,
                ..
            } => {
                assert_eq!(thinking, "plan");
                assert_eq!(calls.len(), 1);
                assert_eq!(replay_state.as_ref(), Some(&orig_state));
            }
            other => panic!("unexpected content: {other:?}"),
        }
    }

    #[test]
    fn messages_preserves_cross_protocol_and_native_anthropic_blocks() {
        let cross_state = ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: json!({ "owner": { "upstream": "https://x", "model": "m" }, "items": [{ "id": "r1" }] }),
        };
        let body = json!({
            "model": "claude-x",
            "messages": [
                { "role": "user", "content": "hi" },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "hmm", "signature": replay::encode_token(&cross_state) },
                        { "type": "tool_use", "id": "toolu_1", "name": "read", "input": {} }
                    ]
                },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_1", "content": "ok" }] }
            ]
        });
        let parsed = parse(Protocol::Messages, &body).unwrap();
        match &parsed.request.history[1].content {
            ProjectedContent::Assistant {
                thinking,
                replay_state,
                calls,
                ..
            } => {
                assert_eq!(thinking, "hmm");
                assert_eq!(calls.len(), 1);
                assert_eq!(replay_state.as_ref(), Some(&cross_state));
            }
            other => panic!("unexpected content: {other:?}"),
        }
    }

    #[test]
    fn placeholder_and_corrupted_replay_tokens_are_never_forwarded_as_native_blocks() {
        let messages_body = json!({
            "model": "claude-x",
            "messages": [
                { "role": "user", "content": "hi" },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "hmm", "signature": crate::model::NO_REPLAY_SIGNATURE },
                        { "type": "redacted_thinking", "data": "haxsd1:corrupted" },
                        { "type": "text", "text": "ok" }
                    ]
                }
            ]
        });
        let parsed_msg = parse(Protocol::Messages, &messages_body).unwrap();
        match &parsed_msg.request.history[1].content {
            ProjectedContent::Assistant {
                thinking,
                replay_state,
                ..
            } => {
                assert_eq!(thinking, "hmm");
                assert!(replay_state.is_none());
            }
            other => panic!("unexpected content: {other:?}"),
        }

        let responses_body = json!({
            "model": "gpt-5",
            "input": [
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "go" }] },
                { "type": "reasoning", "id": "rs_1", "encrypted_content": "haxsd1:corrupted" },
                { "type": "reasoning", "id": "rs_native", "encrypted_content": "native-cipher" }
            ]
        });
        let parsed_resp = parse(Protocol::Responses, &responses_body).unwrap();
        match &parsed_resp.request.history[1].content {
            ProjectedContent::Assistant { replay_state, .. } => {
                let state = replay_state.as_ref().unwrap();
                assert_eq!(state.provider_kind, "openai_responses");
                assert_eq!(state.value["external_passthrough"], json!(true));
                let items = state.value["items"].as_array().unwrap();
                assert_eq!(items.len(), 1);
                assert_eq!(items[0]["id"], "rs_native");
            }
            other => panic!("unexpected content: {other:?}"),
        }
    }
}
