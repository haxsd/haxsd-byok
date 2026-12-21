//! Gemini REST wire 协议编解码与结构归一化，桥接到 `haxsd-byok` 核心 `ModelRequest` / `ModelEvent`。
//!
//! 关键不变量：
//! - 发往客户端的 `thoughtSignature` 永远只写标准 base64 占位符 `PLACEHOLDER_THOUGHT_SIGNATURE`；
//! - 解析请求时同时兼容 `role: "user"` 与 `role: "model"` 中的 `functionResponse`
//!   （Antigravity Desktop 会把工具执行结果回放成相邻的 `role: "model"` content）；
//! - 严格校验工具调用与结果的紧邻配对，孤立调用/结果转为纯文本摘要以保留上下文且避免上游 400；
//! - 截断或非法工具调用参数绝不下发给客户端；
//! - 历史助手轮次的真实推理/思考状态仅从进程内存 `ReplayCache` 回填，零落盘、永不进 wire。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::antigravity_executor::catalog::ExecutorCatalogModel;
use crate::antigravity_executor::replay_cache::ReplayCache;
use crate::model::{
    ClientRequestOptions, ContentPart, ModelRequest, ModelSpec, ProjectedContent, ProjectedMessage,
    PromptSpec, ProviderReplayState, ReasoningSpec, Role, ToolCallContent, ToolDefinition,
    ToolMetadata, ToolResultContent, Usage,
};
use crate::provider::{FinishReason, ModelEvent};
use crate::Error;

/// 官方客户端可接受的标准 base64 占位签名（`base64("skip_thought_signature_validator")`）
pub const PLACEHOLDER_THOUGHT_SIGNATURE: &str = "c2tpcF90aG91Z2h0X3NpZ25hdHVyZV92YWxpZGF0b3I=";

const MAX_TOOL_RESPONSE_DEPTH: usize = 4;
const ORPHAN_CALL_ARGS_MAX_CHARS: usize = 300;
const ORPHAN_RESULT_MAX_CHARS: usize = 2000;

pub type ReplayRecord = (String, Vec<(String, String, String)>, ProviderReplayState);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GeminiAction {
    Stream,
    Generate,
    CountTokens,
}

/// 解析 `/v1beta/models/<id>:action`、`/v1/models/<id>:action` 或 `/models/<id>:action`
pub fn parse_action_path(path: &str) -> Option<(String, GeminiAction)> {
    let trimmed = path.trim_start_matches('/');
    let rest = if let Some(idx) = trimmed.find("v1beta/models/") {
        &trimmed[idx + "v1beta/models/".len()..]
    } else if let Some(idx) = trimmed.find("v1/models/") {
        &trimmed[idx + "v1/models/".len()..]
    } else if let Some(after) = trimmed.strip_prefix("models/") {
        after
    } else {
        let idx = trimmed.find("models/")?;
        &trimmed[idx + "models/".len()..]
    };

    let (raw_model, raw_action) = rest.rsplit_once(':')?;
    let model = raw_model.trim();
    if model.is_empty() {
        return None;
    }
    let action = match raw_action.trim() {
        "streamGenerateContent" => GeminiAction::Stream,
        "generateContent" => GeminiAction::Generate,
        "countTokens" => GeminiAction::CountTokens,
        _ => return None,
    };
    Some((model.to_string(), action))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiGenerateRequest {
    #[serde(default, alias = "system_instruction")]
    pub system_instruction: Option<Value>,
    #[serde(default)]
    pub contents: Vec<Value>,
    #[serde(default)]
    pub tools: Vec<Value>,
    #[serde(default, alias = "tool_config")]
    pub tool_config: Option<Value>,
    #[serde(default, alias = "generation_config")]
    pub generation_config: Option<Value>,
}

/// 解析并归一化 Gemini 请求体（含工具 Schema、toolConfig、stopSequences、多模态图片与 `role: "model"` 工具结果回放），
/// 并转换为 `haxsd-byok` 核心 `ModelRequest`。
pub fn parse_gemini_request(
    raw: &[u8],
    selected_model_id: &str,
    meta: &ExecutorCatalogModel,
    replay_cache: &ReplayCache,
) -> crate::Result<ModelRequest> {
    let req: GeminiGenerateRequest = serde_json::from_slice(raw)
        .map_err(|error| Error::Protocol(format!("Invalid Gemini JSON payload: {error}")))?;

    let instructions = req
        .system_instruction
        .as_ref()
        .map(extract_plain_text)
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_default();

    let tools = parse_tools(&req.tools);
    let tool_choice = req.tool_config.as_ref().and_then(parse_tool_choice);

    let mut temperature = None;
    let mut top_p = None;
    let mut requested_max_output_tokens: Option<u64> = None;
    let mut stop_sequences = Vec::new();
    if let Some(gen_cfg) = req.generation_config.as_ref().and_then(Value::as_object) {
        if let Some(value) = gen_cfg.get("temperature").and_then(Value::as_f64) {
            temperature = Some(value);
        }
        if let Some(value) = gen_cfg
            .get("topP")
            .or_else(|| gen_cfg.get("top_p"))
            .and_then(Value::as_f64)
        {
            top_p = Some(value);
        }
        if let Some(value) = gen_cfg
            .get("maxOutputTokens")
            .or_else(|| gen_cfg.get("max_output_tokens"))
            .and_then(Value::as_u64)
        {
            if value >= 256 {
                requested_max_output_tokens = Some(value.clamp(256, 262_144));
            }
        }
        if let Some(stops) = gen_cfg
            .get("stopSequences")
            .or_else(|| gen_cfg.get("stop_sequences"))
            .and_then(Value::as_array)
        {
            for stop in stops {
                if let Some(text) = stop.as_str() {
                    if !text.is_empty() {
                        stop_sequences.push(text.to_string());
                    }
                }
            }
        }
    }

    let effective_max_output_tokens = match (requested_max_output_tokens, meta.max_output_tokens) {
        (Some(requested), Some(configured)) => {
            Some(requested.min(configured.max(256)).clamp(256, 262_144))
        }
        (Some(requested), None) => Some(requested.clamp(256, 262_144)),
        (None, Some(configured)) => Some(configured.clamp(256, 262_144)),
        (None, None) => None,
    };

    let history = parse_contents(&req.contents, meta.supports_images, replay_cache);

    let mut model = ModelSpec::new(selected_model_id.to_owned());
    model.display_name = Some(meta.display_name.clone());
    model.max_output_tokens = effective_max_output_tokens;
    model.context_window_tokens = Some(meta.context_window.clamp(4_096, 10_000_000));
    model.stop_sequences = stop_sequences;
    if selected_model_id.starts_with(crate::plugin::ADAPTER_ID_PREFIX) {
        model.reasoning = ReasoningSpec {
            enabled: Some(meta.supports_thinking),
            effort: (!meta.reasoning_effort.trim().is_empty())
                .then(|| meta.reasoning_effort.trim().to_ascii_lowercase()),
            ..Default::default()
        };
    }
    model.client = Box::new(ClientRequestOptions {
        tool_choice,
        temperature,
        top_p,
        ..Default::default()
    });

    Ok(ModelRequest {
        prompt: PromptSpec {
            instructions,
            tools,
        },
        model,
        history,
    })
}

fn parse_tool_choice(val: &Value) -> Option<Value> {
    let fcc = val
        .get("functionCallingConfig")
        .or_else(|| val.get("function_calling_config"))
        .and_then(Value::as_object)?;
    let mode = fcc
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    match mode.as_str() {
        "NONE" => Some(json!({ "type": "none" })),
        "AUTO" => Some(json!({ "type": "auto" })),
        "ANY" => {
            let allowed = fcc
                .get("allowedFunctionNames")
                .or_else(|| fcc.get("allowed_function_names"))
                .and_then(Value::as_array);
            if let Some(list) = allowed {
                if list.len() == 1 {
                    if let Some(name) = list[0].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        return Some(json!({ "type": "tool", "name": name }));
                    }
                }
            }
            Some(json!({ "type": "any" }))
        }
        _ => None,
    }
}

