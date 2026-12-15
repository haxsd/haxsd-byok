//! Anthropic Messages 请求映射与 SSE 响应生成。
//!
//! 这里只做协议边界的翻译：请求变成共享的 `ModelInvocation`，共享的 `ModelEvent`
//! 流变回 Anthropic 的 `message_start` / `content_block_*` / `message_delta` /
//! `message_stop`。出站协议由 `crate::provider` 的适配器决定。
use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    model::{
        ContentPart, ModelInvocation, ModelSpec, ProjectedContent, ProjectedMessage, PromptSpec,
        ProviderReplayState, Role, ToolCallContent, ToolDefinition, ToolMetadata,
        ToolResultContent, Usage,
    },
    network::NetworkClients,
    provider::{FinishReason, ModelEvent},
    store::Store,
};

use super::{models, ApiError, ClaudeSettings};

/// URL 图片的下载上限与时限。Claude 客户端绝大多数时候发 base64，URL 只是协议允许的
/// 另一种来源；下载行为必须有明确边界，不能把任意地址变成无界的内存占用。
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const IMAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(20);

/// SSE 心跳间隔。上游还没产出第一个事件时也要让客户端看到字节，否则连接会被
/// 客户端自己的请求超时掐断。
pub const PING_INTERVAL: Duration = Duration::from_secs(10);

/// 中途 `role: "system"` 转成 user 文本块时加的一行说明：模型需要知道这段话不是
/// 用户说的，而是客户端插入的操作方提醒。
const OPERATOR_NOTE: &str = "[operator note from the client]";

const RESPONSES_REPLAY_PREFIX: &str = "haxsd-openai-responses:";
const CHAT_REPLAY_PREFIX: &str = "haxsd-openai-chat:";
const CROSS_REPLAY_B64_PREFIX: &str = "aGF4c2Qtb3BlbmFp";
const MAX_REPLAY_STATE_BYTES: usize = 512 * 1024;

pub struct PreparedRequest {
    pub invocation: ModelInvocation,
    /// 回给客户端的 `message.model`：原样回显它请求的 ID（缺省时用解析出的哈希）。
    pub requested_model: String,
    /// 客户端是否要求 SSE。`stream` 缺省按 Anthropic 的默认（非流式）处理。
    pub stream: bool,
}

/// 把 `POST /v1/messages` 的正文投影成一次共享模型调用。
///
/// 流式与非流式共用同一条投影与同一个上游调用：非流式只是把事件流收起之后再写成
/// 一份完整消息，协议语义（思考签名、停止序列、stop_reason）只实现一次。
pub async fn prepare(
    store: &Store,
    settings: &ClaudeSettings,
    body: &Value,
    clients: &NetworkClients,
) -> Result<PreparedRequest, ApiError> {
    let object = body
        .as_object()
        .ok_or_else(|| ApiError::invalid("request body must be a JSON object"))?;
    let stream = object
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_tokens = object
        .get("max_tokens")
        .and_then(Value::as_u64)
        .filter(|tokens| *tokens > 0)
        .ok_or_else(|| ApiError::invalid("max_tokens must be a positive integer"))?;
    let (invocation, requested_model) =
        build(store, settings, object, clients, Some(max_tokens), true).await?;
    Ok(PreparedRequest {
        invocation,
        requested_model,
        stream,
    })
}

/// `POST /v1/messages/count_tokens`：没有精确分词器，返回共享估算器的结果。
///
/// `max_tokens` 与 `stream` 在这个端点上都不是必填，所以复用同一个映射函数时只要求
/// 消息本身合法。
///
/// 这里**不下载 URL 图片**：估算只需要一个量级，而一次 20 秒的下载超时会把 Claude
/// Code 的计数请求变成网络副作用。图片按共享估算器的固定价格计入。
pub async fn count_tokens(
    store: &Store,
    settings: &ClaudeSettings,
    body: &Value,
    clients: &NetworkClients,
) -> Result<u64, ApiError> {
    let object = body
        .as_object()
        .ok_or_else(|| ApiError::invalid("request body must be a JSON object"))?;
    let (invocation, _) = build(store, settings, object, clients, None, false).await?;
    Ok(crate::model::estimate_context_tokens(
        &invocation.request.prompt,
        &invocation.request.history,
    ))
}

async fn build(
    store: &Store,
    settings: &ClaudeSettings,
    object: &serde_json::Map<String, Value>,
    clients: &NetworkClients,
    max_tokens: Option<u64>,
    fetch_images: bool,
) -> Result<(ModelInvocation, String), ApiError> {
    let requested = object.get("model").and_then(Value::as_str).unwrap_or("");
    let model = models::resolve(store, settings, requested).await?;
    let (mut history, leading_system) =
        history(object.get("messages"), clients, fetch_images).await?;
    replay_thinking(&mut history, &model);
    let prompt_instructions_tail = leading_system.clone();
    // 对话开头的 system 消息属于顶层 system：它们比 `system` 参数晚出现，接在后面
    // 保持时间顺序。
    let mut instructions = system_text(object.get("system"))?;
    for text in leading_system {
        if !instructions.is_empty() {
            instructions.push_str("\n\n");
        }
        instructions.push_str(&text);
    }
    let prompt = PromptSpec {
        instructions,
        tools: tool_definitions(object.get("tools"))?,
    };
    let stop_sequences = stop_sequences(object.get("stop_sequences"))?;

    let mut spec = ModelSpec::new(model.model_hash.clone());
    if let Some(requested) = max_tokens {
        spec.max_output_tokens = Some(match model.max_output_tokens() {
            Some(limit) => requested.min(limit),
            None => requested,
        });
    }
    spec.stop_sequences = stop_sequences;
    apply_thinking(object.get("thinking"), &mut spec)?;
    apply_client_options(object, &mut spec)?;
    let thinking_explicitly_disabled = object
        .get("thinking")
        .and_then(|value| value.get("type"))
        .and_then(Value::as_str)
        == Some("disabled");
    if thinking_explicitly_disabled {
        spec.reasoning.enabled = Some(false);
        spec.reasoning.effort = None;
        spec.reasoning.thinking_budget_tokens = None;
        spec.reasoning.prefer_effort = false;
    } else if spec.reasoning.effort.is_some() && spec.reasoning.enabled == Some(false) {
        spec.reasoning.enabled = Some(true);
    }
    if let Some(mut blocks) = cached_system_blocks(object.get("system")) {
        // 对话开头的 system 消息照旧接在顶层 system 之后（不带断点）。
        for text in leading_system_texts(&prompt_instructions_tail) {
            blocks.push(json!({"type": "text", "text": text}));
        }
        spec.client.anthropic_system_blocks = Some(blocks);
    }

    let call_id = format!("claude-{}", Uuid::new_v4());
    let conversation_id = object
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get("user_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| format!("claude:{value}"))
        .unwrap_or_else(|| call_id.clone());
    let invocation = ModelInvocation {
        purpose: crate::model::CallPurpose::Chat,
        client_source: crate::model::CallClient::Claude,
        run_id: call_id.clone(),
        call_id,
        conversation_id,
        provider_call_index: 0,
        request: crate::model::ModelRequest {
            prompt,
            model: spec,
            history,
        },
    };
    let echoed = if requested.trim().is_empty() {
        model.model_hash
    } else {
        requested.to_owned()
    };
    Ok((invocation, echoed))
}

fn leading_system_texts(texts: &[String]) -> impl Iterator<Item = &String> {
    texts.iter().filter(|text| !text.is_empty())
}

/// 客户端自己在 `system` 里放了缓存断点时，原样保留它的文本块。
///
/// 拼成一个字符串会丢掉这些断点（以及 1h ttl 之类的设置），Anthropic 上游只能按我们
/// 自己放的断点缓存，粒度更粗。没有断点时返回 `None`，走原来的拼接路径。
fn cached_system_blocks(value: Option<&Value>) -> Option<Vec<Value>> {
    let blocks = value?.as_array()?;
    if !blocks.iter().any(|block| {
        block
            .get("cache_control")
            .is_some_and(|value| !value.is_null())
    }) {
        return None;
    }
    let kept: Vec<Value> = blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter(|block| {
            block
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty())
        })
        .map(|block| {
            let mut kept = json!({"type": "text", "text": block["text"].clone()});
            if let Some(cache) = block.get("cache_control").filter(|value| !value.is_null()) {
                kept["cache_control"] = cache.clone();
            }
            kept
        })
        .collect();
    (!kept.is_empty()).then_some(kept)
}

/// 客户端请求级参数：`tool_choice`、`temperature`、`output_config.effort`。
///
/// effort 只在客户端给了时覆盖；没给时 `ModelConfig::configure` 仍按模型库配置补。
fn apply_client_options(
    object: &serde_json::Map<String, Value>,
    spec: &mut ModelSpec,
) -> Result<(), ApiError> {
    if let Some(choice) = object.get("tool_choice").filter(|value| !value.is_null()) {
        match choice.get("type").and_then(Value::as_str) {
            Some("auto" | "any" | "none") => {}
            Some("tool") if choice.get("name").and_then(Value::as_str).is_some() => {}
            _ => return Err(ApiError::invalid("unsupported tool_choice")),
        }
        spec.client.tool_choice = Some(choice.clone());
    }
    if let Some(value) = object.get("temperature").filter(|value| !value.is_null()) {
        let temperature = value
            .as_f64()
            .ok_or_else(|| ApiError::invalid("temperature must be a number"))?;
        spec.client.temperature = Some(temperature);
    }
    if let Some(value) = object.get("top_p").filter(|value| !value.is_null()) {
        let top_p = value
            .as_f64()
            .ok_or_else(|| ApiError::invalid("top_p must be a number"))?;
        if !(0.0..=1.0).contains(&top_p) {
            return Err(ApiError::invalid("top_p must be between 0 and 1"));
        }
        spec.client.top_p = Some(top_p);
    }
    if let Some(value) = object.get("top_k").filter(|value| !value.is_null()) {
        let top_k = value
            .as_u64()
            .ok_or_else(|| ApiError::invalid("top_k must be a non-negative integer"))?;
        if top_k == 0 {
            return Err(ApiError::invalid("top_k must be greater than zero"));
        }
        spec.client.top_k = Some(top_k);
    }
    if let Some(service_tier) = object
        .get("service_tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        spec.client.service_tier = Some(service_tier.to_owned());
    }
    if let Some(context_management) = object
        .get("context_management")
        .filter(|value| !value.is_null())
    {
        if !context_management.is_object() && !context_management.is_array() {
            return Err(ApiError::invalid(
                "context_management must be an object or array",
            ));
        }
        spec.client.context_management = Some(context_management.clone());
    }
    if let Some(effort) = object
        .get("output_config")
        .and_then(|config| config.get("effort"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
    {
        spec.reasoning.effort = Some(effort.to_owned());
    }
    Ok(())
}

/// `document` 块的文本降级。
///
/// base64 来源由 [`document_part`] 保留为 `ContentPart::Document` 原生透传；纯文本来源
/// 原样转成文本；其它来源换成一段明确的说明，而不是静默丢弃——模型至少知道这里有一份
/// 它看不到的文档，可以换用别的方式读取。
fn document_text(block: &Value) -> String {
    let title = block
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty());
    let source = block.get("source");
    let kind = source
        .and_then(|source| source.get("type"))
        .and_then(Value::as_str);
    if kind == Some("text") {
        if let Some(data) = source
            .and_then(|source| source.get("data"))
            .and_then(Value::as_str)
        {
            return match title {
                Some(title) => format!("[document: {title}]\n{data}"),
                None => data.to_owned(),
            };
        }
    }
    let media = source
        .and_then(|source| source.get("media_type"))
        .and_then(Value::as_str)
        .unwrap_or("unknown type");
    format!(
        "[document omitted{}: {media} content cannot be forwarded through this model gateway; read the file with a text-based tool instead]",
        title.map(|title| format!(" \"{title}\"")).unwrap_or_default()
    )
}

fn document_part(block: &Value, fetch_images: bool) -> Result<ContentPart, ApiError> {
    let Some(source) = block.get("source") else {
        return Ok(ContentPart::Text {
            text: document_text(block),
        });
    };
    let Some(kind) = source.get("type").and_then(Value::as_str) else {
        return Ok(ContentPart::Text {
            text: document_text(block),
        });
    };
    if kind != "base64" {
        return Ok(ContentPart::Text {
            text: document_text(block),
        });
    }
    let mime_type = source
        .get("media_type")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::invalid("document.source.media_type is required"))?;
    let encoded = source
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid("document.source.data is required"))?;
    // `/count_tokens` 只需要固定估算值，不解码整份 PDF；实际消息仍必须通过 base64 校验。
    let data = if fetch_images {
        STANDARD.decode(encoded).map_err(|error| {
            ApiError::invalid(format!("document.source.data is not base64: {error}"))
        })?
    } else {
        Vec::new()
    };
    Ok(ContentPart::Document {
        mime_type: mime_type.to_owned(),
        data,
        title: block
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned),
        cache_control: block
            .get("cache_control")
            .filter(|value| !value.is_null())
            .cloned(),
    })
}

