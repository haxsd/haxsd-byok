//! Encodes canonical Messages into stable Cursor checkpoint message data.
use std::collections::HashSet;

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};

use crate::{
    model::{
        project_messages, CanonicalMessage, ContentPart, ProjectedContent, ProjectedMessage, Role,
        ToolCall, ToolCallContent, ToolRoundAssistant,
    },
    Error, Result,
};

use super::REPLAY_ENVELOPE_PREFIX;

pub fn stable_messages(
    instructions: &str,
    messages: &[CanonicalMessage],
    model: &str,
) -> Result<Vec<Vec<u8>>> {
    let mut projected = project_messages(messages)?;
    if !instructions.is_empty() {
        projected.insert(
            0,
            ProjectedMessage {
                message_id: "system".into(),
                role: Role::System,
                content: ProjectedContent::Parts(vec![ContentPart::Text {
                    text: instructions.into(),
                }]),
            },
        );
    }
    projected
        .iter()
        .map(|message| wire_message_bytes(message, model, None))
        .collect::<std::result::Result<_, _>>()
}

pub fn staged_tool_round(
    assistant: &ToolRoundAssistant,
    calls: &[ToolCall],
    model: &str,
    allowed_tools: &[String],
    dynamic_tools: &HashSet<String>,
    started_at_ms: u64,
) -> Result<String> {
    let message = ProjectedMessage {
        message_id: assistant.model_call_id.clone(),
        role: Role::Assistant,
        content: ProjectedContent::Assistant {
            text: assistant.text.clone(),
            thinking: assistant.thinking.clone(),
            replay_state: assistant.replay_state.clone(),
            calls: calls
                .iter()
                .map(|call| ToolCallContent {
                    index: call.index,
                    call_id: call.call_id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                })
                .collect(),
        },
    };
    wire_message_string(
        &message,
        model,
        Some(PendingContext {
            allowed_tools,
            dynamic_tools,
            started_at_ms,
            tool_calls: Some(calls),
        }),
    )
}

pub fn staged_final(
    message: &CanonicalMessage,
    model: &str,
    allowed_tools: &[String],
    dynamic_tools: &HashSet<String>,
    started_at_ms: u64,
) -> Result<String> {
    let projected = project_messages(std::slice::from_ref(message))?;
    let assistant = projected
        .first()
        .filter(|message| message.role == Role::Assistant)
        .ok_or_else(|| {
            Error::Protocol("final checkpoint stage is not an assistant message".into())
        })?;
    wire_message_string(
        assistant,
        model,
        Some(PendingContext {
            allowed_tools,
            dynamic_tools,
            started_at_ms,
            tool_calls: None,
        }),
    )
}

#[derive(Clone, Copy)]
pub(super) struct PendingContext<'a> {
    allowed_tools: &'a [String],
    dynamic_tools: &'a HashSet<String>,
    started_at_ms: u64,
    tool_calls: Option<&'a [ToolCall]>,
}

#[derive(serde::Serialize)]
struct WireMessage {
    role: &'static str,
    content: Value,
    id: String,
    #[serde(rename = "providerOptions", skip_serializing_if = "Option::is_none")]
    provider_options: Option<Value>,
}

fn wire_message_fields(
    message: &ProjectedMessage,
    model: &str,
    pending: Option<PendingContext<'_>>,
) -> Result<WireMessage> {
    let mut provider_options = None;
    if let ProjectedContent::Assistant { calls, .. } = &message.content {
        let mut cursor = Map::new();
        if let Some(pending) = pending {
            cursor.insert(
                "pendingToolCallStartedAtMs".into(),
                json!(pending.started_at_ms),
            );
            cursor.insert(
                "pendingToolExecutionContracts".into(),
                Value::Object(
                    calls
                        .iter()
                        .map(|call| {
                            let mut contract = json!({
                                "toolCallId": call.call_id,
                                "outerToolName": call.name,
                                "toolIdentifier": tool_identifier(&call.name, pending.dynamic_tools),
                                "isDynamic": pending.dynamic_tools.contains(&call.name),
                                "allowedToolNames": pending.allowed_tools,
                            });
                            if let Some(error) = pending
                                .tool_calls
                                .and_then(|calls| {
                                    calls.iter().find(|candidate| candidate.call_id == call.call_id)
                                })
                                .and_then(|call| call.argument_error.as_deref())
                            {
                                contract["argumentError"] = Value::String(error.into());
                            }
                            (call.call_id.clone(), contract)
                        })
                        .collect(),
                ),
            );
        }
        if !cursor.is_empty() {
            provider_options = Some(json!({"cursor": cursor}));
        }
    }
    Ok(WireMessage {
        role: role_name(&message.role),
        content: wire_content(&message.role, &message.content, model)?,
        id: wire_message_id(message),
        provider_options,
    })
}

