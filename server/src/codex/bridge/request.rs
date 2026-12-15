//! Responses 请求 → 上游 Chat/Anthropic 请求：完整历史、工具声明、tool_choice、并行、图像与推理回放。
//!
//! 无法表达的语义（远端存储、跨请求引用、hosted 工具、远端压缩）一律明确报错，不做静默降级。
//! 少数为了兼容严格上游的必要动作（未配对工具回合、孤儿工具结果）在下面逐处说明；不属于本
//! 模型/协议的推理密文则降级成"没有可回放状态"（见 `replay::decode`），不拖着整轮一起失败。
//! Codex 多代理消息在非 Responses 上游投影成用户消息；只有无法解密的载荷降级为占位。
use super::{replay, tools::ToolMap, BridgeRequest, UpstreamFormat};
use crate::{Error, Result};
use serde_json::{json, Map, Value};

/// Anthropic 的 `max_tokens` 是必填字段，模型没配输出上限时总得给一个值。
///
/// 与 provider 路径共用同一个口径（`model::anthropic_fallback_max_output_tokens`）：
/// 老模型取 4096，未知/兼容网关在不思考时取 8192、思考时取 16384。它只是必填字段的
/// 兜底，不是上限：客户端自己给了值就听客户端的。
/// 翻译 Codex 请求时来自模型配置/调用方的选项，不属于客户端请求正文本身。
#[derive(Clone, Copy)]
pub(crate) struct RequestOptions<'a> {
    pub(crate) configured_max_tokens: Option<u64>,
    pub(crate) thinking_budget_tokens: Option<u64>,
    pub(crate) explicit_thinking_disabled: bool,
    pub(crate) deepseek: bool,
    pub(crate) owner: &'a str,
}

pub fn translate_request(
    source: &Value,
    format: UpstreamFormat,
    model: &str,
    max_tokens: u64,
) -> Result<BridgeRequest> {
    translate_request_owned(
        source,
        format,
        model,
        RequestOptions {
            configured_max_tokens: Some(max_tokens),
            thinking_budget_tokens: None,
            explicit_thinking_disabled: false,
            deepseek: requires_deepseek_tool_reasoning(model),
            owner: model,
        },
    )
}

pub(crate) fn translate_request_owned(
    source: &Value,
    format: UpstreamFormat,
    model: &str,
    options: RequestOptions<'_>,
) -> Result<BridgeRequest> {
    let source = source
        .as_object()
        .ok_or_else(|| Error::Protocol("Codex request must be a JSON object".into()))?;
    reject_unsupported(source)?;
    let tools = ToolMap::parse(source.get("tools"))?;
    let items = input_items(source)?;
    validate_tool_history(&items)?;
    let thinking_requested = thinking_requested(
        source,
        options.thinking_budget_tokens,
        options.explicit_thinking_disabled,
    );
    let anthropic_fallback_max =
        crate::model::anthropic_fallback_max_output_tokens(model, thinking_requested);
    // 客户端可以要求更小的输出上限，但不能超过模型配置；模型没配上限时，客户端的
    // 要求原样发出——以前这里凭空按 4096 夹取，配置留空的模型连客户端更大的请求
    // 都被压低，长回答在 4096 处被截断，而目录里没有任何地方说过这个上限。
    let max_tokens = match (
        source.get("max_output_tokens").and_then(Value::as_u64),
        options.configured_max_tokens,
    ) {
        (Some(client), Some(limit)) => Some(client.min(limit)),
        (Some(client), None) => Some(client),
        (None, limit) => limit,
    }
    .map(|value| value.max(1));
    let body = match format {
        UpstreamFormat::Chat => chat_body(source, &items, model, max_tokens, &tools, options)?,
        UpstreamFormat::Anthropic => anthropic_body(
            source,
            &items,
            model,
            max_tokens.unwrap_or(anthropic_fallback_max),
            &tools,
            options,
        )?,
    };
    Ok(BridgeRequest { body, tools })
}

fn reject_unsupported(source: &Map<String, Value>) -> Result<()> {
    for key in ["previous_response_id", "conversation", "background"] {
        if source.get(key).is_some_and(|value| !value.is_null()) {
            return Err(Error::Protocol(format!(
                "{key} is not supported: the bridge always sends the complete Codex history"
            )));
        }
    }
    if source.get("store").and_then(Value::as_bool) == Some(true) {
        return Err(Error::Protocol(
            "store is not supported: the bridge keeps no server-side response state".into(),
        ));
    }
    if source
        .get("compaction_trigger")
        .is_some_and(|value| !value.is_null())
    {
        return Err(Error::Protocol(
            "compaction_trigger is not supported: remote compaction is declared unsupported, Codex must compact locally".into(),
        ));
    }
    Ok(())
}

fn input_items(source: &Map<String, Value>) -> Result<Vec<Value>> {
    match source.get("input") {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(vec![
            json!({"type": "message", "role": "user", "content": text}),
        ]),
        Some(Value::Array(items)) if !items.is_empty() => Ok(items.clone()),
        _ => Err(Error::Protocol(
            "Codex request input must be a non-empty string or array".into(),
        )),
    }
}

fn is_leading_system_item(item: &Value) -> bool {
    item_type(item) == "message"
        && (is_internal_context(item)
            || matches!(
                item.get("role").and_then(Value::as_str),
                Some("system" | "developer")
            ))
}

fn leading_system_count(items: &[Value]) -> usize {
    items
        .iter()
        .take_while(|item| is_leading_system_item(item))
        .count()
}

/// 顶层模型指令：只合并 `instructions` 与开头的连续 system/developer 消息；
/// 中段出现的 developer/internal_context 留在历史相对位置以保持 Prefix Cache 稳定。
fn system_parts(source: &Map<String, Value>, items: &[Value]) -> Result<(Vec<String>, usize)> {
    let mut parts = Vec::new();
    if let Some(text) = source
        .get("instructions")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        parts.push(text.to_string());
    }
    let leading = leading_system_count(items);
    for item in &items[..leading] {
        let text = message_text(item)?.trim().to_string();
        if !text.is_empty() {
            parts.push(text);
        }
    }
    Ok((parts, leading))
}

/// 系统指令按工具声明裁剪：`base.md` 的目录模板会在每个模型上静态提到 `update_plan`，
/// 但 Codex 在默认模式/压缩后的回合可能不声明这个工具。模型按提示词调用一个不存在的
/// 工具时，bridge 只能报 “upstream returned undeclared tool”，所以这里先删掉相关段落。
fn system_text(
    source: &Map<String, Value>,
    items: &[Value],
    tools: &ToolMap,
) -> Result<(String, usize)> {
    let (parts, leading) = system_parts(source, items)?;
    let mut text = parts.join("\n\n");
    if !tools.declares("update_plan") {
        text = strip_update_plan_instructions(&text);
    }
    Ok((text, leading))
}

pub(crate) fn strip_update_plan_instructions(text: &str) -> String {
    let mut kept = Vec::new();
    let mut skipping = false;
    for line in text.lines() {
        if line.trim_start().starts_with("## ") {
            skipping = matches!(line.trim(), "## Planning" | "## `update_plan`");
        }
        if !skipping && !line.contains("update_plan") {
            kept.push(line);
        }
    }
    kept.join("\n").trim().to_string()
}

// ===================== 回合累积 =====================

#[derive(Clone)]
struct Call {
    call_id: String,
    /// 已经是上游可用的工具名。
    name: String,
    arguments: String,
}

#[derive(Default)]
struct Turn {
    text: Option<String>,
    reasoning_text: Option<String>,
    calls: Vec<Call>,
    results: Vec<(String, Value)>,
    /// 子代理消息可能在父会话的工具调用还没拿到结果时到达。Chat/Anthropic 不允许
    /// 消息插在 assistant tool_calls 与 tool result 之间，所以先按到达顺序暂存，
    /// 等这一轮工具结果写完后，再作为用户消息补在末尾。
    incoming: Vec<String>,
}

fn item_type(item: &Value) -> &str {
    item.get("type")
        .and_then(Value::as_str)
        .unwrap_or("message")
}

