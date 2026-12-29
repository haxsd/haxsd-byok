//! Implements the Anthropic provider adapter.
use async_stream::try_stream;
use base64::{engine::general_purpose::STANDARD, Engine};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use std::collections::HashSet;

use crate::{
    config::ProviderConfig,
    model::{
        ContentPart, ModelInvocation, ProjectedContent, ProjectedMessage, Role, ToolDefinition,
        Usage,
    },
    network::OutboundClient,
    Error, Result,
};

use super::{
    effort_fallback, map_sse_error, merge_extra_params, provider_event_error,
    recorder::recorded_headers,
    wire::anthropic::{
        anthropic_stop, has_one_hour_cache, mark_cache_breakpoint, thinking_budget, AnthropicStop,
    },
    CallRecorder, FinishReason, ModelEvent, Provider, ProviderStream,
};
use crate::upstream::{self, UpstreamCall};

pub struct AnthropicProvider {
    outbound: OutboundClient,
    config: ProviderConfig,
    recorder: Option<CallRecorder>,
}

impl AnthropicProvider {
    pub fn new(outbound: OutboundClient, config: ProviderConfig) -> Self {
        Self {
            outbound,
            config,
            recorder: None,
        }
    }

    pub fn with_recorder(mut self, recorder: Option<CallRecorder>) -> Self {
        self.recorder = recorder;
        self
    }
}

impl Provider for AnthropicProvider {
    fn stream(
        &self,
        invocation: ModelInvocation,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> ProviderStream {
        let outbound = self.outbound.clone();
        let config = self.config.clone();
        let recorder = self.recorder.clone();
        Box::pin(try_stream! {
            let ModelInvocation { call_id, request, .. } = invocation;
            let mut messages = anthropic_messages(&request.history)?;
            // 客户端自己放了 system 断点时原样使用；Anthropic 一次请求最多 4 个断点。
            // system 断点已经覆盖它前面的工具前缀，再给 tools 加一个默认 5 分钟断点
            // 会把短 TTL 放在客户端 1 小时断点之前，既多余又可能违反上游顺序。
            let client_system = request.model.client.anthropic_system_blocks.clone();
            let default_system = client_system.is_none() && !request.prompt.instructions.is_empty();
            let (mark_messages, mark_tools, mark_system) = cache_breakpoint_plan(
                client_system.as_deref(),
                &messages,
                &request.prompt.tools,
                default_system,
            );
            if mark_messages {
                mark_cache_breakpoint(&mut messages);
            }
            let one_hour_cache = client_system
                .as_deref()
                .is_some_and(|blocks| blocks.iter().any(has_one_hour_cache))
                || messages.iter().any(has_one_hour_cache);
            let system = if let Some(blocks) = client_system {
                Value::Array(blocks)
            } else if request.prompt.instructions.is_empty() {
                Value::String(String::new())
            } else if one_hour_cache || !mark_system {
                json!([{
                    "type": "text",
                    "text": request.prompt.instructions,
                }])
            } else {
                json!([{
                    "type": "text",
                    "text": request.prompt.instructions,
                    "cache_control": {"type": "ephemeral"}
                }])
            };
            let (max_tokens, max_tokens_fallback) =
                resolve_max_output_tokens(&request.model, config.max_output_tokens);
            if max_tokens_fallback {
                if let Some(recorder) = &recorder {
                    recorder.record_max_tokens_fallback();
                }
            }
            let mut body = json!({
                "model": request.model.model_id, "system": system, "messages": messages,
                "max_tokens": max_tokens, "stream": true
            });
            if !request.prompt.tools.is_empty() {
                body["tools"] = anthropic_tools(&request.prompt.tools, mark_tools);
            }
            if !request.model.stop_sequences.is_empty() {
                body["stop_sequences"] = json!(request.model.stop_sequences);
            }
            apply_model(&mut body, &request.model, max_tokens)?;
            apply_client_options(&mut body, &request.model.client);
            merge_extra_params(&mut body, &request.model.extra_params)?;
            let beta = request.model.client.anthropic_beta.clone();
            let mut static_headers = vec![("content-type", "application/json"), ("anthropic-version", "2023-06-01")];
            if let Some(beta) = beta.as_deref() {
                static_headers.push(("anthropic-beta", beta));
            }
            let request_headers = recorded_headers(&config, &static_headers);
            if let Some(recorder) = &recorder {
                recorder.request(request_headers.clone(), &body).await?;
            }
            let Some(response) = upstream::send_json(
                &UpstreamCall { label: "Anthropic", model: &request.model.model_id, url: &config.request_url },
                &outbound,
                upstream::JsonRequest { body: &mut body, effort: effort_fallback::EffortField::Anthropic, timeout: config.request_timeout },
                |client, body| client.post(&config.request_url)
                    .header("x-api-key", &config.api_key).header("anthropic-version", "2023-06-01")
                    .headers(beta_header(beta.as_deref()))
                    .headers(config.custom_headers.clone())
                    .json(body),
                &cancellation,
                recorder.as_ref(),
            ).await? else { return };
            yield ModelEvent::Start { model_call_id: call_id };
            let chunk_recorder = recorder.clone();
            let chunks = response.bytes_stream()
                .map(|chunk| chunk.map_err(Error::from))
                .then(move |chunk| {
                    let recorder = chunk_recorder.clone();
                    async move {
                        let chunk = chunk?;
                        if let Some(recorder) = recorder { recorder.response_chunk(&chunk).await?; }
                        Ok::<_, Error>(chunk)
                    }
                });
            let source = chunks.eventsource();
            futures_util::pin_mut!(source);
            let mut block_types = std::collections::BTreeMap::<usize, String>::new();
            let mut thinking_text = std::collections::HashMap::<usize, String>::new();
            let mut thinking_signatures = std::collections::HashMap::<usize, String>::new();
            let mut thinking_blocks = Vec::new();
            let mut finish = None;
            let mut saw_tool = false;
            let mut terminal = false;
            let mut final_usage = None::<Usage>;
            while let Some(event) = tokio::select! {
                _ = cancellation.cancelled() => { return; }
                event = source.next() => event,
            } {
                let event = event.map_err(|error| map_sse_error("Anthropic", error))?;
                let value: Value = serde_json::from_str(&event.data)?;
                if let Some(error) = provider_event_error("Anthropic", &value) {
                    Err(error)?;
                }
                let data_kind = value.get("type").and_then(Value::as_str);
                let kind = match event.event.as_str() {
                    "" | "message" => data_kind.unwrap_or(event.event.as_str()),
                    kind => kind,
                };
                match kind {
                    "message_start" => {
                        if let Some(context_management) = value
                            .pointer("/message/context_management")
                            .filter(|value| !value.is_null())
                        {
                            yield ModelEvent::ContextManagement(context_management.clone());
                        }
                        if let Some(usage) = value.pointer("/message/usage") {
                            merge_usage(final_usage.get_or_insert_default(), anthropic_usage(usage));
                        }
                    }
                    "content_block_start" => {
                        let index = required_u64(&value, "index")? as usize;
                        let block = value.get("content_block").unwrap_or(&Value::Null);
                        let kind = required_string(block, "type")?;
                        block_types.insert(index, kind.into());
                        match kind {
                            "text" => {
                                yield ModelEvent::TextStart;
                                // 部分网关把首段文本直接放进 content_block_start。
                                if let Some(initial) = block.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                                    yield ModelEvent::TextDelta(initial.into());
                                }
                            }
                            "thinking" => {
                                let initial = block.get("thinking").and_then(Value::as_str).unwrap_or_default();
                                thinking_text.insert(index, initial.to_string());
                                thinking_signatures.insert(index, block.get("signature").and_then(Value::as_str).unwrap_or_default().to_string());
                                yield ModelEvent::ThinkingStart;
                                if !initial.is_empty() {
                                    yield ModelEvent::ThinkingDelta(initial.into());
                                }
                            }
                            "redacted_thinking" => thinking_blocks.push(block.clone()),
                            "tool_use" => {
                                saw_tool = true;
                                yield ModelEvent::ToolCallStart {
                                    index,
                                    call_id: required_string(block, "id")?.into(),
                                    name: required_string(block, "name")?.into(),
                                };
                                // 有的兼容网关把完整 input 放在 start 里、不再发
                                // input_json_delta。只有非空 input 才交付，避免把 `{}` 当成
                                // 参数前缀再拼后续分片。
                                if let Some(input) = block.get("input").filter(|input| match input {
                                    Value::Object(map) => !map.is_empty(),
                                    Value::Array(items) => !items.is_empty(),
                                    _ => false,
                                }) {
                                    yield ModelEvent::ToolCallArgumentsDelta {
                                        index,
                                        delta: serde_json::to_string(input)?,
                                    };
                                }
                            }
                            _ => {}
                        }
                    }
                    "content_block_delta" => {
                        let index = required_u64(&value, "index")? as usize;
                        let delta = value.get("delta").unwrap_or(&Value::Null);
                        let delta_kind = required_string(delta, "type")?;
                        if let std::collections::btree_map::Entry::Vacant(entry) = block_types.entry(index) {
                            match delta_kind {
                                "text_delta" => {
                                    entry.insert("text".into());
                                    yield ModelEvent::TextStart;
                                }
                                "thinking_delta" | "signature_delta" => {
                                    entry.insert("thinking".into());
                                    thinking_text.insert(index, String::new());
                                    thinking_signatures.insert(index, String::new());
                                    yield ModelEvent::ThinkingStart;
                                }
                                _ => {}
                            }
                        }
                        match delta_kind {
                            "text_delta" => if let Some(text) = delta.get("text").and_then(Value::as_str) { yield ModelEvent::TextDelta(text.into()); },
                            "thinking_delta" => if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                                thinking_text.entry(index).or_default().push_str(text);
                                yield ModelEvent::ThinkingDelta(text.into());
                            },
                            "signature_delta" => if let Some(signature) = delta.get("signature").and_then(Value::as_str) {
                                thinking_signatures.entry(index).or_default().push_str(signature);
                            },
                            "input_json_delta" => if let Some(text) = delta.get("partial_json").and_then(Value::as_str) { yield ModelEvent::ToolCallArgumentsDelta { index, delta: text.into() }; },
                            _ => {}
                        }
                    }
                    "content_block_stop" => {
                        let index = required_u64(&value, "index")? as usize;
                        if let Some(kind) = block_types.remove(&index) {
                            for event in close_anthropic_block(index, &kind, &mut thinking_text, &mut thinking_signatures, &mut thinking_blocks) {
                                yield event;
                            }
                        }
                    }
                    "message_delta" => {
                        if let Some(context_management) = value
                            .get("context_management")
                            .filter(|value| !value.is_null())
                        {
                            yield ModelEvent::ContextManagement(context_management.clone());
                        }
                        if let Some(usage) = value.get("usage") {
                            merge_usage(final_usage.get_or_insert_default(), anthropic_usage(usage));
                        }
                        // `stop_sequence` 只在上游确实按停止序列收尾时出现；把它单独交付，
                        // 入站网关才能回 `stop_reason: "stop_sequence"` 与命中的那段文本，
                        // 而不是把所有正常结束都折成 `end_turn`。
                        if let Some(sequence) = value
                            .pointer("/delta/stop_sequence")
                            .and_then(Value::as_str)
                            .filter(|sequence| !sequence.is_empty())
                        {
                            yield ModelEvent::StopSequence(sequence.into());
                        }
                        finish = match value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                            Some(reason) => Some(match anthropic_stop(reason) {
                                AnthropicStop::ToolUse => FinishReason::ToolUse,
                                AnthropicStop::MaxTokens | AnthropicStop::ContextWindowExceeded => {
                                    FinishReason::Length
                                }
                                AnthropicStop::EndTurn
                                | AnthropicStop::StopSequence
                                | AnthropicStop::Pause
                                | AnthropicStop::Refusal => FinishReason::Stop,
                                AnthropicStop::Unknown => {
                                    if saw_tool {
                                        FinishReason::ToolUse
                                    } else {
                                        FinishReason::Stop
                                    }
                                }
                            }),
                            None => finish,
                        };
                    }
                    "message_stop" => {
                        for (index, kind) in std::mem::take(&mut block_types) {
                            for event in close_anthropic_block(index, &kind, &mut thinking_text, &mut thinking_signatures, &mut thinking_blocks) {
                                yield event;
                            }
                        }
                        terminal = true;
                        if !thinking_blocks.is_empty() {
                            yield ModelEvent::ProviderReplayState(
                                crate::model::ProviderReplayState {
                                    provider_kind: "anthropic".into(),
                                    value: json!({"blocks": std::mem::take(&mut thinking_blocks)}),
                                },
                            );
                        }
                        if let Some(usage) = final_usage {
                            yield ModelEvent::Usage(usage);
                        }
                        let finish = match finish {
                            Some(FinishReason::Length) => FinishReason::Length,
                            _ if saw_tool => FinishReason::ToolUse,
                            Some(finish) => finish,
                            None => FinishReason::Stop,
                        };
                        yield ModelEvent::Done(finish);
                    }
                    _ => {}
                }
            }
            if !terminal && finish.is_some() {
                for (index, kind) in std::mem::take(&mut block_types) {
                    for event in close_anthropic_block(index, &kind, &mut thinking_text, &mut thinking_signatures, &mut thinking_blocks) {
                        yield event;
                    }
                }
                if !thinking_blocks.is_empty() {
                    yield ModelEvent::ProviderReplayState(crate::model::ProviderReplayState {
                        provider_kind: "anthropic".into(),
                        value: json!({"blocks": std::mem::take(&mut thinking_blocks)}),
                    });
                }
                if let Some(usage) = final_usage { yield ModelEvent::Usage(usage); }
                terminal = true;
                let finish = match finish {
                    Some(FinishReason::Length) => FinishReason::Length,
                    _ if saw_tool => FinishReason::ToolUse,
                    Some(finish) => finish,
                    None => FinishReason::Stop,
                };
                yield ModelEvent::Done(finish);
            }
            if !terminal {
                Err(Error::Provider("Anthropic stream ended without message_stop".into()))?;
            }
        })
    }
}