fn system_text(value: Option<&Value>) -> Result<String, ApiError> {
    match value {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(Value::Array(blocks)) => {
            let mut text = String::new();
            for block in blocks {
                let Some(kind) = block.get("type").and_then(Value::as_str) else {
                    continue;
                };
                if kind != "text" {
                    continue;
                }
                if let Some(part) = block.get("text").and_then(Value::as_str) {
                    if !part.is_empty() {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(part);
                    }
                }
            }
            Ok(text)
        }
        Some(_) => Err(ApiError::invalid(
            "system must be a string or an array of text blocks",
        )),
    }
}

fn tool_definitions(value: Option<&Value>) -> Result<Vec<ToolDefinition>, ApiError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let tools = value
        .as_array()
        .ok_or_else(|| ApiError::invalid("tools must be an array"))?;
    tools
        .iter()
        .enumerate()
        .map(|(index, tool)| {
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| ApiError::invalid(format!("tools[{index}].name is required")))?;
            let parameters = tool
                .get("input_schema")
                .filter(|schema| schema.is_object())
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            Ok(ToolDefinition {
                name: name.to_owned(),
                description: tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                parameters,
                metadata: ToolMetadata {
                    strict: tool.get("strict").and_then(Value::as_bool).unwrap_or(false),
                    cache_control: tool
                        .get("cache_control")
                        .filter(|value| !value.is_null())
                        .cloned(),
                    ..Default::default()
                },
            })
        })
        .collect()
}

fn stop_sequences(value: Option<&Value>) -> Result<Vec<String>, ApiError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let sequences = value
        .as_array()
        .ok_or_else(|| ApiError::invalid("stop_sequences must be an array of strings"))?;
    Ok(sequences
        .iter()
        .filter_map(Value::as_str)
        .filter(|sequence| !sequence.is_empty())
        .map(str::to_owned)
        .collect())
}

fn apply_thinking(value: Option<&Value>, spec: &mut ModelSpec) -> Result<(), ApiError> {
    let mut enabled = false;
    match value {
        None | Some(Value::Null) => {}
        Some(Value::Object(object)) => match object.get("type").and_then(Value::as_str) {
            Some("enabled") => {
                enabled = true;
                spec.reasoning.thinking_budget_tokens =
                    object.get("budget_tokens").and_then(Value::as_u64);
            }
            Some("adaptive") => {
                enabled = true;
                // 客户端明确要走 adaptive + effort，模型库里保存的固定预算不能覆盖它。
                spec.reasoning.prefer_effort = true;
            }
            // `disabled` 与缺省都表示这一轮不要在网关侧再补思考：Claude 客户端的请求
            // 是自己能力的声明，不能按模型配置替它打开。
            Some("disabled") | None => {}
            Some(other) => {
                return Err(ApiError::invalid(format!(
                    "unsupported thinking type: {other}"
                )))
            }
        },
        Some(_) => return Err(ApiError::invalid("thinking must be an object")),
    }
    spec.reasoning.enabled = Some(enabled);
    Ok(())
}

/// 把入站 `messages` 投影成共享历史，并挑出属于顶层 system 的前导 system 文本。
///
/// `role: "system"` 在 Anthropic 的会话数组里不是合法角色，但 Opus 4.8+ 与一些未
/// 识别模型会把 reminder / attachment 以这个角色塞进对话中间。处理方式（参照
/// LiteLLM）：
/// - 对话开头的连续 system 合并进顶层 `system`；
/// - 中途的 system 转成带 operator note 的 user 文本块；
/// - 中途 system 一律排在 tool_result 之后，绝不插在 tool_use 与它的结果之间。
///
/// 已经存在的 user / assistant 消息不做改写，只新增块，缓存前缀因此保持稳定。
async fn history(
    value: Option<&Value>,
    clients: &NetworkClients,
    fetch_images: bool,
) -> Result<(Vec<ProjectedMessage>, Vec<String>), ApiError> {
    let Some(value) = value else {
        return Err(ApiError::invalid("messages is required"));
    };
    let messages = value
        .as_array()
        .ok_or_else(|| ApiError::invalid("messages must be an array"))?;
    if messages.is_empty() {
        return Err(ApiError::invalid("messages must not be empty"));
    }
    let mut history = Vec::new();
    let mut leading_system = Vec::new();
    let mut pending_system: Vec<(usize, String)> = Vec::new();
    let mut leading = true;
    for (index, message) in messages.iter().enumerate() {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::invalid(format!("messages[{index}].role is required")))?;
        let content = message
            .get("content")
            .ok_or_else(|| ApiError::invalid(format!("messages[{index}].content is required")))?;
        if role == "system" {
            let text = system_text(Some(content))?;
            if text.is_empty() {
                continue;
            }
            if leading {
                leading_system.push(text);
            } else {
                pending_system.push((index, text));
            }
            continue;
        }
        leading = false;
        match role {
            "user" => {
                // 含工具结果的用户消息必须紧跟在 assistant 的 tool_use 之后，所以
                // 待落位的 system 要等这条消息投影完再追加。
                let after_tool_result = has_tool_result(content);
                if !after_tool_result {
                    flush_system(&mut pending_system, &mut history);
                }
                user_message(index, content, clients, fetch_images, &mut history).await?;
                if after_tool_result {
                    flush_system(&mut pending_system, &mut history);
                }
            }
            "assistant" => {
                flush_system(&mut pending_system, &mut history);
                assistant_message(index, content, &mut history)?;
            }
            other => {
                return Err(ApiError::invalid(format!(
                    "unsupported message role: {other}"
                )))
            }
        }
    }
    flush_system(&mut pending_system, &mut history);
    Ok((history, leading_system))
}

fn has_tool_result(content: &Value) -> bool {
    content.as_array().is_some_and(|blocks| {
        blocks
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
    })
}

/// 把待落位的中途 system 写成一条独立的 user 消息：每个 system 文本块一个文本块，
/// 各带一行 operator note。连续多条合并进同一条消息，块顺序保持原样。
fn flush_system(pending: &mut Vec<(usize, String)>, history: &mut Vec<ProjectedMessage>) {
    if pending.is_empty() {
        return;
    }
    let index = pending[0].0;
    let parts = pending
        .drain(..)
        .map(|(_, text)| {
            let mut content = String::from(OPERATOR_NOTE);
            content.push('\n');
            content.push_str(&text);
            ContentPart::Text { text: content }
        })
        .collect();
    history.push(ProjectedMessage {
        message_id: message_id(index, 0),
        role: Role::User,
        content: ProjectedContent::Parts(parts),
    });
}

async fn user_message(
    index: usize,
    content: &Value,
    clients: &NetworkClients,
    fetch_images: bool,
    history: &mut Vec<ProjectedMessage>,
) -> Result<(), ApiError> {
    if let Some(text) = content.as_str() {
        push_user_text(index, text, history);
        return Ok(());
    }
    let blocks = content.as_array().ok_or_else(|| {
        ApiError::invalid(format!(
            "messages[{index}].content must be a string or an array"
        ))
    })?;
    let mut parts = Vec::new();
    let mut sequence = 0_usize;
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        parts.push(ContentPart::Text {
                            text: text.to_owned(),
                        });
                    }
                }
            }
            Some("image") => parts.push(image_part(block, clients, fetch_images).await?),
            Some("document") => parts.push(document_part(block, fetch_images)?),
            Some("tool_result") => {
                flush_parts(index, sequence, &mut parts, history);
                sequence += 1;
                history.push(
                    tool_result_message(index, sequence, block, clients, fetch_images).await?,
                );
                sequence += 1;
            }
            // 未识别的块（未来的协议扩展）跳过，而不是让整轮请求失败。
            Some(_) | None => {}
        }
    }
    flush_parts(index, sequence, &mut parts, history);
    Ok(())
}

fn assistant_message(
    index: usize,
    content: &Value,
    history: &mut Vec<ProjectedMessage>,
) -> Result<(), ApiError> {
    let blocks = match content {
        Value::String(text) => {
            if !text.is_empty() {
                history.push(ProjectedMessage {
                    message_id: message_id(index, 0),
                    role: Role::Assistant,
                    content: ProjectedContent::Assistant {
                        text: text.clone(),
                        thinking: String::new(),
                        replay_state: None,
                        calls: Vec::new(),
                    },
                });
            }
            return Ok(());
        }
        Value::Array(blocks) => blocks,
        _ => {
            return Err(ApiError::invalid(format!(
                "messages[{index}].content must be a string or an array"
            )))
        }
    };
    let mut text = String::new();
    let mut thinking = String::new();
    let mut calls = Vec::new();
    let mut replay_blocks = Vec::new();
    let mut explicit_replay = None;
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(part) = block.get("text").and_then(Value::as_str) {
                    if !part.is_empty() {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(part);
                    }
                }
            }
            Some("thinking") => {
                let part = block.get("thinking").and_then(Value::as_str).unwrap_or("");
                thinking.push_str(part);
                let signature = block.get("signature").and_then(Value::as_str).unwrap_or("");
                if !signature.is_empty() {
                    replay_blocks.push(json!({
                        "type": "thinking",
                        "thinking": part,
                        "signature": signature,
                    }));
                }
            }
            Some("redacted_thinking") => {
                // 跨协议不透明推理状态由网关打成 base64 存进 redacted_thinking.data；
                // 原生 Anthropic 块则保留供直接回放。
                if let Some(data) = block.get("data").and_then(Value::as_str) {
                    if let Some(state) = decode_cross_provider_replay(data) {
                        explicit_replay = Some(state);
                    } else {
                        replay_blocks.push(block.clone());
                    }
                }
            }
            Some("tool_use") => {
                let call_id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        ApiError::invalid(format!(
                            "messages[{index}].content tool_use.id is required"
                        ))
                    })?;
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| {
                        ApiError::invalid(format!(
                            "messages[{index}].content tool_use.name is required"
                        ))
                    })?;
                calls.push(ToolCallContent {
                    index: calls.len(),
                    call_id: call_id.to_owned(),
                    name: name.to_owned(),
                    arguments: block.get("input").cloned().unwrap_or_else(|| json!({})),
                });
            }
            Some(_) | None => {}
        }
    }
    if text.is_empty()
        && thinking.is_empty()
        && calls.is_empty()
        && replay_blocks.is_empty()
        && explicit_replay.is_none()
    {
        return Ok(());
    }
    let replay_state = explicit_replay.or_else(|| {
        (!replay_blocks.is_empty()).then(|| ProviderReplayState {
            provider_kind: "anthropic".into(),
            value: json!({"blocks": replay_blocks}),
        })
    });
    history.push(ProjectedMessage {
        message_id: message_id(index, 0),
        role: Role::Assistant,
        content: ProjectedContent::Assistant {
            text,
            thinking,
            replay_state,
            calls,
        },
    });
    Ok(())
}

fn encode_cross_provider_replay(state: &ProviderReplayState) -> Option<String> {
    let prefix = match state.provider_kind.as_str() {
        "openai_responses" => RESPONSES_REPLAY_PREFIX,
        "openai_chat" => CHAT_REPLAY_PREFIX,
        _ => return None,
    };
    let encoded_json = serde_json::to_string(&state.value).ok()?;
    let payload_len = prefix.len() + encoded_json.len();
    if payload_len > MAX_REPLAY_STATE_BYTES {
        tracing::warn!(
            provider_kind = %state.provider_kind,
            bytes = payload_len,
            limit = MAX_REPLAY_STATE_BYTES,
            "cross-provider replay state exceeds limit; skipping redacted_thinking block"
        );
        return None;
    }
    let mut payload = String::with_capacity(payload_len);
    payload.push_str(prefix);
    payload.push_str(&encoded_json);
    Some(STANDARD.encode(payload.as_bytes()))
}