/// `create_thread` 是 Codex 的跨会话委派入口：新会话的第一项不是普通用户消息，
/// 而是没有 `call_id` 的 `function_call_output`。它的 output 就是可见的用户任务，
/// 可以作为普通用户消息重放；不能用工具结果分支要求一个并不存在的调用。
fn create_thread_input(item: &Value) -> Option<&str> {
    if !matches!(
        item_type(item),
        "function_call_output" | "custom_tool_call_output"
    ) || item
        .get("call_id")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
        || item.get("name").and_then(Value::as_str) != Some("create_thread")
        || item.get("namespace").and_then(Value::as_str) != Some("codex_app")
    {
        return None;
    }
    item.get("output")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

/// Goal 会在工具调用还没拿到结果时插入一条 `<codex_internal_context …>` 消息。
/// 它不是用户的新一轮发言，也不该切断工具调用链；按 system 处理。
fn is_internal_context(item: &Value) -> bool {
    item_type(item) == "message"
        && message_text(item)
            .is_ok_and(|text| text.trim_start().starts_with("<codex_internal_context"))
}

const AGENT_PAYLOAD_OMITTED: &str = "[subagent payload omitted: it is encrypted for another model]";

/// Codex 多代理消息是当前模型收到的一条外部消息，不是助手的输出。非 Responses 上游
/// 无法回放 `agent_message` 条目本身，但可以把它投影成一条 user 消息，让子代理的
/// `NEW_TASK` / `FINAL_ANSWER` 继续参与工具循环。
///
/// 新版 Codex 在本机把任务正文放在 `encrypted_content` 里时仍是明文，所以可读内容
/// 原样保留；官方 Responses 模型签发的真正密文（base64 / hex / JWT 形状）不能解密，
/// 替换为明确占位，避免把密文当正文送给第三方上游。
fn agent_message_text(item: &Value) -> String {
    let mut parts = Vec::new();
    match item.get("content") {
        Some(Value::String(text)) => parts.push(text.clone()),
        Some(Value::Array(content)) => {
            for part in content {
                match part.get("type").and_then(Value::as_str) {
                    Some("input_text" | "text" | "output_text") => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            if !text.trim().is_empty() {
                                parts.push(text.to_string());
                            }
                        }
                    }
                    Some("encrypted_content") => {
                        if let Some(text) = part.get("encrypted_content").and_then(Value::as_str) {
                            let text = text.trim();
                            if !text.is_empty() {
                                parts.push(if agent_payload_is_readable(text) {
                                    text.to_string()
                                } else {
                                    AGENT_PAYLOAD_OMITTED.to_string()
                                });
                            }
                        }
                    }
                    Some(_) | None => {}
                }
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => {}
    }
    let text = parts.join("\n").trim().to_string();
    if !text.is_empty() {
        return text;
    }
    let author = item
        .get("author")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let recipient = item
        .get("recipient")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    format!("[subagent message from {author} to {recipient} is unavailable to this model]")
}

/// `encrypted_content` 在官方 Responses 历史里是密文；在本机多代理历史里可能是明文。
/// 只把明显是密文的整块（base64 / hex / JWT）降级，避免误伤自然语言。
fn agent_payload_is_readable(text: &str) -> bool {
    // 自然语言几乎一定有空白（句间空格或换行）。先在原文上判断，不能先剥掉空白再比
    // 字符集，否则一段 128 字符以上的纯英文会被误判成密文而整段丢掉。
    if text.chars().any(char::is_whitespace) {
        return true;
    }
    let compact: Vec<char> = text.chars().filter(|ch| !ch.is_whitespace()).collect();
    if compact.len() < 128 {
        return true;
    }
    if compact.iter().any(|ch| !ch.is_ascii()) {
        return true;
    }
    let opaque = compact
        .iter()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '=' | '-' | '_' | '.'))
        .count();
    opaque != compact.len()
}

fn history_call(item: &Value, tools: &ToolMap, kind: &str) -> Result<Call> {
    let name = required_str(item, "name")?;
    let upstream = tools.upstream_name(name, item.get("namespace").and_then(Value::as_str));
    let call_id = required_str(item, "call_id")?;
    let arguments = if kind == "custom_tool_call" {
        let input = item.get("input").and_then(Value::as_str).ok_or_else(|| {
            Error::Protocol("Codex custom_tool_call requires a string input".into())
        })?;
        serde_json::to_string(&json!({"input": input}))?
    } else {
        required_str(item, "arguments")?.to_string()
    };
    Ok(Call {
        call_id: call_id.to_string(),
        name: upstream,
        arguments,
    })
}

fn validate_tool_history(items: &[Value]) -> Result<()> {
    use std::collections::{HashMap, HashSet};
    let mut pending = HashMap::new();
    let mut seen = HashSet::new();
    for item in items {
        if is_internal_context(item) {
            continue;
        }
        if create_thread_input(item).is_some() {
            if !pending.is_empty() {
                return Err(Error::Protocol(
                    "tool calls are missing results before the next message".into(),
                ));
            }
            continue;
        }
        match item_type(item) {
            kind @ ("function_call" | "custom_tool_call") => {
                let id = required_str(item, "call_id")?;
                if !seen.insert(id) {
                    return Err(Error::Protocol("duplicate call_id in Codex history".into()));
                }
                pending.insert(id, kind);
            }
            "agent_message" => {
                // 子代理消息是异步到达的，不切断工具调用链；投影时会把它排到
                // 当前工具结果之后。工具结果本身仍由下面的分支严格配对。
            }
            kind @ ("function_call_output" | "custom_tool_call_output") => {
                let id = required_str(item, "call_id")?;
                let expected = if kind == "function_call_output" {
                    "function_call"
                } else {
                    "custom_tool_call"
                };
                if pending.remove(id) != Some(expected) {
                    return Err(Error::Protocol(
                        "tool result has no matching call in Codex history".into(),
                    ));
                }
                if item.get("output").is_none() {
                    return Err(Error::Protocol("tool result is missing output".into()));
                }
            }
            "message"
                if !pending.is_empty()
                    && !matches!(
                        item.get("role").and_then(Value::as_str),
                        Some("system" | "developer")
                    ) =>
            {
                return Err(Error::Protocol(
                    "tool calls are missing results before the next message".into(),
                ))
            }
            _ => {}
        }
    }
    if !pending.is_empty() {
        return Err(Error::Protocol(
            "tool calls are missing results; send a complete history or start a new conversation"
                .into(),
        ));
    }
    Ok(())
}

fn turn_results_complete(turn: &Turn) -> bool {
    !turn.results.is_empty()
        && turn
            .calls
            .iter()
            .all(|call| turn.results.iter().any(|(id, _)| id == &call.call_id))
}

fn push_tool_result(turn: &mut Turn, item: &Value) {
    let call_id = required_str(item, "call_id")
        .expect("history was validated")
        .to_string();
    turn.results.push((call_id, item["output"].clone()));
}

// ===================== Chat 请求 =====================