fn close_anthropic_block(
    index: usize,
    kind: &str,
    thinking_text: &mut std::collections::HashMap<usize, String>,
    thinking_signatures: &mut std::collections::HashMap<usize, String>,
    thinking_blocks: &mut Vec<Value>,
) -> Vec<ModelEvent> {
    match kind {
        "text" => vec![ModelEvent::TextEnd],
        "thinking" => {
            let thinking = thinking_text.remove(&index).unwrap_or_default();
            let signature = thinking_signatures.remove(&index).unwrap_or_default();
            let mut events = Vec::new();
            if !signature.is_empty() {
                thinking_blocks.push(json!({
                    "type": "thinking",
                    "thinking": thinking,
                    "signature": signature,
                }));
                // 签名在 `ThinkingEnd` 之前交付：入站网关要把它写进同一个
                // `content_block_delta`（`signature_delta`），而块一关就不能再追加了。
                events.push(ModelEvent::ThinkingSignature(signature));
            }
            events.push(ModelEvent::ThinkingEnd);
            events
        }
        "tool_use" => vec![ModelEvent::ToolCallEnd { index }],
        _ => Vec::new(),
    }
}

/// 本轮请求的 `max_tokens`：调用方指定的优先（压缩/摘要这类调用会按需收紧），
/// 其次是模型配置，都没有才用兜底。返回 `(max_tokens, 是否使用了兜底)`。
fn resolve_max_output_tokens(
    model: &crate::model::ModelSpec,
    route_max: Option<u64>,
) -> (u64, bool) {
    match model.max_output_tokens.or(route_max) {
        Some(limit) => (limit, false),
        None => (
            crate::model::anthropic_fallback_max_output_tokens(
                &model.model_id,
                model.reasoning.is_enabled(),
            ),
            true,
        ),
    }
}

pub(crate) fn beta_header(beta: Option<&str>) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(value) = beta.and_then(|beta| reqwest::header::HeaderValue::from_str(beta).ok()) {
        headers.insert("anthropic-beta", value);
    }
    headers
}