fn decode_cross_provider_replay(data: &str) -> Option<ProviderReplayState> {
    let max_b64_len = MAX_REPLAY_STATE_BYTES.div_ceil(3) * 4 + 4;
    if data.len() > max_b64_len {
        if data.starts_with(CROSS_REPLAY_B64_PREFIX) {
            tracing::warn!(
                encoded_len = data.len(),
                limit = MAX_REPLAY_STATE_BYTES,
                "cross-provider replay payload exceeds limit; degrading replay"
            );
        }
        return None;
    }
    let raw = match STANDARD.decode(data) {
        Ok(raw) => raw,
        Err(error) => {
            if data.starts_with(CROSS_REPLAY_B64_PREFIX) {
                tracing::warn!(
                    %error,
                    "cross-provider replay payload failed base64 decoding; degrading replay"
                );
            }
            return None;
        }
    };
    if !raw.starts_with(b"haxsd-openai-") {
        return None;
    }
    if raw.len() > MAX_REPLAY_STATE_BYTES {
        tracing::warn!(
            bytes = raw.len(),
            limit = MAX_REPLAY_STATE_BYTES,
            "decoded cross-provider replay payload exceeds limit; degrading replay"
        );
        return None;
    }
    let text = match String::from_utf8(raw) {
        Ok(text) => text,
        Err(error) => {
            tracing::warn!(
                %error,
                "cross-provider replay payload is not valid UTF-8; degrading replay"
            );
            return None;
        }
    };
    let (provider_kind, rest) = if let Some(rest) = text.strip_prefix(RESPONSES_REPLAY_PREFIX) {
        ("openai_responses", rest)
    } else {
        let rest = text.strip_prefix(CHAT_REPLAY_PREFIX)?;
        ("openai_chat", rest)
    };
    match serde_json::from_str::<Value>(rest) {
        Ok(value) => Some(ProviderReplayState {
            provider_kind: provider_kind.into(),
            value,
        }),
        Err(error) => {
            tracing::warn!(
                provider_kind,
                %error,
                "cross-provider replay payload JSON is corrupted; degrading replay"
            );
            None
        }
    }
}

fn replay_thinking(history: &mut [ProjectedMessage], model: &crate::model::ModelConfig) {
    if model.model_type != crate::model::ModelType::OpenAi
        || model.openai_endpoint.as_str() != crate::model::OPENAI_CHAT_ENDPOINT
    {
        return;
    }
    for message in history.iter_mut() {
        let ProjectedContent::Assistant {
            thinking,
            replay_state,
            ..
        } = &mut message.content
        else {
            continue;
        };
        if replay_state
            .as_ref()
            .is_some_and(|state| state.provider_kind == "openai_chat")
        {
            continue;
        }
        if !thinking.is_empty() {
            *replay_state = Some(ProviderReplayState {
                provider_kind: "openai_chat".into(),
                value: json!({ "reasoning_content": thinking }),
            });
        }
    }
}

async fn tool_result_message(
    index: usize,
    ordinal: usize,
    block: &Value,
    clients: &NetworkClients,
    fetch_images: bool,
) -> Result<ProjectedMessage, ApiError> {
    let call_id = block
        .get("tool_use_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            ApiError::invalid(format!(
                "messages[{index}].content tool_result.tool_use_id is required"
            ))
        })?
        .to_owned();
    let mut text = String::new();
    let mut provider_parts = Vec::new();
    match block.get("content") {
        None | Some(Value::Null) => {}
        Some(Value::String(content)) => text.push_str(content),
        Some(Value::Array(parts)) => {
            for part in parts {
                match part.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(value) = part.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(value);
                            provider_parts.push(ContentPart::Text {
                                text: value.to_owned(),
                            });
                        }
                    }
                    Some("image") => {
                        provider_parts.push(image_part(part, clients, fetch_images).await?)
                    }
                    Some("document") => {
                        provider_parts.push(document_part(part, fetch_images)?);
                        let value = document_text(part);
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&value);
                    }
                    Some(_) | None => {}
                }
            }
        }
        Some(_) => {
            return Err(ApiError::invalid(format!(
                "messages[{index}].content tool_result.content must be a string or an array"
            )))
        }
    }
    Ok(ProjectedMessage {
        message_id: message_id(index, ordinal),
        role: Role::Tool,
        content: ProjectedContent::ToolResult(ToolResultContent {
            call_id,
            // tool_result 不回传工具名；出站 Anthropic 适配器只使用 call_id 与内容。
            name: "_".into(),
            content: text,
            is_error: block
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            image: None,
            provider_parts,
        }),
    })
}

fn push_user_text(index: usize, text: &str, history: &mut Vec<ProjectedMessage>) {
    if text.is_empty() {
        return;
    }
    history.push(ProjectedMessage {
        message_id: message_id(index, 0),
        role: Role::User,
        content: ProjectedContent::Parts(vec![ContentPart::Text {
            text: text.to_owned(),
        }]),
    });
}

fn flush_parts(
    index: usize,
    ordinal: usize,
    parts: &mut Vec<ContentPart>,
    history: &mut Vec<ProjectedMessage>,
) {
    if parts.is_empty() {
        return;
    }
    history.push(ProjectedMessage {
        message_id: message_id(index, ordinal),
        role: Role::User,
        content: ProjectedContent::Parts(std::mem::take(parts)),
    });
}

fn message_id(index: usize, ordinal: usize) -> String {
    let mut id = String::from("claude-message-");
    id.push_str(&index.to_string());
    id.push('-');
    id.push_str(&ordinal.to_string());
    id
}

/// 图片块 → canonical 图片。`fetch_images` 为假时（`/count_tokens`）只做形状校验，
/// 不解码也不下载：估算器对空字节给出固定价格，正好是"知道这里有一张图"的量级。
async fn image_part(
    block: &Value,
    clients: &NetworkClients,
    fetch_images: bool,
) -> Result<ContentPart, ApiError> {
    let source = block
        .get("source")
        .ok_or_else(|| ApiError::invalid("image.source is required"))?;
    match source.get("type").and_then(Value::as_str) {
        Some("base64") => {
            let mime_type = source
                .get("media_type")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| ApiError::invalid("image.source.media_type is required"))?;
            let encoded = source
                .get("data")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiError::invalid("image.source.data is required"))?;
            if !fetch_images {
                if encoded.is_empty() {
                    return Err(ApiError::invalid("image.source.data is required"));
                }
                return Ok(ContentPart::Image {
                    mime_type: mime_type.to_owned(),
                    data: Vec::new(),
                });
            }
            let data = STANDARD.decode(encoded).map_err(|error| {
                ApiError::invalid(format!("image.source.data is not base64: {error}"))
            })?;
            Ok(ContentPart::Image {
                mime_type: mime_type.to_owned(),
                data,
            })
        }
        Some("url") => {
            let url = source
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiError::invalid("image.source.url is required"))?;
            if !fetch_images {
                // 校验 URL 形状但不联网：估算只需要"这里有一张图"。
                reqwest::Url::parse(url)
                    .map_err(|error| ApiError::invalid(format!("invalid image URL: {error}")))?;
                return Ok(ContentPart::Image {
                    mime_type: "image/unknown".into(),
                    data: Vec::new(),
                });
            }
            let (mime_type, data) = fetch_image(clients, url).await?;
            Ok(ContentPart::Image { mime_type, data })
        }
        Some(other) => Err(ApiError::invalid(format!(
            "unsupported image source type: {other}"
        ))),
        None => Err(ApiError::invalid("image.source.type is required")),
    }
}

/// 图片 URL 不得落到 RFC 6890 里的保留/特殊用途网段。
///
/// 只挡私有网段与回环是不够的：`0.0.0.0/8`、运营商级 NAT 之外的几种"文档/基准"网段、
/// `198.18.0.0/15` 这类用于设备间链路测试的地址、以及 `240.0.0.0/4` 保留段在某些栈上
/// 会被路由到本机或内网设备。判据取自 IANA 的 IPv4/IPv6 特殊用途地址注册表。
fn is_disallowed_image_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                // 0.0.0.0/8：本网络，不少栈把它解释成本机。
                || octets[0] == 0
                // 192.0.0.0/24：IETF 协议分配。
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
                // 192.0.2.0/24、198.51.100.0/24、203.0.113.0/24：文档示例网段。
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 2)
                || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
                || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113)
                // 198.18.0.0/15：网络设备基准测试。
                || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
                // 100.64.0.0/10：运营商级 NAT。
                || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
                // 240.0.0.0/4：保留段（含已弃用的 255.255.255.255 广播）。
                || octets[0] >= 240
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_disallowed_image_ip(std::net::IpAddr::V4(mapped));
            }
            let segments = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // fc00::/7 唯一本地地址。
                || (segments[0] & 0xfe00) == 0xfc00
                // fe80::/10 链路本地。
                || (segments[0] & 0xffc0) == 0xfe80
                // ::/96 已弃用的 IPv4-compatible 地址（含 ::1 之外的 IPv4 投影）。
                || segments[..6] == [0, 0, 0, 0, 0, 0]
                // 64:ff9b::/96 与 64:ff9b:1::/48：NAT64 翻译前缀，可以指回内网。
                || (segments[0] == 0x0064
                    && segments[1] == 0xff9b
                    && (segments[2] == 0 || segments[2] == 1))
                // 100::/64 丢弃前缀。
                || (segments[0] == 0x0100
                    && segments[1] == 0
                    && segments[2] == 0
                    && segments[3] == 0)
                // 2001:db8::/32 文档网段。
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
                // 2001:2::/48 基准测试。
                || (segments[0] == 0x2001 && segments[1] == 0x0002 && segments[2] == 0)
                // fec0::/10 弃用的站点本地地址。
                || (segments[0] & 0xffc0) == 0xfec0
        }
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static ALLOW_LOOPBACK_IMAGE_URL_FOR_TEST: bool;
}

async fn validate_public_image_url(
    parsed: &reqwest::Url,
) -> Result<Option<(String, Vec<std::net::SocketAddr>)>, ApiError> {
    #[cfg(test)]
    if ALLOW_LOOPBACK_IMAGE_URL_FOR_TEST
        .try_with(|allowed| *allowed)
        .unwrap_or(false)
    {
        return Ok(None);
    }
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ApiError::invalid("image URL must use http or https"));
    }
    let Some(host) = parsed.host_str() else {
        return Err(ApiError::invalid("image URL must include a host"));
    };
    let normalized = host.trim_start_matches('[').trim_end_matches(']');
    if normalized.eq_ignore_ascii_case("localhost")
        || normalized.to_ascii_lowercase().ends_with(".localhost")
    {
        return Err(ApiError::invalid("image URL must not target localhost"));
    }
    // 字面 IP 没有 DNS 可被重绑，所以不需要钉住解析结果；仍然禁重定向。
    if let Ok(ip) = normalized.parse::<std::net::IpAddr>() {
        if is_disallowed_image_ip(ip) {
            return Err(ApiError::invalid(
                "image URL must not target private or loopback networks",
            ));
        }
        return Ok(None);
    }
    // 域名：这次解析出的地址既要校验、也要钉给 reqwest，否则校验与真正连接会各解析
    // 一次，中间那段就是 DNS rebinding 的窗口。解析失败也不放行——以前静默放行等于
    // 让一个临时性故障变成一次未校验的请求。
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| ApiError::invalid("image URL must include a valid port"))?;
    let addrs = tokio::net::lookup_host((normalized, port))
        .await
        .map_err(|error| ApiError::invalid(format!("image URL host resolution failed: {error}")))?
        .collect::<Vec<_>>();
    if addrs.is_empty() {
        return Err(ApiError::invalid("image URL host resolved to no addresses"));
    }
    for addr in &addrs {
        if is_disallowed_image_ip(addr.ip()) {
            return Err(ApiError::invalid(
                "image URL must not resolve to private or loopback networks",
            ));
        }
    }
    Ok(Some((normalized.to_owned(), addrs)))
}