fn chat_body(
    source: &Map<String, Value>,
    items: &[Value],
    model: &str,
    max_tokens: Option<u64>,
    tools: &ToolMap,
    options: RequestOptions<'_>,
) -> Result<Value> {
    let (system, leading) = system_text(source, items, tools)?;
    let mut messages: Vec<Value> = Vec::new();
    if !system.is_empty() {
        messages.push(json!({"role": "system", "content": system}));
    }
    let mut turn = Turn::default();
    let mut pending_reasoning: Option<String> = None;
    for item in &items[leading..] {
        if let Some(text) = create_thread_input(item) {
            flush_chat(&mut messages, &mut turn, &mut pending_reasoning)?;
            flush_chat_reasoning_turn(&mut messages, &mut pending_reasoning);
            messages.push(json!({"role": "user", "content": text}));
            continue;
        }
        if is_leading_system_item(item) {
            let text = message_text(item)?.trim().to_string();
            if !text.is_empty() {
                if turn.calls.is_empty() {
                    flush_chat(&mut messages, &mut turn, &mut pending_reasoning)?;
                    flush_chat_reasoning_turn(&mut messages, &mut pending_reasoning);
                    messages.push(json!({"role": "user", "content": text}));
                } else {
                    turn.incoming.push(text);
                }
            }
            continue;
        }
        match item_type(item) {
            "message" => match item.get("role").and_then(Value::as_str) {
                Some("system" | "developer") => {}
                Some("user") => {
                    flush_chat(&mut messages, &mut turn, &mut pending_reasoning)?;
                    flush_chat_reasoning_turn(&mut messages, &mut pending_reasoning);
                    messages.push(json!({"role": "user", "content": chat_content(item)?}));
                }
                Some("assistant") => {
                    flush_chat(&mut messages, &mut turn, &mut pending_reasoning)?;
                    let text = message_text(item)?;
                    if !text.trim().is_empty() {
                        turn.text = Some(text);
                    }
                }
                other => {
                    return Err(Error::Protocol(format!(
                        "unsupported Codex message role: {other:?}"
                    )))
                }
            },
            "reasoning" => {
                // 上一轮工具已经拿到结果、又出现新的 reasoning：客户端开始下一轮了，
                // 必须先收束上一轮；否则多轮"只调工具"的回合会被折叠成一条 assistant。
                if turn_results_complete(&turn) {
                    flush_chat(&mut messages, &mut turn, &mut pending_reasoning)?;
                }
                if let Some(text) = chat_reasoning_text(item, options.owner)? {
                    pending_reasoning = Some(match pending_reasoning.take() {
                        Some(previous) => format!("{previous}\n\n{text}"),
                        None => text,
                    });
                }
            }
            "function_call" | "custom_tool_call" => {
                if turn_results_complete(&turn) {
                    flush_chat(&mut messages, &mut turn, &mut pending_reasoning)?;
                }
                if let Some(reasoning) = item
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    turn.reasoning_text
                        .get_or_insert_with(|| reasoning.to_string());
                }
                let call = history_call(item, tools, item_type(item))?;
                turn.calls.push(call);
            }
            kind @ ("function_call_output" | "custom_tool_call_output") => {
                let _ = kind;
                push_tool_result(&mut turn, item);
            }
            "agent_message" => {
                let text = agent_message_text(item);
                if turn.calls.is_empty() {
                    flush_chat(&mut messages, &mut turn, &mut pending_reasoning)?;
                    flush_chat_reasoning_turn(&mut messages, &mut pending_reasoning);
                    messages.push(json!({"role": "user", "content": text}));
                } else {
                    turn.incoming.push(text);
                }
            }
            "context_compaction" | "world_state" | "configuration_update" => {
                if let Some(text) = context_item_text(item) {
                    if turn.calls.is_empty() {
                        flush_chat(&mut messages, &mut turn, &mut pending_reasoning)?;
                        flush_chat_reasoning_turn(&mut messages, &mut pending_reasoning);
                        messages.push(json!({"role": "user", "content": text}));
                    } else {
                        turn.incoming.push(text);
                    }
                }
            }
            other => {
                return Err(Error::Protocol(format!(
                    "unsupported Codex input item type: {other}"
                )));
            }
        }
    }
    flush_chat(&mut messages, &mut turn, &mut pending_reasoning)?;
    if let Some(reasoning) = pending_reasoning.take() {
        attach_trailing_reasoning(&mut messages, reasoning);
    }
    let definitions = tools.definitions(false);
    // DeepSeek 的思考模式在请求带 `tools` 时要求把历史里**每一轮** assistant 的
    // `reasoning_content` 都回传，包括没有调用工具的轮次；缺一轮就 400，而且该会话
    // 之后每一轮都会带着这条坏历史重放。所以按"带工具 + 未显式关闭思考"补齐字段，
    // 已有真实推理内容的轮次不动。
    if !thinking_disabled(source, options.explicit_thinking_disabled)
        && (options.deepseek || requires_deepseek_tool_reasoning(model))
    {
        ensure_reasoning_content(&mut messages);
    }
    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    // 模型没配输出上限、客户端也没要求时干脆不写：交给上游自己的默认值，
    // 这才和"留空使用默认值"的说法一致。
    if let Some(max_tokens) = max_tokens {
        body["max_completion_tokens"] = json!(max_tokens);
    }
    if !definitions.is_empty() {
        body["tools"] = json!(definitions);
        if let Some(choice) = source.get("tool_choice") {
            body["tool_choice"] = chat_tool_choice(choice, tools)?;
        }
        if let Some(parallel) = source.get("parallel_tool_calls").and_then(Value::as_bool) {
            body["parallel_tool_calls"] = json!(parallel);
        }
    }
    if let Some(effort) = source
        .get("reasoning")
        .and_then(|reasoning| reasoning.get("effort"))
        .and_then(Value::as_str)
    {
        let effort = effort.trim();
        if !matches!(effort, "" | "none" | "off" | "disabled") {
            body["reasoning_effort"] = json!(effort);
        }
    }
    if let Some(key) = source
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        body["prompt_cache_key"] = json!(key);
    }
    if let Some(format) =
        chat_response_format(source.get("text").and_then(|text| text.get("format")))
    {
        body["response_format"] = format;
    }
    for key in ["temperature", "top_p", "user"] {
        if let Some(value) = source.get(key).filter(|value| !value.is_null()) {
            body[key] = value.clone();
        }
    }
    Ok(body)
}

fn flush_chat_reasoning_turn(_messages: &mut Vec<Value>, pending_reasoning: &mut Option<String>) {
    if let Some(reasoning) = pending_reasoning.take() {
        // Chat Completions 不接受 `content: null` 且没有 tool_calls 的 assistant 轮
        // （部分上游连空字符串也拒绝）。纯推理截断轮没有可回放的文本，只能省略；
        // 保留 reasoning_content 的 null-content 形状会把坏历史永久写进会话。
        // Responses/Anthropic 端点仍保留完整的 reasoning/replay 语义。
        tracing::warn!(
            reasoning_chars = reasoning.chars().count(),
            "omitting pure-reasoning assistant turn without text or tool_calls for OpenAI Chat compatibility"
        );
    }
}

fn chat_response_format(format: Option<&Value>) -> Option<Value> {
    let object = format?.as_object()?;
    match object.get("type").and_then(Value::as_str) {
        Some("json_object") => Some(json!({"type": "json_object"})),
        Some("json_schema") => {
            let mut schema = serde_json::Map::new();
            for key in ["name", "description", "schema", "strict"] {
                if let Some(value) = object.get(key) {
                    schema.insert(key.into(), value.clone());
                }
            }
            Some(json!({"type": "json_schema", "json_schema": Value::Object(schema)}))
        }
        _ => None,
    }
}

fn context_item_text(item: &Value) -> Option<String> {
    if let Some(text) = summary_text(item) {
        return Some(text);
    }
    if let Some(text) = item
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return Some(text.to_string());
    }
    if item.get("content").is_some() {
        if let Ok(text) = message_text(item) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn flush_chat(
    messages: &mut Vec<Value>,
    turn: &mut Turn,
    pending_reasoning: &mut Option<String>,
) -> Result<()> {
    let calls = std::mem::take(&mut turn.calls);
    let results = std::mem::take(&mut turn.results);
    let text = turn.text.take();
    let mut reasoning = turn.reasoning_text.take();
    if !calls.is_empty() {
        let mut message =
            json!({"role": "assistant", "content": text.map(Value::String).unwrap_or(Value::Null)});
        message["tool_calls"] = Value::Array(
            calls
                .iter()
                .map(|call| {
                    json!({"id": call.call_id, "type": "function",
                        "function": {"name": call.name, "arguments": call.arguments}})
                })
                .collect(),
        );
        if let Some(reasoning) = reasoning.take().or_else(|| pending_reasoning.take()) {
            message["reasoning_content"] = json!(reasoning);
        }
        messages.push(message);
        let mut tool_images = Vec::new();
        for call in &calls {
            if let Some((_, output)) = results.iter().find(|(call_id, _)| call_id == &call.call_id)
            {
                // Chat 的 tool 消息只接受文本；图片留到这一批 tool 消息之后再以 user
                // 消息投递，否则严格上游会判成非法 tool 内容或"工具调用缺少结果"。
                let (content, images) = chat_tool_output(output)?;
                messages.push(
                    json!({"role": "tool", "tool_call_id": call.call_id, "content": content}),
                );
                tool_images.extend(images);
            } else {
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call.call_id,
                    "content": "Tool result missing from history."
                }));
            }
        }
        if !tool_images.is_empty() {
            messages.push(json!({"role": "user", "content": Value::Array(tool_images)}));
        }
    } else if let Some(text) = text {
        let mut message = json!({"role": "assistant", "content": text});
        if let Some(reasoning) = reasoning.take().or_else(|| pending_reasoning.take()) {
            message["reasoning_content"] = json!(reasoning);
        }
        messages.push(message);
    }
    for text in turn.incoming.drain(..) {
        messages.push(json!({"role": "user", "content": text}));
    }
    Ok(())
}

fn attach_trailing_reasoning(messages: &mut [Value], reasoning: String) {
    let Some(message) = messages
        .last_mut()
        .filter(|message| message["role"] == "assistant")
    else {
        tracing::warn!(
            reasoning_chars = reasoning.chars().count(),
            "omitting trailing reasoning without an assistant turn for OpenAI Chat compatibility"
        );
        return;
    };
    let existing = message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .map(str::to_string);
    message["reasoning_content"] = json!(match existing {
        Some(previous) => format!("{previous}\n\n{reasoning}"),
        None => reasoning,
    });
}