/// 本地估算 Token 数（不转发外部服务）
pub fn estimate_tokens(raw: &[u8]) -> u64 {
    let chars = std::str::from_utf8(raw).map_or(raw.len(), |text| text.chars().count());
    ((chars as u64) / 4).max(1)
}

fn extract_plain_text(val: &Value) -> String {
    if let Some(text) = val.as_str() {
        return text.to_string();
    }
    let Some(parts) = val.get("parts").and_then(Value::as_array) else {
        return String::new();
    };
    let mut out = String::new();
    for part in parts {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

fn parse_tools(raw_tools: &[Value]) -> Vec<ToolDefinition> {
    let mut tools = Vec::new();
    for tool in raw_tools {
        let Some(decls) = tool
            .get("functionDeclarations")
            .or_else(|| tool.get("function_declarations"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for decl in decls {
            let Some(name) = decl.get("name").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let description = decl
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let raw_schema = decl
                .get("parametersJsonSchema")
                .or_else(|| decl.get("parameters_json_schema"))
                .or_else(|| decl.get("parameters"))
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            let mut parameters = normalize_json_schema(raw_schema);
            if let Some(obj) = parameters.as_object_mut() {
                obj.entry("type".to_string())
                    .or_insert_with(|| json!("object"));
                if obj.get("type").and_then(Value::as_str) == Some("object")
                    && !obj.contains_key("properties")
                {
                    obj.insert("properties".to_string(), json!({}));
                }
            } else {
                parameters = json!({ "type": "object", "properties": {} });
            }
            tools.push(ToolDefinition {
                name: name.to_string(),
                description,
                parameters,
                metadata: ToolMetadata::default(),
            });
        }
    }
    tools
}

fn normalize_json_schema(val: Value) -> Value {
    match val {
        Value::Object(mut map) => {
            for kw in [
                "$schema",
                "$id",
                "propertyOrdering",
                "nullable",
                "example",
                "examples",
            ] {
                map.remove(kw);
            }

            if let Some(Value::String(fmt)) = map.get("format") {
                if matches!(
                    fmt.trim().to_ascii_lowercase().as_str(),
                    "enum" | "int32" | "int64" | "float" | "double"
                ) {
                    map.remove("format");
                }
            }

            if let Some(type_val) = map.get("type").cloned() {
                match type_val {
                    Value::String(text) => {
                        let lower = text.trim().to_ascii_lowercase();
                        let resolved = if lower.is_empty() || lower == "type_unspecified" {
                            "string".to_string()
                        } else {
                            lower
                        };
                        map.insert("type".to_string(), Value::String(resolved));
                    }
                    Value::Array(arr) => {
                        let picked = arr
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|text| text.trim().to_ascii_lowercase())
                            .find(|text| {
                                !text.is_empty() && text != "null" && text != "type_unspecified"
                            })
                            .unwrap_or_else(|| "string".to_string());
                        map.insert("type".to_string(), Value::String(picked));
                    }
                    _ => {}
                }
            }

            for key in [
                "minItems",
                "maxItems",
                "minLength",
                "maxLength",
                "minProperties",
                "maxProperties",
            ] {
                if let Some(Value::String(text)) = map.get(key) {
                    if let Ok(value) = text.parse::<u64>() {
                        map.insert(key.to_string(), json!(value));
                    }
                }
            }

            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                if let Some(child) = map.remove(&key) {
                    let normalized = if key == "properties" {
                        normalize_properties_map(child)
                    } else {
                        normalize_json_schema(child)
                    };
                    map.insert(key, normalized);
                }
            }

            let schema_type = map.get("type").and_then(Value::as_str).map(str::to_string);
            if schema_type.as_deref() == Some("array") && !map.contains_key("items") {
                map.insert("items".to_string(), json!({ "type": "string" }));
            }
            if schema_type.as_deref() == Some("object")
                && !map.contains_key("properties")
                && !map.contains_key("additionalProperties")
            {
                map.insert("properties".to_string(), json!({}));
            }

            if let Some(Value::Array(req_arr)) = map.remove("required") {
                let prop_keys: Option<HashSet<String>> = map
                    .get("properties")
                    .and_then(Value::as_object)
                    .filter(|props| !props.is_empty())
                    .map(|props| props.keys().cloned().collect());
                let mut seen = HashSet::new();
                let mut cleaned = Vec::new();
                for item in req_arr {
                    if let Some(name) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        let allowed = prop_keys.as_ref().is_none_or(|keys| keys.contains(name));
                        if allowed && seen.insert(name.to_string()) {
                            cleaned.push(Value::String(name.to_string()));
                        }
                    }
                }
                if !cleaned.is_empty() {
                    map.insert("required".to_string(), Value::Array(cleaned));
                }
            }

            Value::Object(map)
        }
        Value::Array(arr) => Value::Array(arr.into_iter().map(normalize_json_schema).collect()),
        other => other,
    }
}

fn normalize_properties_map(val: Value) -> Value {
    let Value::Object(props) = val else {
        return normalize_json_schema(val);
    };
    let mut out = serde_json::Map::with_capacity(props.len());
    for (prop_name, prop_schema) in props {
        let mut normalized = normalize_json_schema(prop_schema);
        if let Some(obj) = normalized.as_object_mut() {
            let has_type_or_combinator = obj.contains_key("type")
                || obj.contains_key("anyOf")
                || obj.contains_key("oneOf")
                || obj.contains_key("allOf")
                || obj.contains_key("enum")
                || obj.contains_key("$ref")
                || obj.contains_key("properties")
                || obj.contains_key("items");
            if !has_type_or_combinator {
                obj.insert("type".to_string(), json!("string"));
            }
        }
        out.insert(prop_name, normalized);
    }
    Value::Object(out)
}

fn is_valid_tool_call_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn normalize_tool_call_id(raw: &str, map: &mut HashMap<String, String>, seq: &mut usize) -> String {
    let trimmed = raw.trim();
    if is_valid_tool_call_id(trimmed) {
        return trimmed.to_string();
    }
    if let Some(existing) = map.get(trimmed) {
        return existing.clone();
    }
    *seq += 1;
    let mut hasher = Sha256::new();
    hasher.update(trimmed.as_bytes());
    let digest = hex::encode(&hasher.finalize()[..4]);
    let normalized = format!("tc_{}_{}", *seq, digest);
    map.insert(trimmed.to_string(), normalized.clone());
    normalized
}

fn canonical_image_mime(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        _ => None,
    }
}