/// 客户端 `system`、历史消息或工具是否自带缓存断点，以及我们还能补哪些断点。
///
/// 返回 `(mark_messages, mark_tools, mark_system)`。Anthropic 一次请求最多 4 个
/// 断点；预算按 system、tools、messages 的整份请求计算。客户端断点已经缓存了它
/// 前面的工具表；再给 tools 加默认 5 分钟断点会把短 TTL 排在客户端的 1 小时断点
/// 之前，因此在客户端自带断点时不再补 tools。1 小时断点也可能出现在历史消息的
/// document 块或工具定义上，同样不能在前面插 5 分钟断点。
fn cache_breakpoint_plan(
    client_system: Option<&[Value]>,
    messages: &[Value],
    tools: &[ToolDefinition],
    default_system: bool,
) -> (bool, bool, bool) {
    fn count_breaks(blocks: &[Value]) -> usize {
        blocks
            .iter()
            .filter(|block| {
                block
                    .get("cache_control")
                    .is_some_and(|value| !value.is_null())
            })
            .count()
    }

    let system_breakpoints = client_system.map(count_breaks).unwrap_or(0);
    let message_breakpoints = messages
        .iter()
        .filter_map(|message| message.get("content").and_then(Value::as_array))
        .map(|blocks| count_breaks(blocks))
        .sum::<usize>();
    let tool_breakpoints = tools
        .iter()
        .filter(|tool| tool.metadata.cache_control.is_some())
        .count();
    let existing = system_breakpoints + message_breakpoints + tool_breakpoints;
    let one_hour = client_system.is_some_and(|blocks| blocks.iter().any(has_one_hour_cache))
        || messages.iter().any(has_one_hour_cache)
        || tools.iter().any(|tool| {
            tool.metadata
                .cache_control
                .as_ref()
                .is_some_and(has_one_hour_cache)
        });
    // 默认 system 断点先占预算；客户端已有断点时不再补 tools。
    let mark_system = default_system && existing < 4 && !one_hour;
    let mark_tools = existing == 0 && !one_hour && !tools.is_empty();
    let mut remaining = 4_usize.saturating_sub(existing + usize::from(mark_system));
    if mark_tools {
        remaining = remaining.saturating_sub(1);
    }
    (remaining > 0, mark_tools, mark_system)
}

/// 客户端给的 `tool_choice` / `temperature`。
///
/// 强制工具调用（`any` / `tool`）与 thinking 互斥，`temperature` 也只能在不开 thinking 时
/// 发：上游对这两种组合都直接 400。强制调用优先：thinking 已开时关掉 thinking 与
/// `output_config.effort`，保留客户端的强制选择；这也与 Codex 桥接的取舍一致。
fn anthropic_tools(tools: &[ToolDefinition], mark_tools: bool) -> Value {
    let tool_count = tools.len();
    let has_client_cache_breakpoint = tools
        .iter()
        .any(|tool| tool.metadata.cache_control.is_some());
    json!(tools
        .iter()
        .enumerate()
        .map(|(index, tool)| {
            let mut value = json!({
                "name": tool.name, "description": tool.description, "input_schema": flatten_top_level_combinators(&tool.parameters)
            });
            if let Some(cache_control) = &tool.metadata.cache_control {
                value["cache_control"] = cache_control.clone();
            } else if mark_tools && index + 1 == tool_count && !has_client_cache_breakpoint {
                value["cache_control"] = json!({"type": "ephemeral"});
            }
            if tool.metadata.strict {
                value["strict"] = json!(true);
            }
            value
        })
        .collect::<Vec<_>>())
}

/// Anthropic（含 Bedrock）拒绝 `input_schema` 顶层的 `oneOf` / `anyOf` / `allOf`，
/// 而 MCP 工具常用它表达“参数二选一”或对象合并。把各分支的 `properties` 合并到顶层：
/// `allOf` 的必填项取并集，`oneOf` / `anyOf` 取交集；同名但类型不同的属性合并为
/// 属性级 `anyOf` 而非丢弃分支定义。局部 `#/$defs/...` 与 `#/definitions/...` 引用
/// 会先解引用（带环路保护），分支自身若仍是顶层组合器则递归拍平。
fn flatten_top_level_combinators(schema: &Value) -> Value {
    let root_defs = schema.as_object().and_then(|map| {
        map.get("$defs")
            .or_else(|| map.get("definitions"))
            .and_then(Value::as_object)
    });
    let mut visited = HashSet::new();
    let resolved = resolve_local_ref(schema, root_defs, &mut visited);
    flatten_combinators_with_defs(&resolved, root_defs, &mut visited)
}

fn resolve_local_ref(
    schema: &Value,
    root_defs: Option<&Map<String, Value>>,
    visited: &mut HashSet<String>,
) -> Value {
    let mut current = schema.clone();
    loop {
        let Some(reference) = current.get("$ref").and_then(Value::as_str) else {
            return current;
        };
        let Some(name) = reference
            .strip_prefix("#/$defs/")
            .or_else(|| reference.strip_prefix("#/definitions/"))
        else {
            return current;
        };
        if !visited.insert(reference.to_owned()) {
            return current;
        }
        let target = current
            .get("$defs")
            .or_else(|| current.get("definitions"))
            .and_then(Value::as_object)
            .and_then(|defs| defs.get(name))
            .or_else(|| root_defs.and_then(|defs| defs.get(name)));
        let Some(target) = target else {
            return current;
        };
        current = target.clone();
    }
}

fn flatten_combinators_with_defs(
    schema: &Value,
    root_defs: Option<&Map<String, Value>>,
    visited: &mut HashSet<String>,
) -> Value {
    let Value::Object(map) = schema else {
        return schema.clone();
    };
    let combinators = ["allOf", "anyOf", "oneOf"]
        .into_iter()
        .filter(|key| map.contains_key(*key))
        .collect::<Vec<_>>();
    if combinators.is_empty() {
        return schema.clone();
    }
    let local_defs = map
        .get("$defs")
        .or_else(|| map.get("definitions"))
        .and_then(Value::as_object)
        .or(root_defs);
    let mut flat = map.clone();
    flat.remove("$ref");
    let mut properties = match flat.remove("properties") {
        Some(Value::Object(properties)) => properties,
        _ => Map::new(),
    };
    let mut required = match flat.remove("required") {
        Some(Value::Array(required)) => required,
        _ => Vec::new(),
    };
    for key in combinators {
        let Some(Value::Array(branches)) = flat.remove(key) else {
            continue;
        };
        let mut shared = None::<Vec<Value>>;
        for raw_branch in &branches {
            let mut branch_visited = visited.clone();
            let resolved = resolve_local_ref(raw_branch, local_defs, &mut branch_visited);
            let branch = flatten_combinators_with_defs(&resolved, local_defs, &mut branch_visited);
            if let Some(Value::Object(branch_properties)) = branch.get("properties") {
                for (name, property) in branch_properties {
                    if let Some(existing) = properties.get_mut(name) {
                        if existing != property {
                            merge_property_schemas(existing, property);
                        }
                    } else {
                        properties.insert(name.clone(), property.clone());
                    }
                }
            }
            let branch_required = branch
                .get("required")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if key == "allOf" {
                required.extend(branch_required);
            } else {
                shared = Some(match shared {
                    None => branch_required,
                    Some(shared) => shared
                        .into_iter()
                        .filter(|name| branch_required.contains(name))
                        .collect(),
                });
            }
        }
        required.extend(shared.unwrap_or_default());
    }
    let mut unique = Vec::with_capacity(required.len());
    for name in required {
        if !unique.contains(&name) {
            unique.push(name);
        }
    }
    flat.insert("type".into(), json!("object"));
    flat.insert("properties".into(), Value::Object(properties));
    if !unique.is_empty() {
        flat.insert("required".into(), Value::Array(unique));
    }
    Value::Object(flat)
}

fn merge_property_schemas(existing: &mut Value, incoming: &Value) {
    let mut variants = match existing {
        Value::Object(map) if map.len() == 1 => match map.get("anyOf") {
            Some(Value::Array(items)) => items.clone(),
            _ => vec![existing.clone()],
        },
        _ => vec![existing.clone()],
    };
    let incoming_variants = match incoming {
        Value::Object(map) if map.len() == 1 => match map.get("anyOf") {
            Some(Value::Array(items)) => items.clone(),
            _ => vec![incoming.clone()],
        },
        _ => vec![incoming.clone()],
    };
    for variant in incoming_variants {
        if !variants.contains(&variant) {
            variants.push(variant);
        }
    }
    *existing = json!({"anyOf": variants});
}