/// DeepSeek 思考模式 + `tools`：历史里每一条 assistant 消息都要带
/// `reasoning_content`，哪怕那一轮没有思考文本、也没有调用工具（空串即可）。
/// 少任何一轮上游都会 400，该会话之后每一轮都会带着这条坏历史重放、永久失败。
/// 已有真实推理内容的轮次保持不变。
fn ensure_reasoning_content(messages: &mut [Value]) {
    for message in messages.iter_mut() {
        if message["role"] == "assistant" && message.get("reasoning_content").is_none() {
            message["reasoning_content"] = json!("");
        }
    }
}

/// DeepSeek 的思考模式默认开启，只有显式要求才关闭。
///
/// 这里判断"关闭"，不能判断"开启"：客户端不传 `reasoning.effort` 时上游仍然是
/// 思考模式，按"开启"判断会漏补 `reasoning_content`，下一轮直接 400。
fn thinking_disabled(source: &Map<String, Value>, explicit_thinking_disabled: bool) -> bool {
    if explicit_thinking_disabled {
        return true;
    }
    let effort_off = source
        .get("reasoning")
        .and_then(|reasoning| reasoning.get("effort"))
        .and_then(Value::as_str)
        .map(|effort| matches!(effort.trim(), "none" | "off" | "disabled"));
    let thinking_off = source
        .get("thinking")
        .and_then(|thinking| thinking.get("type"))
        .and_then(Value::as_str)
        .map(|kind| kind.trim() == "disabled");
    effort_off == Some(true) || thinking_off == Some(true)
}

/// DeepSeek 的思考模式在带工具的请求上要求 `reasoning_content`。
/// 其它 Chat 兼容上游不认这个字段，不能因为客户端开了思考强度就一并塞过去。
fn requires_deepseek_tool_reasoning(model: &str) -> bool {
    model.to_ascii_lowercase().contains("deepseek")
}

fn chat_tool_choice(value: &Value, tools: &ToolMap) -> Result<Value> {
    match value {
        Value::String(choice) => match choice.as_str() {
            "auto" | "none" | "required" => Ok(value.clone()),
            other => Err(Error::Protocol(format!("unsupported tool_choice: {other}"))),
        },
        Value::Object(object) => match object.get("type").and_then(Value::as_str) {
            Some("function" | "custom") => Ok(json!({
                "type": "function",
                "function": {"name": tools.upstream_name_for_tool_choice(value)?}
            })),
            other => Err(Error::Protocol(format!(
                "unsupported tool_choice shape: {other:?}; forced hosted tools are not implemented"
            ))),
        },
        other => Err(Error::Protocol(format!(
            "unsupported tool_choice value: {other}"
        ))),
    }
}

// ===================== Anthropic 请求 =====================

fn anthropic_body(
    source: &Map<String, Value>,
    items: &[Value],
    model: &str,
    max_tokens: u64,
    tools: &ToolMap,
    options: RequestOptions<'_>,
) -> Result<Value> {
    let (system, leading) = system_text(source, items, tools)?;
    let mut messages: Vec<Value> = Vec::new();
    let mut turn = Turn::default();
    let mut pending_thinking: Vec<Value> = Vec::new();
    for item in &items[leading..] {
        if let Some(text) = create_thread_input(item) {
            flush_anthropic(&mut messages, &mut turn, &mut pending_thinking)?;
            flush_anthropic_thinking_turn(&mut messages, &mut pending_thinking);
            push_anthropic(
                &mut messages,
                "user",
                vec![json!({"type": "text", "text": text})],
            );
            continue;
        }
        if is_leading_system_item(item) {
            let text = message_text(item)?.trim().to_string();
            if !text.is_empty() {
                if turn.calls.is_empty() {
                    flush_anthropic(&mut messages, &mut turn, &mut pending_thinking)?;
                    flush_anthropic_thinking_turn(&mut messages, &mut pending_thinking);
                    push_anthropic(
                        &mut messages,
                        "user",
                        vec![json!({"type": "text", "text": text})],
                    );
                } else {
                    turn.incoming.push(text);
                }
            }
            continue;
        }
        match item_type(item) {
            "message" => match item.get("role").and_then(Value::as_str) {
                Some("system" | "developer") => {}
                Some("user") => {
                    flush_anthropic(&mut messages, &mut turn, &mut pending_thinking)?;
                    flush_anthropic_thinking_turn(&mut messages, &mut pending_thinking);
                    let blocks = anthropic_blocks(item)?;
                    push_anthropic(&mut messages, "user", blocks);
                }
                Some("assistant") => {
                    flush_anthropic(&mut messages, &mut turn, &mut pending_thinking)?;
                    let text = message_text(item)?;
                    if !text.trim().is_empty() {
                        turn.text = Some(text);
                    }
                }
                other => {
                    return Err(Error::Protocol(format!(
                        "unsupported Codex message role: {other:?}"
                    )))
                }
            },
            "reasoning" => {
                // 与 Chat 同一条口径：上一轮工具结果之后的新 reasoning 属于新一轮，
                // 先把上一轮收束成独立的 assistant/tool 组。
                if turn_results_complete(&turn) {
                    flush_anthropic(&mut messages, &mut turn, &mut pending_thinking)?;
                }
                pending_thinking.extend(anthropic_thinking_blocks(item, options.owner)?);
            }
            "function_call" | "custom_tool_call" => {
                if turn_results_complete(&turn) {
                    flush_anthropic(&mut messages, &mut turn, &mut pending_thinking)?;
                }
                let call = history_call(item, tools, item_type(item))?;
                turn.calls.push(call);
            }
            "function_call_output" | "custom_tool_call_output" => push_tool_result(&mut turn, item),
            "agent_message" => {
                let text = agent_message_text(item);
                if turn.calls.is_empty() {
                    flush_anthropic(&mut messages, &mut turn, &mut pending_thinking)?;
                    flush_anthropic_thinking_turn(&mut messages, &mut pending_thinking);
                    push_anthropic(
                        &mut messages,
                        "user",
                        vec![json!({"type": "text", "text": text})],
                    );
                } else {
                    turn.incoming.push(text);
                }
            }
            "context_compaction" | "world_state" | "configuration_update" => {
                if let Some(text) = context_item_text(item) {
                    if turn.calls.is_empty() {
                        flush_anthropic(&mut messages, &mut turn, &mut pending_thinking)?;
                        flush_anthropic_thinking_turn(&mut messages, &mut pending_thinking);
                        push_anthropic(
                            &mut messages,
                            "user",
                            vec![json!({"type": "text", "text": text})],
                        );
                    } else {
                        turn.incoming.push(text);
                    }
                }
            }
            other => {
                return Err(Error::Protocol(format!(
                    "unsupported Codex input item type: {other}"
                )));
            }
        }
    }
    flush_anthropic(&mut messages, &mut turn, &mut pending_thinking)?;
    flush_anthropic_thinking_turn(&mut messages, &mut pending_thinking);
    drop_empty_messages(&mut messages);
    if messages.is_empty() {
        return Err(Error::Protocol(
            "Codex history produced no Anthropic messages".into(),
        ));
    }
    trim_trailing_assistant_prefill(&mut messages);
    let mut body =
        json!({"model": model, "max_tokens": max_tokens, "stream": true, "messages": messages});
    if !system.is_empty() {
        body["system"] = json!(system);
    }
    let definitions = tools.definitions(true);
    let mut tool_choice = None;
    if !definitions.is_empty() {
        body["tools"] = json!(definitions);
        if let Some(value) = source.get("tool_choice") {
            tool_choice = Some(anthropic_tool_choice(value, tools)?);
        }
        if let Some(parallel) = source.get("parallel_tool_calls").and_then(Value::as_bool) {
            let choice = tool_choice.get_or_insert_with(|| json!({"type": "auto"}));
            choice["disable_parallel_tool_use"] = json!(!parallel);
        }
    }
    let forced_choice = tool_choice
        .as_ref()
        .is_some_and(|choice| matches!(choice["type"].as_str(), Some("any" | "tool")));
    if let Some(choice) = tool_choice {
        body["tool_choice"] = choice;
    }
    let (thinking, output_config) = thinking_and_effort_config(
        source,
        max_tokens,
        &body["messages"],
        forced_choice,
        options.thinking_budget_tokens,
        options.explicit_thinking_disabled,
    );
    match &thinking {
        Some(thinking) => {
            body["thinking"] = thinking.clone();
            if let Some(output_config) = output_config {
                body["output_config"] = output_config;
            }
        }
        None => {
            // thinking 与采样参数互斥：只有不开启 thinking 时才发 temperature/top_p。
            for key in ["temperature", "top_p"] {
                if let Some(value) = source.get(key).filter(|value| !value.is_null()) {
                    body[key] = value.clone();
                }
            }
        }
    }
    crate::provider::wire::anthropic::mark_request_cache_breakpoints(&mut body);
    Ok(body)
}