/// 序列化成客户端认得的字节形状。
///
/// 这里不能用 `serde_json::Value`：`serde_json` 未启用 `preserve_order` 时 `Map` 是
/// `BTreeMap`，输出按字典序，`content` 会排到 `role` 前面。客户端 `engine.cjs` 的
/// `Mb()` worktree reroot（`{"role":"user"` 前缀检查）与 `V7n()` 工具结果替换
/// （`{"role":"tool"` 前缀检查）都依赖 `role` 排在首字段，所以必须用字段顺序固定的
/// 结构体直接序列化。返回值给测试/解析用 `Value` 时仍走 `wire_message`。
pub(super) fn wire_message_bytes(
    message: &ProjectedMessage,
    model: &str,
    pending: Option<PendingContext<'_>>,
) -> Result<Vec<u8>> {
    serde_json::to_vec(&wire_message_fields(message, model, pending)?).map_err(Into::into)
}

pub(super) fn wire_message_string(
    message: &ProjectedMessage,
    model: &str,
    pending: Option<PendingContext<'_>>,
) -> Result<String> {
    serde_json::to_string(&wire_message_fields(message, model, pending)?).map_err(Into::into)
}

#[cfg(test)]
pub(super) fn wire_message(
    message: &ProjectedMessage,
    model: &str,
    pending: Option<PendingContext<'_>>,
) -> Result<Value> {
    serde_json::to_value(wire_message_fields(message, model, pending)?).map_err(Into::into)
}

fn tool_identifier(name: &str, dynamic_tools: &HashSet<String>) -> String {
    if dynamic_tools.contains(name) {
        return name.into();
    }
    match name {
        "CallMcpTool" | "CallDynamicTool" | "SembleSearch" | "SembleFindRelated" => "MCP".into(),
        "GetMcpTools" | "GetDynamicTools" => "GET_MCP_TOOLS".into(),
        "CreatePlan" => "CREATE_PLAN_V2".into(),
        "UpdateCurrentStep" => "COMMUNICATE_UPDATE".into(),
        _ => name
            .chars()
            .enumerate()
            .fold(String::new(), |mut value, (index, character)| {
                if index > 0 && character.is_ascii_uppercase() {
                    value.push('_');
                }
                value.push(character.to_ascii_uppercase());
                value
            }),
    }
}

fn wire_message_id(message: &ProjectedMessage) -> String {
    match &message.content {
        ProjectedContent::Assistant { .. } => "1".into(),
        ProjectedContent::ToolResult(result) => result.call_id.clone(),
        ProjectedContent::Parts(_) => message.message_id.clone(),
    }
}