fn apply_client_options(body: &mut Value, client: &crate::model::ClientRequestOptions) {
    // Anthropic 协议没有 response_format / responseSchema 的原生表达。显式降级为普通
    // 文本并告警，而不是静默丢弃客户端的结构化输出要求。
    if client.response_format.is_some() {
        tracing::warn!(
            "Anthropic protocol cannot express structured output (responseMimeType/responseSchema); degrading to free-form text"
        );
    }
    let mut thinking = body.get("thinking").is_some();
    if body.get("tools").is_some() {
        if let Some(choice) = &client.tool_choice {
            let choice = choice.clone();
            let forced = matches!(choice["type"].as_str(), Some("any" | "tool"));
            if forced && thinking {
                if let Some(object) = body.as_object_mut() {
                    object.remove("thinking");
                    object.remove("output_config");
                }
                thinking = false;
            }
            body["tool_choice"] = choice;
        }
    }
    if !thinking {
        if let Some(temperature) = client.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(top_p) = client.top_p {
            body["top_p"] = json!(top_p);
        }
        if let Some(top_k) = client.top_k {
            body["top_k"] = json!(top_k);
        }
    }
    if let Some(service_tier) = &client.service_tier {
        body["service_tier"] = json!(service_tier);
    }
    if let Some(context_management) = &client.context_management {
        body["context_management"] = context_management.clone();
    }
}

fn apply_model(body: &mut Value, model: &crate::model::ModelSpec, max_tokens: u64) -> Result<()> {
    let object = body
        .as_object_mut()
        .ok_or_else(|| Error::Provider("Anthropic request body is not an object".into()))?;
    if model.reasoning.is_enabled() {
        object.insert(
            "thinking".into(),
            thinking_config(&model.reasoning, max_tokens),
        );
    }
    // 决定不开 thinking 时,思考强度的 output_config 也得一起去掉:留着它等于
    // "说了不算",上游可以据此判定请求自相矛盾。用 `enabled + budget_tokens` 形态时同理:
    // `effort` 只属于 adaptive thinking,两种形态一起发就是两个互相冲突的强度。
    if model.reasoning.is_enabled() && model.reasoning.thinking_budget_tokens.is_none() {
        if let Some(effort) = &model.reasoning.effort {
            object.insert("output_config".into(), json!({"effort":effort}));
        }
    }
    Ok(())
}

/// 思考配置。界面上的"思考预算 Token"有值时发 `{"type":"enabled","budget_tokens":N}`——
/// 这是"按预算思考"的形态，也是 Cursor/Devin 路径上唯一会读这个字段的地方；留空才发
/// adaptive（上游按强度自适应）。预算必须小于 `max_tokens`，否则上游直接 400。
fn thinking_config(reasoning: &crate::model::ReasoningSpec, max_tokens: u64) -> Value {
    match thinking_budget(reasoning.thinking_budget_tokens, max_tokens) {
        Some(budget) => json!({
            "type": "enabled",
            "budget_tokens": budget,
        }),
        None => json!({"type":"adaptive", "display":"summarized"}),
    }
}

/// 末条 assistant 带 `tool_use` 且之后**尚未进入新的用户文本/媒体回合**，却缺少
/// `thinking` / `redacted_thinking` 块时，严格 Anthropic 上游不接受这一轮继续开 thinking：
/// 工具续轮必须回放上一条助手消息的签名 thinking。若末条 assistant 之后已出现新的用户
/// 文本/图片/文档消息（与 tool_result 合并在同一 user 消息里也算），说明已进入全新回合，
/// 不再受上一轮无签名工具续轮约束。
pub(crate) fn trailing_turn_supports_thinking(messages: &[Value]) -> bool {
    let Some(assistant_index) = messages
        .iter()
        .rposition(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
    else {
        return true;
    };
    let started_new_user_turn = messages[assistant_index + 1..].iter().any(|message| {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            return false;
        }
        match message.get("content") {
            Some(Value::String(text)) => !text.is_empty(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) != Some("tool_result")),
            _ => false,
        }
    });
    if started_new_user_turn {
        return true;
    }
    let Some(blocks) = messages[assistant_index]
        .get("content")
        .and_then(Value::as_array)
    else {
        return true;
    };
    if !blocks
        .iter()
        .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
    {
        return true;
    }
    blocks.iter().any(|block| {
        matches!(
            block.get("type").and_then(Value::as_str),
            Some("thinking" | "redacted_thinking")
        )
    })
}

pub(crate) fn merge_usage(total: &mut Usage, update: Usage) {
    merge_usage_field(&mut total.input_tokens, update.input_tokens);
    merge_usage_field(&mut total.context_input_tokens, update.context_input_tokens);
    merge_usage_field(&mut total.output_tokens, update.output_tokens);
    merge_usage_field(&mut total.total_tokens, update.total_tokens);
    merge_usage_field(&mut total.cache_read_tokens, update.cache_read_tokens);
    merge_usage_field(&mut total.cache_write_tokens, update.cache_write_tokens);
    merge_usage_field(&mut total.reasoning_tokens, update.reasoning_tokens);
    if let Some(request_tokens) = total
        .context_input_tokens
        .zip(total.output_tokens)
        .and_then(|(input, output)| input.checked_add(output))
    {
        total.total_tokens = Some(request_tokens);
    }
}

fn merge_usage_field(total: &mut Option<u64>, update: Option<u64>) {
    if let Some(update) = update {
        *total = Some(total.map_or(update, |current| current.max(update)));
    }
}

fn anthropic_messages(messages: &[ProjectedMessage]) -> Result<Vec<Value>> {
    let mut output = Vec::new();
    for message in messages {
        match &message.content {
            ProjectedContent::Parts(parts) => {
                let content = anthropic_parts(&message.role, parts)?;
                if !content.is_empty() {
                    push_anthropic(&mut output, role_name(&message.role), content);
                }
            }
            ProjectedContent::ToolResult(result) => {
                let content = if result.provider_parts.is_empty() {
                    Value::String(result.content.clone())
                } else {
                    Value::Array(anthropic_parts(&Role::User, &result.provider_parts)?)
                };
                let mut block = json!({
                    "type": "tool_result",
                    "tool_use_id": result.call_id,
                    "content": content,
                });
                // 失败的工具调用要标出来:不标的话模型把它当普通结果继续推理,
                // 于是"命令没跑成"被理解成"命令成功了但没输出"。
                if result.is_error {
                    block["is_error"] = json!(true);
                }
                push_anthropic(&mut output, "user", vec![block]);
            }
            ProjectedContent::Assistant {
                text,
                replay_state,
                calls,
                ..
            } => {
                let mut content = Vec::new();
                if let Some(blocks) = replay_state
                    .as_ref()
                    .filter(|state| state.provider_kind == "anthropic")
                    .and_then(|state| state.value.get("blocks"))
                    .and_then(Value::as_array)
                {
                    content.extend(blocks.iter().cloned());
                }
                if !text.is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
                content.extend(calls.iter().map(|call| {
                    json!({
                        "type": "tool_use",
                        "id": call.call_id,
                        "name": call.name,
                        "input": call.arguments,
                    })
                }));
                if !content.is_empty() {
                    push_anthropic(&mut output, "assistant", content);
                }
            }
        }
    }
    Ok(output)
}

fn anthropic_parts(role: &Role, parts: &[ContentPart]) -> Result<Vec<Value>> {
    parts
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } if text.is_empty() => None,
            ContentPart::Text { text } => Some(Ok(json!({"type":"text", "text":text}))),
            ContentPart::Image { mime_type, data } if *role == Role::User => Some(Ok(json!({
                "type":"image",
                "source":{
                    "type":"base64",
                    "media_type":mime_type,
                    "data":STANDARD.encode(data),
                },
            }))),
            ContentPart::Image { .. } => Some(Err(Error::Protocol(
                "Anthropic only accepts images in user messages".into(),
            ))),
            ContentPart::Document {
                mime_type,
                data,
                title,
                cache_control,
            } if *role == Role::User => {
                let mut block = json!({
                    "type": "document",
                    "source": {
                        "type": "base64",
                        "media_type": mime_type,
                        "data": STANDARD.encode(data),
                    },
                });
                if let Some(title) = title {
                    block["title"] = json!(title);
                }
                if let Some(cache_control) = cache_control {
                    block["cache_control"] = cache_control.clone();
                }
                Some(Ok(block))
            }
            ContentPart::Document { .. } => Some(Err(Error::Protocol(
                "Anthropic only accepts documents in user messages".into(),
            ))),
        })
        .collect()
}