fn flush_anthropic_thinking_turn(messages: &mut Vec<Value>, pending_thinking: &mut Vec<Value>) {
    if !pending_thinking.is_empty() {
        push_anthropic(messages, "assistant", std::mem::take(pending_thinking));
    }
}

/// 把累积的一个回合写进 Anthropic 消息序列。
///
/// 签名 thinking 的唯一来源是 `pending_thinking`：解析历史时它就直接记在那里，回合结构
/// 里没有第二份。
fn flush_anthropic(
    messages: &mut Vec<Value>,
    turn: &mut Turn,
    pending_thinking: &mut Vec<Value>,
) -> Result<()> {
    let calls = std::mem::take(&mut turn.calls);
    let results = std::mem::take(&mut turn.results);
    let text = turn.text.take();
    if !calls.is_empty() {
        let mut blocks = std::mem::take(pending_thinking);
        if let Some(text) = text {
            blocks.push(json!({"type": "text", "text": text}));
        }
        for call in &calls {
            blocks.push(
                json!({"type": "tool_use", "id": call.call_id, "name": call.name,
                "input": tool_use_input(call)?}),
            );
        }
        push_anthropic(messages, "assistant", blocks);
        let result_blocks = calls
            .iter()
            .map(
                |call| match results.iter().find(|(call_id, _)| call_id == &call.call_id) {
                    Some((_, output)) => Ok(json!({
                        "type": "tool_result",
                        "tool_use_id": call.call_id,
                        "content": tool_output(output, true)?
                    })),
                    None => Ok(json!({
                        "type": "tool_result",
                        "tool_use_id": call.call_id,
                        "is_error": true,
                        "content": [{"type": "text", "text": "Tool result missing from history."}]
                    })),
                },
            )
            .collect::<Result<Vec<Value>>>()?;
        push_anthropic(messages, "user", result_blocks);
    } else if let Some(text) = text {
        let mut blocks = std::mem::take(pending_thinking);
        blocks.push(json!({"type": "text", "text": text}));
        push_anthropic(messages, "assistant", blocks);
    }
    for text in turn.incoming.drain(..) {
        push_anthropic(
            messages,
            "user",
            vec![json!({"type": "text", "text": text})],
        );
    }
    Ok(())
}

fn push_anthropic(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if messages
        .last()
        .is_some_and(|message| message["role"] == role)
    {
        if let Some(content) = messages
            .last_mut()
            .and_then(|message| message["content"].as_array_mut())
        {
            content.extend(blocks);
            return;
        }
    }
    messages.push(json!({"role": role, "content": blocks}));
}

fn tool_use_input(call: &Call) -> Result<Value> {
    let value: Value = serde_json::from_str(&call.arguments).map_err(|_| {
        Error::Protocol(format!(
            "Codex tool call {} carries arguments that are not JSON",
            call.call_id
        ))
    })?;
    if !value.is_object() {
        return Err(Error::Protocol(format!(
            "Anthropic tool_use input must be a JSON object for tool call {}",
            call.call_id
        )));
    }
    Ok(value)
}

fn drop_empty_messages(messages: &mut Vec<Value>) {
    messages.retain(|message| {
        message["content"]
            .as_array()
            .is_some_and(|blocks| !blocks.is_empty())
    });
}

/// Anthropic 允许最后一条是 assistant 预填，但不能以空白结尾；这里只修剪这种尾巴。
fn trim_trailing_assistant_prefill(messages: &mut Vec<Value>) {
    let Some(last) = messages.last_mut() else {
        return;
    };
    if last["role"] != "assistant" {
        return;
    }
    let Some(blocks) = last["content"].as_array_mut() else {
        return;
    };
    if !blocks.iter().all(|block| block["type"] == "text") {
        return;
    }
    for block in blocks.iter_mut() {
        if let Some(text) = block["text"].as_str() {
            block["text"] = json!(text.trim_end());
        }
    }
    blocks.retain(|block| block["text"].as_str().is_some_and(|text| !text.is_empty()));
    if blocks.is_empty() {
        messages.pop();
    }
}

fn anthropic_tool_choice(value: &Value, tools: &ToolMap) -> Result<Value> {
    match value {
        Value::String(choice) => match choice.as_str() {
            "auto" => Ok(json!({"type": "auto"})),
            "none" => Ok(json!({"type": "none"})),
            "required" => Ok(json!({"type": "any"})),
            other => Err(Error::Protocol(format!("unsupported tool_choice: {other}"))),
        },
        Value::Object(object) => match object.get("type").and_then(Value::as_str) {
            Some("function" | "custom") => Ok(json!({
                "type": "tool",
                "name": tools.upstream_name_for_tool_choice(value)?
            })),
            other => Err(Error::Protocol(format!(
                "unsupported tool_choice shape: {other:?}; forced hosted tools are not implemented"
            ))),
        },
        other => Err(Error::Protocol(format!(
            "unsupported tool_choice value: {other}"
        ))),
    }
}

// ===================== Anthropic thinking 决策 =====================

fn requested_effort(source: &Map<String, Value>) -> Option<String> {
    source
        .get("reasoning")
        .and_then(|reasoning| reasoning.get("effort"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|effort| !matches!(*effort, "" | "none" | "off" | "disabled"))
        .map(|effort| effort.to_ascii_lowercase())
}

fn thinking_requested(
    source: &Map<String, Value>,
    thinking_budget_tokens: Option<u64>,
    explicit_thinking_disabled: bool,
) -> bool {
    if explicit_thinking_disabled {
        return false;
    }
    let explicit_off = source
        .get("reasoning")
        .and_then(|reasoning| reasoning.get("effort"))
        .and_then(Value::as_str)
        .is_some_and(|effort| matches!(effort.trim(), "" | "none" | "off" | "disabled"));
    if explicit_off {
        return false;
    }
    requested_effort(source).is_some() || thinking_budget_tokens.is_some()
}

fn thinking_and_effort_config(
    source: &Map<String, Value>,
    max_tokens: u64,
    messages: &Value,
    forced_choice: bool,
    thinking_budget_tokens: Option<u64>,
    explicit_thinking_disabled: bool,
) -> (Option<Value>, Option<Value>) {
    if forced_choice
        || !thinking_requested(source, thinking_budget_tokens, explicit_thinking_disabled)
    {
        return (None, None);
    }
    if !trailing_turn_supports_thinking(messages) {
        return (None, None);
    }
    if let Some(configured) = thinking_budget_tokens {
        return match crate::provider::wire::anthropic::thinking_budget(Some(configured), max_tokens)
        {
            Some(budget) => (
                Some(json!({"type": "enabled", "budget_tokens": budget})),
                None,
            ),
            None => (
                Some(json!({"type": "adaptive", "display": "summarized"})),
                None,
            ),
        };
    }
    let effort = requested_effort(source).map(|effort| match effort.as_str() {
        "minimal" => "low".to_string(),
        "ultra" => "max".to_string(),
        _ => effort,
    });
    (
        Some(json!({"type": "adaptive", "display": "summarized"})),
        effort.map(|effort| json!({"effort": effort})),
    )
}

/// Anthropic 要求工具续轮里回放上一条 assistant 的签名 thinking；
/// 只有可见摘要（没有签名）时不能继续 thinking，否则上游直接 400。
fn trailing_turn_supports_thinking(messages: &Value) -> bool {
    let Some(messages) = messages.as_array() else {
        return true;
    };
    let Some(blocks) = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "assistant")
        .and_then(|message| message["content"].as_array())
    else {
        return true;
    };
    if !blocks.iter().any(|block| block["type"] == "tool_use") {
        return true;
    }
    blocks.iter().any(|block| {
        matches!(
            block["type"].as_str(),
            Some("thinking" | "redacted_thinking")
        )
    })
}

// ===================== 推理回放 =====================