fn sanitize_function_call_args(args: Option<&Value>) -> String {
    match args {
        Some(Value::Object(obj)) => serde_json::to_string(obj).unwrap_or_else(|_| "{}".to_string()),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                "{}".to_string()
            } else if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
                serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".to_string())
            } else {
                "{}".to_string()
            }
        }
        _ => "{}".to_string(),
    }
}

enum RawMessage {
    User(Vec<ContentPart>),
    Assistant {
        text: String,
        thinking: String,
        tool_calls: Vec<RawToolCall>,
    },
    ToolResult {
        call_id: String,
        name: String,
        output: String,
    },
}

struct RawToolCall {
    call_id: String,
    name: String,
    arguments_json: String,
}

fn parse_contents(
    contents: &[Value],
    allow_images: bool,
    replay_cache: &ReplayCache,
) -> Vec<ProjectedMessage> {
    let mut raw_messages = Vec::new();
    let mut pending_call_ids: VecDeque<(String, String)> = VecDeque::new();
    let mut call_id_map: HashMap<String, String> = HashMap::new();
    let mut generated_id_seq = 0usize;
    let mut orphan_resp_seq = 0usize;
    let mut normalized_id_seq = 0usize;

    for item in contents {
        let role = item
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_ascii_lowercase();
        let Some(parts) = item.get("parts").and_then(Value::as_array) else {
            continue;
        };

        let mut user_parts = Vec::new();
        let mut assistant_text = String::new();
        let mut assistant_thinking = String::new();
        let mut assistant_calls = Vec::new();
        let mut tool_results = Vec::new();

        for part in parts {
            if let Some(resp) = part
                .get("functionResponse")
                .or_else(|| part.get("function_response"))
            {
                let name = resp
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let explicit_id = resp
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(|raw| {
                        normalize_tool_call_id(raw, &mut call_id_map, &mut normalized_id_seq)
                    });
                let call_id = if let Some(id) = explicit_id {
                    if let Some(pos) = pending_call_ids.iter().position(|(cid, _)| cid == &id) {
                        pending_call_ids.remove(pos);
                    }
                    id
                } else if let Some(pos) = pending_call_ids.iter().position(|(_, n)| n == &name) {
                    pending_call_ids
                        .remove(pos)
                        .map(|(cid, _)| cid)
                        .unwrap_or_default()
                } else if let Some((cid, _)) = pending_call_ids.pop_front() {
                    cid
                } else {
                    orphan_resp_seq += 1;
                    format!("orphan_resp_{orphan_resp_seq}")
                };
                let output = extract_tool_response_text(resp, 0);
                tool_results.push(RawMessage::ToolResult {
                    call_id,
                    name,
                    output,
                });
                continue;
            }

            if let Some(call) = part
                .get("functionCall")
                .or_else(|| part.get("function_call"))
            {
                let name = call
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if name.is_empty() {
                    continue;
                }
                let raw_call_id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        generated_id_seq += 1;
                        format!("call_{generated_id_seq}")
                    });
                let call_id =
                    normalize_tool_call_id(&raw_call_id, &mut call_id_map, &mut normalized_id_seq);
                let arguments_json = sanitize_function_call_args(call.get("args"));
                pending_call_ids.push_back((call_id.clone(), name.clone()));
                assistant_calls.push(RawToolCall {
                    call_id,
                    name,
                    arguments_json,
                });
                continue;
            }

            if part.get("thought").and_then(Value::as_bool) == Some(true) {
                if role == "model" {
                    if let Some(thought_text) = part.get("text").and_then(Value::as_str) {
                        if !thought_text.trim().is_empty() {
                            if !assistant_thinking.is_empty() && !assistant_thinking.ends_with('\n')
                            {
                                assistant_thinking.push('\n');
                            }
                            assistant_thinking.push_str(thought_text);
                        }
                    }
                }
                continue;
            }

            if let Some(text) = part.get("text").and_then(Value::as_str) {
                if role == "model" {
                    assistant_text.push_str(text);
                } else if !text.is_empty() {
                    user_parts.push(ContentPart::Text {
                        text: text.to_string(),
                    });
                }
                continue;
            }

            if let Some(inline) = part.get("inlineData").or_else(|| part.get("inline_data")) {
                let mime = inline
                    .get("mimeType")
                    .or_else(|| inline.get("mime_type"))
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream");
                let cleaned_b64: String = inline
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .filter(|ch| !ch.is_ascii_whitespace())
                    .collect();
                if let Some(canon_mime) = canonical_image_mime(mime).filter(|_| allow_images) {
                    if !cleaned_b64.is_empty() {
                        match STANDARD.decode(&cleaned_b64) {
                            Ok(data) if !data.is_empty() => {
                                user_parts.push(ContentPart::Image {
                                    mime_type: canon_mime.to_string(),
                                    data,
                                });
                            }
                            _ => {
                                user_parts.push(ContentPart::Text {
                                    text: format!("[Attachment {mime} omitted by executor policy]"),
                                });
                            }
                        }
                    }
                } else if !cleaned_b64.is_empty() {
                    user_parts.push(ContentPart::Text {
                        text: format!("[Attachment {mime} omitted by executor policy]"),
                    });
                }
                continue;
            }

            if let Some(file_data) = part.get("fileData").or_else(|| part.get("file_data")) {
                let mime = file_data
                    .get("mimeType")
                    .or_else(|| file_data.get("mime_type"))
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream");
                user_parts.push(ContentPart::Text {
                    text: format!("[Attachment {mime} omitted by executor policy]"),
                });
            }
        }

        if role == "model" {
            if !assistant_text.is_empty() || !assistant_calls.is_empty() {
                raw_messages.push(RawMessage::Assistant {
                    text: assistant_text,
                    thinking: assistant_thinking,
                    tool_calls: assistant_calls,
                });
            }
            raw_messages.extend(tool_results);
        } else {
            raw_messages.extend(tool_results);
            if !user_parts.is_empty() {
                raw_messages.push(RawMessage::User(user_parts));
            }
        }
    }

    sanitize_tool_history(raw_messages, replay_cache)
}

