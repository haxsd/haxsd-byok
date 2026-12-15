//! Gemini `generateContent` 请求到宿主 `ModelRequest` 的转换。

use std::collections::{HashMap, HashSet, VecDeque};

use axum::http::StatusCode;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::model::{
    decode_replay_token, CallClient, CallPurpose, ContentPart, ModelConfig, ModelInvocation,
    ModelRequest, ModelSpec, ProjectedContent, ProjectedMessage, PromptSpec, ProviderReplayState,
    Role, ToolCallContent, ToolDefinition, ToolMetadata, ToolResultContent,
};

use super::model::LevelDefinition;
use super::wire::{
    FileData, FunctionDeclaration, FunctionResponse, GenerateContentRequest, GenerationConfig,
    Part, ThinkingConfig, ToolConfig,
};

/// 生成请求体上限；与文件网关的其它入口保持同一数量级。
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// `fileData` 错误的稳定码；客户端可以按它本地化，而不是把它当成参数格式错误。
pub(crate) const FILE_DATA_UNSUPPORTED_CODE: &str = "antigravity-file-data-unsupported";

/// 请求层对客户端可见的结构化错误。
///
/// 网关按 `http_status()` / `gemini_status()` 生成 Gemini 错误体；`Display` 输出
/// `code: message`，所以即使调用点暂时只取 `to_string()`，客户端也能拿到稳定码，
/// 不会把"这项功能本机没有实现"误读成"请求参数不合法"。
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // 网关集成在并行改动中接管；状态/码字段由集成方读取。
pub(crate) struct RequestError {
    status: RequestErrorStatus,
    code: &'static str,
    message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestErrorStatus {
    InvalidArgument,
    Unimplemented,
}

#[allow(dead_code)] // 网关集成在并行改动中接管；状态/码读取方法由集成方调用。
impl RequestError {
    fn invalid(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: RequestErrorStatus::InvalidArgument,
            code,
            message: message.into(),
        }
    }

    fn unimplemented(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: RequestErrorStatus::Unimplemented,
            code,
            message: message.into(),
        }
    }

    /// Gemini 错误体里应使用的 HTTP 状态：参数问题 400，本机未实现 501。
    pub(crate) fn http_status(&self) -> StatusCode {
        match self.status {
            RequestErrorStatus::InvalidArgument => StatusCode::BAD_REQUEST,
            RequestErrorStatus::Unimplemented => StatusCode::NOT_IMPLEMENTED,
        }
    }

    /// Gemini `error.status` 字符串。
    pub(crate) fn gemini_status(&self) -> &'static str {
        match self.status {
            RequestErrorStatus::InvalidArgument => "INVALID_ARGUMENT",
            RequestErrorStatus::Unimplemented => "UNIMPLEMENTED",
        }
    }

    /// 稳定的机器可读错误码。
    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    /// Gemini 错误体：`code` 是 HTTP 状态号，`status` 是协议状态名，`message` 是
    /// `稳定码: 回退文案`。稳定码放在 message 里，客户端可据此本地化，不依赖英文正文。
    pub(crate) fn gemini_body(&self) -> Value {
        json!({
            "error": {
                "code": self.http_status().as_u16(),
                "message": self.to_string(),
                "status": self.gemini_status(),
            }
        })
    }
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

/// 从目录键或 `wire@level` 里拆出模型 hash 与思考档位。
///
/// 支持 `haxsd/<hash>`、`haxsd/<hash>-high`、`<hash>@high` 三种写法；档位不认识时
/// 整体当作模型 hash，交给调用方判 404。
pub fn split_level(model: &str) -> (String, Option<&'static str>) {
    let raw = model.trim().strip_prefix("haxsd/").unwrap_or(model.trim());
    if let Some((wire, level)) = raw.rsplit_once('@') {
        if let Some(level) = LevelDefinition::normalize(level) {
            return (wire.to_owned(), Some(level));
        }
    }
    if let Some((wire, level)) = raw.rsplit_once('-') {
        if let Some(level) = LevelDefinition::normalize(level) {
            return (wire.to_owned(), Some(level));
        }
    }
    (raw.to_owned(), None)
}

#[cfg(test)]
pub fn build_invocation(
    config: &ModelConfig,
    requested_model: &str,
    body: GenerateContentRequest,
) -> std::result::Result<ModelInvocation, RequestError> {
    build_invocation_with_session(config, requested_model, None, body)
}

pub(crate) fn build_invocation_with_session(
    config: &ModelConfig,
    requested_model: &str,
    session_hint: Option<&str>,
    body: GenerateContentRequest,
) -> std::result::Result<ModelInvocation, RequestError> {
    let (wire, level) = split_level(requested_model);
    if !wire.is_empty() && wire != config.model_hash {
        return Err(RequestError::invalid(
            "antigravity-model-mismatch",
            format!(
                "Gemini model '{}' is not the bound model {}",
                requested_model, config.model_hash
            ),
        ));
    }

    let mut spec = ModelSpec::new(config.model_hash.clone());
    config.configure(&mut spec);
    let zero_thinking_budget = body
        .generation_config
        .as_ref()
        .and_then(|config| config.thinking_config.as_ref())
        .and_then(|thinking| thinking.thinking_budget)
        == Some(0);
    apply_generation_config(&mut spec, body.generation_config.as_ref());
    // URL 中显式指定的 `@off` / `@level` 优先于客户端默认 `thinkingConfig`；
    // `@off` 始终强制关闭，非 off 档位只在未显式传 `thinkingBudget: 0` 时覆盖。
    if level == Some("off") || !zero_thinking_budget {
        apply_level(&mut spec, level);
    }
    apply_tool_config(&mut spec, body.tool_config.as_ref(), !body.tools.is_empty());
    warn_unsupported_request_fields(&body);

    let (instructions, tools, history) = build_request(&body)?;
    if history.is_empty() {
        return Err(RequestError::invalid(
            "antigravity-empty-conversation",
            "Gemini request contains no user or assistant content",
        ));
    }

    let call_id = format!("antigravity:{}", Uuid::new_v4());
    // 客户端每轮都重新发全部历史，且 `call_id` 逐轮随机；优先用请求头里的稳定
    // session/trajectory id，其次用剥离动态元数据后的「模型 + 系统提示 + 首条用户文本」派生。
    let conversation_id =
        derive_conversation_id(&config.model_hash, session_hint, &instructions, &history)
            .unwrap_or_else(|| call_id.clone());
    Ok(ModelInvocation {
        client_source: CallClient::Antigravity,
        run_id: call_id.clone(),
        conversation_id,
        call_id,
        provider_call_index: 0,
        purpose: CallPurpose::Chat,
        request: ModelRequest {
            prompt: PromptSpec {
                instructions,
                tools,
            },
            model: spec,
            history,
        },
    })
}

/// 会话 id 的稳定派生。
///
/// 客户端每轮重发完整历史、`call_id` 却是随机 UUID，直接用 call id 会把同一会话
/// 拆成无数个“新对话”。优先取上游会话头；否则剥离动态注入的元数据块再哈希。
fn derive_conversation_id(
    model_hash: &str,
    session_hint: Option<&str>,
    instructions: &str,
    history: &[ProjectedMessage],
) -> Option<String> {
    if let Some(session_id) = session_hint
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let mut hasher = Sha256::new();
        hasher.update(model_hash.as_bytes());
        hasher.update(b"\0session\0");
        hasher.update(session_id.as_bytes());
        let digest = hex::encode(hasher.finalize());
        return Some(format!("ag-{}", &digest[..32]));
    }
    let raw_user_text = history
        .iter()
        .find(|message| message.role == Role::User)
        .map(|message| match &message.content {
            ProjectedContent::Parts(parts) => parts
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        })
        .unwrap_or_default();
    // 没有首条用户文本（例如首轮只发图片）时无法区分会话；宁可回退随机 call_id，
    // 也不要让多个会话共享同一个 conversation_id、把缓存与统计混在一起。
    if raw_user_text.is_empty() {
        return None;
    }
    let clean_instructions = strip_dynamic_metadata(instructions);
    let stripped_user = strip_dynamic_metadata(&raw_user_text);
    let clean_user = if stripped_user.trim().is_empty() {
        raw_user_text.trim().to_owned()
    } else {
        stripped_user
    };
    let mut hasher = Sha256::new();
    hasher.update(model_hash.as_bytes());
    hasher.update(b"\0");
    hasher.update(clean_instructions.as_bytes());
    hasher.update(b"\0");
    hasher.update(clean_user.as_bytes());
    let digest = hex::encode(hasher.finalize());
    Some(format!("ag-{}", &digest[..32]))
}