fn chat_reasoning_text(item: &Value, owner: &str) -> Result<Option<String>> {
    match replay::decode(item, UpstreamFormat::Chat, owner)? {
        Some(Value::String(text)) => Ok((!text.trim().is_empty()).then(|| text.trim().to_string())),
        Some(other) => Err(Error::Protocol(format!(
            "Codex chat reasoning state must be text, got {other}"
        ))),
        // 没有密文时退回可见摘要；上游未声明 thinking 也能接受。
        None => Ok(summary_text(item)),
    }
}

fn anthropic_thinking_blocks(item: &Value, owner: &str) -> Result<Vec<Value>> {
    match replay::decode(item, UpstreamFormat::Anthropic, owner)? {
        Some(Value::Array(blocks)) => Ok(blocks),
        Some(other) => Err(Error::Protocol(format!(
            "Codex Anthropic reasoning state must be a list of thinking blocks, got {other}"
        ))),
        // 只有可见摘要：没有签名，不能冒充 thinking 回放。
        None => Ok(Vec::new()),
    }
}

fn summary_text(item: &Value) -> Option<String> {
    let mut parts = Vec::new();
    for key in ["summary", "content"] {
        if let Some(items) = item.get(key).and_then(Value::as_array) {
            for part in items {
                if let Some(text) = part
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    parts.push(text.to_string());
                }
            }
        }
    }
    if let Some(text) = item
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        parts.push(text.to_string());
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

// ===================== 正文与图像 =====================

enum Part {
    Text(String),
    Image(Value),
}

fn content_parts(item: &Value) -> Result<Vec<Part>> {
    match item.get("content") {
        Some(Value::String(text)) => Ok(vec![Part::Text(text.clone())]),
        Some(Value::Array(parts)) => parts
            .iter()
            .map(|part| match part.get("type").and_then(Value::as_str) {
                Some("text" | "input_text" | "output_text") => Ok(Part::Text(
                    part.get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                )),
                Some("input_image") => Ok(Part::Image(part.clone())),
                other => Err(Error::Protocol(format!(
                    "unsupported Codex content part: {other:?}"
                ))),
            })
            .collect(),
        _ => Err(Error::Protocol(
            "Codex message content must be text or an array".into(),
        )),
    }
}

fn message_text(item: &Value) -> Result<String> {
    let mut texts = Vec::new();
    for part in content_parts(item)? {
        match part {
            Part::Text(text) => texts.push(text),
            Part::Image(_) => {
                return Err(Error::Protocol(
                    "Codex system/developer/assistant messages cannot carry images".into(),
                ))
            }
        }
    }
    Ok(texts.join("\n\n"))
}

fn chat_content(item: &Value) -> Result<Value> {
    let parts = content_parts(item)?;
    let mut blocks = Vec::new();
    let mut text_only = true;
    for part in parts {
        match part {
            Part::Text(text) => blocks.push(json!({"type": "text", "text": text})),
            Part::Image(image) => {
                text_only = false;
                blocks.push(chat_image_part(&image)?);
            }
        }
    }
    if text_only {
        let text = blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        return Ok(json!(text));
    }
    Ok(Value::Array(blocks))
}

fn anthropic_blocks(item: &Value) -> Result<Vec<Value>> {
    let mut blocks = Vec::new();
    for part in content_parts(item)? {
        match part {
            Part::Text(text) => {
                if !text.trim().is_empty() {
                    blocks.push(json!({"type": "text", "text": text}));
                }
            }
            Part::Image(image) => blocks.push(image_block(&image)?),
        }
    }
    Ok(blocks)
}

fn chat_image_part(part: &Value) -> Result<Value> {
    let url = image_url(part)?;
    let mut image_url = json!({"url": url});
    if let Some(detail) = part.get("detail").and_then(Value::as_str) {
        image_url["detail"] = json!(detail);
    }
    Ok(json!({"type": "image_url", "image_url": image_url}))
}

fn image_block(part: &Value) -> Result<Value> {
    let url = image_url(part)?;
    if let Some(data) = url.strip_prefix("data:") {
        let (media_type, payload) = data.split_once(";base64,").ok_or_else(|| {
            Error::Protocol("Codex input_image data URL must be base64 encoded".into())
        })?;
        return Ok(
            json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": payload}}),
        );
    }
    Ok(json!({"type": "image", "source": {"type": "url", "url": url}}))
}

fn image_url(part: &Value) -> Result<String> {
    part.get("image_url")
        .and_then(|value| {
            value
                .as_str()
                .map(str::to_string)
                .or_else(|| value.get("url").and_then(Value::as_str).map(str::to_string))
        })
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| Error::Protocol("Codex input_image requires an image_url".into()))
}

/// Chat 的 tool 消息内容：文本进 tool 消息，图片块单独返回，由调用方在这批 tool
/// 消息之后补一条 user 消息。
fn chat_tool_output(output: &Value) -> Result<(Value, Vec<Value>)> {
    if !output.is_array() {
        return Ok((tool_output(output, false)?, Vec::new()));
    }
    let item = json!({"content": output});
    let mut text = String::new();
    let mut images = Vec::new();
    for part in content_parts(&item)? {
        match part {
            Part::Text(part) => {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&part);
            }
            Part::Image(image) => images.push(chat_image_part(&image)?),
        }
    }
    Ok((json!(text), images))
}

/// 工具结果保留文本与图像块，不能降级成只包含 text 的字符串。
fn tool_output(output: &Value, anthropic: bool) -> Result<Value> {
    if output.is_array() {
        let item = json!({"content":output});
        if anthropic {
            Ok(json!(anthropic_blocks(&item)?))
        } else {
            chat_content(&item)
        }
    } else if output.is_string() {
        Ok(output.clone())
    } else {
        Ok(json!(output.to_string()))
    }
}