/// 下载 URL 图片。共享消息类型只存字节，没有 URL 形态，所以这里必须把图片取回来——
/// 或者明确拒绝；让 URL 原样穿过投影会在出站适配器里变成一张空图片。
async fn fetch_image(clients: &NetworkClients, url: &str) -> Result<(String, Vec<u8>), ApiError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|error| ApiError::invalid(format!("invalid image URL: {error}")))?;
    let pinned = validate_public_image_url(&parsed).await?;
    let client = match &pinned {
        Some((host, addrs)) => clients.image_fetch_client(host, addrs).await,
        None => clients.image_fetch_client("", &[]).await,
    }
    .map_err(|error| models::internal(error.to_string()))?;
    let response = client
        .get(parsed)
        .timeout(IMAGE_FETCH_TIMEOUT)
        .send()
        .await
        .map_err(|error| ApiError::invalid(format!("image download failed: {error}")))?;
    // 客户端禁了重定向：3xx 原样回来时不能当成图片，也不能跟着跳到未校验的地址。
    if response.status().is_redirection() {
        return Err(ApiError::invalid(format!(
            "image URL redirected with HTTP {}",
            response.status()
        )));
    }
    if !response.status().is_success() {
        return Err(ApiError::invalid(format!(
            "image download returned HTTP {}",
            response.status()
        )));
    }
    let mime_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or(value).trim().to_owned())
        .filter(|value| value.starts_with("image/"))
        .ok_or_else(|| ApiError::invalid("image URL did not return an image content type"))?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_IMAGE_BYTES as u64)
    {
        return Err(ApiError::invalid("image is larger than 20 MB"));
    }
    let mut data = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|error| ApiError::invalid(format!("image download failed: {error}")))?;
        if data.len() + chunk.len() > MAX_IMAGE_BYTES {
            return Err(ApiError::invalid("image is larger than 20 MB"));
        }
        data.extend_from_slice(&chunk);
    }
    Ok((mime_type, data))
}

/// 共享事件流 → Anthropic SSE 事件。
pub struct ResponseTranslator {
    message_id: String,
    model: String,
    next_index: usize,
    open: Option<OpenBlock>,
    /// 客户端内容块下标 → 已预留的工具块；参数缓冲到 `ToolCallEnd` 再整段交付。
    ///
    /// 以客户端块下标为键，交付顺序就等于调用顺序，与 provider 交错完成的顺序无关。
    tools: BTreeMap<usize, PendingTool>,
    /// `message_start` 里的输入估算；`message_delta` 的权威用量会覆盖它。
    estimated_input_tokens: u64,
    usage: Usage,
    context_management: Option<serde_json::Value>,
    finish: Option<FinishReason>,
    stopped_by: Option<String>,
    text: StopFilter,
    finished: bool,
}

struct OpenBlock {
    index: usize,
    kind: BlockKind,
    provider_index: usize,
}

/// 一个已经开始、但还没收完参数的工具调用。
struct PendingTool {
    /// provider 给的工具下标；`ToolCallArgumentsDelta` / `ToolCallEnd` 按它找回来。
    provider_index: usize,
    call_id: String,
    name: String,
    arguments: String,
    /// provider 已经发了 `ToolCallEnd`；等前面的工具先交付完再整段发出。
    ended: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Thinking,
}

impl ResponseTranslator {
    pub fn new(
        message_id: impl Into<String>,
        model: impl Into<String>,
        stop_sequences: Vec<String>,
        estimated_input_tokens: u64,
    ) -> Self {
        Self {
            message_id: message_id.into(),
            model: model.into(),
            next_index: 0,
            open: None,
            tools: BTreeMap::new(),
            estimated_input_tokens,
            usage: Usage::default(),
            context_management: None,
            finish: None,
            stopped_by: None,
            text: StopFilter::new(stop_sequences),
            finished: false,
        }
    }

    pub fn start(&self) -> Value {
        json!({
            "type": "message_start",
            "message": {
                "id": self.message_id,
                "type": "message",
                "role": "assistant",
                "model": self.model,
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "context_management": null,
                // 客户端在 `message_start` 就要显示上下文占用，而权威用量要到
                // `message_delta` 才到；这里给共享估算器的值，后者仍然覆盖它。
                "usage": {
                    "input_tokens": self.estimated_input_tokens,
                    "output_tokens": 0,
                },
            },
        })
    }

    pub fn push(&mut self, event: ModelEvent) -> Vec<Value> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        if self.stopped_by.is_some() {
            // 停止序列命中之后不再产出内容；用量与终止原因仍要收下。
            match event {
                ModelEvent::Usage(usage) => self.usage = usage,
                ModelEvent::Done(reason) => self.finish = Some(reason),
                ModelEvent::ProviderReplayState(state) => self.redacted_blocks(&mut out, state),
                ModelEvent::ContextManagement(context) => {
                    self.context_management = Some(context);
                }
                _ => {}
            }
            return out;
        }
        match event {
            ModelEvent::Start { .. } => {}
            ModelEvent::TextStart => {
                self.open_block(&mut out, BlockKind::Text, 0);
            }
            ModelEvent::TextDelta(delta) => {
                self.ensure_open(&mut out, BlockKind::Text, 0);
                let text = self.text.push(&delta);
                if !text.is_empty() {
                    self.delta(
                        &mut out,
                        BlockKind::Text,
                        0,
                        json!({
                            "type": "text_delta",
                            "text": text,
                        }),
                    );
                }
                if self.text.stopped.is_some() {
                    self.stopped_by = self.text.stopped.clone();
                    self.close(&mut out);
                }
            }
            ModelEvent::TextEnd => self.close_kind(&mut out, BlockKind::Text),
            ModelEvent::ThinkingStart => {
                self.open_block(&mut out, BlockKind::Thinking, 0);
            }
            ModelEvent::ThinkingDelta(delta) => {
                self.ensure_open(&mut out, BlockKind::Thinking, 0);
                self.delta(
                    &mut out,
                    BlockKind::Thinking,
                    0,
                    json!({
                        "type": "thinking_delta",
                        "thinking": delta,
                    }),
                );
            }
            ModelEvent::ThinkingSignature(signature) => {
                if self
                    .open
                    .as_ref()
                    .is_some_and(|b| b.kind == BlockKind::Thinking)
                {
                    self.delta(
                        &mut out,
                        BlockKind::Thinking,
                        0,
                        json!({
                            "type": "signature_delta",
                            "signature": signature,
                        }),
                    );
                }
            }
            ModelEvent::ThinkingEnd => self.close_kind(&mut out, BlockKind::Thinking),
            ModelEvent::ToolCallStart {
                index,
                call_id,
                name,
            } => {
                // 只预留块下标：参数可能交错到达（Anthropic 用 index 区分并行工具），
                // 而一个流里同时只能有一个打开的内容块。整段参数在 `ToolCallEnd`
                // 统一交付，见 `flush_tool`。
                if !self.tools.values().any(|tool| tool.provider_index == index) {
                    let block = self.next_index;
                    self.next_index += 1;
                    self.tools.insert(
                        block,
                        PendingTool {
                            provider_index: index,
                            call_id,
                            name,
                            arguments: String::new(),
                            ended: false,
                        },
                    );
                }
            }
            ModelEvent::ToolCallArgumentsDelta { index, delta } => {
                // 没有 start 的参数增量无法写进合法的 content block；丢掉它，
                // 而不是发一段没有块头的 delta。
                if let Some(tool) = self.pending_tool_mut(index) {
                    tool.arguments.push_str(&delta);
                }
            }
            ModelEvent::ToolCallEnd { index } => {
                if let Some(tool) = self.pending_tool_mut(index) {
                    tool.ended = true;
                }
                self.flush_finished_tools(&mut out);
            }
            ModelEvent::ProviderReplayState(state) => {
                self.redacted_blocks(&mut out, state);
            }
            ModelEvent::ContextManagement(context) => {
                self.context_management = Some(context);
            }
            ModelEvent::StopSequence(sequence) => {
                // 上游命中的停止序列是权威答案：本地过滤器只能在文本里看见序列时
                // 才命中，模型在序列前就收尾时它无从得知。以它为准并关掉当前块，
                // 后面不会再产出内容。
                if self.stopped_by.is_none() {
                    self.stopped_by = Some(sequence);
                    self.close(&mut out);
                }
            }
            ModelEvent::Usage(usage) => self.usage = usage,
            ModelEvent::Done(reason) => self.finish = Some(reason),
        }
        out
    }

    pub fn finish(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        self.finished = true;
        // provider 没发 `ToolCallEnd` 就结束时，缓冲的参数仍然要交付：块已经预留，
        // 丢掉等于让客户端看到一次没有参数的工具调用。顺序仍是调用顺序。
        for (block, tool) in std::mem::take(&mut self.tools) {
            self.flush_tool(&mut out, block, tool);
        }
        self.close(&mut out);
        let mut message_delta = json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": self.stop_reason(),
                "stop_sequence": self.stopped_by,
            },
            "usage": self.usage_json(),
        });
        message_delta["context_management"] =
            self.context_management.clone().unwrap_or(Value::Null);
        out.push(message_delta);
        out.push(json!({"type": "message_stop"}));
        out
    }

    /// 流中途失败：Anthropic 用 `error` 事件终止，不发 `message_delta` / `message_stop`。
    pub fn fail(&mut self, error: &crate::Error) -> Value {
        self.finished = true;
        let error = ApiError::from_error(error);
        json!({
            "type": "error",
            "error": {"type": error.kind, "message": error.message},
        })
    }

    fn stop_reason(&self) -> &'static str {
        match self.finish {
            Some(FinishReason::Length) => "max_tokens",
            Some(FinishReason::ToolUse) => "tool_use",
            _ if self.stopped_by.is_some() => "stop_sequence",
            _ => "end_turn",
        }
    }

    fn usage_json(&self) -> Value {
        let cache_read = self.usage.cache_read_tokens.unwrap_or(0);
        let cache_write = self.usage.cache_write_tokens.unwrap_or(0);
        let input = self
            .usage
            .context_input_tokens
            .map(|total| total.saturating_sub(cache_read).saturating_sub(cache_write))
            .or(self.usage.input_tokens)
            .unwrap_or(0);
        let mut usage = json!({
            "input_tokens": input,
            "output_tokens": self.usage.output_tokens.unwrap_or(0),
        });
        if self.usage.cache_read_tokens.is_some() {
            usage["cache_read_input_tokens"] = json!(cache_read);
        }
        if self.usage.cache_write_tokens.is_some() {
            usage["cache_creation_input_tokens"] = json!(cache_write);
        }
        usage
    }

    fn ensure_open(&mut self, out: &mut Vec<Value>, kind: BlockKind, provider_index: usize) {
        if self.open.as_ref().is_some_and(|block| block.kind == kind) {
            return;
        }
        self.open_block(out, kind, provider_index);
    }

    fn open_block(
        &mut self,
        out: &mut Vec<Value>,
        kind: BlockKind,
        provider_index: usize,
    ) -> usize {
        self.close(out);
        let index = self.next_index;
        self.next_index += 1;
        self.open = Some(OpenBlock {
            index,
            kind,
            provider_index,
        });
        let content_block = match kind {
            BlockKind::Text => json!({"type": "text", "text": ""}),
            BlockKind::Thinking => json!({"type": "thinking", "thinking": ""}),
        };
        out.push(json!({
            "type": "content_block_start",
            "index": index,
            "content_block": content_block,
        }));
        index
    }

    /// 一个工具调用收尾：关掉打开中的块，再写完整的三段（start → delta → stop）。
    ///
    /// 参数一次性交付而不是边到边转：并行工具的参数在流里可能交错，而协议一次只允许
    /// 一个打开的内容块，边转必然给交错的那一方丢字节（以前非流式会得到 `input: {}`）。
    fn flush_tool(&mut self, out: &mut Vec<Value>, block: usize, tool: PendingTool) {
        self.close(out);
        out.push(json!({
            "type": "content_block_start",
            "index": block,
            "content_block": {
                "type": "tool_use",
                "id": tool.call_id,
                "name": tool.name,
                "input": {},
            },
        }));
        if !tool.arguments.is_empty() {
            out.push(json!({
                "type": "content_block_delta",
                "index": block,
                "delta": {"type": "input_json_delta", "partial_json": tool.arguments},
            }));
        }
        out.push(json!({
            "type": "content_block_stop",
            "index": block,
        }));
    }

    /// 按块下标（= 调用顺序）依次交付已经收完参数的工具。
    ///
    /// 后开始的工具可能先收完（并行工具交错完成）；先交付它会让客户端收到
    /// `index: 1` 的块头却没有 `index: 0`，按数组累积的 SDK 会错位。所以只要
    /// 前一个工具还没收完，后面收完的也先压着。
    fn flush_finished_tools(&mut self, out: &mut Vec<Value>) {
        while self.tools.values().next().is_some_and(|tool| tool.ended) {
            let Some(block) = self.tools.keys().next().copied() else {
                return;
            };
            if let Some(tool) = self.tools.remove(&block) {
                self.flush_tool(out, block, tool);
            }
        }
    }

    fn pending_tool_mut(&mut self, provider_index: usize) -> Option<&mut PendingTool> {
        self.tools
            .values_mut()
            .find(|tool| tool.provider_index == provider_index)
    }

    fn delta(&self, out: &mut Vec<Value>, kind: BlockKind, provider_index: usize, delta: Value) {
        let Some(block) = self.open.as_ref() else {
            return;
        };
        if block.kind != kind || block.provider_index != provider_index {
            return;
        }
        out.push(json!({
            "type": "content_block_delta",
            "index": block.index,
            "delta": delta,
        }));
    }

    fn close_kind(&mut self, out: &mut Vec<Value>, kind: BlockKind) {
        if self.open.as_ref().is_some_and(|block| block.kind == kind) {
            self.close(out);
        }
    }

    fn close(&mut self, out: &mut Vec<Value>) {
        let Some(block) = self.open.take() else {
            return;
        };
        if block.kind == BlockKind::Text {
            let rest = self.text.flush();
            if !rest.is_empty() {
                out.push(json!({
                    "type": "content_block_delta",
                    "index": block.index,
                    "delta": {"type": "text_delta", "text": rest},
                }));
            }
        }
        out.push(json!({
            "type": "content_block_stop",
            "index": block.index,
        }));
    }

    fn redacted_blocks(&mut self, out: &mut Vec<Value>, state: ProviderReplayState) {
        if state.provider_kind != "anthropic" {
            if let Some(encoded) = encode_cross_provider_replay(&state) {
                let index = self.next_index;
                self.next_index += 1;
                self.close(out);
                out.push(json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {
                        "type": "redacted_thinking",
                        "data": encoded,
                    },
                }));
                out.push(json!({
                    "type": "content_block_stop",
                    "index": index,
                }));
            }
            return;
        }
        let Some(blocks) = state.value.get("blocks").and_then(Value::as_array) else {
            return;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("redacted_thinking") {
                continue;
            }
            let index = self.next_index;
            self.next_index += 1;
            self.close(out);
            out.push(json!({
                "type": "content_block_start",
                "index": index,
                "content_block": block,
            }));
            out.push(json!({
                "type": "content_block_stop",
                "index": index,
            }));
        }
    }
}