fn push_anthropic(output: &mut Vec<Value>, role: &str, mut content: Vec<Value>) {
    if let Some(last) = output
        .last_mut()
        .filter(|last| last.get("role").and_then(Value::as_str) == Some(role))
    {
        if let Some(existing) = last.get_mut("content").and_then(Value::as_array_mut) {
            existing.append(&mut content);
            return;
        }
    }
    output.push(json!({"role":role, "content":content}));
}

fn role_name(role: &Role) -> &'static str {
    match role {
        Role::System => "user",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "user",
    }
}

fn required_string<'a>(value: &'a Value, name: &str) -> Result<&'a str> {
    value
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Provider(format!("Anthropic event is missing {name}")))
}

fn required_u64(value: &Value, name: &str) -> Result<u64> {
    value
        .get(name)
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
        })
        .ok_or_else(|| Error::Provider(format!("Anthropic event is missing {name}")))
}

pub(crate) fn anthropic_usage(value: &Value) -> Usage {
    let input_tokens = value.get("input_tokens").and_then(Value::as_u64);
    let cache_read_tokens = value.get("cache_read_input_tokens").and_then(Value::as_u64);
    let cache_write_tokens = value
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64);
    let context_input_tokens = input_tokens.map(|input| {
        input
            .saturating_add(cache_read_tokens.unwrap_or_default())
            .saturating_add(cache_write_tokens.unwrap_or_default())
    });
    Usage {
        input_tokens,
        context_input_tokens,
        output_tokens: value.get("output_tokens").and_then(Value::as_u64),
        total_tokens: value.get("total_tokens").and_then(Value::as_u64),
        cache_read_tokens,
        cache_write_tokens,
        reasoning_tokens: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_sampling_and_context_fields_are_forwarded_to_anthropic() {
        let client = crate::model::ClientRequestOptions {
            top_p: Some(0.9),
            top_k: Some(40),
            service_tier: Some("standard".into()),
            context_management: Some(json!({"edits": [{"type": "clear_tool_uses"}]})),
            ..Default::default()
        };
        let mut body = json!({"messages": []});
        apply_client_options(&mut body, &client);
        assert_eq!(body["top_p"], 0.9);
        assert_eq!(body["top_k"], 40);
        assert_eq!(body["service_tier"], "standard");
        assert_eq!(
            body["context_management"]["edits"][0]["type"],
            "clear_tool_uses"
        );

        let mut thinking = json!({"messages": [], "thinking": {"type": "adaptive"}});
        apply_client_options(&mut thinking, &client);
        assert!(
            thinking.get("top_p").is_none(),
            "thinking 开启时不能发送 top_p"
        );
        assert!(
            thinking.get("top_k").is_none(),
            "thinking 开启时不能发送 top_k"
        );
    }

    #[test]
    fn anthropic_tools_preserve_client_cache_control_and_strict() {
        let tools = vec![ToolDefinition {
            name: "Bash".into(),
            description: "run".into(),
            parameters: json!({"type": "object"}),
            metadata: crate::model::ToolMetadata {
                cache_control: Some(json!({"type": "ephemeral", "ttl": "1h"})),
                strict: true,
                ..Default::default()
            },
        }];
        let body = anthropic_tools(&tools, true);
        assert_eq!(body[0]["cache_control"]["ttl"], "1h");
        assert_eq!(body[0]["strict"], true);
    }

    #[test]
    fn forced_tool_choice_disables_thinking_instead_of_degrading() {
        let client = crate::model::ClientRequestOptions {
            tool_choice: Some(json!({"type": "any", "disable_parallel_tool_use": true})),
            temperature: Some(0.3),
            ..Default::default()
        };
        let mut thinking = json!({
            "tools": [],
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "xhigh"},
        });
        apply_client_options(&mut thinking, &client);
        assert_eq!(
            thinking["tool_choice"],
            json!({"type": "any", "disable_parallel_tool_use": true}),
            "强制工具调用必须原样保留"
        );
        assert!(thinking.get("thinking").is_none(), "thinking 必须让位");
        assert!(
            thinking.get("output_config").is_none(),
            "effort 也要一起去掉"
        );
        assert_eq!(thinking["temperature"], 0.3, "关掉 thinking 后温度可以发送");

        let mut plain = json!({"tools": []});
        apply_client_options(&mut plain, &client);
        assert_eq!(plain["tool_choice"]["type"], "any");
        assert_eq!(plain["temperature"], 0.3);
    }

    #[test]
    fn structured_output_is_explicitly_degraded_on_anthropic() {
        let client = crate::model::ClientRequestOptions {
            response_format: Some(json!({
                "type": "json_schema",
                "name": "antigravity_response",
                "schema": { "type": "object" }
            })),
            ..Default::default()
        };
        let mut body = json!({"messages": []});
        apply_client_options(&mut body, &client);
        // Anthropic 没有对应字段：不伪造 response_format / text.format，只按普通文本走。
        assert!(body.get("response_format").is_none());
        assert!(body.get("text").is_none());
        assert!(body.get("output_config").is_none());
    }

    #[test]
    fn client_system_cache_blocks_do_not_add_a_shorter_tool_breakpoint() {
        let one_hour = vec![json!({
            "type": "text",
            "text": "stable",
            "cache_control": {"type": "ephemeral", "ttl": "1h"},
        })];
        assert_eq!(
            cache_breakpoint_plan(Some(&one_hour), &[], &[], false),
            (true, false, false),
            "system 的 1 小时断点已覆盖工具前缀，不能再加 5 分钟工具断点"
        );

        let cache_control_only = vec![json!({
            "type": "text",
            "text": "stable",
            "cache_control": {"type": "ephemeral"},
        })];
        assert_eq!(
            cache_breakpoint_plan(Some(&cache_control_only), &[], &[], false),
            (true, false, false)
        );

        let plain = vec![json!({"type": "text", "text": "stable"})];
        let one_tool = vec![ToolDefinition {
            name: "read".into(),
            description: String::new(),
            parameters: json!({"type": "object"}),
            metadata: crate::model::ToolMetadata::default(),
        }];
        assert_eq!(
            cache_breakpoint_plan(Some(&plain), &[], &one_tool, false),
            (true, true, false),
            "客户端没放断点时仍按原逻辑补 tools 和末条消息"
        );

        let one_hour_message = vec![json!({
            "role": "user",
            "content": [{
                "type": "document",
                "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0="},
                "cache_control": {"type": "ephemeral", "ttl": "1h"},
            }],
        })];
        assert_eq!(
            cache_breakpoint_plan(None, &one_hour_message, &[], false),
            (true, false, false),
            "历史消息里的 1 小时文档断点也不能被前面的 5 分钟工具断点抢先生效"
        );
        assert_eq!(
            cache_breakpoint_plan(None, &[], &[], false),
            (true, false, false)
        );

        let tools = (0..4)
            .map(|index| ToolDefinition {
                name: format!("tool-{index}"),
                description: String::new(),
                parameters: json!({"type": "object"}),
                metadata: crate::model::ToolMetadata {
                    cache_control: Some(json!({"type": "ephemeral"})),
                    ..Default::default()
                },
            })
            .collect::<Vec<_>>();
        assert_eq!(
            cache_breakpoint_plan(None, &[], &tools, true),
            (false, false, false),
            "四个工具断点已经占满预算，不能再加 system 或消息断点"
        );

        let three = &tools[..3];
        assert_eq!(
            cache_breakpoint_plan(None, &[], three, true),
            (false, false, true),
            "三个工具断点后只能再加一个 system 断点"
        );
    }

    #[test]
    fn top_level_any_of_is_flattened_into_one_object_schema() {
        let schema = json!({
            "type": "object",
            "anyOf": [
                {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {"rootPath": {"type": "string"}},
                    "required": ["rootPath"]
                },
                {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {"rootPaths": {"type": "array", "items": {"type": "string"}}},
                    "required": ["rootPaths"]
                }
            ]
        });
        let flat = flatten_top_level_combinators(&schema);
        assert!(flat.get("anyOf").is_none());
        assert_eq!(flat["type"], "object");
        assert_eq!(flat["properties"]["rootPath"]["type"], "string");
        assert_eq!(flat["properties"]["rootPaths"]["type"], "array");
        assert!(flat.get("required").is_none(), "二选一的分支不能都变成必填");

        let all_of = json!({
            "allOf": [
                {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
                {"type": "object", "properties": {"b": {"type": "string"}}, "required": ["b"]}
            ]
        });
        let flat_all = flatten_top_level_combinators(&all_of);
        assert!(flat_all.get("allOf").is_none());
        assert_eq!(flat_all["type"], "object");
        assert_eq!(flat_all["required"], json!(["a", "b"]));

        let one_of = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"shared": {"type": "string"}, "x": {"type": "string"}},
                    "required": ["shared", "x"]
                },
                {
                    "type": "object",
                    "properties": {"shared": {"type": "string"}, "y": {"type": "number"}},
                    "required": ["shared", "y"]
                }
            ]
        });
        let flat_one = flatten_top_level_combinators(&one_of);
        assert_eq!(flat_one["required"], json!(["shared"]));
        assert_eq!(flat_one["properties"]["y"]["type"], "number");
    }

    #[test]
    fn duplicate_property_with_different_type_merges_into_property_any_of() {
        let schema = json!({
            "anyOf": [
                {"type": "object", "properties": {"target": {"type": "string"}}},
                {"type": "object", "properties": {"target": {"type": "array", "items": {"type": "string"}}}}
            ]
        });
        let flat = flatten_top_level_combinators(&schema);
        assert_eq!(
            flat["properties"]["target"],
            json!({
                "anyOf": [
                    {"type": "string"},
                    {"type": "array", "items": {"type": "string"}}
                ]
            })
        );
    }

    #[test]
    fn nested_combinators_and_local_refs_are_flattened_without_breaking_plain_schemas() {
        let schema = json!({
            "$defs": {
                "PathOnly": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }
            },
            "allOf": [
                {"$ref": "#/$defs/PathOnly"},
                {
                    "anyOf": [
                        {"type": "object", "properties": {"single": {"type": "boolean"}}, "required": ["single"]},
                        {"type": "object", "properties": {"list": {"type": "array"}}, "required": ["list"]}
                    ]
                }
            ]
        });
        let flat = flatten_top_level_combinators(&schema);
        assert!(flat.get("allOf").is_none());
        assert!(flat.get("anyOf").is_none());
        assert_eq!(flat["required"], json!(["path"]));
        assert_eq!(flat["properties"]["path"]["type"], "string");
        assert_eq!(flat["properties"]["single"]["type"], "boolean");
        assert_eq!(flat["properties"]["list"]["type"], "array");

        let plain = json!({
            "type": "object",
            "properties": {"nested": {"anyOf": [{"type": "string"}, {"type": "null"}]}},
            "required": ["nested"]
        });
        assert_eq!(flatten_top_level_combinators(&plain), plain);

        let tools = vec![ToolDefinition {
            name: "move_agent_to_root".into(),
            description: "move".into(),
            parameters: json!({
                "type": "object",
                "anyOf": [
                    {"type": "object", "properties": {"rootPath": {"type": "string"}}, "required": ["rootPath"]},
                    {"type": "object", "properties": {"rootPaths": {"type": "array"}}, "required": ["rootPaths"]}
                ]
            }),
            metadata: crate::model::ToolMetadata {
                cache_control: Some(json!({"type": "ephemeral"})),
                strict: true,
                ..Default::default()
            },
        }];
        let rendered = anthropic_tools(&tools, false);
        assert!(rendered[0]["input_schema"].get("anyOf").is_none());
        assert_eq!(rendered[0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(rendered[0]["strict"], json!(true));
    }

    #[test]
    fn sibling_branches_may_share_a_local_ref_and_cyclic_refs_terminate() {
        let shared_ref = json!({
            "$defs": {
                "Shared": {
                    "type": "object",
                    "properties": {"common": {"type": "string"}},
                    "required": ["common"]
                }
            },
            "anyOf": [
                {"$ref": "#/$defs/Shared"},
                {"$ref": "#/$defs/Shared"}
            ]
        });
        let flat_shared = flatten_top_level_combinators(&shared_ref);
        assert!(flat_shared.get("anyOf").is_none());
        assert_eq!(flat_shared["properties"]["common"]["type"], "string");
        assert_eq!(flat_shared["required"], json!(["common"]));

        let cyclic = json!({
            "$defs": {
                "Loop": {"$ref": "#/$defs/Loop"},
                "Wrap": {
                    "anyOf": [
                        {"$ref": "#/$defs/Loop"},
                        {"type": "object", "properties": {"ok": {"type": "boolean"}}}
                    ]
                }
            },
            "$ref": "#/$defs/Wrap"
        });
        let flat_cyclic = flatten_top_level_combinators(&cyclic);
        assert!(flat_cyclic.get("anyOf").is_none());
        assert_eq!(flat_cyclic["properties"]["ok"]["type"], "boolean");
    }

    #[test]
    fn a_pdf_document_stays_a_document_on_the_anthropic_wire() {
        let parts = vec![ContentPart::Document {
            mime_type: "application/pdf".into(),
            data: b"%PDF-1.7\n".to_vec(),
            title: Some("paper".into()),
            cache_control: Some(json!({"type": "ephemeral", "ttl": "1h"})),
        }];
        let blocks = anthropic_parts(&Role::User, &parts).unwrap();
        assert_eq!(blocks[0]["type"], "document");
        assert_eq!(blocks[0]["source"]["media_type"], "application/pdf");
        assert_eq!(blocks[0]["source"]["data"], "JVBERi0xLjcK");
        assert_eq!(blocks[0]["title"], "paper");
        assert_eq!(blocks[0]["cache_control"]["ttl"], "1h");
        assert!(
            anthropic_parts(&Role::Assistant, &parts).is_err(),
            "Anthropic 只接受 user 消息里的 document"
        );
    }
    use crate::model::{ModelSpec, ReasoningSpec, ToolResultContent};
    use crate::provider::testing;

    /// 测试用的输出上限，够大，不会参与思考预算的夹取。
    const MAX_TOKENS: u64 = 64_000;

    /// 普通 Anthropic 请求照旧发 thinking：强度来自模型配置的"思考强度"，
    /// `configure` 兜底后就是这个形状。P2-1 让"关闭"可表达之后，这条不能被顺手关掉。
    #[test]
    fn a_request_that_did_not_ask_for_reasoning_still_sends_thinking() {
        let mut model = ModelSpec::new("claude-sonnet-4");
        model.reasoning.enabled = Some(true);
        model.reasoning.effort = Some("xhigh".into());

        let mut body = serde_json::json!({"messages": [
            {"role": "user", "content": [{"type": "text", "text": "你好"}]},
        ]});
        apply_model(&mut body, &model, MAX_TOKENS).unwrap();

        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "xhigh");
    }

    /// 界面上的"思考预算 Token"有值时发 `enabled + budget_tokens`：Cursor/Devin 路径
    /// 以前完全不读这个字段，用户设了等于没设。
    #[test]
    fn a_thinking_budget_switches_to_the_enabled_form_and_is_capped_by_max_tokens() {
        let mut model = ModelSpec::new("claude-sonnet-4");
        model.reasoning.enabled = Some(true);
        model.reasoning.effort = Some("xhigh".into());
        model.reasoning.thinking_budget_tokens = Some(8_192);

        let mut body = serde_json::json!({"messages": [
            {"role": "user", "content": [{"type": "text", "text": "你好"}]},
        ]});
        apply_model(&mut body, &model, 4_096).unwrap();

        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(
            body["thinking"]["budget_tokens"], 4_095,
            "预算必须小于 max_tokens，否则上游 400"
        );
        assert!(
            body.get("output_config").is_none(),
            "effort 只属于 adaptive 形态，两种形态不能一起发"
        );

        let mut body = serde_json::json!({"messages": []});
        apply_model(&mut body, &model, MAX_TOKENS).unwrap();
        assert_eq!(body["thinking"]["budget_tokens"], 8_192);
    }

    /// Anthropic 要求预算不小于 1024。
    #[test]
    fn a_budget_below_the_api_minimum_is_raised_to_it() {
        let mut model = ModelSpec::new("claude-sonnet-4");
        model.reasoning.enabled = Some(true);
        model.reasoning.thinking_budget_tokens = Some(100);

        let mut body = serde_json::json!({"messages": []});
        apply_model(&mut body, &model, MAX_TOKENS).unwrap();

        assert_eq!(body["thinking"]["budget_tokens"], 1_024);
    }

    /// `max_tokens` 小到装不下合法预算时不要发 enabled：`budget_tokens >= 1024`
    /// 与 `< max_tokens` 无法同时满足，发出去必然 400。退回 adaptive。
    #[test]
    fn a_max_tokens_below_the_budget_floor_falls_back_to_adaptive() {
        let mut model = ModelSpec::new("claude-sonnet-4");
        model.reasoning.enabled = Some(true);
        model.reasoning.thinking_budget_tokens = Some(2_048);

        let mut body = serde_json::json!({"messages": []});
        apply_model(&mut body, &model, 1_024).unwrap();

        assert_eq!(body["thinking"]["type"], "adaptive");
        assert!(body["thinking"].get("budget_tokens").is_none());
    }

    /// 显式关思考的请求（摘要/压缩）既不发 thinking，也不发预算或强度。
    #[test]
    fn an_explicitly_disabled_request_sends_no_thinking_at_all() {
        let mut model = ModelSpec::new("claude-sonnet-4");
        model.reasoning.enabled = Some(false);
        model.reasoning.effort = Some("xhigh".into());
        model.reasoning.thinking_budget_tokens = Some(8_192);

        let mut body = serde_json::json!({"messages": []});
        apply_model(&mut body, &model, MAX_TOKENS).unwrap();

        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
    }

    /// 留空"最大输出 Token"时用的兜底必须被在役模型接受：以前是 65000，输出上限更低的
    /// 模型每个请求都被 400 拒（不可重试，提示只说 max_tokens 超限）。
    #[test]
    fn the_fallback_max_tokens_fits_every_model_and_never_overrides_a_configured_limit() {
        let mut model = ModelSpec::new("my-gateway/claude-alias");
        assert_eq!(
            resolve_max_output_tokens(&model, None),
            (8_192, true),
            "未知别名不思考时用 8192 兜底"
        );
        model.reasoning.enabled = Some(true);
        assert_eq!(
            resolve_max_output_tokens(&model, None),
            (16_384, true),
            "未知别名开启思考时给 32k 级预算留出空间"
        );
        let legacy = ModelSpec::new("claude-3-haiku-20240307");
        assert_eq!(
            resolve_max_output_tokens(&legacy, None),
            (4_096, true),
            "老模型仍取最小公共上限 4096"
        );
        let mut model = ModelSpec::new("claude-sonnet-4");
        assert_eq!(
            resolve_max_output_tokens(&model, Some(32_000)),
            (32_000, false),
            "模型配置里写了真实上限就用它，不被兜底压低"
        );
        model.max_output_tokens = Some(8_192);
        assert_eq!(
            resolve_max_output_tokens(&model, Some(1_024)),
            (8_192, false),
            "调用方指定的预算优先于模型配置"
        );
    }

    /// 已知上限的模型不能被兜底压到 4096：桌面端留空"最大输出 Token"时，模型配置会给出该
    /// 模型自己的上限（见 `model::configuration` 的模型表用例），这里钉住 provider 侧真的
    /// 用了它——否则 64k 级模型的回答会被静默截断，而且思考预算会被 4096 夹成 4095。
    #[test]
    fn a_known_model_keeps_its_real_limit_instead_of_the_fallback() {
        let mut model = ModelSpec::new("claude-sonnet-4");
        model.reasoning.enabled = Some(true);
        model.reasoning.thinking_budget_tokens = Some(32_000);

        let route_max = crate::model::known_anthropic_max_output_tokens(&model.model_id);
        assert_eq!(route_max, Some(64_000), "claude-sonnet-4 的真实上限");
        let (max_tokens, max_tokens_fallback) = resolve_max_output_tokens(&model, route_max);
        assert_eq!(max_tokens, 64_000, "模型配置里已知的上限不被 4096 兜底压低");
        assert!(!max_tokens_fallback);

        let mut body = serde_json::json!({"messages": []});
        apply_model(&mut body, &model, max_tokens).unwrap();
        assert_eq!(
            body["thinking"]["budget_tokens"], 32_000,
            "思考预算按真实上限夹取，而不是被 4096 夹成 4095"
        );
    }

    /// 表里没有的模型（自建网关、别名）仍要能出请求：`max_tokens` 落在所有在役模型都接受
    /// 的兜底值上，思考预算严格小于它。上游对 `budget_tokens >= max_tokens` 直接 400，
    /// 而 4xx 不可重试，这条历史会一直留在会话里。
    #[test]
    fn an_unknown_model_still_produces_a_request_the_api_accepts() {
        let mut model = ModelSpec::new("my-gateway/claude-alias");
        model.reasoning.enabled = Some(true);
        model.reasoning.thinking_budget_tokens = Some(32_000);

        assert_eq!(
            crate::model::known_anthropic_max_output_tokens(&model.model_id),
            None,
            "未知模型不猜上限"
        );
        let (max_tokens, fallback) = resolve_max_output_tokens(&model, None);
        assert_eq!(max_tokens, 16_384);
        assert!(fallback);
        assert!(max_tokens > 0);

        let mut body = serde_json::json!({"messages": []});
        apply_model(&mut body, &model, max_tokens).unwrap();
        assert_eq!(body["thinking"]["budget_tokens"], 16_383);
        assert!(
            body["thinking"]["budget_tokens"].as_u64().unwrap() < max_tokens,
            "预算必须严格小于 max_tokens"
        );
    }

    /// 结束条件一：上游发了 message_stop，正常收尾。
    #[tokio::test]
    async fn a_message_stop_ends_the_stream_with_done() {
        let url = testing::sse_upstream(
            "/v1/messages",
            vec![
                json!({"type":"message_start","message":{"usage":{"input_tokens":3}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"你好"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
                json!({"type":"message_stop"}),
            ],
        )
        .await;
        let provider = AnthropicProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::Anthropic, url),
        );

        let events = testing::drain(provider.stream(
            testing::invocation("claude-sonnet-4"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .unwrap_or_else(|error| panic!("带 message_stop 的流必须正常收尾: {error}"));

        assert_eq!(testing::text_of(&events), "你好");
        assert_eq!(testing::finish_of(&events), Some(FinishReason::Stop));
    }

    /// 上游 `message_delta.context_management` 必须作为事件交给入站 Anthropic
    /// 网关，不能当成未知字段丢掉。
    #[tokio::test]
    async fn context_management_from_message_delta_is_forwarded() {
        let context = json!({
            "applied_edits": [{
                "type": "clear_tool_uses_20250919",
                "cleared_input_tokens": 12,
                "cleared_tool_uses": 1
            }]
        });
        let url = testing::sse_upstream(
            "/v1/messages",
            vec![
                json!({"type":"message_start","message":{"usage":{"input_tokens":3}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"完成"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"context_management":context,"usage":{"output_tokens":2}}),
                json!({"type":"message_stop"}),
            ],
        )
        .await;
        let provider = AnthropicProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::Anthropic, url),
        );

        let events = testing::drain(provider.stream(
            testing::invocation("claude-sonnet-4"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .unwrap();

        assert!(
            events.iter().any(
                |event| matches!(event, ModelEvent::ContextManagement(value) if value == &context)
            ),
            "context_management 应作为独立事件转发"
        );
    }

    /// 结束条件二：上游发了 stop_reason 却没发 message_stop 就断开——内容与收尾都要交付，
    /// 不能把用户已经看到的回答丢掉。
    #[tokio::test]
    async fn a_truncated_stream_with_a_stop_reason_still_finishes() {
        let url = testing::sse_upstream(
            "/v1/messages",
            vec![
                json!({"type":"message_start","message":{"usage":{"input_tokens":3}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"半句"}}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            ],
        )
        .await;
        let provider = AnthropicProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::Anthropic, url),
        );

        let events = testing::drain(provider.stream(
            testing::invocation("claude-sonnet-4"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .unwrap_or_else(|error| panic!("有 stop_reason 时缺终止符也要收尾: {error}"));

        assert_eq!(testing::text_of(&events), "半句");
        assert_eq!(testing::finish_of(&events), Some(FinishReason::Stop));
    }

    /// 有些 Anthropic 兼容网关把块索引编码成十进制字符串。工具块的开始、参数增量
    /// 与结束都必须接受这种形状，否则工具调用参数会静默缺失。
    #[tokio::test]
    async fn string_block_indices_keep_anthropic_tool_arguments_intact() {
        let url = testing::sse_upstream(
            "/v1/messages",
            vec![
                json!({"type":"message_start","message":{"usage":{"input_tokens":3}}}),
                json!({"type":"content_block_start","index":"0","content_block":{"type":"tool_use","id":"call-1","name":"read_file","input":{}}}),
                json!({"type":"content_block_delta","index":"0","delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
                json!({"type":"content_block_delta","index":"0","delta":{"type":"input_json_delta","partial_json":"\"README.md\"}"}}),
                json!({"type":"content_block_stop","index":"0"}),
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}),
                json!({"type":"message_stop"}),
            ],
        )
        .await;
        let provider = AnthropicProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::Anthropic, url),
        );

        let events = testing::drain(provider.stream(
            testing::invocation("claude-sonnet-4"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .unwrap_or_else(|error| panic!("字符串块索引必须按工具调用解析: {error}"));

        assert!(
            events.iter().any(|event| matches!(
                event,
                ModelEvent::ToolCallStart { index: 0, call_id, name }
                    if call_id.as_str() == "call-1" && name.as_str() == "read_file"
            )),
            "工具调用开始事件缺失: {events:?}"
        );
        let arguments = events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::ToolCallArgumentsDelta { index: 0, delta } => Some(delta.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(arguments, r#"{"path":"README.md"}"#);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ModelEvent::ToolCallEnd { index: 0 })),
            "工具调用结束事件缺失: {events:?}"
        );
        assert_eq!(testing::finish_of(&events), Some(FinishReason::ToolUse));
    }

    /// 上游按停止序列收尾时，命中的那段文本要单独交付：入站网关只有拿到它才能回
    /// `stop_reason: "stop_sequence"` 与 `stop_sequence`，而不是一律 `end_turn`。
    #[tokio::test]
    async fn a_stop_sequence_is_delivered_as_its_own_event() {
        let url = testing::sse_upstream(
            "/v1/messages",
            vec![
                json!({"type":"message_start","message":{"usage":{"input_tokens":3}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello "}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"stop_sequence","stop_sequence":"STOP"},"usage":{"output_tokens":2}}),
                json!({"type":"message_stop"}),
            ],
        )
        .await;
        let provider = AnthropicProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::Anthropic, url),
        );

        let events = testing::drain(provider.stream(
            testing::invocation("claude-sonnet-4"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .unwrap();

        assert_eq!(testing::text_of(&events), "hello ");
        assert_eq!(testing::finish_of(&events), Some(FinishReason::Stop));
        assert!(
            events.iter().any(
                |event| matches!(event, ModelEvent::StopSequence(sequence) if sequence == "STOP")
            ),
            "命中的停止序列必须出现在事件流里: {events:?}"
        );
    }

    /// 结束条件三：既没有 stop_reason 也没有 message_stop 就断开——必须报错，不能当作
    /// "回答完了"静默成功。
    #[tokio::test]
    async fn a_stream_that_ends_without_any_terminator_is_an_error() {
        let url = testing::sse_upstream(
            "/v1/messages",
            vec![
                json!({"type":"message_start","message":{"usage":{"input_tokens":3}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"断"}}),
            ],
        )
        .await;
        let provider = AnthropicProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::Anthropic, url),
        );

        let error = testing::drain(provider.stream(
            testing::invocation("claude-sonnet-4"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .expect_err("没有终止符的流必须报错");

        assert!(
            error.to_string().contains("without message_stop"),
            "{error}"
        );
    }

    /// 失败的工具结果必须带 is_error,否则模型把失败当成功继续推理。
    #[test]
    fn failed_tool_results_are_marked_as_errors() {
        let message = |is_error: bool| ProjectedMessage {
            message_id: "m1".into(),
            role: Role::Tool,
            content: ProjectedContent::ToolResult(ToolResultContent {
                call_id: "call-1".into(),
                name: "shell".into(),
                content: "exit code 1: no such file".into(),
                is_error,
                image: None,
                provider_parts: Vec::new(),
            }),
        };

        let failed = anthropic_messages(&[message(true)]).unwrap();
        assert_eq!(failed[0]["content"][0]["type"], "tool_result");
        assert_eq!(failed[0]["content"][0]["is_error"], true);

        let succeeded = anthropic_messages(&[message(false)]).unwrap();
        assert!(
            succeeded[0]["content"][0].get("is_error").is_none(),
            "成功的结果不需要这个字段"
        );
    }

    /// 工具续轮没有签名 thinking 时不能开 thinking,否则上游 400 且不可重试。
    #[test]
    fn thinking_replay_guard_resets_on_new_user_turn_and_apply_model_keeps_thinking() {
        let mut model = ModelSpec::new("claude-sonnet-4");
        model.reasoning = ReasoningSpec {
            enabled: Some(true),
            effort: Some("xhigh".into()),
            thinking_budget_tokens: None,
            prefer_effort: false,
        };

        // 末条 assistant 只有 tool_use 且仍在工具续轮内：守卫判 false。
        let unsigned_tool_loop = serde_json::json!({
            "messages": [
                {"role": "user", "content": "run"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "call-1", "name": "shell", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call-1", "content": "ok"}]}
            ]
        });
        assert!(!trailing_turn_supports_thinking(
            unsigned_tool_loop["messages"].as_array().unwrap()
        ));

        // 同一 user 消息合并了新用户文本（tool_result + text）：视为进入新回合。
        let merged_new_user = serde_json::json!({
            "messages": [
                {"role": "user", "content": "run"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "call-1", "name": "shell", "input": {}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call-1", "content": "ok"},
                    {"type": "text", "text": "new question"}
                ]}
            ]
        });
        assert!(trailing_turn_supports_thinking(
            merged_new_user["messages"].as_array().unwrap()
        ));

        // 独立的 next user 文本消息：同样进入新回合。
        let mut next_turn = unsigned_tool_loop.clone();
        next_turn["messages"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "role": "user",
                "content": [{"type": "text", "text": "continue"}]
            }));
        assert!(trailing_turn_supports_thinking(
            next_turn["messages"].as_array().unwrap()
        ));

        // 不先验关闭 adaptive thinking：第三方无签名或 Claude 4.6 adaptive 跳过单步时不锁死整轮。
        let mut body = unsigned_tool_loop.clone();
        apply_model(&mut body, &model, MAX_TOKENS).unwrap();
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "xhigh");

        // 带签名 thinking 或 redacted_thinking 的续轮照旧开。
        let mut signed_body = serde_json::json!({"messages": [{
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "…", "signature": "sig"},
                {"type": "tool_use", "id": "call-1", "name": "shell", "input": {}},
            ],
        }]});
        apply_model(&mut signed_body, &model, MAX_TOKENS).unwrap();
        assert_eq!(signed_body["thinking"]["type"], "adaptive");
        assert_eq!(signed_body["output_config"]["effort"], "xhigh");

        let mut redacted_body = serde_json::json!({"messages": [{
            "role": "assistant",
            "content": [
                {"type": "redacted_thinking", "data": "…"},
                {"type": "tool_use", "id": "call-1", "name": "shell", "input": {}},
            ],
        }]});
        apply_model(&mut redacted_body, &model, MAX_TOKENS).unwrap();
        assert_eq!(redacted_body["thinking"]["type"], "adaptive");
    }

    #[test]
    fn cached_tokens_are_included_once_in_anthropic_context_input() {
        let usage = anthropic_usage(&serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 5,
            "cache_read_input_tokens": 20,
            "cache_creation_input_tokens": 30
        }));

        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.context_input_tokens, Some(60));
        assert_eq!(usage.output_tokens, Some(5));
    }

    #[test]
    fn streamed_anthropic_usage_includes_cached_input_in_total() {
        let mut usage = Usage::default();
        merge_usage(
            &mut usage,
            anthropic_usage(&serde_json::json!({
                "input_tokens": 414,
                "output_tokens": 0,
                "cache_read_input_tokens": 100_352,
                "cache_creation_input_tokens": 0
            })),
        );
        merge_usage(
            &mut usage,
            anthropic_usage(&serde_json::json!({"output_tokens": 191})),
        );

        assert_eq!(usage.input_tokens, Some(414));
        assert_eq!(usage.cache_read_tokens, Some(100_352));
        assert_eq!(usage.cache_write_tokens, Some(0));
        assert_eq!(usage.context_input_tokens, Some(100_766));
        assert_eq!(usage.output_tokens, Some(191));
        assert_eq!(usage.total_tokens, Some(100_957));
    }
}