fn required_str<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| Error::Protocol(format!("Codex item is missing {key}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 模型没配输出上限时上游请求正文里的 `max_tokens`：Chat 缺省就是不写这个字段，
    /// Anthropic 是必填字段，用与 provider 路径同一个兜底。
    fn mapped_for(
        format: UpstreamFormat,
        source: Value,
        configured: Option<u64>,
        model: &str,
    ) -> Value {
        translate_request_owned(
            &source,
            format,
            model,
            RequestOptions {
                configured_max_tokens: configured,
                thinking_budget_tokens: None,
                explicit_thinking_disabled: false,
                deepseek: requires_deepseek_tool_reasoning(model),
                owner: "owner",
            },
        )
        .unwrap()
        .body
    }

    fn mapped(format: UpstreamFormat, source: Value, configured: Option<u64>) -> Value {
        mapped_for(format, source, configured, "vendor-model")
    }

    #[test]
    fn an_unconfigured_output_limit_does_not_cap_the_clients_request() {
        let source = json!({"input": "go", "max_output_tokens": 128_000});
        assert_eq!(
            mapped(UpstreamFormat::Chat, source.clone(), None)["max_completion_tokens"],
            json!(128_000),
            "模型里留空时客户端更大的要求必须原样发出，不能被凭空造的 4096 压低"
        );
        assert_eq!(
            mapped(UpstreamFormat::Anthropic, source, None)["max_tokens"],
            json!(128_000)
        );
    }

    #[test]
    fn an_unconfigured_chat_limit_is_omitted_and_the_anthropic_one_falls_back() {
        let source = json!({"input": "go"});
        let chat = mapped(UpstreamFormat::Chat, source.clone(), None);
        assert!(
            chat.get("max_completion_tokens").is_none() && chat.get("max_tokens").is_none(),
            "留空就是交给上游默认值，不该自己造一个上限：{chat}"
        );
        // Anthropic 的 max_tokens 必填：未知别名/网关不思考时取 8192，老模型仍取 4096。
        assert_eq!(
            mapped(UpstreamFormat::Anthropic, source.clone(), None)["max_tokens"],
            json!(8_192)
        );
        assert_eq!(
            mapped_for(
                UpstreamFormat::Anthropic,
                source,
                None,
                "claude-3-haiku-20240307"
            )["max_tokens"],
            json!(4_096)
        );
    }

    #[test]
    fn a_configured_output_limit_still_caps_the_clients_request() {
        let source = json!({"input": "go", "max_output_tokens": 128_000});
        assert_eq!(
            mapped(UpstreamFormat::Chat, source.clone(), Some(8_192))["max_completion_tokens"],
            json!(8_192)
        );
        assert_eq!(
            mapped(UpstreamFormat::Anthropic, source, Some(8_192))["max_tokens"],
            json!(8_192)
        );
    }

    #[test]
    fn a_configured_output_limit_is_used_when_the_client_asks_for_nothing() {
        let source = json!({"input": "go"});
        assert_eq!(
            mapped(UpstreamFormat::Chat, source.clone(), Some(8_192))["max_completion_tokens"],
            json!(8_192)
        );
        assert_eq!(
            mapped(UpstreamFormat::Anthropic, source, Some(8_192))["max_tokens"],
            json!(8_192)
        );
    }

    /// 公开入口的语义不变：调用方给的就是"模型配置里的输出上限"。
    #[test]
    fn the_public_entry_point_treats_its_argument_as_the_configured_limit() {
        let source = json!({"input": "go", "max_output_tokens": 128_000});
        assert_eq!(
            translate_request(&source, UpstreamFormat::Chat, "vendor-model", 4_096)
                .unwrap()
                .body["max_completion_tokens"],
            json!(4_096)
        );
    }

    #[test]
    fn update_plan_instructions_are_removed_when_the_tool_is_not_declared() {
        let text = "intro\n\n## Planning\nuse update_plan to plan\n\n## Other\nkeep this\n\n## `update_plan`\nnot available";
        let stripped = strip_update_plan_instructions(text);
        assert!(!stripped.contains("update_plan"), "{stripped}");
        assert!(stripped.contains("## Other"), "{stripped}");
        assert!(stripped.contains("keep this"), "{stripped}");

        let source = json!({"instructions": text});
        let tools = ToolMap::parse(Some(&json!([]))).unwrap();
        let (system, _) = system_text(source.as_object().unwrap(), &[], &tools).unwrap();
        assert!(!system.contains("update_plan"), "{system}");

        let tools = ToolMap::parse(Some(&json!([
            {"type": "function", "name": "update_plan"}
        ])))
        .unwrap();
        let (system, _) = system_text(source.as_object().unwrap(), &[], &tools).unwrap();
        assert!(system.contains("update_plan"), "{system}");
    }
    /// Goal 在工具调用未拿到结果时插入 `<codex_internal_context …>`；它不能算新的一轮，
    /// 也不能挪到顶层 system 破坏 Prefix Cache，而是留在工具结果之后以 user 注入。
    #[test]
    fn goal_internal_context_does_not_break_a_pending_tool_call() {
        let source = json!({
            "instructions": "stable-prefix",
            "input": [
                {"type": "message", "role": "user", "content": "跑一下"},
                {"type": "function_call", "call_id": "c1", "name": "exec_command", "arguments": "{}"},
                {"type": "message", "role": "user", "content": "<codex_internal_context source=\"user_goal\">目标</codex_internal_context>"},
                {"type": "function_call_output", "call_id": "c1", "output": "ok"}
            ]
        });
        let body = mapped(UpstreamFormat::Chat, source, None);
        let messages = body["messages"]
            .as_array()
            .expect("chat body carries messages");
        assert_eq!(
            messages[0],
            json!({"role": "system", "content": "stable-prefix"})
        );
        let tool_pos = messages
            .iter()
            .position(|message| message["role"] == "tool")
            .expect("工具结果必须留在历史里");
        let goal_pos = messages
            .iter()
            .position(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .is_some_and(|text| text.contains("<codex_internal_context"))
            })
            .expect("中段内部上下文应留在工具结果之后而不污染顶层 system");
        assert!(goal_pos > tool_pos, "{messages:?}");
    }

    /// 思考模式下用工具但那一轮没有思考文本：必须补空 `reasoning_content`，
    /// 否则上游 400，且该会话后续每一轮都会带着这条坏历史重放。
    #[test]
    fn a_tool_call_without_reasoning_still_carries_the_field() {
        let source = json!({
            "reasoning": {"effort": "max"},
            "input": [
                {"type": "message", "role": "user", "content": "跑一下"},
                {"type": "function_call", "call_id": "c1", "name": "exec_command", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "ok"}
            ]
        });
        let body = mapped_for(UpstreamFormat::Chat, source, None, "deepseek-flash");
        let call_message = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message.get("tool_calls").is_some())
            .expect("历史里应有带工具调用的助手消息");
        assert_eq!(call_message["reasoning_content"], json!(""));
    }

    /// 带 `tools` 时，DeepSeek 要求历史里所有 assistant 轮次都回传字段——纯文本轮次
    /// 也算。少一轮就会一直带着坏历史 400。
    #[test]
    fn a_text_only_assistant_turn_also_carries_the_field() {
        let source = json!({
            "reasoning": {"effort": "max"},
            "tools": [{"type": "function", "name": "shell", "parameters": {"type": "object", "properties": {}}}],
            "input": [
                {"type": "message", "role": "user", "content": "看看"},
                {"type": "message", "role": "assistant", "content": "看完了"},
                {"type": "message", "role": "user", "content": "继续"},
                {"type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "ok"}
            ]
        });
        let body = mapped_for(UpstreamFormat::Chat, source, None, "deepseek-flash");
        let assistants: Vec<&Value> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "assistant")
            .collect();
        assert_eq!(
            assistants.len(),
            2,
            "history must keep both assistant turns"
        );
        for message in assistants {
            assert_eq!(
                message["reasoning_content"],
                json!(""),
                "每一条 assistant 消息都要带字段: {message}"
            );
        }
    }

    /// 客户端显式关闭思考时不该伪造推理字段：上游不看，也不该把空串塞进历史。
    #[test]
    fn explicitly_disabled_thinking_does_not_gain_reasoning_content() {
        let source = json!({
            "reasoning": {"effort": "none"},
            "input": [
                {"type": "message", "role": "user", "content": "跑一下"},
                {"type": "function_call", "call_id": "c1", "name": "exec_command", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "ok"}
            ]
        });
        let body = mapped_for(UpstreamFormat::Chat, source, None, "deepseek-flash");
        let call_message = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message.get("tool_calls").is_some())
            .expect("历史里应有带工具调用的助手消息");
        assert!(call_message.get("reasoning_content").is_none());
    }

    /// 只有 DeepSeek 的思考模式需要回传 `reasoning_content`；其它 Chat 上游不认这个
    /// 字段，不能因为客户端选了思考强度就一起塞过去。
    #[test]
    fn a_non_deepseek_chat_model_does_not_gain_reasoning_content() {
        let source = json!({
            "reasoning": {"effort": "max"},
            "input": [
                {"type": "message", "role": "user", "content": "跑一下"},
                {"type": "function_call", "call_id": "c1", "name": "exec_command", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "ok"}
            ]
        });
        let body = mapped_for(UpstreamFormat::Chat, source, None, "gpt-4.1-mini");
        let call_message = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message.get("tool_calls").is_some())
            .expect("历史里应有带工具调用的助手消息");
        assert!(
            call_message.get("reasoning_content").is_none(),
            "非 DeepSeek 上游不应收到 DeepSeek 专有字段: {call_message}"
        );
    }

    #[test]
    fn anthropic_budget_only_config_enables_thinking_and_raises_default_max_tokens() {
        let source = json!({"input": "solve"});
        let translated = translate_request_owned(
            &source,
            UpstreamFormat::Anthropic,
            "claude-sonnet",
            RequestOptions {
                configured_max_tokens: None,
                thinking_budget_tokens: Some(8_192),
                explicit_thinking_disabled: false,
                deepseek: false,
                owner: "owner",
            },
        )
        .unwrap();
        assert_eq!(translated.body["max_tokens"], json!(16_384));
        assert_eq!(
            translated.body["thinking"],
            json!({"type": "enabled", "budget_tokens": 8_192})
        );
        assert!(translated.body.get("output_config").is_none());
    }

    #[test]
    fn pure_reasoning_truncation_keeps_order_before_continuation_user_turn() {
        let encrypted_chat = super::super::replay::encode(
            UpstreamFormat::Chat,
            "owner",
            &json!("long prior thought"),
        )
        .unwrap();
        let chat_source = json!({
            "input": [
                {"type": "message", "role": "user", "content": "start"},
                {"type": "reasoning", "summary": [], "encrypted_content": encrypted_chat},
                {"type": "message", "role": "user", "content": "continue"}
            ]
        });
        let chat = mapped(UpstreamFormat::Chat, chat_source, None);
        let chat_msgs = chat["messages"].as_array().unwrap();
        assert_eq!(chat_msgs.len(), 2, "{chat_msgs:?}");
        assert_eq!(chat_msgs[0]["role"], "user");
        assert_eq!(chat_msgs[1]["role"], "user");
        assert_eq!(chat_msgs[1]["content"], "continue");
        assert!(
            chat_msgs
                .iter()
                .all(|message| message.get("reasoning_content").is_none()),
            "pure-reasoning Chat turns must not become null-content assistant messages"
        );

        let encrypted_anthropic = super::super::replay::encode(
            UpstreamFormat::Anthropic,
            "owner",
            &json!([{"type": "thinking", "thinking": "prior", "signature": "sig-p"}]),
        )
        .unwrap();
        let anthropic_source = json!({
            "reasoning": {"effort": "high"},
            "input": [
                {"type": "message", "role": "user", "content": "start"},
                {"type": "reasoning", "summary": [], "encrypted_content": encrypted_anthropic},
                {"type": "message", "role": "user", "content": "continue"}
            ]
        });
        let ant = mapped(UpstreamFormat::Anthropic, anthropic_source, Some(32_000));
        let ant_msgs = ant["messages"].as_array().unwrap();
        assert_eq!(ant_msgs.len(), 3, "{ant_msgs:?}");
        assert_eq!(ant_msgs[1]["role"], "assistant");
        assert_eq!(ant_msgs[1]["content"][0]["signature"], "sig-p");
        assert_eq!(ant_msgs[2]["role"], "user");
    }

    #[test]
    fn chat_forwards_prompt_cache_key_response_format_and_benign_context_items() {
        let source = json!({
            "prompt_cache_key": "thread-cache-1",
            "text": {
                "format": {
                    "type": "json_schema",
                    "name": "answer",
                    "strict": true,
                    "schema": {"type": "object"}
                }
            },
            "input": [
                {"type": "message", "role": "user", "content": "hi"},
                {"type": "world_state", "summary": "workspace clean"},
                {"type": "configuration_update"}
            ]
        });
        let chat = mapped(UpstreamFormat::Chat, source, None);
        assert_eq!(chat["prompt_cache_key"], "thread-cache-1");
        assert_eq!(chat["response_format"]["type"], "json_schema");
        assert_eq!(chat["response_format"]["json_schema"]["name"], "answer");
        assert_eq!(chat["response_format"]["json_schema"]["strict"], true);
        assert!(chat["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|msg| msg["content"] == "workspace clean"));
    }

    #[test]
    fn interleaved_tool_results_do_not_flush_early_or_panic() {
        let source = json!({
            "input": [
                {"type": "message", "role": "user", "content": "check files"},
                {"type": "function_call", "call_id": "c1", "name": "exec_command", "arguments": "{}"},
                {"type": "function_call", "call_id": "c2", "name": "exec_command", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "ok-1"},
                {"type": "function_call", "call_id": "c3", "name": "exec_command", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c2", "output": "ok-2"},
                {"type": "function_call_output", "call_id": "c3", "output": "ok-3"}
            ]
        });

        let ant = mapped(UpstreamFormat::Anthropic, source.clone(), Some(8_192));
        let ant_msgs = ant["messages"].as_array().unwrap();
        let tool_results = ant_msgs[2]["content"].as_array().unwrap();
        assert_eq!(tool_results.len(), 3);
        assert_eq!(tool_results[0]["tool_use_id"], "c1");
        assert_eq!(tool_results[1]["tool_use_id"], "c2");
        assert_eq!(tool_results[2]["tool_use_id"], "c3");

        let chat = mapped(UpstreamFormat::Chat, source, None);
        let chat_msgs = chat["messages"].as_array().unwrap();
        let tool_msgs: Vec<_> = chat_msgs.iter().filter(|m| m["role"] == "tool").collect();
        assert_eq!(tool_msgs.len(), 3);
        assert_eq!(tool_msgs[1]["content"], "ok-2");
        assert_eq!(tool_msgs[2]["content"], "ok-3");
    }

    #[test]
    fn trailing_reasoning_after_user_turn_does_not_attach_to_older_assistant() {
        let encrypted_chat =
            super::super::replay::encode(UpstreamFormat::Chat, "owner", &json!("trailing thought"))
                .unwrap();
        let source = json!({
            "input": [
                {"type": "message", "role": "user", "content": "q1"},
                {"type": "message", "role": "assistant", "content": "a1"},
                {"type": "message", "role": "user", "content": "q2"},
                {"type": "reasoning", "summary": [], "encrypted_content": encrypted_chat}
            ]
        });
        let chat = mapped(UpstreamFormat::Chat, source, None);
        let msgs = chat["messages"].as_array().unwrap();
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"], "a1");
        assert!(
            msgs[1].get("reasoning_content").is_none(),
            "trailing reasoning after q2 must not attach to a1: {msgs:?}"
        );
        assert_eq!(msgs[2]["role"], "user");
        assert!(
            msgs.iter()
                .all(|message| message.get("reasoning_content").is_none()),
            "trailing reasoning without an assistant turn must be omitted: {msgs:?}"
        );

        let encrypted_ant = super::super::replay::encode(
            UpstreamFormat::Anthropic,
            "owner",
            &json!([{"type": "thinking", "thinking": "tail", "signature": "sig-tail"}]),
        )
        .unwrap();
        let ant_source = json!({
            "reasoning": {"effort": "high"},
            "input": [
                {"type": "message", "role": "user", "content": "q1"},
                {"type": "reasoning", "summary": [], "encrypted_content": encrypted_ant}
            ]
        });
        let ant = mapped(UpstreamFormat::Anthropic, ant_source, Some(16_000));
        let ant_msgs = ant["messages"].as_array().unwrap();
        assert_eq!(ant_msgs.len(), 2);
        assert_eq!(ant_msgs[1]["role"], "assistant");
        assert_eq!(ant_msgs[1]["content"][0]["signature"], "sig-tail");
    }

    #[test]
    fn unknown_codex_input_items_are_rejected_in_both_formats() {
        let source = json!({
            "input": [
                {"type": "future_codex_metadata", "foo": 1},
                {"type": "message", "role": "user", "content": "hello"}
            ]
        });

        for format in [UpstreamFormat::Chat, UpstreamFormat::Anthropic] {
            let error = translate_request_owned(
                &source,
                format,
                "vendor-model",
                RequestOptions {
                    configured_max_tokens: Some(4096),
                    thinking_budget_tokens: None,
                    explicit_thinking_disabled: false,
                    deepseek: false,
                    owner: "owner",
                },
            )
            .expect_err("unknown Codex input items must fail closed instead of being dropped");
            assert!(
                matches!(error, Error::Protocol(ref message) if message.contains("future_codex_metadata")),
                "unexpected error for {format:?}: {error:?}"
            );
        }
    }

    #[test]
    fn explicit_thinking_disable_beats_a_configured_budget_and_deepseek_fill() {
        let source = json!({
            "input": [
                {"type": "message", "role": "user", "content": "run"},
                {"type": "function_call", "call_id": "c1", "name": "exec_command", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "ok"}
            ]
        });
        let chat = translate_request_owned(
            &source,
            UpstreamFormat::Chat,
            "deepseek-chat",
            RequestOptions {
                configured_max_tokens: None,
                thinking_budget_tokens: None,
                explicit_thinking_disabled: true,
                deepseek: true,
                owner: "owner",
            },
        )
        .unwrap();
        let call_message = chat.body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message.get("tool_calls").is_some())
            .expect("history should carry the tool call");
        assert!(call_message.get("reasoning_content").is_none());

        let anthropic = translate_request_owned(
            &source,
            UpstreamFormat::Anthropic,
            "claude-sonnet",
            RequestOptions {
                configured_max_tokens: None,
                thinking_budget_tokens: Some(8_192),
                explicit_thinking_disabled: true,
                deepseek: false,
                owner: "owner",
            },
        )
        .unwrap();
        assert!(anthropic.body.get("thinking").is_none());
        assert_eq!(anthropic.body["max_tokens"], json!(8_192));
    }

    #[test]
    fn deepseek_family_flag_enables_reasoning_content_for_alias_model_ids() {
        let source = json!({
            "reasoning": {"effort": "max"},
            "input": [
                {"type": "message", "role": "user", "content": "run"},
                {"type": "function_call", "call_id": "c1", "name": "exec_command", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "ok"}
            ]
        });
        let body = translate_request_owned(
            &source,
            UpstreamFormat::Chat,
            "alias-model",
            RequestOptions {
                configured_max_tokens: None,
                thinking_budget_tokens: None,
                explicit_thinking_disabled: false,
                deepseek: true,
                owner: "owner",
            },
        )
        .unwrap();
        let call_message = body.body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message.get("tool_calls").is_some())
            .expect("history should carry the tool call");
        assert_eq!(call_message["reasoning_content"], json!(""));
    }
}