fn extract_tool_response_text(resp: &Value, depth: usize) -> String {
    let mut chunks = Vec::new();
    let main = unwrap_tool_response(resp.get("response"));
    if !main.is_empty() {
        chunks.push(main);
    }
    if depth < MAX_TOOL_RESPONSE_DEPTH {
        if let Some(nested_parts) = resp.get("parts").and_then(Value::as_array) {
            for nested_part in nested_parts {
                if let Some(text) = nested_part.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        chunks.push(text.to_string());
                    }
                } else if let Some(inline) = nested_part
                    .get("inlineData")
                    .or_else(|| nested_part.get("inline_data"))
                {
                    let mime = inline
                        .get("mimeType")
                        .or_else(|| inline.get("mime_type"))
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream");
                    chunks.push(format!("[Nested attachment {mime}]"));
                } else if let Some(nested_resp) = nested_part
                    .get("functionResponse")
                    .or_else(|| nested_part.get("function_response"))
                {
                    let sub = extract_tool_response_text(nested_resp, depth + 1);
                    if !sub.is_empty() {
                        chunks.push(sub);
                    }
                }
            }
        }
    }
    chunks.join("\n")
}

fn unwrap_tool_response(response: Option<&Value>) -> String {
    let Some(val) = response else {
        return String::new();
    };
    if let Some(obj) = val.as_object() {
        if obj.len() == 1 {
            if let Some(Value::String(output)) = obj.get("output") {
                return output.clone();
            }
            if let Some(Value::String(result)) = obj.get("result") {
                return result.clone();
            }
        }
    }
    if let Some(text) = val.as_str() {
        return text.to_string();
    }
    serde_json::to_string(val).unwrap_or_default()
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

/// 保证每个 `Assistant.tool_calls` 与紧随其后的 `ToolResult` 严格一一紧邻配对；
/// 孤立的工具调用与孤立的工具结果一律转为可读纯文本（不丢上下文、不触发上游 HTTP 400），
/// 同时从内存 `ReplayCache` 回填历史助手轮次的 `ProviderReplayState`。
fn sanitize_tool_history(
    messages: Vec<RawMessage>,
    replay_cache: &ReplayCache,
) -> Vec<ProjectedMessage> {
    let mut out = Vec::with_capacity(messages.len());
    let mut index = 0;
    let mut message_seq = 0usize;

    let next_message_id = |seq: &mut usize| {
        let id = format!("msg-{}", *seq);
        *seq += 1;
        id
    };

    while index < messages.len() {
        match &messages[index] {
            RawMessage::Assistant {
                text,
                thinking,
                tool_calls,
            } if !tool_calls.is_empty() => {
                let mut adj_end = index + 1;
                while adj_end < messages.len()
                    && matches!(messages[adj_end], RawMessage::ToolResult { .. })
                {
                    adj_end += 1;
                }

                let mut adj_results_by_id: HashMap<String, VecDeque<(String, String)>> =
                    HashMap::new();
                let mut adj_order: Vec<(String, String, String)> = Vec::new();
                for msg in &messages[index + 1..adj_end] {
                    if let RawMessage::ToolResult {
                        call_id,
                        name,
                        output,
                    } = msg
                    {
                        adj_results_by_id
                            .entry(call_id.clone())
                            .or_default()
                            .push_back((name.clone(), output.clone()));
                        adj_order.push((call_id.clone(), name.clone(), output.clone()));
                    }
                }

                let mut matched_calls: Vec<ToolCallContent> = Vec::new();
                let mut matched_results: Vec<ProjectedMessage> = Vec::new();
                let mut next_text = text.clone();
                let mut consumed_counts: HashMap<String, usize> = HashMap::new();

                for tool_call in tool_calls {
                    if let Some(queue) = adj_results_by_id.get_mut(&tool_call.call_id) {
                        if let Some((res_name, res_output)) = queue.pop_front() {
                            *consumed_counts
                                .entry(tool_call.call_id.clone())
                                .or_insert(0) += 1;
                            let call_index = matched_calls.len();
                            let arguments =
                                serde_json::from_str::<Value>(&tool_call.arguments_json)
                                    .unwrap_or_else(|_| json!({}));
                            matched_calls.push(ToolCallContent {
                                index: call_index,
                                call_id: tool_call.call_id.clone(),
                                name: tool_call.name.clone(),
                                arguments,
                            });
                            matched_results.push(ProjectedMessage {
                                message_id: next_message_id(&mut message_seq),
                                role: Role::Tool,
                                content: ProjectedContent::ToolResult(ToolResultContent {
                                    call_id: tool_call.call_id.clone(),
                                    name: res_name,
                                    content: res_output,
                                    is_error: false,
                                    image: None,
                                    provider_parts: Vec::new(),
                                }),
                            });
                            continue;
                        }
                    }
                    if !next_text.is_empty() && !next_text.ends_with('\n') {
                        next_text.push('\n');
                    }
                    next_text.push_str(&format!(
                        "[Earlier tool call {}({})]",
                        tool_call.name,
                        truncate_chars(&tool_call.arguments_json, ORPHAN_CALL_ARGS_MAX_CHARS)
                    ));
                }

                let tuples: Vec<(String, String, String)> = matched_calls
                    .iter()
                    .map(|call| {
                        (
                            call.call_id.clone(),
                            call.name.clone(),
                            serde_json::to_string(&call.arguments)
                                .unwrap_or_else(|_| "{}".to_string()),
                        )
                    })
                    .collect();
                let replay_state = replay_cache.lookup(&next_text, &tuples);

                if !next_text.is_empty() || !matched_calls.is_empty() {
                    out.push(ProjectedMessage {
                        message_id: next_message_id(&mut message_seq),
                        role: Role::Assistant,
                        content: ProjectedContent::Assistant {
                            text: next_text,
                            thinking: thinking.clone(),
                            replay_state,
                            calls: matched_calls,
                        },
                    });
                }
                out.extend(matched_results);

                let mut skipped_so_far: HashMap<String, usize> = HashMap::new();
                for (cid, res_name, res_output) in adj_order {
                    let target_skip = consumed_counts.get(&cid).copied().unwrap_or(0);
                    let seen = skipped_so_far.entry(cid).or_insert(0);
                    if *seen < target_skip {
                        *seen += 1;
                    } else {
                        out.push(ProjectedMessage {
                            message_id: next_message_id(&mut message_seq),
                            role: Role::User,
                            content: ProjectedContent::Parts(vec![ContentPart::Text {
                                text: format!(
                                    "[Earlier tool result ({res_name}): {}]",
                                    truncate_chars(res_output.trim(), ORPHAN_RESULT_MAX_CHARS)
                                ),
                            }]),
                        });
                    }
                }

                index = adj_end;
            }
            RawMessage::Assistant {
                text,
                thinking,
                tool_calls: _,
            } => {
                if !text.is_empty() {
                    let replay_state = replay_cache.lookup(text, &[]);
                    out.push(ProjectedMessage {
                        message_id: next_message_id(&mut message_seq),
                        role: Role::Assistant,
                        content: ProjectedContent::Assistant {
                            text: text.clone(),
                            thinking: thinking.clone(),
                            replay_state,
                            calls: Vec::new(),
                        },
                    });
                }
                index += 1;
            }
            RawMessage::ToolResult { name, output, .. } => {
                out.push(ProjectedMessage {
                    message_id: next_message_id(&mut message_seq),
                    role: Role::User,
                    content: ProjectedContent::Parts(vec![ContentPart::Text {
                        text: format!(
                            "[Earlier tool result ({name}): {}]",
                            truncate_chars(output.trim(), ORPHAN_RESULT_MAX_CHARS)
                        ),
                    }]),
                });
                index += 1;
            }
            RawMessage::User(parts) => {
                out.push(ProjectedMessage {
                    message_id: next_message_id(&mut message_seq),
                    role: Role::User,
                    content: ProjectedContent::Parts(parts.clone()),
                });
                index += 1;
            }
        }
    }

    out
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiPartOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function_call: Option<GeminiFunctionCallOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct GeminiFunctionCallOut {
    pub name: String,
    pub args: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiContentOut {
    pub role: &'static str,
    pub parts: Vec<GeminiPartOut>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiCandidateOut {
    pub content: GeminiContentOut,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<&'static str>,
    pub index: u32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiUsageOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_token_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates_token_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_token_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_content_token_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thoughts_token_count: Option<u64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiResponseOut {
    pub candidates: Vec<GeminiCandidateOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_metadata: Option<GeminiUsageOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
}

#[derive(Default)]
struct PendingTool {
    call_id: String,
    name: String,
    arguments: String,
}

pub struct GeminiStreamBuilder {
    text: String,
    thinking: String,
    tools: BTreeMap<usize, PendingTool>,
    usage: Option<Usage>,
    finish: FinishReason,
    response_id: Option<String>,
    replay_state: Option<ProviderReplayState>,
}

impl Default for GeminiStreamBuilder {
    fn default() -> Self {
        Self {
            text: String::new(),
            thinking: String::new(),
            tools: BTreeMap::new(),
            usage: None,
            finish: FinishReason::Stop,
            response_id: None,
            replay_state: None,
        }
    }
}

impl GeminiStreamBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply(&mut self, event: ModelEvent) -> Vec<GeminiResponseOut> {
        match event {
            ModelEvent::Start { model_call_id } => {
                if !model_call_id.is_empty() {
                    self.response_id = Some(model_call_id);
                }
                Vec::new()
            }
            ModelEvent::TextStart | ModelEvent::TextEnd => Vec::new(),
            ModelEvent::TextDelta(text) if !text.is_empty() => {
                self.text.push_str(&text);
                vec![self.chunk(vec![GeminiPartOut {
                    text: Some(text),
                    ..Default::default()
                }])]
            }
            ModelEvent::ThinkingStart | ModelEvent::ThinkingEnd => Vec::new(),
            ModelEvent::ThinkingDelta(text) if !text.is_empty() => {
                self.thinking.push_str(&text);
                vec![self.chunk(vec![GeminiPartOut {
                    text: Some(text),
                    thought: Some(true),
                    ..Default::default()
                }])]
            }
            // Anthropic 思考块签名只用于内部 ReplayCache，绝不透传到客户端 wire
            ModelEvent::ThinkingSignature(_) => Vec::new(),
            ModelEvent::ToolCallStart {
                index,
                call_id,
                name,
            } => {
                let entry = self.tools.entry(index).or_default();
                if !call_id.is_empty()
                    && (entry.call_id.is_empty() || entry.call_id.starts_with("call_"))
                {
                    entry.call_id = call_id;
                }
                if !name.is_empty() && entry.name.is_empty() {
                    entry.name = name;
                }
                Vec::new()
            }
            ModelEvent::ToolCallArgumentsDelta { index, delta } => {
                let entry = self.tools.entry(index).or_default();
                entry.arguments.push_str(&delta);
                Vec::new()
            }
            ModelEvent::ToolCallEnd { .. } => Vec::new(),
            ModelEvent::ProviderReplayState(state) => {
                self.replay_state = Some(match self.replay_state.take() {
                    Some(existing) => existing.merged_with(state),
                    None => state,
                });
                Vec::new()
            }
            ModelEvent::ContextManagement(_) => Vec::new(),
            ModelEvent::Usage(usage) => {
                self.usage = Some(usage);
                Vec::new()
            }
            ModelEvent::StopSequence(_) => Vec::new(),
            ModelEvent::Done(reason) => {
                self.finish = reason;
                Vec::new()
            }
            ModelEvent::TextDelta(_) | ModelEvent::ThinkingDelta(_) => Vec::new(),
        }
    }

    pub fn replay_record(&self) -> Option<ReplayRecord> {
        let state = self.replay_state.clone()?;
        let tool_calls = if self.finish == FinishReason::Length {
            Vec::new()
        } else {
            self.tools
                .values()
                .filter(|tool| !tool.name.trim().is_empty())
                .filter_map(|tool| {
                    let args = parse_tool_arguments(&tool.arguments)?;
                    Some((
                        tool.call_id.clone(),
                        tool.name.clone(),
                        serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string()),
                    ))
                })
                .collect::<Vec<_>>()
        };
        Some((self.text.clone(), tool_calls, state))
    }

    pub fn finish(&self) -> GeminiResponseOut {
        GeminiResponseOut {
            candidates: vec![GeminiCandidateOut {
                content: GeminiContentOut {
                    role: "model",
                    parts: self.tool_parts(),
                },
                finish_reason: Some(map_finish_reason(self.finish)),
                index: 0,
            }],
            usage_metadata: self.usage.as_ref().map(map_usage),
            response_id: self.response_id.clone(),
        }
    }

    pub fn into_non_streaming(self) -> GeminiResponseOut {
        let mut parts = Vec::new();
        if !self.thinking.trim().is_empty() {
            parts.push(GeminiPartOut {
                text: Some(self.thinking.clone()),
                thought: Some(true),
                ..Default::default()
            });
        }
        if !self.text.is_empty() {
            parts.push(GeminiPartOut {
                text: Some(self.text.clone()),
                ..Default::default()
            });
        }
        parts.extend(self.tool_parts());
        GeminiResponseOut {
            candidates: vec![GeminiCandidateOut {
                content: GeminiContentOut {
                    role: "model",
                    parts,
                },
                finish_reason: Some(map_finish_reason(self.finish)),
                index: 0,
            }],
            usage_metadata: self.usage.as_ref().map(map_usage),
            response_id: self.response_id,
        }
    }

    fn chunk(&self, parts: Vec<GeminiPartOut>) -> GeminiResponseOut {
        GeminiResponseOut {
            candidates: vec![GeminiCandidateOut {
                content: GeminiContentOut {
                    role: "model",
                    parts,
                },
                finish_reason: None,
                index: 0,
            }],
            usage_metadata: None,
            response_id: self.response_id.clone(),
        }
    }

    fn tool_parts(&self) -> Vec<GeminiPartOut> {
        if self.finish == FinishReason::Length {
            return Vec::new();
        }
        self.tools
            .values()
            .filter(|tool| !tool.name.trim().is_empty())
            .filter_map(|tool| {
                let args = parse_tool_arguments(&tool.arguments)?;
                Some(GeminiPartOut {
                    function_call: Some(GeminiFunctionCallOut {
                        name: tool.name.clone(),
                        args,
                        id: (!tool.call_id.is_empty()).then(|| tool.call_id.clone()),
                    }),
                    thought_signature: Some(PLACEHOLDER_THOUGHT_SIGNATURE.to_string()),
                    ..Default::default()
                })
            })
            .collect()
    }
}

fn parse_tool_arguments(raw: &str) -> Option<Value> {
    if raw.trim().is_empty() {
        return Some(json!({}));
    }
    match serde_json::from_str::<Value>(raw).ok()? {
        Value::Object(map) => Some(Value::Object(map)),
        Value::Null => Some(json!({})),
        _ => None,
    }
}

fn map_finish_reason(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop | FinishReason::ToolUse => "STOP",
        FinishReason::Length => "MAX_TOKENS",
    }
}

fn map_usage(usage: &Usage) -> GeminiUsageOut {
    let prompt = usage.input_tokens;
    let total = usage.total_tokens.or_else(|| {
        Some(
            prompt
                .unwrap_or_default()
                .saturating_add(usage.output_tokens.unwrap_or_default()),
        )
    });
    GeminiUsageOut {
        prompt_token_count: prompt,
        candidates_token_count: usage.output_tokens,
        total_token_count: total,
        cached_content_token_count: usage.cache_read_tokens,
        thoughts_token_count: usage.reasoning_tokens,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_meta() -> ExecutorCatalogModel {
        ExecutorCatalogModel {
            slug_source: "deepseek-chat".into(),
            display_name: "DeepSeek V3".into(),
            context_window: 128_000,
            max_output_tokens: Some(8_192),
            supports_images: false,
            supports_thinking: true,
            reasoning_effort: "high".into(),
        }
    }

    #[test]
    fn parses_model_role_function_responses_tool_config_and_stops() {
        let meta = default_meta();
        let replay_cache = ReplayCache::new();
        let payload = serde_json::to_vec(&json!({
            "systemInstruction": { "parts": [{ "text": "You are an executor." }] },
            "tools": [{
                "functionDeclarations": [{
                    "name": "read_file",
                    "description": "Read a file",
                    "parameters": {
                        "$schema": "http://json-schema.org/draft-07/schema#",
                        "type": "OBJECT",
                        "propertyOrdering": ["path"],
                        "properties": {
                            "path": { "type": "STRING" },
                            "lines": { "type": "ARRAY", "minItems": "1", "items": { "type": "INTEGER" } }
                        },
                        "required": ["path"]
                    }
                }]
            }],
            "toolConfig": {
                "functionCallingConfig": {
                    "mode": "ANY",
                    "allowedFunctionNames": ["read_file"]
                }
            },
            "generationConfig": {
                "stopSequences": ["END_MARKER"]
            },
            "contents": [
                { "role": "user", "parts": [{ "text": "Read foo.rs" }] },
                { "role": "model", "parts": [
                    { "text": "thinking...", "thought": true },
                    { "functionCall": { "name": "read_file", "args": { "path": "foo.rs" }, "id": "c1" }, "thoughtSignature": PLACEHOLDER_THOUGHT_SIGNATURE }
                ]},
                { "role": "model", "parts": [
                    { "functionResponse": { "name": "read_file", "id": "c1", "response": { "output": "fn main() {}" } } }
                ]}
            ]
        }))
        .unwrap();

        let req = parse_gemini_request(&payload, "model-hash", &meta, &replay_cache).unwrap();
        assert_eq!(req.prompt.instructions, "You are an executor.");
        assert_eq!(
            req.model.client.tool_choice,
            Some(json!({ "type": "tool", "name": "read_file" }))
        );
        assert_eq!(req.model.stop_sequences, vec!["END_MARKER".to_string()]);
        assert_eq!(req.prompt.tools.len(), 1);
        assert_eq!(req.prompt.tools[0].parameters["type"], "object");
        assert!(req.prompt.tools[0].parameters.get("$schema").is_none());
        assert!(req.prompt.tools[0]
            .parameters
            .get("propertyOrdering")
            .is_none());
        assert_eq!(
            req.prompt.tools[0].parameters["properties"]["path"]["type"],
            "string"
        );
        assert_eq!(
            req.prompt.tools[0].parameters["properties"]["lines"]["minItems"],
            1
        );

        assert_eq!(req.history.len(), 3);
        match &req.history[2].content {
            ProjectedContent::ToolResult(result) => {
                assert_eq!(result.call_id, "c1");
                assert_eq!(result.name, "read_file");
                assert_eq!(result.content, "fn main() {}");
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn converts_non_adjacent_orphan_tool_calls_and_results_to_plain_text() {
        let messages = vec![
            RawMessage::Assistant {
                text: "calling".into(),
                thinking: String::new(),
                tool_calls: vec![RawToolCall {
                    call_id: "c_lost".into(),
                    name: "grep".into(),
                    arguments_json: r#"{"q":"x"}"#.into(),
                }],
            },
            RawMessage::User(vec![ContentPart::Text {
                text: "interrupted".into(),
            }]),
            RawMessage::ToolResult {
                call_id: "c_lost".into(),
                name: "grep".into(),
                output: "some output".into(),
            },
        ];

        let cache = ReplayCache::new();
        let sanitized = sanitize_tool_history(messages, &cache);
        assert_eq!(sanitized.len(), 3);
        match &sanitized[0].content {
            ProjectedContent::Assistant { text, calls, .. } => {
                assert!(calls.is_empty());
                assert!(text.contains("[Earlier tool call grep"));
            }
            other => panic!("expected Assistant text fallback, got {other:?}"),
        }
        match &sanitized[2].content {
            ProjectedContent::Parts(parts) => {
                let joined = match &parts[0] {
                    ContentPart::Text { text } => text.as_str(),
                    _ => "",
                };
                assert!(joined.contains("[Earlier tool result (grep): some output]"));
            }
            other => panic!("expected User text fallback, got {other:?}"),
        }
    }

    #[test]
    fn builder_merges_split_tool_metadata_and_emits_placeholder_signature_only() {
        let mut builder = GeminiStreamBuilder::new();
        builder.apply(ModelEvent::ThinkingDelta("plan".into()));
        builder.apply(ModelEvent::ThinkingSignature(
            "private-anthropic-sig".into(),
        ));
        builder.apply(ModelEvent::ToolCallStart {
            index: 0,
            call_id: "call_0".into(),
            name: String::new(),
        });
        builder.apply(ModelEvent::ToolCallArgumentsDelta {
            index: 0,
            delta: r#"{"path":"#.into(),
        });
        builder.apply(ModelEvent::ToolCallStart {
            index: 0,
            call_id: "c_real".into(),
            name: "read".into(),
        });
        builder.apply(ModelEvent::ToolCallArgumentsDelta {
            index: 0,
            delta: r#""a.txt"}"#.into(),
        });
        builder.apply(ModelEvent::ToolCallStart {
            index: 1,
            call_id: "c2".into(),
            name: "broken".into(),
        });
        builder.apply(ModelEvent::ToolCallArgumentsDelta {
            index: 1,
            delta: r#"{"half"#.into(),
        });
        builder.apply(ModelEvent::ProviderReplayState(ProviderReplayState {
            provider_kind: "openai_chat".into(),
            value: json!({"reasoning_content": "plan"}),
        }));
        builder.apply(ModelEvent::Done(FinishReason::ToolUse));

        let replay = builder.replay_record().expect("replay record");
        assert_eq!(replay.0, "");
        assert_eq!(replay.1.len(), 1);
        assert_eq!(replay.1[0].1, "read");
        assert_eq!(replay.2.provider_kind, "openai_chat");

        let done = builder.finish();
        let parts = &done.candidates[0].content.parts;
        assert_eq!(parts.len(), 1);
        let call = parts[0].function_call.as_ref().unwrap();
        assert_eq!(call.name, "read");
        assert_eq!(call.id.as_deref(), Some("c_real"));
        assert_eq!(call.args["path"], "a.txt");
        assert_eq!(
            parts[0].thought_signature.as_deref(),
            Some(PLACEHOLDER_THOUGHT_SIGNATURE)
        );
    }

    #[test]
    fn preserves_planner_thinking_normalizes_call_ids_images_and_mcp_schemas() {
        let meta = ExecutorCatalogModel {
            supports_images: true,
            ..default_meta()
        };
        let replay_cache = ReplayCache::new();
        let long_call_id = "very/long:mcp.call#id_exceeding_forty_characters_1234567890";
        let payload = serde_json::to_vec(&json!({
            "tools": [{
                "functionDeclarations": [{
                    "name": "mcp_memweave",
                    "description": "mcp tool with edge schemas",
                    "parameters": {
                        "type": "OBJECT",
                        "nullable": true,
                        "properties": {
                            "action": {},
                            "tags": { "type": "ARRAY" },
                            "count": { "type": "INTEGER", "format": "int64" },
                            "nested": { "type": "OBJECT" },
                            "opt": { "type": ["STRING", "null"] }
                        },
                        "required": ["action", "ghost_field"]
                    }
                }]
            }],
            "contents": [
                {
                    "role": "user",
                    "parts": [
                        { "text": "check screenshot" },
                        { "inlineData": { "mimeType": "image/jpg", "data": "aGVsbG8=" } },
                        { "inlineData": { "mimeType": "application/pdf", "data": "JVBERi0x" } }
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        { "text": "Planner step 1.", "thought": true },
                        { "text": "Planner step 2.", "thought": true },
                        { "functionCall": { "name": "mcp_memweave", "args": "{\"action\":\"list\"}", "id": long_call_id } }
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        { "functionResponse": { "name": "mcp_memweave", "id": long_call_id, "response": { "output": "ok" } } }
                    ]
                }
            ]
        }))
        .unwrap();

        let req = parse_gemini_request(&payload, "model-hash", &meta, &replay_cache).unwrap();
        let params = &req.prompt.tools[0].parameters;
        assert_eq!(params["type"], "object");
        assert!(params.get("nullable").is_none());
        assert_eq!(params["properties"]["action"]["type"], "string");
        assert_eq!(params["properties"]["tags"]["type"], "array");
        assert_eq!(params["properties"]["tags"]["items"]["type"], "string");
        assert!(params["properties"]["count"].get("format").is_none());
        assert_eq!(params["properties"]["nested"]["properties"], json!({}));
        assert_eq!(params["properties"]["opt"]["type"], "string");
        assert_eq!(params["required"], json!(["action"]));

        match &req.history[0].content {
            ProjectedContent::Parts(parts) => {
                assert_eq!(parts.len(), 3);
                assert_eq!(
                    parts[1],
                    ContentPart::Image {
                        mime_type: "image/jpeg".to_string(),
                        data: b"hello".to_vec(),
                    }
                );
                assert!(
                    matches!(&parts[2], ContentPart::Text { text } if text.contains("application/pdf"))
                );
            }
            other => panic!("expected User, got {other:?}"),
        }

        let normalized_id = match &req.history[1].content {
            ProjectedContent::Assistant {
                thinking,
                calls,
                replay_state,
                ..
            } => {
                assert_eq!(thinking, "Planner step 1.\nPlanner step 2.");
                assert_eq!(calls.len(), 1);
                assert!(replay_state.is_none());
                let cid = calls[0].call_id.clone();
                assert!(cid.len() <= 40);
                assert!(cid
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')));
                assert_eq!(calls[0].arguments, json!({"action": "list"}));
                cid
            }
            other => panic!("expected Assistant, got {other:?}"),
        };

        match &req.history[2].content {
            ProjectedContent::ToolResult(result) => {
                assert_eq!(result.call_id, normalized_id);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn replays_cached_provider_replay_state_for_tool_rounds() {
        let meta = default_meta();
        let replay_cache = ReplayCache::new();
        let state = ProviderReplayState {
            provider_kind: "openai_chat".into(),
            value: json!({"reasoning_content": "step-by-step thought"}),
        };
        replay_cache.insert(
            "checking file",
            &[(
                "call_1".into(),
                "read_file".into(),
                r#"{"path":"a.rs"}"#.into(),
            )],
            state.clone(),
        );

        let payload = serde_json::to_vec(&json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "read" }] },
                {
                    "role": "model",
                    "parts": [
                        { "text": "checking file" },
                        { "functionCall": { "name": "read_file", "args": { "path": "a.rs" }, "id": "call_1" } }
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        { "functionResponse": { "name": "read_file", "id": "call_1", "response": { "output": "ok" } } }
                    ]
                }
            ]
        }))
        .unwrap();

        let req = parse_gemini_request(&payload, "model-hash", &meta, &replay_cache).unwrap();
        match &req.history[1].content {
            ProjectedContent::Assistant { replay_state, .. } => {
                assert_eq!(replay_state.as_ref(), Some(&state));
            }
            other => panic!("expected Assistant, got {other:?}"),
        }
    }

    #[test]
    fn unset_model_max_output_tokens_stays_unbounded_and_honors_client_limit() {
        let unbounded = ExecutorCatalogModel {
            slug_source: "claude-sonnet".into(),
            display_name: "Claude Sonnet".into(),
            context_window: 200_000,
            max_output_tokens: None,
            supports_images: true,
            supports_thinking: true,
            reasoning_effort: "high".into(),
        };
        let replay_cache = ReplayCache::new();

        let plain = serde_json::to_vec(&json!({
            "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }]
        }))
        .unwrap();
        let req = parse_gemini_request(&plain, "m1", &unbounded, &replay_cache).unwrap();
        assert_eq!(req.model.max_output_tokens, None);

        let with_client_cap = serde_json::to_vec(&json!({
            "generationConfig": { "maxOutputTokens": 64000 },
            "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }]
        }))
        .unwrap();
        let req = parse_gemini_request(&with_client_cap, "m1", &unbounded, &replay_cache).unwrap();
        assert_eq!(req.model.max_output_tokens, Some(64_000));
    }

    #[test]
    fn truncated_length_finish_drops_tool_calls_from_replay_record() {
        let mut builder = GeminiStreamBuilder::new();
        let _ = builder.apply(ModelEvent::TextDelta("partial".into()));
        let _ = builder.apply(ModelEvent::ToolCallStart {
            index: 0,
            call_id: "call_trunc".into(),
            name: "read_file".into(),
        });
        let _ = builder.apply(ModelEvent::ToolCallArgumentsDelta {
            index: 0,
            delta: r#"{"path":"trun"#.into(),
        });
        let _ = builder.apply(ModelEvent::ProviderReplayState(ProviderReplayState {
            provider_kind: "openai_chat".into(),
            value: json!({"reasoning_content": "think"}),
        }));
        let _ = builder.apply(ModelEvent::Done(FinishReason::Length));

        let finish = builder.finish();
        assert!(finish.candidates[0].content.parts.is_empty());
        let (_, cached_tools, _) = builder.replay_record().expect("replay record");
        assert!(cached_tools.is_empty());
    }
}