fn strip_dynamic_metadata(input: &str) -> String {
    const TAGS: [&str; 4] = [
        "ADDITIONAL_METADATA",
        "EPHEMERAL_MESSAGE",
        "CURRENT_TIME",
        "SYSTEM_REMINDER",
    ];
    let mut text = input.to_owned();
    for tag in TAGS {
        let open = format!("<{tag}");
        let close = format!("</{tag}>");
        while let Some(start) = text.find(&open) {
            let after_open = start + open.len();
            let Some(rel_end) = text[after_open..].find(&close) else {
                break;
            };
            let end = after_open + rel_end + close.len();
            text.replace_range(start..end, "");
        }
    }
    text.trim().to_owned()
}

/// `countTokens` 的近似值；与目录里的预算估算使用同一套共享实现。
pub fn estimate_tokens(body: &GenerateContentRequest) -> std::result::Result<u64, RequestError> {
    let (instructions, tools, history) = build_request(body)?;
    let prompt = PromptSpec {
        instructions,
        tools,
    };
    Ok(crate::model::estimate_context_tokens(&prompt, &history))
}

fn build_request(
    body: &GenerateContentRequest,
) -> std::result::Result<(String, Vec<ToolDefinition>, Vec<ProjectedMessage>), RequestError> {
    let mut instructions = String::new();
    if let Some(system) = &body.system_instruction {
        append_system_text(&mut instructions, &system.parts);
    }

    let mut call_ids = CallIds::default();
    let mut history = Vec::new();

    for (index, content) in body.contents.iter().enumerate() {
        let role = content
            .role
            .as_deref()
            .unwrap_or("user")
            .to_ascii_lowercase();
        if role == "system" {
            append_system_text(&mut instructions, &content.parts);
            continue;
        }
        let message_id = format!("antigravity:{index}");
        if role == "model" || role == "assistant" {
            let mut text = String::new();
            let mut thinking = String::new();
            let mut replay_state: Option<ProviderReplayState> = None;
            let mut calls = Vec::new();
            let mut results = Vec::new();
            for part in &content.parts {
                if let Some(decoded) = decode_thought_signature(part.thought_signature.as_deref()) {
                    replay_state = Some(match replay_state.take() {
                        Some(existing) => existing.merged_with(decoded),
                        None => decoded,
                    });
                }
                if let Some(call) = &part.function_call {
                    let call_id = call_ids.push_call(call);
                    calls.push(ToolCallContent {
                        index: calls.len(),
                        call_id,
                        name: call.name.clone(),
                        arguments: call.args.clone().unwrap_or_else(|| json!({})),
                    });
                    continue;
                }
                // Antigravity 会把工具结果单独回放成一条 `role: "model"` 的 content
                // （与发起调用的 model content 同 id 配对），不能只认 user 角色。
                if let Some(response) = &part.function_response {
                    results.push(function_result(response, &mut call_ids)?);
                    continue;
                }
                if let Some(text_part) = &part.text {
                    if part.thought == Some(true) {
                        thinking.push_str(text_part);
                    } else {
                        text.push_str(text_part);
                    }
                }
                if let Some(file) = &part.file_data {
                    return Err(file_data_unsupported(file));
                }
            }
            if !text.is_empty()
                || !thinking.is_empty()
                || replay_state.is_some()
                || !calls.is_empty()
            {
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
            for (pos, result) in results.into_iter().enumerate() {
                history.push(ProjectedMessage {
                    message_id: format!("antigravity:{index}:tool:{pos}"),
                    role: Role::Tool,
                    content: ProjectedContent::ToolResult(result),
                });
            }
            continue;
        }

        let mut parts = Vec::new();
        let mut results = Vec::new();
        for part in &content.parts {
            if let Some(response) = &part.function_response {
                results.push(function_result(response, &mut call_ids)?);
                continue;
            }
            if let Some(call) = &part.function_call {
                // 客户端把调用写在 user 内容里时仍然按 assistant 调用处理。
                let call_id = call_ids.push_call(call);
                history.push(ProjectedMessage {
                    message_id: format!("{message_id}:call"),
                    role: Role::Assistant,
                    content: ProjectedContent::Assistant {
                        text: String::new(),
                        thinking: String::new(),
                        replay_state: decode_thought_signature(part.thought_signature.as_deref()),
                        calls: vec![ToolCallContent {
                            index: 0,
                            call_id,
                            name: call.name.clone(),
                            arguments: call.args.clone().unwrap_or_else(|| json!({})),
                        }],
                    },
                });
                continue;
            }
            if let Some(text) = &part.text {
                if !text.is_empty() {
                    parts.push(ContentPart::Text { text: text.clone() });
                }
                continue;
            }
            if let Some(blob) = &part.inline_data {
                parts.push(decode_inline_data(&blob.mime_type, &blob.data)?);
                continue;
            }
            if let Some(file) = &part.file_data {
                return Err(file_data_unsupported(file));
            }
            // thoughtSignature / 未知空 part 不进入宿主历史。
        }
        // 工具结果必须先于同一条 content 里的文本落位：它属于上一条 assistant
        // 的 call，排在 user 文本之后会变成“先问再答”，provider 会判调用无人应答。
        for (pos, result) in results.into_iter().enumerate() {
            history.push(ProjectedMessage {
                message_id: format!("antigravity:{index}:tool:{pos}"),
                role: Role::Tool,
                content: ProjectedContent::ToolResult(result),
            });
        }
        if !parts.is_empty() {
            history.push(ProjectedMessage {
                message_id,
                role: Role::User,
                content: ProjectedContent::Parts(parts),
            });
        }
    }

    let tools = body
        .tools
        .iter()
        .flat_map(|tool| tool.function_declarations.iter())
        .filter_map(tool_definition)
        .collect();
    Ok((instructions, tools, history))
}

fn append_system_text(target: &mut String, parts: &[Part]) {
    for part in parts {
        if let Some(text) = &part.text {
            if !target.is_empty() {
                target.push('\n');
            }
            target.push_str(text);
        }
    }
}

/// 调用与结果的 id 配对状态。
///
/// Antigravity 回放的调用有时没有 id：按 "同名调用 FIFO" 兜底配对。显式 id 也进 FIFO，
/// 因为同一个调用的结果也可能缺 id；结果显式带 id 时先把队列里的同一 id 移除，避免
/// 后面的缺 id 结果错配到已经配对过的调用。重复的显式 id 用序号后缀区分，保证 provider
/// 侧 `tool_call.id` 唯一（OpenAI/Anthropic 都会拒绝重复 id）。
#[derive(Default)]
struct CallIds {
    pending: HashMap<String, VecDeque<String>>,
    call_occurrences: HashMap<String, usize>,
    result_occurrences: HashMap<String, usize>,
    used: HashSet<String>,
    generated: usize,
}

impl CallIds {
    /// 登记一次调用并返回它最终使用的 id；同时按名字入 FIFO 队列。
    fn push_call(&mut self, call: &super::wire::FunctionCall) -> String {
        let id = match non_empty(call.id.as_deref()) {
            Some(raw) => {
                let occurrence = self.call_occurrences.entry(raw.to_owned()).or_insert(0);
                *occurrence += 1;
                let candidate = match *occurrence {
                    1 => raw.to_owned(),
                    occurrence => format!("{raw}_{occurrence}"),
                };
                if self.used.insert(candidate.clone()) {
                    candidate
                } else {
                    self.generate()
                }
            }
            None => self.generate(),
        };
        self.pending
            .entry(call.name.clone())
            .or_default()
            .push_back(id.clone());
        id
    }

    /// 解析一次工具结果对应的调用 id。
    fn resolve_result(&mut self, response: &FunctionResponse) -> String {
        if let Some(raw) = non_empty(response.id.as_deref()) {
            let occurrence = self.result_occurrences.entry(raw.to_owned()).or_insert(0);
            *occurrence += 1;
            let candidate = match *occurrence {
                1 => raw.to_owned(),
                occurrence => format!("{raw}_{occurrence}"),
            };
            // 这次结果显式指定了 id：对应调用已经从 FIFO 里完成配对，删掉队列中的
            // 同 id 条目，后续缺 id 的结果才会落到下一个调用上。
            for queue in self.pending.values_mut() {
                queue.retain(|id| id != &candidate);
            }
            return candidate;
        }
        if let Some(id) = self
            .pending
            .get_mut(&response.name)
            .and_then(VecDeque::pop_front)
        {
            return id;
        }
        self.generate()
    }

    fn generate(&mut self) -> String {
        loop {
            self.generated += 1;
            let id = format!("call_{}", self.generated);
            if self.used.insert(id.clone()) {
                return id;
            }
        }
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn decode_inline_data(
    mime_type: &str,
    encoded: &str,
) -> std::result::Result<ContentPart, RequestError> {
    let data = STANDARD.decode(encoded).map_err(|_| {
        RequestError::invalid(
            "antigravity-invalid-inline-data",
            "Gemini inlineData is not valid base64",
        )
    })?;
    let mime_type = mime_type.trim().to_ascii_lowercase();
    if mime_type.starts_with("image/") {
        return Ok(ContentPart::Image { mime_type, data });
    }
    if mime_type.starts_with("video/") || mime_type.starts_with("audio/") {
        return Err(RequestError::invalid(
            "antigravity-unsupported-inline-media",
            format!("Gemini inlineData type is not supported: {mime_type}"),
        ));
    }
    Ok(ContentPart::Document {
        mime_type,
        data,
        title: None,
        cache_control: None,
    })
}

/// `fileData` 走官方 Files API，本机没有上传链路，无法把 URI 变成宿主模型能读的附件。
///
/// 返回带稳定码的结构化错误（HTTP 501 / UNIMPLEMENTED），不再伪装成"请求参数不合法"；
/// 消息里也不回显 `fileUri`，官方把签名令牌放在 URL 里，错误体不应把它带出去。
fn file_data_unsupported(_file: &FileData) -> RequestError {
    RequestError::unimplemented(
        FILE_DATA_UNSUPPORTED_CODE,
        "Gemini fileData (Files API) attachments are not supported by local BYOK models; attach the media as inlineData instead",
    )
}

fn decode_thought_signature(raw: Option<&str>) -> Option<ProviderReplayState> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let decoded = STANDARD.decode(raw).ok()?;
    let text = std::str::from_utf8(&decoded).ok()?;
    decode_replay_token(text)
}

fn function_result(
    response: &FunctionResponse,
    call_ids: &mut CallIds,
) -> std::result::Result<ToolResultContent, RequestError> {
    let call_id = call_ids.resolve_result(response);
    let content = match &response.response {
        Some(Value::String(text)) => text.clone(),
        // Antigravity 的工具结果统一包在 `{"output": "..."}` 里，交给宿主模型时
        // 只保留正文，避免执行模型读到多余的 JSON 外壳。
        Some(Value::Object(fields)) if fields.len() == 1 => match fields.get("output") {
            Some(Value::String(text)) => text.clone(),
            _ => Value::Object(fields.clone()).to_string(),
        },
        Some(value) => value.to_string(),
        None => String::new(),
    };
    let is_error = response
        .response
        .as_ref()
        .and_then(|value| value.get("error"))
        .is_some_and(|error| !error.is_null());
    let mut provider_parts = Vec::new();
    if !response.parts.is_empty() {
        if !content.is_empty() {
            provider_parts.push(ContentPart::Text {
                text: content.clone(),
            });
        }
        for part in &response.parts {
            if let Some(blob) = &part.inline_data {
                provider_parts.push(decode_inline_data(&blob.mime_type, &blob.data)?);
            } else if let Some(text) = &part.text {
                if !text.is_empty() {
                    provider_parts.push(ContentPart::Text { text: text.clone() });
                }
            } else if let Some(file) = &part.file_data {
                return Err(file_data_unsupported(file));
            }
        }
    }
    Ok(ToolResultContent {
        call_id,
        name: response.name.clone(),
        content,
        is_error,
        image: None,
        provider_parts,
    })
}

fn tool_definition(declaration: &FunctionDeclaration) -> Option<ToolDefinition> {
    let name = declaration.name.trim();
    if name.is_empty() {
        return None;
    }
    // `parameters` 是 Gemini Schema 方言，`parametersJsonSchema` 已是标准 JSON Schema；
    // 两者都过同一套归一化，保证上游拿到的一定是标准 JSON Schema。
    let parameters = declaration
        .parameters
        .as_ref()
        .filter(|value| !value.is_null())
        .or_else(|| {
            declaration
                .parameters_json_schema
                .as_ref()
                .filter(|value| !value.is_null())
        })
        .map(normalize_parameters)
        .unwrap_or_else(default_object_schema);
    Some(ToolDefinition {
        name: name.to_owned(),
        description: declaration.description.clone().unwrap_or_default(),
        parameters,
        metadata: ToolMetadata::default(),
    })
}

fn default_object_schema() -> Value {
    json!({ "type": "object", "properties": {} })
}

/// 工具参数归一化成标准 JSON Schema。
///
/// Gemini Schema 用大写 `type`、`propertyOrdering`、`nullable` 等方言；OpenAI/Anthropic
/// 的上游只认标准 JSON Schema。已经是标准 JSON Schema 的键（小写 `type`、`required`、
/// `additionalProperties`、`$ref` 等）原样保留，不因归一化被破坏。
fn normalize_parameters(value: &Value) -> Value {
    if !value.is_object() {
        return default_object_schema();
    }
    match normalize_schema(value) {
        Value::Object(fields) if fields.is_empty() => default_object_schema(),
        normalized => normalized,
    }
}

fn normalize_schema(value: &Value) -> Value {
    let Value::Object(fields) = value else {
        return value.clone();
    };
    let mut normalized = Map::new();
    let mut nullable = false;
    for (key, child) in fields {
        match key.as_str() {
            "type" => {
                if let Some(kind) = normalize_schema_type(child) {
                    normalized.insert("type".into(), kind);
                }
            }
            "nullable" => nullable = child.as_bool().unwrap_or(false),
            "properties" | "patternProperties" | "definitions" | "$defs" => {
                normalized.insert(key.clone(), normalize_schema_map(child));
            }
            "items" => {
                let items = match child {
                    Value::Array(schemas) => {
                        Value::Array(schemas.iter().map(normalize_schema).collect())
                    }
                    other => normalize_schema(other),
                };
                normalized.insert("items".into(), items);
            }
            "additionalProperties" => {
                let additional = match child {
                    Value::Object(_) => normalize_schema(child),
                    other => other.clone(),
                };
                normalized.insert("additionalProperties".into(), additional);
            }
            "anyOf" | "oneOf" | "allOf" => {
                normalized.insert(key.clone(), normalize_schema_list(child));
            }
            // 标准 JSON Schema 的安全键：原样保留（枚举值是数据，不做大小写转换）。
            "required" | "enum" | "format" | "description" | "title" | "default" | "const"
            | "examples" | "example" | "minimum" | "maximum" | "exclusiveMinimum"
            | "exclusiveMaximum" | "multipleOf" | "minLength" | "maxLength" | "pattern"
            | "minItems" | "maxItems" | "uniqueItems" | "minProperties" | "maxProperties"
            | "$ref" | "$schema" | "$comment" | "readOnly" | "writeOnly" => {
                normalized.insert(key.clone(), child.clone());
            }
            // propertyOrdering 等 Gemini 专有键与未知键：标准 JSON Schema 没有对应
            // 语义，丢弃比原样传给上游安全。
            _ => {}
        }
    }
    if nullable {
        return nullable_schema(Value::Object(normalized));
    }
    Value::Object(normalized)
}

fn normalize_schema_type(value: &Value) -> Option<Value> {
    match value {
        Value::String(kind) => normalize_type_name(kind).map(|kind| json!(kind)),
        Value::Array(kinds) => {
            let normalized: Vec<Value> = kinds
                .iter()
                .filter_map(Value::as_str)
                .filter_map(normalize_type_name)
                .map(|kind| json!(kind))
                .collect();
            (!normalized.is_empty()).then_some(Value::Array(normalized))
        }
        _ => None,
    }
}

/// `type` 的大小写归一：Gemini 发大写枚举（`OBJECT`/`STRING`...），标准 JSON Schema
/// 用小写；未知类型不猜，直接丢弃。
fn normalize_type_name(kind: &str) -> Option<&'static str> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "object" => Some("object"),
        "array" => Some("array"),
        "string" => Some("string"),
        "number" => Some("number"),
        "integer" => Some("integer"),
        "boolean" => Some("boolean"),
        "null" => Some("null"),
        _ => None,
    }
}