/// 把 [`ResponseTranslator`] 产出的事件折叠成一条完整的 Anthropic 消息。
///
/// 非流式响应与流式响应必须同源：停止序列、思考签名、工具参数拼接都只在 translator
/// 里实现一次，这里只负责「事件 → 最终文档」，不重新解释 provider 事件。
#[derive(Default)]
pub struct MessageAssembler {
    message: Value,
    blocks: BTreeMap<usize, Value>,
    partial_json: HashMap<usize, String>,
}

impl MessageAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, event: &Value) -> Result<(), ApiError> {
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                self.message = event.get("message").cloned().unwrap_or(Value::Null);
                self.message["content"] = Value::Array(Vec::new());
            }
            Some("content_block_start") => {
                let block = event.get("content_block").cloned().unwrap_or(Value::Null);
                self.blocks.insert(block_index(event), block);
            }
            Some("content_block_delta") => {
                let index = block_index(event);
                let Some(block) = self.blocks.get_mut(&index) else {
                    return Ok(());
                };
                let Some(delta) = event.get("delta") else {
                    return Ok(());
                };
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => append(block, "text", delta.get("text")),
                    Some("thinking_delta") => append(block, "thinking", delta.get("thinking")),
                    Some("signature_delta") => append(block, "signature", delta.get("signature")),
                    Some("input_json_delta") => {
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                            self.partial_json
                                .entry(index)
                                .or_default()
                                .push_str(partial);
                        }
                    }
                    _ => {}
                }
            }
            Some("content_block_stop") => {
                let index = block_index(event);
                let Some(partial) = self.partial_json.remove(&index) else {
                    return Ok(());
                };
                if let Some(block) = self.blocks.get_mut(&index) {
                    // 参数解析失败不能折成 `{}`：那会把"工具收到了空参数"当成成功交给
                    // 客户端，工具会带着错误的理解执行下去。上游协议错误 -> 502。
                    block["input"] = parse_tool_arguments(&partial)?;
                }
            }
            Some("message_delta") => {
                if let Some(delta) = event.get("delta") {
                    if let Some(stop_reason) = delta.get("stop_reason") {
                        self.message["stop_reason"] = stop_reason.clone();
                    }
                    if let Some(stop_sequence) = delta.get("stop_sequence") {
                        self.message["stop_sequence"] = stop_sequence.clone();
                    }
                }
                if let Some(usage) = event.get("usage") {
                    self.message["usage"] = usage.clone();
                }
                if let Some(context_management) = event.get("context_management") {
                    self.message["context_management"] = context_management.clone();
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Value, ApiError> {
        let mut message = self.message;
        if !message.is_object() {
            // 上游没发 message_start 时给客户端一个形状完整的空消息，而不是 null。
            message = json!({
                "id": "",
                "type": "message",
                "role": "assistant",
                "model": "",
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "context_management": null,
                "usage": {"input_tokens": 0, "output_tokens": 0},
            });
        }
        message["content"] = Value::Array(self.blocks.into_values().collect());
        if message.get("stop_reason").is_none() {
            message["stop_reason"] = Value::Null;
        }
        if message.get("stop_sequence").is_none() {
            message["stop_sequence"] = Value::Null;
        }
        Ok(message)
    }
}

/// 工具参数是一段完整的 JSON 对象；解析不出来或不是对象都是上游协议错误。
fn parse_tool_arguments(partial: &str) -> Result<Value, ApiError> {
    let arguments: Value = serde_json::from_str(partial).map_err(|error| {
        ApiError::from_error(&crate::Error::Provider(format!(
            "tool call arguments are not valid JSON: {error}"
        )))
    })?;
    if !arguments.is_object() {
        return Err(ApiError::from_error(&crate::Error::Provider(
            "tool call arguments must be a JSON object".into(),
        )));
    }
    Ok(arguments)
}

fn block_index(event: &Value) -> usize {
    event
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .unwrap_or(0)
}

fn append(block: &mut Value, field: &str, value: Option<&Value>) {
    let Some(text) = value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    else {
        return;
    };
    let mut combined = block
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    combined.push_str(text);
    block[field] = Value::String(combined);
}

/// 逐字符缓冲，保证停止序列跨 `text_delta` 也能命中，同时不把半截序列发给客户端。
struct StopFilter {
    sequences: Vec<String>,
    buffer: String,
    stopped: Option<String>,
}

impl StopFilter {
    fn new(sequences: Vec<String>) -> Self {
        Self {
            sequences,
            buffer: String::new(),
            stopped: None,
        }
    }

    fn push(&mut self, delta: &str) -> String {
        if self.stopped.is_some() {
            return String::new();
        }
        self.buffer.push_str(delta);
        if let Some((position, sequence)) = earliest_match(&self.buffer, &self.sequences) {
            let emitted = self.buffer[..position].to_owned();
            self.stopped = Some(sequence);
            self.buffer.clear();
            return emitted;
        }
        let keep = pending_suffix(&self.buffer, &self.sequences);
        let split = self.buffer.len() - keep;
        let emitted = self.buffer[..split].to_owned();
        self.buffer.drain(..split);
        emitted
    }

    fn flush(&mut self) -> String {
        std::mem::take(&mut self.buffer)
    }
}

fn earliest_match(text: &str, sequences: &[String]) -> Option<(usize, String)> {
    let mut best: Option<(usize, &str)> = None;
    for sequence in sequences {
        if let Some(position) = text.find(sequence.as_str()) {
            if best.is_none_or(|(current, _)| position < current) {
                best = Some((position, sequence));
            }
        }
    }
    best.map(|(position, sequence)| (position, sequence.to_owned()))
}

/// `text` 末尾有多长的后缀是某条停止序列的前缀；这段先不发。
fn pending_suffix(text: &str, sequences: &[String]) -> usize {
    let mut keep = 0;
    for (start, _) in text.char_indices() {
        let suffix = &text[start..];
        if suffix.is_empty() {
            continue;
        }
        if sequences
            .iter()
            .any(|sequence| sequence.starts_with(suffix))
        {
            keep = suffix.len();
            break;
        }
    }
    keep
}

pub fn sse_bytes(value: &Value) -> Bytes {
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("message");
    format!("event: {kind}\ndata: {value}\n\n").into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::ClaudeSettings;
    use crate::model::{ModelConfigInput, ModelType};

    async fn fixture() -> (tempfile::TempDir, Store, ClaudeSettings) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("claude-messages.db").display()
        ))
        .await
        .unwrap();
        let model = store
            .create_model(&ModelConfigInput {
                sort_order: 0,
                display_name: "Claude".into(),
                group_name: None,
                model_type: ModelType::Anthropic,
                model_family: Default::default(),
                base_url: "https://api.anthropic.com".into(),
                use_full_url: false,
                api_key: "key".into(),
                tooltip_data: "Claude".into(),
                model_id: "claude-sonnet-4".into(),
                reasoning_effort: None,
                openai_endpoint: String::new(),
                openai_extra_params_enabled: false,
                openai_extra_params: json!({}),
                custom_headers_enabled: false,
                custom_headers: json!({}),
                anthropic_extra_params_enabled: false,
                anthropic_extra_params: json!({}),
                context_window_tokens: Some(200_000),
                max_completion_tokens: None,
                anthropic_max_tokens: Some(8_192),
                anthropic_thinking_effort: None,
                thinking_budget_tokens: None,
            })
            .await
            .unwrap();
        let settings = ClaudeSettings {
            enabled: true,
            default_model_hash: Some(model.model_hash.clone()),
            sonnet_model_hash: Some(model.model_hash),
            ..ClaudeSettings::default()
        };
        store.set_claude_settings(settings.clone()).await.unwrap();
        (directory, store, settings)
    }

    fn clients(store: &Store) -> NetworkClients {
        NetworkClients::new(store.clone())
    }

    /// RFC 6890 的保留/特殊用途网段一律拒绝；真实公网地址必须放行。
    ///
    /// 只挡私有网段与回环时，`0.0.0.0`、文档网段、NAT64 前缀这些地址会漏过去：
    /// 一部分栈把它们解释成本机或内网设备。
    #[test]
    fn image_urls_reject_reserved_and_special_purpose_networks() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

        let disallowed_v4 = [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "172.16.0.1",
            "192.0.0.8",
            "192.0.2.5",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.7",
            "203.0.113.9",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ];
        for value in disallowed_v4 {
            let ip = IpAddr::V4(value.parse::<Ipv4Addr>().unwrap());
            assert!(is_disallowed_image_ip(ip), "{value} 必须被拒绝");
        }

        let disallowed_v6 = [
            "::",
            "::1",
            "::192.168.1.1",
            "::ffff:10.0.0.1",
            "64:ff9b::808:808",
            "64:ff9b:1::1",
            "100::1",
            "2001:2::1",
            "2001:db8::1",
            "fc00::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ];
        for value in disallowed_v6 {
            let ip = IpAddr::V6(value.parse::<Ipv6Addr>().unwrap());
            assert!(is_disallowed_image_ip(ip), "{value} 必须被拒绝");
        }

        for value in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
            let ip: IpAddr = value.parse().unwrap();
            assert!(!is_disallowed_image_ip(ip), "{value} 不能误伤");
        }
    }

    #[tokio::test]
    async fn client_cache_blocks_tool_choice_temperature_and_effort_are_kept() {
        let (_directory, store, settings) = fixture().await;
        let body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 4_096,
            "system": [
                {"type": "text", "text": "static", "cache_control": {"type": "ephemeral", "ttl": "1h"}},
                {"type": "text", "text": "dynamic"}
            ],
            "tool_choice": {"type": "tool", "name": "Bash"},
            "temperature": 0.2,
            "top_p": 0.9,
            "top_k": 40,
            "service_tier": "standard",
            "context_management": {"edits": [{"type": "clear_tool_uses", "keep": 3}]},
            "output_config": {"effort": "low"},
            "tools": [{"name": "Bash", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "hello"}],
        });
        let prepared = ALLOW_LOOPBACK_IMAGE_URL_FOR_TEST
            .scope(true, prepare(&store, &settings, &body, &clients(&store)))
            .await
            .unwrap();
        let model = &prepared.invocation.request.model;
        let blocks = model.client.anthropic_system_blocks.as_ref().unwrap();
        assert_eq!(blocks[0]["cache_control"]["ttl"], "1h");
        assert!(blocks[1].get("cache_control").is_none());
        assert_eq!(model.client.tool_choice.as_ref().unwrap()["name"], "Bash");
        assert_eq!(model.client.temperature, Some(0.2));
        assert_eq!(model.client.top_p, Some(0.9));
        assert_eq!(model.client.top_k, Some(40));
        assert_eq!(model.client.service_tier.as_deref(), Some("standard"));
        assert_eq!(
            model.client.context_management,
            Some(json!({"edits": [{"type": "clear_tool_uses", "keep": 3}]}))
        );
        assert_eq!(model.reasoning.effort.as_deref(), Some("low"));
        // 拼接后的 instructions 仍然在，异协议上游照旧使用它。
        assert_eq!(
            prepared.invocation.request.prompt.instructions,
            "static\ndynamic"
        );
    }

    #[test]
    fn document_blocks_become_text_instead_of_disappearing() {
        let text = document_text(&json!({
            "type": "document", "title": "notes",
            "source": {"type": "text", "media_type": "text/plain", "data": "body"}
        }));
        assert_eq!(text, "[document: notes]\nbody");
        let part = document_part(
            &json!({
                "type": "document", "title": "paper",
                "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0="}
            }),
            true,
        )
        .unwrap();
        match part {
            ContentPart::Document {
                mime_type,
                data,
                title,
                ..
            } => {
                assert_eq!(mime_type, "application/pdf");
                assert_eq!(data, b"%PDF-");
                assert_eq!(title.as_deref(), Some("paper"));
            }
            other => panic!("PDF document must stay a document, got {other:?}"),
        }
    }

    #[test]
    fn count_tokens_does_not_decode_a_document_payload() {
        let part = document_part(
            &json!({
                "type": "document",
                "source": {"type": "base64", "media_type": "application/pdf", "data": "not-base64"}
            }),
            false,
        )
        .unwrap();
        match part {
            ContentPart::Document { data, .. } => assert!(data.is_empty()),
            other => panic!("PDF document must stay a document, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn system_blocks_tools_and_stop_sequences_map_to_the_shared_request() {
        let (_directory, store, settings) = fixture().await;
        let body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 4_096,
            "stream": true,
            "system": [{"type": "text", "text": "first", "cache_control": {"type": "ephemeral"}},
                       {"type": "text", "text": "second"}],
            "stop_sequences": ["STOP", ""],
            "tools": [{"name": "Bash", "description": "run", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "hello"}],
        });
        let prepared = ALLOW_LOOPBACK_IMAGE_URL_FOR_TEST
            .scope(true, prepare(&store, &settings, &body, &clients(&store)))
            .await
            .unwrap();
        let request = &prepared.invocation.request;
        assert_eq!(request.prompt.instructions, "first\nsecond");
        assert_eq!(request.prompt.tools[0].name, "Bash");
        assert_eq!(request.model.stop_sequences, vec!["STOP"]);
        assert_eq!(request.model.max_output_tokens, Some(4_096));
        assert_eq!(
            prepared.invocation.client_source,
            crate::model::CallClient::Claude
        );
        assert_eq!(prepared.requested_model, "claude-sonnet-4-5");
    }

    #[tokio::test]
    async fn tool_round_trips_keep_their_ids_arguments_and_error_flag() {
        let (_directory, store, settings) = fixture().await;
        let body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 1_024,
            "messages": [
                {"role": "user", "content": "list files"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "running"},
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "is_error": true,
                     "content": [{"type": "text", "text": "exit 1"}]},
                ]},
            ],
        });
        let prepared = ALLOW_LOOPBACK_IMAGE_URL_FOR_TEST
            .scope(true, prepare(&store, &settings, &body, &clients(&store)))
            .await
            .unwrap();
        let history = &prepared.invocation.request.history;
        assert_eq!(history.len(), 3);
        let ProjectedContent::Assistant { text, calls, .. } = &history[1].content else {
            panic!("assistant message expected");
        };
        assert_eq!(text, "running");
        assert_eq!(calls[0].call_id, "toolu_1");
        assert_eq!(calls[0].arguments, json!({"command": "ls"}));
        let ProjectedContent::ToolResult(result) = &history[2].content else {
            panic!("tool result expected");
        };
        assert_eq!(result.call_id, "toolu_1");
        assert!(result.is_error);
        assert_eq!(result.content, "exit 1");
        assert_eq!(result.provider_parts.len(), 1);
    }

    #[tokio::test]
    async fn signed_thinking_becomes_replay_state_and_unsigned_thinking_is_only_text() {
        let (_directory, store, settings) = fixture().await;
        let body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 1_024,
            "thinking": {"type": "enabled", "budget_tokens": 2_048},
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "plan", "signature": "sig-1"},
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}},
                ]},
            ],
        });
        let prepared = ALLOW_LOOPBACK_IMAGE_URL_FOR_TEST
            .scope(true, prepare(&store, &settings, &body, &clients(&store)))
            .await
            .unwrap();
        let request = &prepared.invocation.request;
        assert_eq!(request.model.reasoning.thinking_budget_tokens, Some(2_048));
        assert!(request.model.reasoning.is_enabled());
        let ProjectedContent::Assistant {
            thinking,
            replay_state,
            ..
        } = &request.history[1].content
        else {
            panic!("assistant message expected");
        };
        assert_eq!(thinking, "plan");
        let replay = replay_state.as_ref().expect("signature must be replayed");
        assert_eq!(replay.provider_kind, "anthropic");
        assert_eq!(replay.value["blocks"][0]["signature"], "sig-1");
    }

    #[tokio::test]
    async fn base64_images_are_decoded_and_url_images_are_fetched() {
        let (_directory, store, settings) = fixture().await;
        let body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 1_024,
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="}},
            ]}],
        });
        let prepared = ALLOW_LOOPBACK_IMAGE_URL_FOR_TEST
            .scope(true, prepare(&store, &settings, &body, &clients(&store)))
            .await
            .unwrap();
        let ProjectedContent::Parts(parts) = &prepared.invocation.request.history[0].content else {
            panic!("user parts expected");
        };
        let ContentPart::Image { mime_type, data } = &parts[0] else {
            panic!("image expected");
        };
        assert_eq!(mime_type, "image/png");
        assert_eq!(data, b"hello");
    }

    #[tokio::test]
    async fn url_images_are_downloaded_into_the_canonical_image_part() {
        use axum::{http::header, routing::get, Router};
        let (_directory, store, settings) = fixture().await;
        let app = Router::new().route(
            "/image.png",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], "png-bytes") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = String::from("http://") + &address.to_string() + "/image.png";
        let body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 1_024,
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "url", "url": url}},
            ]}],
        });
        let prepared = ALLOW_LOOPBACK_IMAGE_URL_FOR_TEST
            .scope(true, prepare(&store, &settings, &body, &clients(&store)))
            .await
            .unwrap();
        let ProjectedContent::Parts(parts) = &prepared.invocation.request.history[0].content else {
            panic!("user parts expected");
        };
        let ContentPart::Image { mime_type, data } = &parts[0] else {
            panic!("image expected");
        };
        assert_eq!(mime_type, "image/png");
        assert_eq!(data, b"png-bytes");
    }

    /// `/count_tokens` 只需要一个量级：URL 图片不能真的下载（20 秒超时会变成一次
    /// 网络副作用），按共享估算器的固定价格计入即可。
    #[tokio::test]
    async fn count_tokens_estimates_url_images_without_downloading_them() {
        use axum::{http::header, routing::get, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let (_directory, store, settings) = fixture().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();
        let app = Router::new().route(
            "/image.png",
            get(move || {
                let counted = counted.clone();
                async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    ([(header::CONTENT_TYPE, "image/png")], "png-bytes")
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = String::from("http://") + &address.to_string() + "/image.png";
        let body = json!({
            "model": "claude-sonnet-4-5",
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "url", "url": url}},
                {"type": "text", "text": "what is this?"},
            ]}],
        });

        let tokens = count_tokens(&store, &settings, &body, &clients(&store))
            .await
            .unwrap();

        assert!(tokens > 0);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "count_tokens 不能下载 URL 图片"
        );
    }

    #[tokio::test]
    async fn a_missing_max_tokens_is_rejected_for_messages_but_not_for_count_tokens() {
        let (_directory, store, settings) = fixture().await;
        let body = json!({
            "model": "claude-sonnet-4-5",
            "messages": [{"role": "user", "content": "hello"}],
        });
        let error = prepare(&store, &settings, &body, &clients(&store))
            .await
            .err()
            .expect("max_tokens is required by /v1/messages");
        assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST);

        let tokens = count_tokens(&store, &settings, &body, &clients(&store))
            .await
            .unwrap();
        assert!(tokens > 0, "估算不能是 0");
    }

    #[tokio::test]
    async fn the_stream_flag_defaults_to_false_and_is_carried_to_the_handler() {
        let (_directory, store, settings) = fixture().await;
        let mut body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 100,
            "messages": [{"role": "user", "content": "hello"}],
        });
        let prepared = ALLOW_LOOPBACK_IMAGE_URL_FOR_TEST
            .scope(true, prepare(&store, &settings, &body, &clients(&store)))
            .await
            .unwrap();
        assert!(!prepared.stream, "缺省按 Anthropic 的非流式处理");

        body["stream"] = json!(true);
        let prepared = ALLOW_LOOPBACK_IMAGE_URL_FOR_TEST
            .scope(true, prepare(&store, &settings, &body, &clients(&store)))
            .await
            .unwrap();
        assert!(prepared.stream);

        body["stream"] = json!(false);
        let prepared = ALLOW_LOOPBACK_IMAGE_URL_FOR_TEST
            .scope(true, prepare(&store, &settings, &body, &clients(&store)))
            .await
            .unwrap();
        assert!(!prepared.stream);
    }

    async fn project(body: Value) -> (Vec<ProjectedMessage>, String) {
        let (_directory, store, settings) = fixture().await;
        let prepared = ALLOW_LOOPBACK_IMAGE_URL_FOR_TEST
            .scope(true, prepare(&store, &settings, &body, &clients(&store)))
            .await
            .unwrap();
        (
            prepared.invocation.request.history,
            prepared.invocation.request.prompt.instructions,
        )
    }

    fn user_text(message: &ProjectedMessage) -> String {
        match &message.content {
            ProjectedContent::Parts(parts) => parts
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.as_str()),
                    ContentPart::Image { .. } | ContentPart::Document { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }

    #[tokio::test]
    async fn a_leading_system_run_joins_the_top_level_instructions() {
        let (history, instructions) = project(json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 100,
            "system": "top",
            "messages": [
                {"role": "system", "content": "lead one"},
                {"role": "system", "content": [
                    {"type": "text", "text": "lead two", "cache_control": {"type": "ephemeral"}},
                ]},
                {"role": "user", "content": "hi"},
            ],
        }))
        .await;
        assert_eq!(instructions, "top\n\nlead one\n\nlead two");
        assert_eq!(history.len(), 1, "前导 system 不是对话消息");
        assert_eq!(history[0].role, Role::User);
    }

    #[tokio::test]
    async fn a_mid_conversation_system_message_becomes_a_user_note() {
        let (history, _) = project(json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 100,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "ok"},
                {"role": "system", "content": "be careful"},
                {"role": "user", "content": "next"},
            ],
        }))
        .await;
        let roles = history.iter().map(|m| m.role.clone()).collect::<Vec<_>>();
        assert_eq!(
            roles,
            vec![Role::User, Role::Assistant, Role::User, Role::User]
        );
        assert_eq!(
            user_text(&history[2]),
            String::from(OPERATOR_NOTE) + "\nbe careful"
        );
        assert_eq!(user_text(&history[3]), "next");
    }

    #[tokio::test]
    async fn a_system_message_between_tool_use_and_tool_result_lands_after_the_result() {
        let (history, _) = project(json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 100,
            "messages": [
                {"role": "user", "content": "list files"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}},
                ]},
                {"role": "system", "content": "reminder"},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "a.txt"},
                ]},
            ],
        }))
        .await;
        let roles = history.iter().map(|m| m.role.clone()).collect::<Vec<_>>();
        assert_eq!(
            roles,
            vec![Role::User, Role::Assistant, Role::Tool, Role::User],
            "system 必须排在 tool_result 之后"
        );
        let ProjectedContent::Assistant { calls, .. } = &history[1].content else {
            panic!("assistant tool call expected");
        };
        assert_eq!(calls[0].call_id, "toolu_1");
        let ProjectedContent::ToolResult(result) = &history[2].content else {
            panic!("tool result expected");
        };
        assert_eq!(result.call_id, "toolu_1");
        assert_eq!(
            user_text(&history[3]),
            String::from(OPERATOR_NOTE) + "\nreminder"
        );
    }

    #[test]
    fn tool_level_cache_and_strict_metadata_survive_request_parsing() {
        let tools = tool_definitions(Some(&json!([{
            "name": "Bash",
            "description": "run",
            "input_schema": {"type": "object"},
            "cache_control": {"type": "ephemeral", "ttl": "1h"},
            "strict": true
        }])))
        .unwrap();

        assert_eq!(
            tools[0].metadata.cache_control,
            Some(json!({"type": "ephemeral", "ttl": "1h"}))
        );
        assert!(tools[0].metadata.strict);
    }

    /// `message_start` 先给估算值（客户端一开始就要显示上下文占用），
    /// `message_delta` 再用上游报的权威用量覆盖它。
    #[test]
    fn message_start_carries_the_estimate_and_message_delta_the_authority() {
        let mut translator = ResponseTranslator::new("msg_1", "m", Vec::new(), 1_234);
        assert_eq!(
            translator.start()["message"]["usage"]["input_tokens"],
            1_234
        );
        translator.push(ModelEvent::Usage(Usage {
            input_tokens: Some(7),
            context_input_tokens: Some(7),
            output_tokens: Some(2),
            total_tokens: Some(9),
            ..Default::default()
        }));
        let finish = translator.finish();
        assert_eq!(finish[0]["delta"]["stop_reason"], "end_turn");
        assert_eq!(
            finish[0]["usage"]["input_tokens"], 7,
            "权威用量必须覆盖估算值"
        );
        assert_eq!(finish[0]["usage"]["output_tokens"], 2);
    }

    /// `context_management` 是响应元数据；流式写在 `message_delta`，非流式折叠后
    /// 保留在完整消息顶层。Claude Desktop 依赖这个字段显示被清理的上下文。
    #[test]
    fn context_management_is_carried_to_message_delta_and_non_streaming_message() {
        let context = json!({
            "applied_edits": [{
                "type": "clear_tool_uses_20250919",
                "cleared_input_tokens": 120,
                "cleared_tool_uses": 2
            }]
        });

        let mut streamed = ResponseTranslator::new("msg_1", "m", Vec::new(), 0);
        streamed.push(ModelEvent::ContextManagement(context.clone()));
        let finish = streamed.finish();
        assert_eq!(finish[0]["context_management"], context);

        let mut folded = ResponseTranslator::new("msg_1", "m", Vec::new(), 0);
        let mut assembler = MessageAssembler::new();
        assembler.push(&folded.start()).unwrap();
        for value in folded.push(ModelEvent::ContextManagement(context.clone())) {
            assembler.push(&value).unwrap();
        }
        for value in folded.finish() {
            assembler.push(&value).unwrap();
        }
        let message = assembler.finish().unwrap();
        assert_eq!(message["context_management"], context);
    }

    /// 停止序列、思考签名与工具参数拼接都只在 translator 里实现一次；非流式折叠必须
    /// 得到与流式完全相同的语义。
    fn assemble(events: Vec<ModelEvent>, stop_sequences: Vec<String>) -> Value {
        let mut translator =
            ResponseTranslator::new("msg_1", "claude-sonnet-4-5", stop_sequences, 0);
        let mut assembler = MessageAssembler::new();
        assembler.push(&translator.start()).unwrap();
        for event in events {
            for value in translator.push(event) {
                assembler.push(&value).unwrap();
            }
        }
        for value in translator.finish() {
            assembler.push(&value).unwrap();
        }
        assembler.finish().unwrap()
    }

    #[test]
    fn a_non_streaming_text_response_is_one_complete_message() {
        let message = assemble(
            vec![
                ModelEvent::Start {
                    model_call_id: "call".into(),
                },
                ModelEvent::TextStart,
                ModelEvent::TextDelta("hel".into()),
                ModelEvent::TextDelta("lo".into()),
                ModelEvent::TextEnd,
                ModelEvent::Usage(Usage {
                    input_tokens: Some(7),
                    context_input_tokens: Some(30),
                    output_tokens: Some(2),
                    total_tokens: Some(32),
                    cache_read_tokens: Some(20),
                    cache_write_tokens: Some(3),
                    reasoning_tokens: None,
                }),
                ModelEvent::Done(FinishReason::Stop),
            ],
            Vec::new(),
        );
        assert_eq!(message["type"], "message");
        assert_eq!(message["id"], "msg_1");
        assert_eq!(message["role"], "assistant");
        assert_eq!(message["model"], "claude-sonnet-4-5");
        assert_eq!(message["content"][0]["type"], "text");
        assert_eq!(message["content"][0]["text"], "hello");
        assert_eq!(message["stop_reason"], "end_turn");
        assert!(message["stop_sequence"].is_null());
        assert_eq!(message["usage"]["input_tokens"], 7);
        assert_eq!(message["usage"]["output_tokens"], 2);
        assert_eq!(message["usage"]["cache_read_input_tokens"], 20);
        assert_eq!(message["usage"]["cache_creation_input_tokens"], 3);
    }

    #[test]
    fn a_non_streaming_tool_response_keeps_signature_and_parsed_input() {
        let message = assemble(
            vec![
                ModelEvent::Start {
                    model_call_id: "call".into(),
                },
                ModelEvent::ThinkingStart,
                ModelEvent::ThinkingDelta("plan".into()),
                ModelEvent::ThinkingSignature("sig-1".into()),
                ModelEvent::ThinkingEnd,
                ModelEvent::ToolCallStart {
                    index: 0,
                    call_id: "toolu_1".into(),
                    name: "Bash".into(),
                },
                ModelEvent::ToolCallArgumentsDelta {
                    index: 0,
                    delta: "{\"command\":".into(),
                },
                ModelEvent::ToolCallArgumentsDelta {
                    index: 0,
                    delta: "\"ls\"}".into(),
                },
                ModelEvent::ToolCallEnd { index: 0 },
                ModelEvent::Done(FinishReason::ToolUse),
            ],
            Vec::new(),
        );
        assert_eq!(message["content"][0]["type"], "thinking");
        assert_eq!(message["content"][0]["thinking"], "plan");
        assert_eq!(message["content"][0]["signature"], "sig-1");
        assert_eq!(message["content"][1]["type"], "tool_use");
        assert_eq!(message["content"][1]["id"], "toolu_1");
        assert_eq!(message["content"][1]["name"], "Bash");
        assert_eq!(message["content"][1]["input"], json!({"command": "ls"}));
        assert_eq!(message["stop_reason"], "tool_use");
    }

    #[test]
    fn a_non_streaming_stop_sequence_sets_stop_sequence_reason() {
        let message = assemble(
            vec![
                ModelEvent::TextStart,
                ModelEvent::TextDelta("hello ST".into()),
                ModelEvent::TextDelta("OP ignored".into()),
                ModelEvent::Done(FinishReason::Stop),
            ],
            vec!["STOP".into()],
        );
        assert_eq!(message["content"][0]["text"], "hello ");
        assert_eq!(message["stop_reason"], "stop_sequence");
        assert_eq!(message["stop_sequence"], "STOP");
    }

    /// 上游报的停止序列是权威答案：模型在序列前就收尾时，本地过滤器在文本里根本
    /// 看不到序列，以前只能回 `end_turn` + `stop_sequence: null`。
    #[test]
    fn the_upstream_stop_sequence_sets_the_reason_and_the_matched_text() {
        let message = assemble(
            vec![
                ModelEvent::TextStart,
                ModelEvent::TextDelta("hello ".into()),
                ModelEvent::StopSequence("STOP".into()),
                ModelEvent::Done(FinishReason::Stop),
            ],
            vec!["STOP".into()],
        );
        assert_eq!(message["content"][0]["text"], "hello ");
        assert_eq!(message["stop_reason"], "stop_sequence");
        assert_eq!(message["stop_sequence"], "STOP");
    }

    /// 两个工具的参数在流里交错到达：每个工具都必须拿到完整的三段序列，参数不能
    /// 因为"当前打开的是另一个块"被丢掉。
    fn interleaved_tool_events() -> Vec<ModelEvent> {
        vec![
            ModelEvent::ToolCallStart {
                index: 0,
                call_id: "toolu_a".into(),
                name: "Read".into(),
            },
            ModelEvent::ToolCallStart {
                index: 1,
                call_id: "toolu_b".into(),
                name: "Bash".into(),
            },
            ModelEvent::ToolCallArgumentsDelta {
                index: 0,
                delta: "{\"path\":".into(),
            },
            ModelEvent::ToolCallArgumentsDelta {
                index: 1,
                delta: "{\"command\":\"ls ".into(),
            },
            ModelEvent::ToolCallArgumentsDelta {
                index: 0,
                delta: "\"a.txt\"}".into(),
            },
            ModelEvent::ToolCallArgumentsDelta {
                index: 1,
                delta: "-la\"}".into(),
            },
            ModelEvent::ToolCallEnd { index: 0 },
            ModelEvent::ToolCallEnd { index: 1 },
            ModelEvent::Done(FinishReason::ToolUse),
        ]
    }

    #[test]
    fn interleaved_tool_arguments_are_buffered_per_index_in_the_stream() {
        let output = collect(interleaved_tool_events());
        let types = output
            .iter()
            .map(|value| value["type"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        let blocks = output
            .iter()
            .filter(|value| value["type"] == "content_block_start")
            .map(|value| {
                (
                    value["content_block"]["id"].as_str().unwrap().to_owned(),
                    value["content_block"]["name"].as_str().unwrap().to_owned(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            blocks,
            vec![
                ("toolu_a".to_string(), "Read".to_string()),
                ("toolu_b".to_string(), "Bash".to_string()),
            ],
            "每个工具都要有自己的块头，顺序与调用顺序一致"
        );
        let arguments = output
            .iter()
            .filter(|value| value["delta"]["type"] == "input_json_delta")
            .map(|value| value["delta"]["partial_json"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            arguments,
            vec![
                r#"{"path":"a.txt"}"#.to_string(),
                r#"{"command":"ls -la"}"#.to_string()
            ],
            "交错到达的参数按 tool index 归位"
        );
    }

    /// 后开始的工具先收完时不能抢跑：否则客户端会先收到 `index: 1` 的块头，
    /// 按数组累积的内容与 `index: 0` 的后续事件都会错位。
    #[test]
    fn a_later_tool_that_finishes_first_waits_for_block_order() {
        let output = collect(vec![
            ModelEvent::ToolCallStart {
                index: 0,
                call_id: "toolu_a".into(),
                name: "Read".into(),
            },
            ModelEvent::ToolCallStart {
                index: 1,
                call_id: "toolu_b".into(),
                name: "Bash".into(),
            },
            ModelEvent::ToolCallArgumentsDelta {
                index: 1,
                delta: "{\"command\":\"ls\"}".into(),
            },
            ModelEvent::ToolCallEnd { index: 1 },
            ModelEvent::ToolCallArgumentsDelta {
                index: 0,
                delta: "{\"path\":\"a.txt\"}".into(),
            },
            ModelEvent::ToolCallEnd { index: 0 },
            ModelEvent::Done(FinishReason::ToolUse),
        ]);
        let steps = output
            .iter()
            .filter(|value| value["type"] != "message_start")
            .map(|value| {
                (
                    value["type"].as_str().unwrap().to_owned(),
                    value["index"].as_u64(),
                    value["content_block"]["id"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| value["delta"]["partial_json"].as_str().map(str::to_owned)),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            steps,
            vec![
                (
                    "content_block_start".into(),
                    Some(0),
                    Some("toolu_a".into())
                ),
                (
                    "content_block_delta".into(),
                    Some(0),
                    Some("{\"path\":\"a.txt\"}".into())
                ),
                ("content_block_stop".into(), Some(0), None),
                (
                    "content_block_start".into(),
                    Some(1),
                    Some("toolu_b".into())
                ),
                (
                    "content_block_delta".into(),
                    Some(1),
                    Some("{\"command\":\"ls\"}".into())
                ),
                ("content_block_stop".into(), Some(1), None),
                ("message_delta".into(), None, None),
                ("message_stop".into(), None, None),
            ]
        );
    }

    #[test]
    fn interleaved_tool_arguments_survive_the_non_streaming_fold() {
        let message = assemble(interleaved_tool_events(), Vec::new());
        assert_eq!(message["content"][0]["type"], "tool_use");
        assert_eq!(message["content"][0]["id"], "toolu_a");
        assert_eq!(message["content"][0]["input"], json!({"path": "a.txt"}));
        assert_eq!(message["content"][1]["type"], "tool_use");
        assert_eq!(message["content"][1]["id"], "toolu_b");
        assert_eq!(message["content"][1]["input"], json!({"command": "ls -la"}));
        assert_eq!(message["stop_reason"], "tool_use");
    }

    /// 参数拼不成 JSON 是上游协议错误：非流式必须报错（502 可重试），而不是把
    /// `{}` 当成工具真的收到了空参数发给客户端。
    #[test]
    fn unparsable_tool_arguments_fail_the_non_streaming_fold() {
        let mut translator = ResponseTranslator::new("msg_1", "m", Vec::new(), 0);
        let mut assembler = MessageAssembler::new();
        assembler.push(&translator.start()).unwrap();
        let events = [
            ModelEvent::ToolCallStart {
                index: 0,
                call_id: "toolu_a".into(),
                name: "Read".into(),
            },
            ModelEvent::ToolCallArgumentsDelta {
                index: 0,
                delta: "{\"path\":".into(),
            },
            ModelEvent::ToolCallEnd { index: 0 },
            ModelEvent::Done(FinishReason::ToolUse),
        ];
        let mut failure = None;
        for event in events {
            for value in translator.push(event) {
                if let Err(error) = assembler.push(&value) {
                    failure = Some(error);
                }
            }
        }
        let error = failure.expect("截断的参数必须让折叠失败");
        assert_eq!(error.status, axum::http::StatusCode::BAD_GATEWAY);
        assert!(error.should_retry);
    }

    fn collect(events: Vec<ModelEvent>) -> Vec<Value> {
        let mut translator = ResponseTranslator::new("msg_1", "claude-sonnet-4-5", Vec::new(), 0);
        let mut output = vec![translator.start()];
        for event in events {
            output.extend(translator.push(event));
        }
        output.extend(translator.finish());
        output
    }

    #[test]
    fn the_sse_sequence_is_well_formed_for_text_thinking_and_tools() {
        let output = collect(vec![
            ModelEvent::Start {
                model_call_id: "call".into(),
            },
            ModelEvent::ThinkingStart,
            ModelEvent::ThinkingDelta("plan".into()),
            ModelEvent::ThinkingSignature("sig".into()),
            ModelEvent::ThinkingEnd,
            ModelEvent::TextStart,
            ModelEvent::TextDelta("hello".into()),
            ModelEvent::TextEnd,
            ModelEvent::ToolCallStart {
                index: 0,
                call_id: "toolu_1".into(),
                name: "Bash".into(),
            },
            ModelEvent::ToolCallArgumentsDelta {
                index: 0,
                delta: "{\"command\":\"ls\"}".into(),
            },
            ModelEvent::ToolCallEnd { index: 0 },
            ModelEvent::Usage(Usage {
                input_tokens: Some(10),
                context_input_tokens: Some(30),
                output_tokens: Some(5),
                total_tokens: Some(35),
                cache_read_tokens: Some(20),
                cache_write_tokens: Some(0),
                reasoning_tokens: None,
            }),
            ModelEvent::Done(FinishReason::ToolUse),
        ]);

        let types = output
            .iter()
            .map(|value| value["type"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(output[3]["delta"]["type"], "signature_delta");
        assert_eq!(output[4]["index"], 0);
        assert_eq!(output[6]["index"], 1);
        assert_eq!(output[8]["content_block"]["type"], "tool_use");
        assert_eq!(output[9]["delta"]["type"], "input_json_delta");
        assert_eq!(output[11]["delta"]["stop_reason"], "tool_use");
        assert_eq!(output[11]["usage"]["input_tokens"], 10);
        assert_eq!(output[11]["usage"]["cache_read_input_tokens"], 20);
    }

    #[test]
    fn a_stop_sequence_split_across_deltas_truncates_before_it() {
        let mut translator = ResponseTranslator::new("msg_1", "m", vec!["STOP".into()], 0);
        let mut output = vec![translator.start()];
        for event in [
            ModelEvent::TextStart,
            ModelEvent::TextDelta("hello ST".into()),
            ModelEvent::TextDelta("OP ignored".into()),
            ModelEvent::Done(FinishReason::Stop),
        ] {
            output.extend(translator.push(event));
        }
        output.extend(translator.finish());
        let text = output
            .iter()
            .filter(|value| value["delta"]["type"] == "text_delta")
            .map(|value| value["delta"]["text"].as_str().unwrap())
            .collect::<String>();
        assert_eq!(text, "hello ");
        assert_eq!(output.last().unwrap()["type"], "message_stop");
        assert_eq!(
            output[output.len() - 2]["delta"]["stop_reason"],
            "stop_sequence"
        );
        assert_eq!(output[output.len() - 2]["delta"]["stop_sequence"], "STOP");
    }

    #[test]
    fn a_partial_stop_prefix_is_flushed_when_the_response_ends() {
        let output = collect(vec![
            ModelEvent::TextStart,
            ModelEvent::TextDelta("almost ST".into()),
            ModelEvent::TextEnd,
            ModelEvent::Done(FinishReason::Stop),
        ]);
        let text = output
            .iter()
            .filter(|value| value["delta"]["type"] == "text_delta")
            .map(|value| value["delta"]["text"].as_str().unwrap())
            .collect::<String>();
        assert_eq!(text, "almost ST");
    }

    #[tokio::test]
    async fn cross_provider_replay_state_round_trips_through_redacted_thinking() {
        let responses_state = ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: json!({
                "items": [{
                    "type": "reasoning",
                    "id": "rs-1",
                    "encrypted_content": "opaque-enc"
                }],
                "owner": {"upstream": "https://api.deepseek.com", "model": "deepseek-flash"}
            }),
        };
        let chat_state = ProviderReplayState {
            provider_kind: "openai_chat".into(),
            value: json!({"reasoning_content": "step by step"}),
        };

        for expected in [&responses_state, &chat_state] {
            let output = collect(vec![
                ModelEvent::ThinkingStart,
                ModelEvent::ThinkingDelta("plan".into()),
                ModelEvent::ThinkingEnd,
                ModelEvent::ProviderReplayState(expected.clone()),
                ModelEvent::TextStart,
                ModelEvent::TextDelta("ok".into()),
                ModelEvent::TextEnd,
                ModelEvent::Done(FinishReason::Stop),
            ]);
            let mut assembler = MessageAssembler::new();
            for event in &output {
                assembler.push(event).unwrap();
            }
            let assembled = assembler.finish().unwrap();
            let mut parsed = Vec::new();
            assistant_message(0, &assembled["content"], &mut parsed).unwrap();
            assert_eq!(parsed.len(), 1);
            match &parsed[0].content {
                ProjectedContent::Assistant { replay_state, .. } => {
                    assert_eq!(replay_state.as_ref(), Some(expected));
                }
                other => panic!("expected assistant, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn openai_chat_thinking_text_without_signature_reconstructs_replay_state() {
        let (_dir, store, mut settings) = fixture().await;
        let chat_model = store
            .create_model(&ModelConfigInput {
                sort_order: 1,
                display_name: "DeepSeek".into(),
                group_name: None,
                model_type: ModelType::OpenAi,
                model_family: Default::default(),
                base_url: "https://api.deepseek.com".into(),
                use_full_url: false,
                api_key: "key".into(),
                tooltip_data: "DeepSeek".into(),
                model_id: "deepseek-flash".into(),
                reasoning_effort: Some("max".into()),
                openai_endpoint: crate::model::OPENAI_CHAT_ENDPOINT.into(),
                openai_extra_params_enabled: false,
                openai_extra_params: json!({}),
                custom_headers_enabled: false,
                custom_headers: json!({}),
                anthropic_extra_params_enabled: false,
                anthropic_extra_params: json!({}),
                context_window_tokens: Some(128_000),
                max_completion_tokens: None,
                anthropic_max_tokens: None,
                anthropic_thinking_effort: None,
                thinking_budget_tokens: None,
            })
            .await
            .unwrap();
        settings.default_model_hash = Some(chat_model.model_hash.clone());
        let body = json!({
            "model": format!("claude-{}", chat_model.model_hash),
            "max_tokens": 4096,
            "thinking": {"type": "disabled"},
            "output_config": {"effort": "max"},
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "previous thought"},
                    {"type": "text", "text": "calling tool"}
                ]},
                {"role": "user", "content": "continue"}
            ]
        });
        let prepared = prepare(&store, &settings, &body, &clients(&store))
            .await
            .unwrap();
        assert_eq!(
            prepared.invocation.request.model.reasoning.enabled,
            Some(false)
        );
        assert!(prepared.invocation.request.model.reasoning.effort.is_none());
        match &prepared.invocation.request.history[1].content {
            ProjectedContent::Assistant { replay_state, .. } => {
                assert_eq!(
                    replay_state.as_ref(),
                    Some(&ProviderReplayState {
                        provider_kind: "openai_chat".into(),
                        value: json!({"reasoning_content": "previous thought"}),
                    })
                );
            }
            other => panic!("expected assistant, got {other:?}"),
        }
    }

    #[test]
    fn oversized_or_corrupted_cross_provider_replay_degrades_safely() {
        let oversized = ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: json!({"blob": "x".repeat(MAX_REPLAY_STATE_BYTES + 1024)}),
        };
        assert!(encode_cross_provider_replay(&oversized).is_none());

        let oversized_raw = format!(
            "{RESPONSES_REPLAY_PREFIX}{{\"blob\":\"{}\"}}",
            "x".repeat(MAX_REPLAY_STATE_BYTES + 1024)
        );
        let oversized_b64 = STANDARD.encode(oversized_raw.as_bytes());
        assert!(decode_cross_provider_replay(&oversized_b64).is_none());

        let corrupted_b64 = STANDARD.encode(format!("{CHAT_REPLAY_PREFIX}{{not-json").as_bytes());
        assert!(decode_cross_provider_replay(&corrupted_b64).is_none());
    }

    /// 客户端禁了重定向：302 指向别处时必须报错，而不能跟着跳到未校验的地址。
    #[tokio::test]
    async fn image_fetch_rejects_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (_directory, store, _settings) = fixture().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/redirect.png", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 1024];
            let _ = socket.read(&mut buffer).await;
            socket
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/secret.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            let _ = socket.shutdown().await;
        });

        let error = ALLOW_LOOPBACK_IMAGE_URL_FOR_TEST
            .scope(true, fetch_image(&clients(&store), &url))
            .await
            .expect_err("a redirecting image URL must be rejected");
        assert!(
            error.message.contains("redirected"),
            "unexpected error: {}",
            error.message
        );
        server.await.unwrap();
    }
}