fn wire_content(role: &Role, content: &ProjectedContent, model: &str) -> Result<Value> {
    // 官方 Cursor `toRedactedSystemMessage` 强制 `role: "system"` 的 `content` 必须是
    // 字符串（不能是数组），否则混合模式切回官方模型会被 InvalidCoreMessageError 拒。
    if *role == Role::System {
        let ProjectedContent::Parts(parts) = content else {
            return Err(Error::Protocol(
                "Cursor system message content must be text parts".into(),
            ));
        };
        let text = parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.as_str()),
                ContentPart::Document { .. } | ContentPart::Image { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Ok(Value::String(text));
    }
    Ok(match content {
        ProjectedContent::Parts(parts) => Value::Array(
            parts
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text } => json!({"type":"text", "text":text}),
                    ContentPart::Image { mime_type, data } => json!({
                        "type":"image",
                        "image": STANDARD.encode(data),
                        "mimeType": mime_type,
                    }),
                    ContentPart::Document {
                        mime_type,
                        data,
                        title,
                        ..
                    } => json!({
                        "type":"text",
                        "text": format!(
                            "[document{}: {} content is not representable in Cursor checkpoints; {} bytes omitted]",
                            title.as_deref().map(|title| format!(" \"{title}\"")).unwrap_or_default(),
                            mime_type,
                            data.len()
                        ),
                    }),
                })
                .collect(),
        ),
        ProjectedContent::Assistant {
            text,
            thinking,
            replay_state,
            calls,
        } => {
            let mut parts = Vec::new();
            let signatures = replay_state
                .as_ref()
                .map(encode_replay_signatures)
                .transpose()?
                .unwrap_or_default();
            if !thinking.is_empty() || !signatures.is_empty() {
                if signatures.len() <= 1 {
                    let mut reasoning = json!({
                        "type": "reasoning",
                        "text": thinking,
                        "providerOptions": {"cursor": {"modelName": model}},
                    });
                    if let Some(signature) = signatures.first() {
                        reasoning["signature"] = Value::String(signature.clone());
                    }
                    parts.push(reasoning);
                } else {
                    // 多段 opaque 签名：一段一个 reasoning 分片，签名原样逐字节保留。
                    // 思考正文挂在第一片上，hydrate 时按序拼回去。
                    for (index, signature) in signatures.iter().enumerate() {
                        parts.push(json!({
                            "type": "reasoning",
                            "text": if index == 0 { thinking.clone() } else { String::new() },
                            "signature": signature,
                            "providerOptions": {"cursor": {"modelName": model}},
                        }));
                    }
                }
            }
            if !text.is_empty() {
                parts.push(json!({"type":"text", "text":text}));
            }
            parts.extend(calls.iter().map(|call| {
                json!({
                    "type": "tool-call",
                    "toolCallId": call.call_id,
                    "toolName": call.name,
                    "args": call.arguments,
                })
            }));
            Value::Array(parts)
        }
        ProjectedContent::ToolResult(result) => json!([{
            "type": "tool-result",
            "toolCallId": result.call_id,
            "toolName": result.name,
            "result": result.content,
            "experimental_content": [{"type":"text", "text":result.content}],
            "isError": result.is_error,
        }]),
    })
}

/// 要写进 `reasoning` 分片的签名列表。
///
/// `cursor_opaque` 可能是多段（每段一个原样字符串），其余来源永远是一个信封串：
/// `anthropic` / `openai_responses` 的多个推理段已经在解码时合并进同一个 `value`，
/// 整体 base64 回放即可。
fn encode_replay_signatures(
    replay_state: &crate::model::ProviderReplayState,
) -> Result<Vec<String>> {
    let segments = replay_state.opaque_segments();
    if segments.len() > 1 {
        return Ok(segments);
    }
    Ok(vec![encode_replay_state(replay_state)?])
}

fn encode_replay_state(replay_state: &crate::model::ProviderReplayState) -> Result<String> {
    if replay_state.provider_kind == "cursor_opaque" {
        // 单段签名保持原来的字符串形态；多段已由 `encode_replay_signatures` 拆开。
        return match &replay_state.value {
            Value::String(segment) => Ok(segment.clone()),
            _ => replay_state
                .opaque_segments()
                .first()
                .cloned()
                .ok_or_else(|| {
                    Error::Protocol("Cursor opaque replay state is not a string".into())
                }),
        };
    }
    Ok(format!(
        "{REPLAY_ENVELOPE_PREFIX}{}",
        STANDARD.encode(serde_json::to_vec(replay_state)?)
    ))
}

fn role_name(role: &Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}