fn normalize_schema_map(value: &Value) -> Value {
    match value {
        Value::Object(schemas) => Value::Object(
            schemas
                .iter()
                .map(|(name, schema)| (name.clone(), normalize_schema(schema)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn normalize_schema_list(value: &Value) -> Value {
    match value {
        Value::Array(schemas) => Value::Array(schemas.iter().map(normalize_schema).collect()),
        other => other.clone(),
    }
}

/// `nullable: true` 转成标准 JSON Schema 的可空表达：`type` 是字符串时加 `"null"`，
/// 否则（无 type / 联合类型）用 `anyOf` 包一层，不丢失可空语义。
fn nullable_schema(schema: Value) -> Value {
    let Value::Object(mut fields) = schema else {
        return schema;
    };
    match fields.get("type").cloned() {
        Some(Value::String(kind)) => {
            fields.insert("type".into(), json!([kind, "null"]));
            Value::Object(fields)
        }
        Some(Value::Array(mut kinds)) => {
            if !kinds.iter().any(|kind| kind == "null") {
                kinds.push(json!("null"));
                fields.insert("type".into(), Value::Array(kinds));
            }
            Value::Object(fields)
        }
        _ => json!({
            "anyOf": [Value::Object(fields), { "type": "null" }]
        }),
    }
}

fn apply_level(spec: &mut ModelSpec, level: Option<&str>) {
    let Some(level) = level.and_then(LevelDefinition::normalize) else {
        return;
    };
    if level == "off" {
        spec.reasoning.enabled = Some(false);
        spec.reasoning.effort = None;
        // 档位是“关闭思考”，残留的预算会让 provider 继续按预算思考。
        spec.reasoning.thinking_budget_tokens = None;
    } else {
        spec.reasoning.enabled = Some(true);
        spec.reasoning.effort = Some(level.to_owned());
        // 显式档位是强度表态，预算只是量化写法；残留预算会让 Anthropic 等 provider
        // 忽略 effort 而继续按预算思考。
        spec.reasoning.thinking_budget_tokens = None;
    }
}

fn apply_generation_config(spec: &mut ModelSpec, config: Option<&GenerationConfig>) {
    let Some(config) = config else {
        return;
    };
    // 0 是客户端的“未设置”占位（部分 SDK 会填 0），当作显式上限会直接卡死生成。
    if let Some(max_output) = config.max_output_tokens.filter(|&value| value > 0) {
        let requested = u64::from(max_output);
        spec.max_output_tokens = Some(
            spec.max_output_tokens
                .map_or(requested, |limit| requested.min(limit)),
        );
    }
    if let Some(stop_sequences) = &config.stop_sequences {
        spec.stop_sequences = stop_sequences.clone();
    }
    spec.client.temperature = config.temperature;
    spec.client.top_p = config.top_p;
    spec.client.top_k = config
        .top_k
        .filter(|value| *value >= 0.0)
        .map(|value| value as u64);
    if let Some(thinking) = &config.thinking_config {
        apply_thinking_config(spec, thinking);
        if thinking.include_thoughts == Some(false) {
            // 宿主 provider 一旦返回思考内容就要按 thought part 回放；这里无法逐请求
            // 抑制，显式告警而不是静默违背客户端要求。
            tracing::warn!(
                "Antigravity includeThoughts=false is not supported; provider thinking parts are still emitted when the upstream returns them"
            );
        }
    }
    if let Some(candidate_count) = config.candidate_count.filter(|count| *count != 1) {
        // 宿主模型一次只生成一个候选；不要静默忽略客户端的多候选要求。
        tracing::warn!(
            candidate_count,
            "Antigravity candidateCount != 1 is not supported; returning a single candidate"
        );
    }
    if let Some(mime_type) = config.response_mime_type.as_deref() {
        apply_response_format(spec, mime_type, config.response_schema.as_ref());
    } else if config
        .response_schema
        .as_ref()
        .is_some_and(|schema| !schema.is_null())
    {
        tracing::warn!(
            "Antigravity responseSchema is ignored because responseMimeType is not application/json"
        );
    }
}

/// `responseMimeType` / `responseSchema` → 请求级结构化输出要求。
///
/// OpenAI Chat / Responses 有原生映射；其它协议由适配器显式降级并 warn。
fn apply_response_format(spec: &mut ModelSpec, mime_type: &str, schema: Option<&Value>) {
    let mime_type = mime_type.trim().to_ascii_lowercase();
    let is_json = mime_type == "application/json" || mime_type.starts_with("application/json;");
    if !is_json {
        tracing::warn!(
            %mime_type,
            "Antigravity responseMimeType is not supported; falling back to free-form text"
        );
        if schema.is_some_and(|schema| !schema.is_null()) {
            tracing::warn!(
                "Antigravity responseSchema is ignored because responseMimeType is not application/json"
            );
        }
        return;
    }
    let schema = schema.filter(|schema| !schema.is_null());
    spec.client.response_format = Some(match schema {
        Some(schema) => json!({
            "type": "json_schema",
            "name": "antigravity_response",
            "schema": normalize_parameters(schema),
            "strict": false,
        }),
        None => json!({ "type": "json_object" }),
    });
}

/// `toolConfig.functionCallingConfig` → 请求级 `tool_choice`（Anthropic 形状，适配器各自翻译）。
fn apply_tool_config(spec: &mut ModelSpec, config: Option<&ToolConfig>, has_tools: bool) {
    let Some(function_calling) = config.and_then(|config| config.function_calling_config.as_ref())
    else {
        return;
    };
    if !has_tools {
        tracing::warn!("Antigravity toolConfig is ignored because the request declares no tools");
        return;
    }
    let allowed: Vec<&str> = function_calling
        .allowed_function_names
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    let mode = function_calling
        .mode
        .as_deref()
        .unwrap_or("AUTO")
        .trim()
        .to_ascii_uppercase();
    let choice = match mode.as_str() {
        "ANY" => match allowed.as_slice() {
            [name] => json!({ "type": "tool", "name": name }),
            [] => json!({ "type": "any" }),
            _ => {
                // OpenAI/Anthropic 的 tool_choice 只能指定一个函数名；多名字时退化为
                // "必须调用工具"（required），而不是静默丢弃调用限制。
                tracing::warn!(
                    allowed_function_names = ?allowed,
                    "Antigravity allowedFunctionNames with multiple names cannot be expressed by upstream tool_choice; falling back to required"
                );
                json!({ "type": "any" })
            }
        },
        "AUTO" => {
            if !allowed.is_empty() {
                tracing::warn!(
                    allowed_function_names = ?allowed,
                    "Antigravity allowedFunctionNames only restricts function calling in ANY mode; ignoring for AUTO"
                );
            }
            json!({ "type": "auto" })
        }
        "NONE" => json!({ "type": "none" }),
        other => {
            tracing::warn!(
                mode = other,
                "unknown Antigravity functionCallingConfig mode; leaving tool choice to the provider"
            );
            return;
        }
    };
    spec.client.tool_choice = Some(choice);
}

/// 无法映射到宿主 provider 的顶层字段：记录告警，避免"客户端以为生效了"。
fn warn_unsupported_request_fields(body: &GenerateContentRequest) {
    if body
        .safety_settings
        .as_ref()
        .is_some_and(|settings| !settings.is_null())
    {
        tracing::warn!("Antigravity safetySettings are not supported for host models; ignoring");
    }
    if body
        .cached_content
        .as_deref()
        .is_some_and(|content| !content.trim().is_empty())
    {
        tracing::warn!("Antigravity cachedContent is not supported for host models; ignoring");
    }
}

fn apply_thinking_config(spec: &mut ModelSpec, thinking: &ThinkingConfig) {
    // 先预算后档位：档位是显式的强度表态，预算只是它的一种量化写法。
    // 反过来的话 `thinkingLevel: "off"` + 残留 `thinkingBudget` 会先关掉再被预算
    // 打开，最后留下 `enabled=true` 却没档位的自相矛盾配置。
    match thinking.thinking_budget {
        Some(budget) if budget > 0 => {
            spec.reasoning.enabled = Some(true);
            spec.reasoning.thinking_budget_tokens = Some(budget as u64);
        }
        Some(0) => {
            spec.reasoning.enabled = Some(false);
            // 预算 0 表示关闭：档位与预算都必须清掉，否则 provider 仍按旧档位思考。
            spec.reasoning.effort = None;
            spec.reasoning.thinking_budget_tokens = None;
        }
        Some(_) => {
            // -1 是 Gemini 的“动态预算”；保留开启，具体预算交给 provider。
            spec.reasoning.enabled = Some(true);
        }
        None => {}
    }
    if let Some(level) = thinking.thinking_level.as_deref() {
        apply_level(spec, Some(level));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::antigravity::source::test_config;
    use crate::model::ModelFamily;
    use serde_json::json;

    fn text_body() -> GenerateContentRequest {
        serde_json::from_value(json!({
            "systemInstruction": { "parts": [{ "text": "be brief" }] },
            "contents": [{ "role": "user", "parts": [{ "text": "hello" }] }],
            "generationConfig": { "temperature": 0.2, "maxOutputTokens": 128, "stopSequences": ["END"] }
        }))
        .unwrap()
    }

    #[test]
    fn splits_catalog_keys_and_levels() {
        assert_eq!(split_level("haxsd/abc-high"), ("abc".into(), Some("high")));
        assert_eq!(split_level("abc@xhigh"), ("abc".into(), Some("xhigh")));
        assert_eq!(split_level("haxsd/abc"), ("abc".into(), None));
        assert_eq!(split_level("abc-nope"), ("abc-nope".into(), None));
    }

    #[test]
    fn builds_a_text_request_with_generation_config() {
        let config = test_config("abc", "Model A");
        let invocation = build_invocation(&config, "haxsd/abc-high", text_body()).unwrap();
        assert_eq!(invocation.client_source, CallClient::Antigravity);
        assert_eq!(invocation.request.prompt.instructions.as_str(), "be brief");
        assert_eq!(invocation.request.history.len(), 1);
        assert_eq!(
            invocation.request.model.reasoning.effort.as_deref(),
            Some("high")
        );
        assert_eq!(invocation.request.model.max_output_tokens, Some(128));
        assert_eq!(
            invocation.request.model.stop_sequences,
            vec!["END".to_string()]
        );
        assert_eq!(invocation.request.model.client.temperature, Some(0.2));
    }

    #[test]
    fn maps_tools_calls_and_responses() {
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "read file" }] },
                { "role": "model", "parts": [
                    { "text": "looking" },
                    { "functionCall": { "name": "read", "args": { "path": "a.txt" }, "id": "call-1" } }
                ] },
                { "role": "user", "parts": [
                    { "functionResponse": { "name": "read", "response": { "text": "hi" }, "id": "call-1" } }
                ] }
            ],
            "tools": [{ "functionDeclarations": [
                { "name": "read", "description": "read a file", "parameters": { "type": "object" } }
            ] }]
        }))
        .unwrap();
        let invocation = build_invocation(&test_config("abc", "Model A"), "abc", body).unwrap();
        let history = &invocation.request.history;
        assert_eq!(history.len(), 3);
        let ProjectedContent::Assistant { calls, .. } = &history[1].content else {
            panic!("expected assistant");
        };
        assert_eq!(calls[0].call_id, "call-1");
        let ProjectedContent::ToolResult(result) = &history[2].content else {
            panic!("expected tool result");
        };
        assert_eq!(result.call_id, "call-1");
        assert_eq!(result.content, "{\"text\":\"hi\"}");
        assert_eq!(invocation.request.prompt.tools.len(), 1);
    }

    #[test]
    fn maps_tool_responses_replayed_in_model_role() {
        // 真实 Antigravity 回放形状：调用和结果各自是一条 role=model 的 content。
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "run echo" }] },
                { "role": "model", "parts": [
                    { "text": "I will run it.", "thought": true },
                    { "functionCall": { "name": "run_command", "args": { "CommandLine": "echo hi" }, "id": "call_00_abc" } }
                ] },
                { "role": "model", "parts": [
                    { "functionResponse": { "name": "run_command", "response": { "output": "hi" }, "id": "call_00_abc" } }
                ] }
            ]
        }))
        .unwrap();
        let invocation = build_invocation(&test_config("abc", "Model A"), "abc", body).unwrap();
        let history = &invocation.request.history;
        assert_eq!(history.len(), 3);
        let ProjectedContent::Assistant {
            thinking, calls, ..
        } = &history[1].content
        else {
            panic!("expected assistant");
        };
        assert_eq!(thinking, "I will run it.");
        assert_eq!(calls[0].call_id, "call_00_abc");
        let ProjectedContent::ToolResult(result) = &history[2].content else {
            panic!("expected tool result");
        };
        assert_eq!(result.call_id, "call_00_abc");
        assert_eq!(result.name, "run_command");
        assert_eq!(result.content, "hi");

        let mut dropped = history.clone();
        crate::model::drop_dangling_tool_history(&mut dropped);
        assert_eq!(dropped.len(), 3);
    }

    #[test]
    fn decodes_images_and_rejects_video() {
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{ "role": "user", "parts": [
                { "text": "look" },
                { "inlineData": { "mimeType": "image/png", "data": "AA==" } }
            ] }]
        }))
        .unwrap();
        let invocation = build_invocation(&test_config("abc", "Model A"), "abc", body).unwrap();
        let ProjectedContent::Parts(parts) = &invocation.request.history[0].content else {
            panic!("expected parts");
        };
        assert!(matches!(&parts[1], ContentPart::Image { .. }));

        let video: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{ "role": "user", "parts": [
                { "inlineData": { "mimeType": "video/mp4", "data": "AA==" } }
            ] }]
        }))
        .unwrap();
        assert!(build_invocation(&test_config("abc", "Model A"), "abc", video).is_err());
    }

    #[test]
    fn requested_model_level_overrides_default_thinking_config() {
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{ "role": "user", "parts": [{ "text": "think" }] }],
            "generationConfig": { "thinkingConfig": { "thinkingLevel": "low", "thinkingBudget": 2048 } }
        }))
        .unwrap();
        let invocation =
            build_invocation(&test_config("abc", "Model A"), "abc-high", body.clone()).unwrap();
        assert_eq!(
            invocation.request.model.reasoning.effort.as_deref(),
            Some("high")
        );
        assert_eq!(
            invocation.request.model.reasoning.thinking_budget_tokens, None,
            "URL explicit level must clear the client thinkingBudget"
        );

        let off = build_invocation(&test_config("abc", "Model A"), "abc@off", body).unwrap();
        assert_eq!(off.request.model.reasoning.enabled, Some(false));
        assert_eq!(off.request.model.reasoning.effort, None);
        assert_eq!(off.request.model.reasoning.thinking_budget_tokens, None);
    }

    #[test]
    fn rejects_an_empty_conversation() {
        let body: GenerateContentRequest = serde_json::from_value(json!({})).unwrap();
        assert!(build_invocation(&test_config("abc", "Model A"), "abc", body).is_err());
    }

    #[test]
    fn test_config_is_reasoning_capable() {
        assert_eq!(
            test_config("abc", "Model A").model_family,
            ModelFamily::OpenAi
        );
    }

    #[test]
    fn normalizes_the_gemini_schema_dialect_recursively() {
        let cases = [
            (
                json!({
                    "type": "OBJECT",
                    "propertyOrdering": ["path"],
                    "properties": {
                        "path": { "type": "STRING", "description": "file path" },
                        "depth": { "type": "INTEGER", "minimum": 1 },
                        "force": { "type": "BOOLEAN" },
                        "ratio": { "type": "NUMBER" }
                    },
                    "required": ["path"],
                    "unknownFlag": true
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "file path" },
                        "depth": { "type": "integer", "minimum": 1 },
                        "force": { "type": "boolean" },
                        "ratio": { "type": "number" }
                    },
                    "required": ["path"]
                }),
            ),
            (
                json!({
                    "type": "ARRAY",
                    "items": { "type": "STRING", "enum": ["a", "b"], "format": "enum" },
                    "minItems": 1
                }),
                json!({
                    "type": "array",
                    "items": { "type": "string", "enum": ["a", "b"], "format": "enum" },
                    "minItems": 1
                }),
            ),
            (
                json!({ "type": "STRING", "nullable": true, "description": "maybe" }),
                json!({ "type": ["string", "null"], "description": "maybe" }),
            ),
            (
                json!({ "type": "OBJECT", "nullable": true, "properties": {} }),
                json!({ "type": ["object", "null"], "properties": {} }),
            ),
            (
                json!({ "nullable": true, "properties": {} }),
                json!({
                    "anyOf": [{ "properties": {} }, { "type": "null" }]
                }),
            ),
            (
                json!({
                    "type": "OBJECT",
                    "properties": {
                        "value": {
                            "oneOf": [
                                { "type": "STRING" },
                                { "type": "ARRAY", "items": { "type": "INTEGER" } }
                            ]
                        }
                    },
                    "additionalProperties": false
                }),
                json!({
                    "type": "object",
                    "properties": {
                        "value": {
                            "oneOf": [
                                { "type": "string" },
                                { "type": "array", "items": { "type": "integer" } }
                            ]
                        }
                    },
                    "additionalProperties": false
                }),
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(normalize_parameters(&input), expected, "input: {input}");
        }
    }

    #[test]
    fn an_already_standard_json_schema_is_not_rewritten() {
        let standard = json!({
            "type": "object",
            "properties": {
                "kind": { "oneOf": [{ "type": "string" }, { "type": "integer" }] },
                "tags": {
                    "type": "array",
                    "items": { "type": "string" },
                    "uniqueItems": true
                }
            },
            "required": ["kind"],
            "additionalProperties": false,
            "$schema": "https://json-schema.org/draft/2020-12/schema"
        });
        assert_eq!(normalize_parameters(&standard), standard);
    }

    #[test]
    fn tool_declarations_receive_normalized_parameters() {
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{ "role": "user", "parts": [{ "text": "go" }] }],
            "tools": [{
                "functionDeclarations": [
                    {
                        "name": "read",
                        "description": "read a file",
                        "parameters": {
                            "type": "OBJECT",
                            "propertyOrdering": ["path"],
                            "properties": { "path": { "type": "STRING" } },
                            "required": ["path"]
                        }
                    },
                    {
                        "name": "standard",
                        "parametersJsonSchema": {
                            "type": "object",
                            "properties": { "x": { "type": "integer" } }
                        }
                    },
                    { "name": "no_args" }
                ]
            }]
        }))
        .unwrap();
        let invocation = build_invocation(&test_config("abc", "Model A"), "abc", body).unwrap();
        let tools = &invocation.request.prompt.tools;
        assert_eq!(
            tools[0].parameters,
            json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            })
        );
        assert_eq!(
            tools[1].parameters,
            json!({ "type": "object", "properties": { "x": { "type": "integer" } } })
        );
        assert_eq!(
            tools[2].parameters,
            json!({ "type": "object", "properties": {} })
        );
    }

    fn tool_choice_for(mode: Option<&str>, allowed: &[&str], with_tools: bool) -> Option<Value> {
        let mut body = json!({
            "contents": [{ "role": "user", "parts": [{ "text": "go" }] }]
        });
        if with_tools {
            body["tools"] = json!([{ "functionDeclarations": [
                { "name": "read" }, { "name": "write" }
            ] }]);
        }
        body["toolConfig"] = json!({
            "functionCallingConfig": match mode {
                Some(mode) => json!({ "mode": mode, "allowedFunctionNames": allowed }),
                None => json!({ "allowedFunctionNames": allowed }),
            }
        });
        let request: GenerateContentRequest = serde_json::from_value(body).unwrap();
        build_invocation(&test_config("abc", "Model A"), "abc", request)
            .unwrap()
            .request
            .model
            .client
            .tool_choice
    }

    #[test]
    fn maps_function_calling_config_to_tool_choice() {
        let cases: [(Option<&str>, &[&str], Option<Value>); 8] = [
            (
                Some("ANY"),
                &["read"],
                Some(json!({ "type": "tool", "name": "read" })),
            ),
            (Some("ANY"), &[], Some(json!({ "type": "any" }))),
            (
                Some("any"),
                &["read", "write"],
                Some(json!({ "type": "any" })),
            ),
            (Some("AUTO"), &[], Some(json!({ "type": "auto" }))),
            (Some("auto"), &[], Some(json!({ "type": "auto" }))),
            (Some("NONE"), &[], Some(json!({ "type": "none" }))),
            (None, &[], Some(json!({ "type": "auto" }))),
            (Some("BOGUS"), &[], None),
        ];
        for (mode, allowed, expected) in cases {
            assert_eq!(
                tool_choice_for(mode, allowed, true),
                expected,
                "mode: {mode:?}, allowed: {allowed:?}"
            );
        }
        assert_eq!(
            tool_choice_for(Some("ANY"), &["read"], false),
            None,
            "没有工具时不能发 tool_choice"
        );
    }

    #[test]
    fn maps_response_mime_type_and_schema_to_structured_output() {
        let format_for = |generation_config: Value| {
            let body: GenerateContentRequest = serde_json::from_value(json!({
                "contents": [{ "role": "user", "parts": [{ "text": "go" }] }],
                "generationConfig": generation_config
            }))
            .unwrap();
            build_invocation(&test_config("abc", "Model A"), "abc", body)
                .unwrap()
                .request
                .model
                .client
                .response_format
        };
        assert_eq!(
            format_for(json!({ "responseMimeType": "application/json" })),
            Some(json!({ "type": "json_object" }))
        );
        assert_eq!(
            format_for(json!({
                "responseMimeType": "application/json",
                "responseSchema": {
                    "type": "OBJECT",
                    "properties": { "answer": { "type": "STRING" } },
                    "required": ["answer"]
                }
            })),
            Some(json!({
                "type": "json_schema",
                "name": "antigravity_response",
                "schema": {
                    "type": "object",
                    "properties": { "answer": { "type": "string" } },
                    "required": ["answer"]
                },
                "strict": false
            }))
        );
        assert_eq!(
            format_for(json!({ "responseMimeType": "text/plain" })),
            None
        );
        assert_eq!(
            format_for(json!({
                "responseSchema": { "type": "OBJECT" }
            })),
            None,
            "没有 application/json 时 schema 不能生效"
        );
    }

    #[test]
    fn file_data_returns_a_structured_unimplemented_error() {
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{ "role": "user", "parts": [
                { "text": "look" },
                { "inlineData": { "mimeType": "image/png", "data": "AA==" } },
                { "fileData": {
                    "mimeType": "image/png",
                    "fileUri": "https://generativelanguage.googleapis.com/v1beta/files/secret-token"
                } }
            ] }]
        }))
        .unwrap();
        let error = build_invocation(&test_config("abc", "Model A"), "abc", body).unwrap_err();
        assert_eq!(error.http_status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(error.gemini_status(), "UNIMPLEMENTED");
        assert_eq!(error.code(), FILE_DATA_UNSUPPORTED_CODE);
        let message = error.to_string();
        assert!(message.contains(FILE_DATA_UNSUPPORTED_CODE), "{message}");
        assert!(
            !message.contains("https://"),
            "错误体不能回显 fileUri: {message}"
        );
        assert!(!message.contains("secret-token"), "{message}");
        let body = error.gemini_body();
        assert_eq!(body["error"]["code"], 501);
        assert_eq!(body["error"]["status"], "UNIMPLEMENTED");
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains(FILE_DATA_UNSUPPORTED_CODE));

        // inlineData 图片仍然照常解码，不受 fileData 分支影响。
        let image: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{ "role": "user", "parts": [
                { "inlineData": { "mimeType": "image/png", "data": "AA==" } }
            ] }]
        }))
        .unwrap();
        let invocation = build_invocation(&test_config("abc", "Model A"), "abc", image).unwrap();
        let ProjectedContent::Parts(parts) = &invocation.request.history[0].content else {
            panic!("expected parts");
        };
        assert!(matches!(&parts[0], ContentPart::Image { .. }));
    }

    fn call_and_result_ids(body: Value) -> (Vec<String>, Vec<String>) {
        let request: GenerateContentRequest = serde_json::from_value(body).unwrap();
        let invocation = build_invocation(&test_config("abc", "Model A"), "abc", request).unwrap();
        let mut calls = Vec::new();
        let mut results = Vec::new();
        for message in &invocation.request.history {
            match &message.content {
                ProjectedContent::Assistant {
                    calls: message_calls,
                    ..
                } => {
                    calls.extend(message_calls.iter().map(|call| call.call_id.clone()));
                }
                ProjectedContent::ToolResult(result) => {
                    results.push(result.call_id.clone());
                }
                ProjectedContent::Parts(_) => {}
            }
        }
        (calls, results)
    }

    #[test]
    fn pairs_calls_and_results_by_id_occurrence_then_name_fifo() {
        let cases: [(Value, Vec<&str>, Vec<&str>); 6] = [
            (
                // 同名多调用、全部缺 id：按 FIFO 依次分配 call_N。
                json!({
                    "contents": [
                        { "role": "user", "parts": [{ "text": "go" }] },
                        { "role": "model", "parts": [
                            { "functionCall": { "name": "read" } },
                            { "functionCall": { "name": "read" } }
                        ] },
                        { "role": "model", "parts": [
                            { "functionResponse": { "name": "read" } },
                            { "functionResponse": { "name": "read" } }
                        ] }
                    ]
                }),
                vec!["call_1", "call_2"],
                vec!["call_1", "call_2"],
            ),
            (
                // 异名多调用、结果顺序与调用相反：各自按名字 FIFO 配对。
                json!({
                    "contents": [
                        { "role": "user", "parts": [{ "text": "go" }] },
                        { "role": "model", "parts": [
                            { "functionCall": { "name": "read" } },
                            { "functionCall": { "name": "write" } }
                        ] },
                        { "role": "model", "parts": [
                            { "functionResponse": { "name": "write" } },
                            { "functionResponse": { "name": "read" } }
                        ] }
                    ]
                }),
                vec!["call_1", "call_2"],
                vec!["call_2", "call_1"],
            ),
            (
                // 调用带显式 id、结果缺 id：FIFO 兜底到显式 id。
                json!({
                    "contents": [
                        { "role": "user", "parts": [{ "text": "go" }] },
                        { "role": "model", "parts": [
                            { "functionCall": { "name": "read", "id": "a" } },
                            { "functionCall": { "name": "read", "id": "b" } }
                        ] },
                        { "role": "model", "parts": [
                            { "functionResponse": { "name": "read" } },
                            { "functionResponse": { "name": "read" } }
                        ] }
                    ]
                }),
                vec!["a", "b"],
                vec!["a", "b"],
            ),
            (
                // 重复显式 id：调用与结果都按出现次数加后缀，保持唯一且配对。
                json!({
                    "contents": [
                        { "role": "user", "parts": [{ "text": "go" }] },
                        { "role": "model", "parts": [
                            { "functionCall": { "name": "read", "id": "dup" } },
                            { "functionCall": { "name": "read", "id": "dup" } }
                        ] },
                        { "role": "model", "parts": [
                            { "functionResponse": { "name": "read", "id": "dup" } },
                            { "functionResponse": { "name": "read", "id": "dup" } }
                        ] }
                    ]
                }),
                vec!["dup", "dup_2"],
                vec!["dup", "dup_2"],
            ),
            (
                // 显式 id 的结果不能把 FIFO 里的旧条目留到下一次缺 id 结果。
                json!({
                    "contents": [
                        { "role": "user", "parts": [{ "text": "go" }] },
                        { "role": "model", "parts": [
                            { "functionCall": { "name": "read", "id": "a" } }
                        ] },
                        { "role": "model", "parts": [
                            { "functionResponse": { "name": "read", "id": "a" } }
                        ] },
                        { "role": "model", "parts": [
                            { "functionCall": { "name": "read", "id": "b" } }
                        ] },
                        { "role": "model", "parts": [
                            { "functionResponse": { "name": "read" } }
                        ] }
                    ]
                }),
                vec!["a", "b"],
                vec!["a", "b"],
            ),
            (
                // 没有任何待配对调用时，结果回落到 call_N 兜底。
                json!({
                    "contents": [
                        { "role": "user", "parts": [{ "text": "go" }] },
                        { "role": "model", "parts": [
                            { "functionResponse": { "name": "read" } }
                        ] }
                    ]
                }),
                vec![],
                vec!["call_1"],
            ),
        ];
        for (body, calls, results) in cases {
            let (actual_calls, actual_results) = call_and_result_ids(body.clone());
            assert_eq!(actual_calls, calls, "calls for {body}");
            assert_eq!(actual_results, results, "results for {body}");
        }
    }

    #[test]
    fn duplicate_and_generated_call_ids_are_unique() {
        let (calls, results) = call_and_result_ids(json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "go" }] },
                { "role": "model", "parts": [
                    { "functionCall": { "name": "read" } },
                    { "functionCall": { "name": "read", "id": "call_1" } },
                    { "functionCall": { "name": "read", "id": "call_1" } }
                ] },
                { "role": "model", "parts": [
                    { "functionResponse": { "name": "read" } },
                    { "functionResponse": { "name": "read" } },
                    { "functionResponse": { "name": "read" } }
                ] }
            ]
        }));
        assert_eq!(calls, ["call_1", "call_2", "call_1_2"]);
        assert_eq!(results, calls);
    }

    #[test]
    fn missing_tool_call_ids_fall_back_to_call_n_without_collisions() {
        let (calls, _) = call_and_result_ids(json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "go" }] },
                { "role": "model", "parts": [
                    { "functionCall": { "name": "read", "id": "call_1" } },
                    { "functionCall": { "name": "read" } }
                ] }
            ]
        }));
        assert_eq!(calls, ["call_1", "call_2"]);
    }

    /// 同一 content 里既有工具结果又有文本时，结果必须先落位：它属于上一条
    /// assistant 的 call，排在 user 文本之后就成了“先问再答”。
    #[test]
    fn tool_results_are_projected_before_the_user_text_of_the_same_content() {
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "do both" }] },
                { "role": "model", "parts": [
                    { "functionCall": { "name": "a", "id": "call-a" } },
                    { "functionCall": { "name": "b", "id": "call-b" } }
                ] },
                { "role": "user", "parts": [
                    { "text": "here are the results" },
                    { "functionResponse": { "name": "a", "response": { "v": 1 }, "id": "call-a" } },
                    { "functionResponse": { "name": "b", "response": { "v": 2 }, "id": "call-b" } }
                ] }
            ]
        }))
        .unwrap();
        let invocation = build_invocation(&test_config("abc", "Model A"), "abc", body).unwrap();
        let history = &invocation.request.history;
        assert_eq!(history.len(), 5, "{history:#?}");
        assert_eq!(history[2].role, Role::Tool);
        assert_eq!(history[3].role, Role::Tool);
        assert_eq!(history[4].role, Role::User);
        assert_eq!(history[2].message_id, "antigravity:2:tool:0");
        assert_eq!(history[3].message_id, "antigravity:2:tool:1");
    }

    #[test]
    fn thinking_off_clears_the_effort_and_the_budget() {
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{ "role": "user", "parts": [{ "text": "think" }] }],
            "generationConfig": { "thinkingConfig": { "thinkingBudget": 4096, "thinkingLevel": "off" } }
        }))
        .unwrap();
        let invocation = build_invocation(&test_config("abc", "Model A"), "abc", body).unwrap();
        let reasoning = &invocation.request.model.reasoning;
        assert_eq!(reasoning.enabled, Some(false));
        assert_eq!(reasoning.effort, None);
        assert_eq!(reasoning.thinking_budget_tokens, None);
    }

    #[test]
    fn a_zero_thinking_budget_disables_reasoning_entirely() {
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{ "role": "user", "parts": [{ "text": "think" }] }],
            "generationConfig": { "thinkingConfig": { "thinkingBudget": 0 } }
        }))
        .unwrap();
        let invocation =
            build_invocation(&test_config("abc", "Model A"), "abc-high", body).unwrap();
        let reasoning = &invocation.request.model.reasoning;
        assert_eq!(reasoning.enabled, Some(false));
        assert_eq!(reasoning.effort, None);
        assert_eq!(reasoning.thinking_budget_tokens, None);
    }

    /// 部分 SDK 把“没设置”填成 0；当成显式上限会让生成直接被截断。
    #[test]
    fn a_zero_max_output_tokens_is_ignored() {
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{ "role": "user", "parts": [{ "text": "hello" }] }],
            "generationConfig": { "maxOutputTokens": 0 }
        }))
        .unwrap();
        let invocation = build_invocation(&test_config("abc", "Model A"), "abc", body).unwrap();
        assert_ne!(invocation.request.model.max_output_tokens, Some(0));
    }

    #[test]
    fn client_max_output_tokens_cannot_exceed_the_model_library_limit() {
        let mut config = test_config("abc", "Model A");
        config.max_completion_tokens = Some(8_192);
        let over: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{ "role": "user", "parts": [{ "text": "hello" }] }],
            "generationConfig": { "maxOutputTokens": 32_000 }
        }))
        .unwrap();
        let invocation = build_invocation(&config, "abc", over).unwrap();
        assert_eq!(invocation.request.model.max_output_tokens, Some(8_192));

        let under: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{ "role": "user", "parts": [{ "text": "hello" }] }],
            "generationConfig": { "maxOutputTokens": 1_024 }
        }))
        .unwrap();
        let invocation = build_invocation(&config, "abc", under).unwrap();
        assert_eq!(invocation.request.model.max_output_tokens, Some(1_024));
    }

    #[test]
    fn multiple_thought_signatures_in_one_model_turn_are_merged() {
        let first = ProviderReplayState {
            provider_kind: "anthropic".into(),
            value: json!({"blocks":[{"type":"thinking","thinking":"a","signature":"s1"}]}),
        };
        let second = ProviderReplayState {
            provider_kind: "anthropic".into(),
            value: json!({"blocks":[{"type":"thinking","thinking":"b","signature":"s2"}]}),
        };
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "think" }] },
                { "role": "model", "parts": [
                    { "text": "a", "thought": true, "thoughtSignature": STANDARD.encode(crate::model::encode_replay_token(&first)) },
                    { "text": "b", "thought": true, "thoughtSignature": STANDARD.encode(crate::model::encode_replay_token(&second)) },
                    { "text": "answer" }
                ] }
            ]
        }))
        .unwrap();
        let invocation = build_invocation(&test_config("abc", "Model A"), "abc", body).unwrap();
        let ProjectedContent::Assistant {
            thinking,
            replay_state,
            ..
        } = &invocation.request.history[1].content
        else {
            panic!("expected assistant");
        };
        assert_eq!(thinking, "ab");
        let blocks = replay_state.as_ref().unwrap().value["blocks"]
            .as_array()
            .unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["signature"], "s1");
        assert_eq!(blocks[1]["signature"], "s2");
    }

    /// 客户端每轮重发完整历史且 call id 随机：会话 id 必须由稳定内容派生，
    /// 否则同一会话每一轮都会开一个新对话。
    #[test]
    fn conversation_ids_are_derived_from_the_stable_prompt_prefix() {
        let config = test_config("abc", "Model A");
        let first: GenerateContentRequest = serde_json::from_value(json!({
            "systemInstruction": { "parts": [{ "text": "be brief" }] },
            "contents": [{ "role": "user", "parts": [{ "text": "hello" }] }]
        }))
        .unwrap();
        let continued: GenerateContentRequest = serde_json::from_value(json!({
            "systemInstruction": { "parts": [{ "text": "be brief" }] },
            "contents": [
                { "role": "user", "parts": [{ "text": "hello" }] },
                { "role": "model", "parts": [{ "text": "hi" }] },
                { "role": "user", "parts": [{ "text": "more" }] }
            ]
        }))
        .unwrap();
        let other: GenerateContentRequest = serde_json::from_value(json!({
            "systemInstruction": { "parts": [{ "text": "be brief" }] },
            "contents": [{ "role": "user", "parts": [{ "text": "different" }] }]
        }))
        .unwrap();

        let first = build_invocation(&config, "abc", first).unwrap();
        let continued = build_invocation(&config, "abc", continued).unwrap();
        let other = build_invocation(&config, "abc", other).unwrap();

        assert!(first.conversation_id.starts_with("ag-"));
        assert_eq!(first.conversation_id, continued.conversation_id);
        assert_ne!(first.conversation_id, other.conversation_id);
        assert_ne!(
            first.conversation_id, first.call_id,
            "会话 id 不能等于随机的 call id"
        );
    }

    /// 首轮只有图片时没有可用于区分会话的前缀，不能让多个会话共享同一个 id。
    #[test]
    fn image_only_first_turn_falls_back_to_the_random_call_id() {
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "systemInstruction": { "parts": [{ "text": "be brief" }] },
            "contents": [{ "role": "user", "parts": [
                { "inlineData": { "mimeType": "image/png", "data": "AA==" } }
            ] }]
        }))
        .unwrap();
        let invocation = build_invocation(&test_config("abc", "Model A"), "abc", body).unwrap();
        assert_eq!(invocation.conversation_id, invocation.call_id);
    }

    #[test]
    fn conversation_id_ignores_dynamic_metadata_and_prefers_session_hint() {
        let config = test_config("abc", "Model A");
        let turn1: GenerateContentRequest = serde_json::from_value(json!({
            "systemInstruction": { "parts": [{ "text": "sys <CURRENT_TIME>t1</CURRENT_TIME>" }] },
            "contents": [{ "role": "user", "parts": [{ "text": "<ADDITIONAL_METADATA>x</ADDITIONAL_METADATA>hello" }] }]
        }))
        .unwrap();
        let turn2: GenerateContentRequest = serde_json::from_value(json!({
            "systemInstruction": { "parts": [{ "text": "sys <CURRENT_TIME>t2</CURRENT_TIME>" }] },
            "contents": [{ "role": "user", "parts": [{ "text": "<ADDITIONAL_METADATA>y</ADDITIONAL_METADATA>hello" }] }]
        }))
        .unwrap();
        let a = build_invocation(&config, "abc", turn1.clone()).unwrap();
        let b = build_invocation(&config, "abc", turn2).unwrap();
        assert_eq!(a.conversation_id, b.conversation_id);

        let hinted = build_invocation_with_session(&config, "abc", Some("traj-99"), turn1).unwrap();
        assert!(hinted.conversation_id.starts_with("ag-"));
        assert_ne!(hinted.conversation_id, a.conversation_id);
    }

    #[test]
    fn decodes_thought_signature_and_multimodal_function_response_parts() {
        let replay = ProviderReplayState {
            provider_kind: "anthropic".into(),
            value: json!({ "blocks": [{ "type": "thinking", "thinking": "t", "signature": "s" }] }),
        };
        let encoded = STANDARD.encode(crate::model::encode_replay_token(&replay));
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "inspect" }] },
                { "role": "model", "parts": [
                    { "functionCall": { "name": "screenshot", "args": {}, "id": "c1" }, "thoughtSignature": encoded }
                ] },
                { "role": "user", "parts": [{
                    "functionResponse": {
                        "name": "screenshot",
                        "id": "c1",
                        "response": { "output": "ok" },
                        "parts": [{ "inlineData": { "mimeType": "image/png", "data": "AA==" } }]
                    }
                }] }
            ]
        }))
        .unwrap();
        let invocation = build_invocation(&test_config("abc", "Model A"), "abc", body).unwrap();
        let ProjectedContent::Assistant { replay_state, .. } =
            &invocation.request.history[1].content
        else {
            panic!("expected assistant");
        };
        assert_eq!(replay_state.as_ref(), Some(&replay));
        let ProjectedContent::ToolResult(result) = &invocation.request.history[2].content else {
            panic!("expected tool result");
        };
        assert_eq!(result.provider_parts.len(), 2);
        assert!(matches!(
            &result.provider_parts[1],
            ContentPart::Image { .. }
        ));
    }
}
