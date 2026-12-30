//! Implements the OpenAI Responses provider adapter.
use async_stream::try_stream;
use base64::{engine::general_purpose::STANDARD, Engine};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};

use crate::{
    config::ProviderConfig,
    model::{
        ContentPart, ModelInvocation, ProjectedContent, ProjectedMessage, ProviderReplayState,
        Role, ToolDefinition, Usage,
    },
    network::OutboundClient,
    Error, Result,
};

use super::{
    apply_openai_prompt_cache_key, effort_fallback, is_deepseek_model, map_sse_error,
    merge_extra_params, provider_event_error, recorder::recorded_headers, CallRecorder,
    FinishReason, ModelEvent, Provider, ProviderStream,
};
use crate::upstream::{self, UpstreamCall};

#[derive(Default)]
struct ResponseToolState {
    call_id: Option<String>,
    name: Option<String>,
    arguments: String,
    emitted_arguments: usize,
    started: bool,
    ended: bool,
}

enum ResponseToolArguments<'a> {
    None,
    Delta(&'a str),
    Snapshot(&'a str),
}

pub struct OpenAiResponsesProvider {
    outbound: OutboundClient,
    config: ProviderConfig,
    recorder: Option<CallRecorder>,
}

impl OpenAiResponsesProvider {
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

impl Provider for OpenAiResponsesProvider {
    fn stream(
        &self,
        invocation: ModelInvocation,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> ProviderStream {
        let outbound = self.outbound.clone();
        let config = self.config.clone();
        let recorder = self.recorder.clone();
        let owner = replay_owner(&config.request_url, &invocation.request.model.model_id);
        Box::pin(try_stream! {
            let ModelInvocation { call_id, conversation_id, request, .. } = invocation;
            let deepseek = is_deepseek_model(&request.model, &config.request_url);
            let deepseek_thinking = deepseek && request.model.reasoning.enabled != Some(false);
            let input = responses_input_with(&request.history, &owner, deepseek_thinking)?;
            let mut body = json!({
                "model": request.model.model_id, "input": input, "stream": true,
                "instructions": request.prompt.instructions,
                "include": ["reasoning.encrypted_content"]
            });
            if !request.prompt.tools.is_empty() {
                body["tools"] = responses_tools(&request.prompt.tools);
            }
            apply_model(&mut body, &request.model, config.max_output_tokens)?;
            apply_client_options(&mut body, &request.model.client);
            merge_extra_params(&mut body, &request.model.extra_params)?;
            // 必须排在 `merge_extra_params` 之后：仅当未指定 `reasoning` 时补 `effort: none`，
            // 避免 DeepSeek 省略 `reasoning` 默认开启思考。
            apply_deepseek_reasoning(&mut body, deepseek);
            apply_service_tier(&mut body, &request.model);
            apply_openai_prompt_cache_key(&mut body, &conversation_id, &config.request_url)?;
            let request_headers = recorded_headers(&config, &[("content-type", "application/json")]);
            if let Some(recorder) = &recorder {
                recorder.request(request_headers.clone(), &body).await?;
            }
            let Some(response) = upstream::send_json(
                &UpstreamCall { label: "OpenAI Responses", model: &request.model.model_id, url: &config.request_url },
                &outbound,
                upstream::JsonRequest { body: &mut body, effort: effort_fallback::EffortField::Responses, timeout: config.request_timeout },
                |client, body| client.post(&config.request_url)
                    .bearer_auth(&config.api_key).headers(config.custom_headers.clone()).json(body),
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
            let mut text_open = false;
            let mut text = String::new();
            let mut thinking_open = false;
            let mut tools = std::collections::BTreeMap::<usize, ResponseToolState>::new();
            let mut reasoning_items = Vec::new();
            let mut saw_tool = false;
            let mut saw_completed_item = false;
            let mut completed_message_ids = std::collections::HashSet::<String>::new();
            let mut completed_message_indices = std::collections::HashSet::<usize>::new();
            let mut terminal = false;
            loop {
                let event = tokio::select! {
                    _ = cancellation.cancelled() => { return; }
                    event = source.next() => event,
                };
                let Some(event) = event else { break };
                let event = event.map_err(|error| map_sse_error("OpenAI Responses", error))?;
                if event.data == "[DONE]" { break; }
                let value: Value = serde_json::from_str(&event.data)?;
                if let Some(error) = provider_event_error("OpenAI Responses", &value) {
                    Err(error)?;
                }
                let kind = value.get("type").and_then(Value::as_str).unwrap_or(&event.event);
                match kind {
                    "response.output_text.delta" => {
                        if thinking_open { thinking_open = false; yield ModelEvent::ThinkingEnd; }
                        if !text_open { text_open = true; yield ModelEvent::TextStart; }
                        if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                            text.push_str(delta);
                            yield ModelEvent::TextDelta(delta.into());
                        }
                    }
                    "response.output_text.done" => {
                        if let Some(final_text) = value.get("text").and_then(Value::as_str) {
                            for event in reconcile_response_text(&mut text_open, &mut text, final_text) { yield event; }
                        }
                        if text_open { text_open = false; yield ModelEvent::TextEnd; }
                    }
                    "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                        if !thinking_open { thinking_open = true; yield ModelEvent::ThinkingStart; }
                        if let Some(delta) = value.get("delta").and_then(Value::as_str) { yield ModelEvent::ThinkingDelta(delta.into()); }
                    }
                    "response.reasoning_summary_text.done" | "response.reasoning_text.done"
                        if thinking_open => { thinking_open = false; yield ModelEvent::ThinkingEnd; }
                    "response.output_item.added" => {
                        let item = value.get("item").unwrap_or(&Value::Null);
                        if item.get("type").and_then(Value::as_str) == Some("function_call") {
                            let index = required_u64(&value, "output_index")? as usize;
                            saw_tool = true;
                            for event in update_response_tool(index, item, ResponseToolArguments::None, false, &mut tools)? { yield event; }
                        }
                    }
                    "response.output_item.done" => {
                        let item = value.get("item").unwrap_or(&Value::Null);
                        match item.get("type").and_then(Value::as_str) {
                            Some("reasoning") => {
                                if thinking_open { thinking_open = false; yield ModelEvent::ThinkingEnd; }
                                reasoning_items.push(item.clone());
                            }
                            Some("message") => {
                                saw_completed_item = true;
                                if let Some(final_text) = response_item_text(item) {
                                    for event in reconcile_response_text(&mut text_open, &mut text, &final_text) { yield event; }
                                }
                                if !text.trim().is_empty() {
                                    if let Some(id) = item.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()) {
                                        completed_message_ids.insert(id.to_string());
                                    }
                                    if let Some(output_index) = value.get("output_index").and_then(Value::as_u64) {
                                        completed_message_indices.insert(output_index as usize);
                                    }
                                }
                                if text_open { text_open = false; yield ModelEvent::TextEnd; }
                                text.clear();
                            }
                            Some("function_call") => {
                                saw_completed_item = true;
                                let index = required_u64(&value, "output_index")? as usize;
                                saw_tool = true;
                                let arguments = item
                                    .get("arguments")
                                    .and_then(Value::as_str)
                                    .map_or(ResponseToolArguments::None, ResponseToolArguments::Snapshot);
                                for event in update_response_tool(index, item, arguments, true, &mut tools)? { yield event; }
                            }
                            other => {
                                tracing::warn!(
                                    item_type = other.unwrap_or("<missing>"),
                                    model = %request.model.model_id,
                                    "OpenAI Responses emitted unhandled output_item.done type"
                                );
                            }
                        }
                    }
                    "response.function_call_arguments.delta" => {
                        let index = required_u64(&value, "output_index")? as usize;
                        if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                            saw_tool = true;
                            for event in update_response_tool(index, &Value::Null, ResponseToolArguments::Delta(delta), false, &mut tools)? { yield event; }
                        }
                    }
                    "response.function_call_arguments.done" => {
                        let index = required_u64(&value, "output_index")? as usize;
                        match value.get("arguments").and_then(Value::as_str) {
                            Some("") => {
                                for event in update_response_tool(
                                    index,
                                    &Value::Null,
                                    ResponseToolArguments::None,
                                    false,
                                    &mut tools,
                                )? { yield event; }
                            }
                            arguments => {
                                let arguments = arguments.map_or(
                                    ResponseToolArguments::None,
                                    ResponseToolArguments::Snapshot,
                                );
                                for event in update_response_tool(index, &Value::Null, arguments, true, &mut tools)? { yield event; }
                            }
                        }
                    }
                    "response.completed" => {
                        if let Some(usage) = value.pointer("/response/usage") { yield ModelEvent::Usage(responses_usage(usage)); }
                        if thinking_open { thinking_open = false; yield ModelEvent::ThinkingEnd; }
                        if let Some(items) = value.pointer("/response/output").and_then(Value::as_array) {
                            for (output_index, item) in items.iter().enumerate() {
                                if item.get("type").and_then(Value::as_str) != Some("message") { continue; }
                                let item_id = item.get("id").and_then(Value::as_str).filter(|id| !id.is_empty());
                                if item_id.is_some_and(|id| completed_message_ids.contains(id))
                                    || (completed_message_ids.is_empty() && completed_message_indices.contains(&output_index))
                                {
                                    continue;
                                }
                                let Some(final_text) = response_item_text(item).filter(|text| !text.trim().is_empty()) else { continue; };
                                if !text.is_empty() && !final_text.starts_with(text.as_str()) {
                                    if let Some(rest) = text.strip_prefix(final_text.as_str()) {
                                        text = rest.to_string();
                                        saw_completed_item = true;
                                        continue;
                                    }
                                }
                                for event in reconcile_response_text(&mut text_open, &mut text, &final_text) { yield event; }
                                if text_open { text_open = false; yield ModelEvent::TextEnd; }
                                text.clear();
                                saw_completed_item = true;
                            }
                            for (output_index, item) in items.iter().enumerate() {
                                if item.get("type").and_then(Value::as_str) != Some("function_call") { continue; }
                                if text_open { text_open = false; yield ModelEvent::TextEnd; }
                                saw_tool = true;
                                saw_completed_item = true;
                                let call_id = item.get("call_id").and_then(Value::as_str);
                                let snapshot_args = item.get("arguments").and_then(Value::as_str);
                                let target_index = call_id
                                    .and_then(|cid| {
                                        tools
                                            .iter()
                                            .find(|(_, tool)| tool.call_id.as_deref() == Some(cid))
                                            .map(|(index, _)| *index)
                                    })
                                    .unwrap_or_else(|| match tools.get(&output_index) {
                                        Some(tool) if tool.call_id.is_some() => {
                                            let orphan = tools
                                                .iter()
                                                .find(|(_, tool)| {
                                                    !tool.started
                                                        && tool.call_id.is_none()
                                                        && !tool.arguments.is_empty()
                                                        && snapshot_args.is_some_and(|snapshot| snapshot.starts_with(&tool.arguments))
                                                })
                                                .map(|(index, _)| *index);
                                            orphan.unwrap_or_else(|| {
                                                tools.keys().next_back().map_or(output_index, |max| max + 1)
                                            })
                                        }
                                        _ => {
                                            let orphan = tools
                                                .iter()
                                                .find(|(_, tool)| {
                                                    !tool.started
                                                        && tool.call_id.is_none()
                                                        && !tool.arguments.is_empty()
                                                        && snapshot_args.is_some_and(|snapshot| snapshot.starts_with(&tool.arguments))
                                                })
                                                .map(|(index, _)| *index);
                                            orphan.unwrap_or(output_index)
                                        }
                                    });
                                let arguments = item
                                    .get("arguments")
                                    .and_then(Value::as_str)
                                    .map_or(ResponseToolArguments::None, ResponseToolArguments::Snapshot);
                                for event in update_response_tool(target_index, item, arguments, true, &mut tools)? { yield event; }
                            }
                            if !saw_completed_item && text.is_empty() && !saw_tool {
                                for item in items {
                                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("<missing>");
                                    if !matches!(item_type, "reasoning" | "message" | "function_call") {
                                        tracing::warn!(
                                            item_type,
                                            model = %request.model.model_id,
                                            "OpenAI Responses response.completed contained unhandled output item type"
                                        );
                                    }
                                }
                            }
                        }
                        if text_open { text_open = false; yield ModelEvent::TextEnd; }
                        for (index, tool) in tools.iter_mut().filter(|(_, tool)| tool.started && !tool.ended) {
                            tool.ended = true;
                            yield ModelEvent::ToolCallEnd { index: *index };
                        }
                        if tools.values().any(|tool| !tool.started) {
                            Err(Error::Provider("OpenAI Responses completed with incomplete tool metadata".into()))?;
                        }
                        terminal = true;
                        if reasoning_items.is_empty() {
                            if let Some(items) = value.pointer("/response/output").and_then(Value::as_array) {
                                reasoning_items.extend(
                                    items
                                        .iter()
                                        .filter(|item| item.get("type").and_then(Value::as_str) == Some("reasoning"))
                                        .cloned(),
                                );
                            }
                        }
                        if !reasoning_items.is_empty() {
                            yield ModelEvent::ProviderReplayState(
                                crate::model::ProviderReplayState {
                                    provider_kind: "openai_responses".into(),
                                    value: json!({
                                        "items": std::mem::take(&mut reasoning_items),
                                        "owner": owner.clone(),
                                    }),
                                },
                            );
                        }
                        yield ModelEvent::Done(if saw_tool { FinishReason::ToolUse } else { FinishReason::Stop });
                    }
                    "response.incomplete" => {
                        if let Some(usage) = value.pointer("/response/usage") { yield ModelEvent::Usage(responses_usage(usage)); }
                        if thinking_open { thinking_open = false; yield ModelEvent::ThinkingEnd; }
                        if text_open { text_open = false; yield ModelEvent::TextEnd; }
                        for (index, tool) in tools.iter_mut().filter(|(_, tool)| tool.started && !tool.ended) {
                            tool.ended = true;
                            yield ModelEvent::ToolCallEnd { index: *index };
                        }
                        if reasoning_items.is_empty() {
                            if let Some(items) = value.pointer("/response/output").and_then(Value::as_array) {
                                reasoning_items.extend(
                                    items
                                        .iter()
                                        .filter(|item| item.get("type").and_then(Value::as_str) == Some("reasoning"))
                                        .cloned(),
                                );
                            }
                        }
                        terminal = true;
                        if !reasoning_items.is_empty() {
                            yield ModelEvent::ProviderReplayState(
                                crate::model::ProviderReplayState {
                                    provider_kind: "openai_responses".into(),
                                    value: json!({
                                        "items": std::mem::take(&mut reasoning_items),
                                        "owner": owner.clone(),
                                    }),
                                },
                            );
                        }
                        yield ModelEvent::Done(FinishReason::Length);
                    }
                    _ => {}
                }
            }
            if !terminal && saw_completed_item {
                if thinking_open { yield ModelEvent::ThinkingEnd; }
                if text_open { yield ModelEvent::TextEnd; }
                if tools.values().any(|tool| !tool.ended) {
                    Err(Error::Provider("OpenAI Responses stream ended with an incomplete tool call".into()))?;
                }
                terminal = true;
                if !reasoning_items.is_empty() {
                    yield ModelEvent::ProviderReplayState(crate::model::ProviderReplayState {
                        provider_kind: "openai_responses".into(),
                        value: json!({
                            "items": std::mem::take(&mut reasoning_items),
                            "owner": owner,
                        }),
                    });
                }
                yield ModelEvent::Done(if saw_tool { FinishReason::ToolUse } else { FinishReason::Stop });
            }
            if !terminal {
                Err(Error::Provider("OpenAI Responses stream ended without response.completed or response.incomplete".into()))?;
            }
        })
    }
}

fn response_item_text(item: &Value) -> Option<String> {
    let text = item
        .get("content")?
        .as_array()?
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("output_text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<String>();
    Some(text)
}

fn reconcile_response_text(
    open: &mut bool,
    streamed: &mut String,
    final_text: &str,
) -> Vec<ModelEvent> {
    let mut events = Vec::new();
    if final_text.starts_with(streamed.as_str()) && final_text.len() > streamed.len() {
        if !*open {
            *open = true;
            events.push(ModelEvent::TextStart);
        }
        let suffix = &final_text[streamed.len()..];
        streamed.push_str(suffix);
        events.push(ModelEvent::TextDelta(suffix.into()));
    }
    events
}

fn update_response_tool(
    index: usize,
    item: &Value,
    arguments: ResponseToolArguments<'_>,
    done: bool,
    tools: &mut std::collections::BTreeMap<usize, ResponseToolState>,
) -> Result<Vec<ModelEvent>> {
    let tool = tools.entry(index).or_default();
    if tool.ended {
        return Ok(Vec::new());
    }
    if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
        tool.call_id.get_or_insert_with(|| call_id.into());
    }
    if let Some(name) = item.get("name").and_then(Value::as_str) {
        tool.name.get_or_insert_with(|| name.into());
    }
    match arguments {
        ResponseToolArguments::None => {}
        ResponseToolArguments::Delta(delta) => tool.arguments.push_str(delta),
        ResponseToolArguments::Snapshot(snapshot) if snapshot == tool.arguments => {}
        ResponseToolArguments::Snapshot(snapshot) if snapshot.starts_with(&tool.arguments) => {
            tool.arguments.push_str(&snapshot[tool.arguments.len()..]);
        }
        ResponseToolArguments::Snapshot(_) => {
            return Err(Error::Provider(
                "OpenAI Responses final tool arguments do not match streamed arguments".into(),
            ));
        }
    }

    let mut events = Vec::new();
    if !tool.started {
        if let (Some(call_id), Some(name)) = (&tool.call_id, &tool.name) {
            tool.started = true;
            events.push(ModelEvent::ToolCallStart {
                index,
                call_id: call_id.clone(),
                name: name.clone(),
            });
        }
    }
    if tool.started && tool.emitted_arguments < tool.arguments.len() {
        let delta = tool.arguments[tool.emitted_arguments..].to_string();
        tool.emitted_arguments = tool.arguments.len();
        events.push(ModelEvent::ToolCallArgumentsDelta { index, delta });
    }
    if done && !tool.ended {
        if !tool.started {
            return Err(Error::Provider(
                "OpenAI Responses function call is missing call_id or name".into(),
            ));
        }
        tool.ended = true;
        events.push(ModelEvent::ToolCallEnd { index });
    }
    Ok(events)
}

/// Translate explicit Claude request options to the Responses wire format.
fn apply_client_options(body: &mut Value, client: &crate::model::ClientRequestOptions) {
    if body.get("tools").is_some() {
        if let Some(choice) = &client.tool_choice {
            let mapped = match choice["type"].as_str() {
                Some("auto") => Some(json!("auto")),
                Some("any") => Some(json!("required")),
                Some("none") => Some(json!("none")),
                Some("tool") => choice["name"]
                    .as_str()
                    .map(|name| json!({"type":"function", "name":name})),
                _ => None,
            };
            if let Some(mapped) = mapped {
                body["tool_choice"] = mapped;
            }
            if choice["disable_parallel_tool_use"].as_bool() == Some(true) {
                body["parallel_tool_calls"] = json!(false);
            }
        }
    }
    if body.get("reasoning").is_none() {
        if let Some(temperature) = client.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(top_p) = client.top_p {
            body["top_p"] = json!(top_p);
        }
    }
    if let Some(format) = &client.response_format {
        if let Some(text) = responses_text_format(format) {
            body["text"] = text;
        }
    }
    if let Some(service_tier) = &client.service_tier {
        body["service_tier"] = json!(service_tier);
    }
}

/// 请求级结构化输出 → Responses 的 `text.format`。
fn responses_text_format(format: &Value) -> Option<Value> {
    match format.get("type").and_then(Value::as_str)? {
        "json_object" => Some(json!({ "format": { "type": "json_object" } })),
        "json_schema" => {
            let name = format.get("name").and_then(Value::as_str)?;
            Some(json!({
                "format": {
                    "type": "json_schema",
                    "name": name,
                    "schema": format
                        .get("schema")
                        .cloned()
                        .unwrap_or_else(|| json!({ "type": "object" })),
                    "strict": format
                        .get("strict")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                }
            }))
        }
        _ => None,
    }
}

fn apply_model(
    body: &mut Value,
    model: &crate::model::ModelSpec,
    route_max_output_tokens: Option<u64>,
) -> Result<()> {
    let object = body
        .as_object_mut()
        .ok_or_else(|| Error::Provider("OpenAI Responses request body is not an object".into()))?;
    if let Some(max) = model.max_output_tokens.or(route_max_output_tokens) {
        object.insert("max_output_tokens".into(), json!(max));
    }
    if model.reasoning.enabled != Some(false)
        && (model.reasoning.is_enabled() || model.reasoning.effort.is_some())
    {
        let mut reasoning = Map::new();
        reasoning.insert("summary".into(), json!("auto"));
        if let Some(effort) = &model.reasoning.effort {
            reasoning.insert("effort".into(), json!(effort));
        }
        object.insert("reasoning".into(), Value::Object(reasoning));
    }
    Ok(())
}

/// DeepSeek 的 Responses API 省略 `reasoning` 时默认开启思考，
/// 因此关闭思考必须显式发 `effort: none`。
///
/// 不再因为当前轮某步缺少 `reasoning_text` 就事前关闭思考：真实 DeepSeek 上游允许
/// 模型自主输出 `reasoning_tokens=0` 的工具步骤并在下一步继续思考；若个别脏历史
/// 确实触发上游 400 `reasoning_text in the thinking mode`，交由 `upstream::send_json`
/// 在当前请求内降级为 `effort: none` 并重试。
fn apply_deepseek_reasoning(body: &mut Value, deepseek: bool) {
    if deepseek && body.get("reasoning").is_none() {
        body["reasoning"] = json!({ "effort": "none" });
    }
}

fn apply_service_tier(body: &mut Value, model: &crate::model::ModelSpec) {
    if body.get("service_tier").is_some() {
        return;
    }
    if let Some(tier) = model.latency.responses_tier() {
        body["service_tier"] = json!(tier);
    }
}

/// 必须写成整数的 JSON Schema 关键字。
const INTEGER_SCHEMA_KEYWORDS: &[&str] = &[
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "minProperties",
    "maxProperties",
    "minContains",
    "maxContains",
];

/// 把这些关键字上的整值浮点归一成整数（`20000.0` → `20000`）。
///
/// Cursor 内置工具的 schema 里会出现浮点写法，而 OpenAI 的 Responses 接口按整数校验这些
/// 关键字，直接回 `keyword "maxLength" must use an integer JSON value: 20000.0` 把整轮请求
/// 挡掉。语义上这些关键字本来就是整数，整值浮点归一不改变含义；非整值原样保留。
fn normalize_schema_integers(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, child)| {
                    let normalized = normalize_schema_integers(child);
                    let integral = INTEGER_SCHEMA_KEYWORDS.contains(&key.as_str())
                        && normalized
                            .as_f64()
                            .is_some_and(|number| number.fract() == 0.0 && number.abs() < 9.0e15);
                    match integral {
                        true => (
                            key.clone(),
                            json!(normalized.as_f64().unwrap_or_default() as i64),
                        ),
                        false => (key.clone(), normalized),
                    }
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(normalize_schema_integers).collect()),
        other => other.clone(),
    }
}

/// 构造 Responses 请求里的 `tools` 字段。
fn responses_tools(tools: &[ToolDefinition]) -> Value {
    json!(tools
        .iter()
        .map(|tool| json!({
            "type": "function",
            "name": tool.name,
            "description": tool.description,
            "parameters": normalize_schema_integers(&tool.parameters),
            "strict": tool.metadata.strict
        }))
        .collect::<Vec<_>>())
}

/// 回放状态的归属：只有产出它的那套上游 + 那个模型才认这些推理密文。
///
/// 用 origin（scheme + 主机 + 端口）而不是完整 URL：路径微调不该让历史推理失效，
/// 换主机（另一台同协议的服务）则必须失效——密文对生成它的上游有效，解不开就会让
/// 上游以 `The encrypted content ... could not be verified` 拒掉整轮请求。
fn replay_owner(request_url: &str, model_id: &str) -> Value {
    let upstream = reqwest::Url::parse(request_url)
        .ok()
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|| request_url.to_owned());
    json!({ "upstream": upstream, "model": model_id })
}

#[cfg(test)]
fn responses_input(messages: &[ProjectedMessage], owner: &Value) -> Result<Vec<Value>> {
    responses_input_with(messages, owner, false)
}

fn responses_input_with(
    messages: &[ProjectedMessage],
    owner: &Value,
    deepseek_reasoning: bool,
) -> Result<Vec<Value>> {
    let current_turn_start = current_turn_start(messages);
    let mut input = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match &message.content {
            ProjectedContent::Parts(parts) => {
                push_responses_parts(&mut input, &message.role, parts)?
            }
            ProjectedContent::ToolResult(result) => {
                let output = responses_tool_output(result)?;
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": result.call_id,
                    "output": output,
                }));
            }
            ProjectedContent::Assistant {
                text,
                thinking,
                replay_state,
                calls,
                ..
            } => {
                let replayed = replayed_reasoning_items(replay_state, owner)?;
                // DeepSeek 只校验当前轮：任何带输出（文本或 tool call）的步骤都必须回传非空 reasoning_text。
                // Antigravity 把上游思考文本原样回放在历史里，可直接转成 reasoning 输入项。
                // 已有回放密文时不能重复上一条：DeepSeek 会看到两段推理而对不上密文。
                if replayed.is_none()
                    && deepseek_reasoning
                    && index >= current_turn_start
                    && (!calls.is_empty() || !text.is_empty())
                    && !thinking.is_empty()
                {
                    input.push(json!({
                        "type": "reasoning",
                        "content": [{ "type": "reasoning_text", "text": thinking }],
                    }));
                }
                if let Some(items) = replayed {
                    input.extend(items);
                }
                push_responses_text(&mut input, &message.role, text);
                for call in calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call.call_id,
                        "name": call.name,
                        "arguments": serde_json::to_string(&call.arguments)?,
                    }));
                }
            }
        }
    }
    Ok(input)
}

/// 可回放的 Responses 推理项（已按归属过滤并转换）；没有可用回放时返回 `None`。
fn replayed_reasoning_items(
    replay_state: &Option<ProviderReplayState>,
    owner: &Value,
) -> Result<Option<Vec<Value>>> {
    if !replayed_reasoning_present(replay_state, owner) {
        return Ok(None);
    }
    let state = replay_state
        .as_ref()
        .expect("checked by replayed_reasoning_present");
    let items = state
        .value
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Protocol("OpenAI Responses replay state is missing items".into()))?;
    Ok(Some(
        items
            .iter()
            .map(response_reasoning_input)
            .collect::<Result<Vec<_>>>()?,
    ))
}

/// 当前轮从最后一条用户可见消息之后开始；tool 结果仍属于当前轮的 agent 步骤。
fn current_turn_start(messages: &[ProjectedMessage]) -> usize {
    messages
        .iter()
        .rposition(|message| {
            message.role == Role::User && matches!(&message.content, ProjectedContent::Parts(_))
        })
        .map(|index| index + 1)
        .unwrap_or(0)
}

/// 回放状态里是否有本轮上游/模型可用的推理项。
///
/// 必须与 `responses_input_with` 用同一套归属判定：属于另一个上游或模型的密文会在
/// 那里被丢掉，若这里仍当作"有推理"，本轮就会带着缺失的 reasoning_text 发出去。
fn replayed_reasoning_present(replay_state: &Option<ProviderReplayState>, owner: &Value) -> bool {
    replay_state
        .as_ref()
        .filter(|state| state.provider_kind == "openai_responses")
        .filter(|state| {
            state.value.get("owner") == Some(owner)
                || state
                    .value
                    .get("external_passthrough")
                    .and_then(Value::as_bool)
                    == Some(true)
        })
        .and_then(|state| state.value.get("items"))
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
}

fn format_tool_result_text(content: &str, is_error: bool) -> String {
    if !is_error {
        return content.to_owned();
    }
    if content.is_empty() {
        return "[Tool Error]".to_owned();
    }
    if content.starts_with("[Tool Error]") {
        content.to_owned()
    } else {
        format!("[Tool Error]\n{content}")
    }
}

fn responses_tool_output(result: &crate::model::ToolResultContent) -> Result<Value> {
    if result.provider_parts.is_empty() {
        return Ok(Value::String(format_tool_result_text(
            &result.content,
            result.is_error,
        )));
    }
    let has_text_part = result
        .provider_parts
        .iter()
        .any(|part| matches!(part, ContentPart::Text { text } if !text.is_empty()));
    let mut parts = Vec::with_capacity(result.provider_parts.len() + 1);
    if !has_text_part && !result.content.is_empty() {
        parts.push(ContentPart::Text {
            text: result.content.clone(),
        });
    }
    parts.extend(result.provider_parts.iter().cloned());
    if result.is_error {
        if let Some(ContentPart::Text { text }) = parts
            .iter_mut()
            .find(|part| matches!(part, ContentPart::Text { text } if !text.is_empty()))
        {
            *text = format_tool_result_text(text, true);
        } else {
            parts.insert(
                0,
                ContentPart::Text {
                    text: "[Tool Error]".into(),
                },
            );
        }
    }
    Ok(Value::Array(responses_content(&parts, "input_text")?))
}

fn response_reasoning_input(item: &Value) -> Result<Value> {
    let source = item
        .as_object()
        .filter(|object| object.get("type").and_then(Value::as_str) == Some("reasoning"))
        .ok_or_else(|| {
            Error::Protocol("OpenAI Responses replay state contains a non-reasoning item".into())
        })?;
    let mut projected = Map::new();
    projected.insert("type".into(), json!("reasoning"));
    for field in ["id", "summary", "content", "encrypted_content"] {
        if let Some(value) = source.get(field) {
            projected.insert(field.into(), value.clone());
        }
    }
    Ok(Value::Object(projected))
}

fn push_responses_parts(input: &mut Vec<Value>, role: &Role, parts: &[ContentPart]) -> Result<()> {
    let text_type = if *role == Role::Assistant {
        "output_text"
    } else {
        "input_text"
    };
    let content = responses_content(parts, text_type)?;
    if !content.is_empty() {
        input.push(json!({
            "type":"message",
            "role":role_name(role),
            "content":content,
        }));
    }
    Ok(())
}

fn responses_content(parts: &[ContentPart], text_type: &str) -> Result<Vec<Value>> {
    parts
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } if text.is_empty() => None,
            ContentPart::Text { text } => Some(Ok(json!({"type":text_type, "text":text}))),
            ContentPart::Image { mime_type, data } => Some(Ok(json!({
                "type":"input_image",
                "detail":"auto",
                "image_url":format!("data:{mime_type};base64,{}", STANDARD.encode(data)),
            }))),
            ContentPart::Document {
                mime_type,
                data,
                title,
                ..
            } => Some(Ok(json!({
                "type":"input_file",
                "filename": title.as_deref().unwrap_or_else(|| {
                    if mime_type.contains("pdf") { "document.pdf" } else { "document" }
                }),
                "file_data": format!("data:{mime_type};base64,{}", STANDARD.encode(data)),
            }))),
        })
        .collect()
}

fn push_responses_text(input: &mut Vec<Value>, role: &Role, text: &str) {
    if text.is_empty() {
        return;
    }
    let content_type = if *role == Role::Assistant {
        "output_text"
    } else {
        "input_text"
    };
    input.push(json!({
        "type": "message",
        "role": role_name(role),
        "content": [{"type": content_type, "text": text}],
    }));
}

fn role_name(role: &Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn required_u64(value: &Value, name: &str) -> Result<u64> {
    value
        .get(name)
        .and_then(Value::as_u64)
        .ok_or_else(|| Error::Provider(format!("OpenAI Responses event is missing {name}")))
}

fn responses_usage(value: &Value) -> Usage {
    let input_tokens = value.get("input_tokens").and_then(Value::as_u64);
    Usage {
        input_tokens,
        context_input_tokens: input_tokens,
        output_tokens: value.get("output_tokens").and_then(Value::as_u64),
        total_tokens: value.get("total_tokens").and_then(Value::as_u64),
        cache_read_tokens: value
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64),
        cache_write_tokens: None,
        reasoning_tokens: value
            .pointer("/output_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ProviderReplayState, ToolMetadata};
    use crate::provider::testing;

    #[test]
    fn external_passthrough_reasoning_is_accepted_while_foreign_owner_is_rejected() {
        let target_owner = json!({ "upstream": "https://api.openai.com", "model": "gpt-5" });
        let external = Some(ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: json!({
                "external_passthrough": true,
                "items": [{ "type": "reasoning", "id": "rs_ext", "encrypted_content": "cipher" }]
            }),
        });
        assert!(replayed_reasoning_present(&external, &target_owner));

        let foreign = Some(ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: json!({
                "owner": { "upstream": "https://other.example", "model": "other" },
                "items": [{ "type": "reasoning", "id": "rs_other", "encrypted_content": "cipher" }]
            }),
        });
        assert!(!replayed_reasoning_present(&foreign, &target_owner));
    }

    #[test]
    fn strict_tool_metadata_is_forwarded_to_responses() {
        let tools = vec![ToolDefinition {
            name: "read_file".into(),
            description: "Read".into(),
            parameters: json!({"type": "object"}),
            metadata: ToolMetadata {
                strict: true,
                ..Default::default()
            },
        }];
        let body = responses_tools(&tools);
        assert_eq!(body[0]["strict"], json!(true));
    }

    #[test]
    fn pdf_documents_become_input_files_on_the_responses_wire() {
        let content = responses_content(
            &[ContentPart::Document {
                mime_type: "application/pdf".into(),
                data: b"%PDF-1.7".to_vec(),
                title: Some("paper".into()),
                cache_control: None,
            }],
            "input_text",
        )
        .unwrap();
        assert_eq!(content[0]["type"], "input_file");
        assert_eq!(content[0]["filename"], "paper");
        assert_eq!(
            content[0]["file_data"],
            "data:application/pdf;base64,JVBERi0xLjc="
        );
    }

    /// 结束条件一：`response.completed` 收尾，文本照常交付。
    #[tokio::test]
    async fn a_completed_response_ends_the_stream_with_done() {
        let url = testing::sse_upstream(
            "/v1/responses",
            vec![
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg-1"}}),
                json!({"type":"response.output_text.delta","delta":"你好"}),
                json!({"type":"response.output_text.done"}),
                json!({"type":"response.completed","response":{"usage":{"input_tokens":3,"output_tokens":2}}}),
            ],
        )
        .await;
        let provider = OpenAiResponsesProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::OpenAiResponses, url),
        );

        let events = testing::drain(provider.stream(
            testing::invocation("gpt-5.1"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .unwrap_or_else(|error| panic!("带 response.completed 的流必须正常收尾: {error}"));

        assert_eq!(testing::text_of(&events), "你好");
        assert_eq!(testing::finish_of(&events), Some(FinishReason::Stop));
    }

    /// 结束条件二：断开时既没有 completed 也没有 incomplete——必须报错，不能当成功。
    #[tokio::test]
    async fn a_stream_that_ends_without_a_completion_event_is_an_error() {
        let url = testing::sse_upstream(
            "/v1/responses",
            vec![json!({"type":"response.output_text.delta","delta":"断"})],
        )
        .await;
        let provider = OpenAiResponsesProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::OpenAiResponses, url),
        );

        let error = testing::drain(provider.stream(
            testing::invocation("gpt-5.1"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .expect_err("没有结束事件的流必须报错");

        assert!(
            error
                .to_string()
                .contains("without response.completed or response.incomplete"),
            "{error}"
        );
    }

    #[test]
    fn responses_service_tiers_are_mapped_without_touching_effort() {
        use crate::model::ModelLatency;
        for (latency, expected) in [
            (ModelLatency::Standard, None),
            (ModelLatency::DefaultTier, Some("default")),
            (ModelLatency::Fast, Some("priority")),
            (ModelLatency::Ultrafast, Some("ultrafast")),
        ] {
            let mut model = crate::model::ModelSpec::new("responses-model");
            model.latency = latency;
            let mut body = json!({});
            apply_service_tier(&mut body, &model);
            assert_eq!(body.get("service_tier").and_then(Value::as_str), expected);
        }
    }

    #[test]
    fn client_top_p_and_service_tier_are_forwarded_to_responses() {
        let client = crate::model::ClientRequestOptions {
            top_p: Some(0.8),
            service_tier: Some("priority".into()),
            ..Default::default()
        };
        let mut body = json!({});
        apply_client_options(&mut body, &client);
        assert_eq!(body["top_p"], 0.8);
        assert_eq!(body["service_tier"], "priority");

        let mut reasoning = json!({"reasoning": {"effort": "high"}});
        apply_client_options(&mut reasoning, &client);
        assert!(reasoning.get("top_p").is_none(), "推理模型不能用 top_p");
        assert_eq!(reasoning["service_tier"], "priority");
    }

    #[test]
    fn structured_output_is_mapped_to_responses_text_format() {
        let client = crate::model::ClientRequestOptions {
            response_format: Some(json!({
                "type": "json_schema",
                "name": "antigravity_response",
                "schema": { "type": "object", "properties": { "answer": { "type": "string" } } },
                "strict": false
            })),
            ..Default::default()
        };
        let mut body = json!({});
        apply_client_options(&mut body, &client);
        assert_eq!(body["text"]["format"]["type"], "json_schema");
        assert_eq!(
            body["text"]["format"]["schema"]["properties"]["answer"]["type"],
            "string"
        );
        assert_eq!(body["text"]["format"]["strict"], false);

        let client = crate::model::ClientRequestOptions {
            response_format: Some(json!({ "type": "json_object" })),
            ..Default::default()
        };
        let mut body = json!({});
        apply_client_options(&mut body, &client);
        assert_eq!(body["text"]["format"], json!({ "type": "json_object" }));
    }

    #[test]
    fn tool_schemas_normalize_float_written_integer_keywords() {
        // Cursor 内置工具会给出 `"maxLength": 20000.0` 这种浮点写法，OpenAI 的 Responses
        // 接口按整数校验这些关键字，直接回 `keyword "maxLength" must use an integer JSON
        // value: 20000.0`，把整轮请求挡掉（实测 78 次同一个路径）。
        let tools = vec![ToolDefinition {
            name: "cursor-app-control-cursor_dialog".into(),
            description: "dialog".into(),
            parameters: json!({
                "type": "object",
                "oneOf": [
                    { "type": "string" },
                    {
                        "type": "object",
                        "properties": {
                            "content": { "type": "string", "maxLength": 20000.0 }
                        }
                    }
                ],
                "properties": {
                    "ids": { "type": "array", "minItems": 1.0, "maxItems": 8.0 },
                    "nested": {
                        "type": "object",
                        "properties": { "title": { "type": "string", "minLength": 1.0 } }
                    },
                    "ratio": { "type": "number", "minimum": 0.5, "maximum": 2.0 }
                }
            }),
            metadata: Default::default(),
        }];

        let body = responses_tools(&tools);
        let serialized = serde_json::to_string(&body).unwrap();
        // 用带分隔符的整词断言：`"maxLength":20000` 是 `"maxLength":20000.0` 的前缀，
        // 前缀断言会让修复失效时测试照样通过（反向验证抓到过这一次）。
        assert!(serialized.contains("\"maxLength\":20000,"), "{serialized}");
        assert!(serialized.contains("\"minItems\":1,"), "{serialized}");
        assert!(serialized.contains("\"maxItems\":8,"), "{serialized}");
        assert!(serialized.contains("\"minLength\":1,"), "{serialized}");
        assert!(!serialized.contains("20000.0"), "{serialized}");
        assert_eq!(
            body[0]["parameters"]["oneOf"][1]["properties"]["content"]["maxLength"],
            json!(20000)
        );
        // 数值关键字允许小数，原样保留。
        assert!(serialized.contains("\"minimum\":0.5"), "{serialized}");
        assert!(serialized.contains("\"maximum\":2.0"), "{serialized}");
        assert_eq!(body[0]["type"], json!("function"));
        assert_eq!(body[0]["name"], json!("cursor-app-control-cursor_dialog"));
        assert_eq!(body[0]["strict"], json!(false));
    }

    #[test]
    fn replay_state_is_only_replayed_to_the_upstream_that_produced_it() {
        let owner = json!({"upstream": "https://api.openai.com", "model": "gpt-5.1"});
        let messages = [ProjectedMessage {
            message_id: "assistant-1".into(),
            role: Role::Assistant,
            content: ProjectedContent::Assistant {
                text: "done".into(),
                thinking: String::new(),
                replay_state: Some(ProviderReplayState {
                    provider_kind: "openai_responses".into(),
                    value: json!({
                        "items": [{
                            "type": "reasoning",
                            "id": "item-1",
                            "summary": [{"type": "summary_text", "text": "why"}],
                            "content": [],
                            "encrypted_content": "opaque"
                        }],
                        "owner": owner
                    }),
                }),
                calls: Vec::new(),
            },
        }];

        // 同一套上游 + 同一个模型：密文可用，照常回放。
        let same = responses_input(&messages, &owner).unwrap();
        assert!(
            same.iter().any(|item| item["type"] == json!("reasoning")),
            "{same:?}"
        );

        // 换了上游（另一台同协议的服务）：密文解不开，只保留正文，不回放推理项。
        let elsewhere =
            json!({"upstream": "https://api.deepseek.com", "model": "deepseek-reasoner"});
        let moved = responses_input(&messages, &elsewhere).unwrap();
        assert!(
            !moved.iter().any(|item| item["type"] == json!("reasoning")),
            "跨上游回放时推理项必须被丢掉：{moved:?}"
        );
        let moved_text = serde_json::to_string(&moved).unwrap();
        assert!(
            moved_text.contains("done"),
            "正文必须照常带上：{moved_text}"
        );

        // 旧数据没有归属（本次改动之前写下的回放状态）：按不匹配处理，宁可少带推理。
        let legacy = responses_input(
            &[ProjectedMessage {
                content: ProjectedContent::Assistant {
                    text: "done".into(),
                    thinking: String::new(),
                    replay_state: Some(ProviderReplayState {
                        provider_kind: "openai_responses".into(),
                        value: json!({"items": [{"type": "reasoning", "id": "item-1"}]}),
                    }),
                    calls: Vec::new(),
                },
                ..messages[0].clone()
            }],
            &owner,
        )
        .unwrap();
        assert!(
            !legacy.iter().any(|item| item["type"] == json!("reasoning")),
            "没有归属的回放状态必须被丢掉：{legacy:?}"
        );
    }

    #[test]
    fn non_integral_length_keywords_are_left_alone() {
        let schema = json!({ "maxLength": 2.5 });
        assert_eq!(normalize_schema_integers(&schema), schema);
    }

    #[test]
    fn reasoning_replay_projects_response_items_to_valid_input_items() {
        let owner = json!({"upstream": "https://api.openai.com", "model": "gpt-5.1"});
        let messages = [ProjectedMessage {
            message_id: "assistant-1".into(),
            role: Role::Assistant,
            content: ProjectedContent::Assistant {
                text: String::new(),
                thinking: String::new(),
                replay_state: Some(ProviderReplayState {
                    provider_kind: "openai_responses".into(),
                    value: json!({
                        "items": [{
                            "type": "reasoning",
                            "id": "item-1",
                            "status": "completed",
                            "summary": [{"type": "summary_text", "text": "why"}],
                            "content": [],
                            "encrypted_content": "opaque",
                            "output_only": true
                        }],
                        "owner": owner
                    }),
                }),
                calls: Vec::new(),
            },
        }];

        assert_eq!(
            responses_input(&messages, &owner).unwrap(),
            vec![json!({
                "type": "reasoning",
                "id": "item-1",
                "summary": [{"type": "summary_text", "text": "why"}],
                "content": [],
                "encrypted_content": "opaque"
            })]
        );
    }

    #[tokio::test]
    async fn incomplete_response_preserves_reasoning_replay_state() {
        let url = testing::sse_upstream(
            "/v1/responses",
            vec![json!({
                "type": "response.incomplete",
                "response": {
                    "output": [{
                        "type": "reasoning",
                        "id": "rs-1",
                        "summary": [{"type": "summary_text", "text": "partial"}],
                        "encrypted_content": "opaque-incomplete"
                    }],
                    "usage": {"input_tokens": 10, "output_tokens": 128000}
                }
            })],
        )
        .await;
        let provider = OpenAiResponsesProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::OpenAiResponses, url),
        );

        let events = testing::drain(provider.stream(
            testing::invocation("deepseek-flash"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .expect("response.incomplete should finish cleanly");

        assert_eq!(testing::finish_of(&events), Some(FinishReason::Length));
        let replay = events.iter().find_map(|event| match event {
            ModelEvent::ProviderReplayState(state) => Some(state),
            _ => None,
        });
        let replay =
            replay.expect("incomplete response with reasoning item must emit replay state");
        assert_eq!(replay.provider_kind, "openai_responses");
        assert_eq!(
            replay.value["items"][0]["encrypted_content"],
            json!("opaque-incomplete")
        );
    }

    #[test]
    fn tool_result_keeps_content_text_with_images_and_marks_errors() {
        let owner = json!({"upstream": "https://api.openai.com", "model": "gpt-5.1"});
        let messages = [
            ProjectedMessage {
                message_id: "tool-img".into(),
                role: Role::Tool,
                content: ProjectedContent::ToolResult(crate::model::ToolResultContent {
                    call_id: "c1".into(),
                    name: "read".into(),
                    content: "image caption".into(),
                    is_error: false,
                    image: None,
                    provider_parts: vec![ContentPart::Image {
                        mime_type: "image/png".into(),
                        data: vec![1, 2, 3],
                    }],
                }),
            },
            ProjectedMessage {
                message_id: "tool-err".into(),
                role: Role::Tool,
                content: ProjectedContent::ToolResult(crate::model::ToolResultContent {
                    call_id: "c2".into(),
                    name: "bash".into(),
                    content: "exit code 1".into(),
                    is_error: true,
                    image: None,
                    provider_parts: Vec::new(),
                }),
            },
        ];

        let projected = responses_input(&messages, &owner).unwrap();
        assert_eq!(
            projected[0]["output"][0],
            json!({"type": "input_text", "text": "image caption"})
        );
        assert_eq!(projected[0]["output"][1]["type"], json!("input_image"));
        assert_eq!(projected[1]["output"], json!("[Tool Error]\nexit code 1"));
    }

    #[test]
    fn deepseek_requests_always_state_thinking_mode() {
        let mut body = json!({});
        apply_deepseek_reasoning(&mut body, true);
        assert_eq!(body["reasoning"], json!({"effort": "none"}));

        let mut body = json!({"reasoning": {"effort": "high"}});
        apply_deepseek_reasoning(&mut body, true);
        assert_eq!(body["reasoning"]["effort"], json!("high"));

        let mut body = json!({});
        apply_deepseek_reasoning(&mut body, false);
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn explicit_disabled_reasoning_suppresses_effort_field() {
        let mut model = crate::model::ModelSpec::new("deepseek-flash");
        model.reasoning.enabled = Some(false);
        model.reasoning.effort = Some("max".into());
        let mut body = json!({});
        apply_model(&mut body, &model, None).unwrap();
        assert!(body.get("reasoning").is_none());
    }

    fn projected_user(text: &str) -> ProjectedMessage {
        ProjectedMessage {
            message_id: "user".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text { text: text.into() }]),
        }
    }

    fn projected_assistant(text: &str, thinking: &str, calls: &[(&str, &str)]) -> ProjectedMessage {
        projected_assistant_with_replay(text, thinking, calls, &json!({}), &[])
    }

    fn projected_assistant_with_replay(
        text: &str,
        thinking: &str,
        calls: &[(&str, &str)],
        owner: &Value,
        items: &[Value],
    ) -> ProjectedMessage {
        let replay_state = if items.is_empty() {
            None
        } else {
            Some(crate::model::ProviderReplayState {
                provider_kind: "openai_responses".into(),
                value: json!({ "owner": owner, "items": items }),
            })
        };
        ProjectedMessage {
            message_id: "assistant".into(),
            role: Role::Assistant,
            content: ProjectedContent::Assistant {
                text: text.into(),
                thinking: thinking.into(),
                replay_state,
                calls: calls
                    .iter()
                    .enumerate()
                    .map(|(index, (call_id, name))| crate::model::ToolCallContent {
                        index,
                        call_id: (*call_id).into(),
                        name: (*name).into(),
                        arguments: json!({}),
                    })
                    .collect(),
            },
        }
    }

    fn projected_tool(call_id: &str) -> ProjectedMessage {
        ProjectedMessage {
            message_id: "tool".into(),
            role: Role::Tool,
            content: ProjectedContent::ToolResult(crate::model::ToolResultContent {
                call_id: call_id.into(),
                name: "run_command".into(),
                content: "ok".into(),
                is_error: false,
                image: None,
                provider_parts: Vec::new(),
            }),
        }
    }

    #[test]
    fn deepseek_reasoning_is_replayed_before_current_turn_tool_calls() {
        let messages = vec![
            projected_user("hi"),
            projected_assistant("", "需要执行命令", &[("fc_1", "run_command")]),
            projected_tool("fc_1"),
        ];
        let input = responses_input_with(&messages, &json!({}), true).unwrap();
        assert_eq!(input[1]["type"], json!("reasoning"));
        assert_eq!(input[1]["content"][0]["text"], json!("需要执行命令"));
        assert_eq!(input[2]["type"], json!("function_call"));
        assert_eq!(input[3]["type"], json!("function_call_output"));

        let without = responses_input_with(&messages, &json!({}), false).unwrap();
        assert_eq!(without.len(), 3);
    }

    /// 已带回放密文时不能再拼一条只有文本的 reasoning：DeepSeek 会看到两段推理，
    /// 与它自己签发的密文对不上。
    #[test]
    fn replayed_reasoning_items_suppress_the_synthesised_thinking_item() {
        let owner = json!({ "upstream": "https://api.deepseek.com", "model": "deepseek-v4" });
        let messages = vec![
            projected_user("hi"),
            projected_assistant_with_replay(
                "",
                "需要执行命令",
                &[("fc_1", "run_command")],
                &owner,
                &[json!({ "type": "reasoning", "encrypted_content": "enc-1" })],
            ),
            projected_tool("fc_1"),
        ];
        let input = responses_input_with(&messages, &owner, true).unwrap();
        let reasoning: Vec<&Value> = input
            .iter()
            .filter(|item| item["type"] == json!("reasoning"))
            .collect();
        assert_eq!(reasoning.len(), 1, "{input:?}");
        assert_eq!(reasoning[0]["encrypted_content"], json!("enc-1"));

        // 另一个上游的密文会被丢掉；但那一轮仍带着思考文本，于是再合成一条 reasoning_text。
        let other = json!({ "upstream": "https://example.test", "model": "deepseek-v4" });
        let fallback_input = responses_input_with(&messages, &other, true).unwrap();
        let fallback_reasoning: Vec<&Value> = fallback_input
            .iter()
            .filter(|item| item["type"] == json!("reasoning"))
            .collect();
        assert_eq!(fallback_reasoning.len(), 1, "{fallback_input:?}");
        assert_eq!(
            fallback_reasoning[0]["content"][0]["text"],
            json!("需要执行命令")
        );

        // 既没有本上游密文、也没有思考文本时，不合成空 reasoning 项，保留思考开启交给上游。
        let mut anonymous = projected_assistant("", "", &[("fc_1", "run_command")]);
        if let ProjectedContent::Assistant { replay_state, .. } = &mut anonymous.content {
            *replay_state = Some(crate::model::ProviderReplayState {
                provider_kind: "openai_responses".into(),
                value: json!({
                    "owner": other.clone(),
                    "items": [{ "type": "reasoning", "encrypted_content": "enc-1" }],
                }),
            });
        }
        let anonymous = vec![projected_user("hi"), anonymous, projected_tool("fc_1")];
        let anonymous_input = responses_input_with(&anonymous, &owner, true).unwrap();
        assert!(!anonymous_input
            .iter()
            .any(|item| item["type"] == json!("reasoning")));
    }

    #[test]
    fn deepseek_synthesizes_reasoning_for_current_turn_text_only_assistant() {
        let owner = json!({ "upstream": "https://api.deepseek.com", "model": "deepseek-flash" });
        let messages = vec![
            projected_user("turn 1"),
            projected_assistant("text step", "text step thinking", &[]),
            projected_assistant("tool step", "tool step thinking", &[("fc_1", "Shell")]),
            projected_tool("fc_1"),
        ];
        let input = responses_input_with(&messages, &owner, true).unwrap();
        validate_deepseek_input(&input, true).unwrap();
    }

    /// 复刻 DeepSeek Responses 对 `input` 的严格校验，让下面矩阵不依赖真实上游。
    fn validate_deepseek_input(
        input: &[Value],
        thinking_enabled: bool,
    ) -> std::result::Result<(), String> {
        let calls: Vec<&str> = input
            .iter()
            .filter(|item| item["type"] == json!("function_call"))
            .filter_map(|item| item["call_id"].as_str())
            .collect();
        let outputs: Vec<&str> = input
            .iter()
            .filter(|item| item["type"] == json!("function_call_output"))
            .filter_map(|item| item["call_id"].as_str())
            .collect();
        for call in &calls {
            if !outputs.contains(call) {
                return Err(format!("no output for call {call}"));
            }
        }
        for output in &outputs {
            if !calls.contains(output) {
                return Err(format!("no call for output {output}"));
            }
        }
        if !thinking_enabled {
            return Ok(());
        }
        let start = input
            .iter()
            .rposition(|item| item["type"] == json!("message") && item["role"] == json!("user"))
            .map(|index| index + 1)
            .unwrap_or(0);
        let mut reasoning_seen = false;
        let mut assistant_text_seen = false;
        for item in &input[start..] {
            match item["type"].as_str() {
                Some("reasoning") => {
                    let text = item["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|part| part["type"] == json!("reasoning_text"))
                        .filter_map(|part| part["text"].as_str())
                        .collect::<String>();
                    reasoning_seen = !text.is_empty();
                    assistant_text_seen = false;
                }
                Some("message") if item["role"] == json!("assistant") => {
                    if !reasoning_seen || assistant_text_seen {
                        return Err("current-turn assistant message without reasoning_text".into());
                    }
                    assistant_text_seen = true;
                }
                Some("function_call") if !reasoning_seen => {
                    return Err("current-turn tool call without reasoning_text".into());
                }
                Some("function_call_output") => {
                    reasoning_seen = false;
                    assistant_text_seen = false;
                }
                Some("message") if item["role"] == json!("user") => {
                    reasoning_seen = false;
                    assistant_text_seen = false;
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[test]
    fn deepseek_request_matrix_passes_strict_upstream_validation() {
        let histories: Vec<(&str, Vec<ProjectedMessage>)> = vec![
            (
                "dangling control-tool call is dropped",
                vec![
                    projected_user("hi"),
                    projected_assistant("", "", &[("call_x", "exit_plan_mode")]),
                    projected_user("continue"),
                ],
            ),
            (
                "orphan tool output is dropped",
                vec![projected_user("hi"), projected_tool("call_orphan")],
            ),
            (
                "current-turn tool call replays reasoning",
                vec![
                    projected_user("hi"),
                    projected_assistant("", "需要先执行命令", &[("fc_1", "run_command")]),
                    projected_tool("fc_1"),
                ],
            ),
            (
                "historical tool call needs no reasoning",
                vec![
                    projected_user("turn 1"),
                    projected_assistant("", "", &[("fc_old", "run_command")]),
                    projected_tool("fc_old"),
                    projected_user("turn 2"),
                ],
            ),
            (
                "multi-round current turn keeps every tool call paired and reasoned",
                vec![
                    projected_user("hi"),
                    projected_assistant("", "第一轮思考", &[("fc_1", "run_command")]),
                    projected_tool("fc_1"),
                    projected_assistant("", "第二轮思考", &[("fc_2", "write_file")]),
                    projected_tool("fc_2"),
                ],
            ),
        ];
        for (name, mut history) in histories {
            crate::model::drop_dangling_tool_history(&mut history);
            let input = responses_input_with(&history, &json!({}), true)
                .unwrap_or_else(|error| panic!("{name}: input projection failed: {error}"));
            validate_deepseek_input(&input, true)
                .unwrap_or_else(|error| panic!("{name}: strict validation failed: {error}"));
        }

        // 当前轮缺少 thinking（如模型自主返回 reasoning_tokens=0）时不合成空 reasoning 项，
        // 也不事前关闭思考；若上游确实 400 拒绝，由 upstream::send_json 按需降级重试。
        let zero_reasoning_turn = vec![
            projected_user("hi"),
            projected_assistant("", "", &[("fc_2", "run_command")]),
            projected_tool("fc_2"),
        ];
        let input = responses_input_with(&zero_reasoning_turn, &json!({}), true).unwrap();
        assert!(!input.iter().any(|item| item["type"] == json!("reasoning")));
        validate_deepseek_input(&input, false).unwrap();
    }

    #[tokio::test]
    async fn response_completed_backfills_unstreamed_message_and_function_call() {
        let url = testing::sse_upstream(
            "/v1/responses",
            vec![json!({
                "type": "response.completed",
                "response": {
                    "output": [
                        {
                            "type": "message",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": "backfilled answer"}]
                        },
                        {
                            "type": "function_call",
                            "call_id": "call_1",
                            "name": "Shell",
                            "arguments": "{\"cmd\":\"ls\"}"
                        }
                    ],
                    "usage": {"input_tokens": 10, "output_tokens": 5}
                }
            })],
        )
        .await;
        let provider = OpenAiResponsesProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::OpenAiResponses, url),
        );
        let events = testing::drain(provider.stream(
            testing::invocation("deepseek-flash"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .expect("completed response with unstreamed output should backfill");
        assert_eq!(testing::text_of(&events), "backfilled answer");
        assert!(events.iter().any(|event| matches!(
            event,
            ModelEvent::ToolCallStart { call_id, name, .. } if call_id == "call_1" && name == "Shell"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ModelEvent::ToolCallArgumentsDelta { delta, .. } if delta == "{\"cmd\":\"ls\"}"
        )));
        assert_eq!(testing::finish_of(&events), Some(FinishReason::ToolUse));
    }

    #[tokio::test]
    async fn response_completed_does_not_duplicate_already_streamed_message_or_tool() {
        for (use_item_done, omit_message_in_completed) in
            [(false, false), (true, false), (false, true)]
        {
            let mut events_sse = Vec::new();
            if use_item_done {
                events_sse.push(json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "streamed once"}]
                    }
                }));
            } else {
                events_sse
                    .push(json!({"type": "response.output_text.delta", "delta": "streamed once"}));
                events_sse
                    .push(json!({"type": "response.output_text.done", "text": "streamed once"}));
            }
            events_sse.push(json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": {"type": "function_call", "call_id": "call_1", "name": "Shell"}
            }));
            events_sse.push(json!({
                "type": "response.function_call_arguments.done",
                "output_index": 1,
                "arguments": "{\"cmd\":\"pwd\"}"
            }));
            let mut completed_output = Vec::new();
            if !omit_message_in_completed {
                completed_output.push(json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "streamed once"}]
                }));
            }
            completed_output.push(json!({
                "type": "function_call",
                "call_id": "call_1",
                "name": "Shell",
                "arguments": "{\"cmd\":\"pwd\"}"
            }));
            events_sse.push(json!({
                "type": "response.completed",
                "response": {
                    "output": completed_output
                }
            }));
            let url = testing::sse_upstream("/v1/responses", events_sse).await;
            let provider = OpenAiResponsesProvider::new(
                crate::network::OutboundClient::fixed(reqwest::Client::new()),
                testing::provider_config(crate::config::ProviderKind::OpenAiResponses, url),
            );
            let events = testing::drain(provider.stream(
                testing::invocation("deepseek-flash"),
                tokio_util::sync::CancellationToken::new(),
            ))
            .await
            .expect("already streamed message and tool must not duplicate");
            let label =
                format!("use_item_done={use_item_done},omit_message={omit_message_in_completed}");
            assert_eq!(testing::text_of(&events), "streamed once", "{label}");
            let tool_starts = events
                .iter()
                .filter(|event| matches!(event, ModelEvent::ToolCallStart { .. }))
                .count();
            assert_eq!(tool_starts, 1, "{label}: {events:?}");
            let tool_ends = events
                .iter()
                .filter(|event| matches!(event, ModelEvent::ToolCallEnd { .. }))
                .count();
            assert_eq!(tool_ends, 1, "{label}: {events:?}");
            assert_eq!(testing::finish_of(&events), Some(FinishReason::ToolUse));
        }
    }

    #[tokio::test]
    async fn response_completed_backfills_partial_text_and_recovers_missing_tool_metadata() {
        let url = testing::sse_upstream(
            "/v1/responses",
            vec![
                json!({"type": "response.output_text.delta", "delta": "hel"}),
                json!({
                    "type": "response.function_call_arguments.delta",
                    "output_index": 2,
                    "delta": "{\"cmd\":"
                }),
                json!({
                    "type": "response.completed",
                    "response": {
                        "output": [
                            {"type": "reasoning", "summary": []},
                            {
                                "type": "message",
                                "role": "assistant",
                                "content": [{"type": "output_text", "text": "hello"}]
                            },
                            {
                                "type": "function_call",
                                "call_id": "call_1",
                                "name": "Shell",
                                "arguments": "{\"cmd\":\"ls\"}"
                            }
                        ]
                    }
                }),
            ],
        )
        .await;
        let provider = OpenAiResponsesProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::OpenAiResponses, url),
        );
        let events = testing::drain(provider.stream(
            testing::invocation("deepseek-flash"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .expect("completed response should reconcile partial text and recover tool metadata");
        assert_eq!(testing::text_of(&events), "hello");
        assert!(events.iter().any(|event| matches!(
            event,
            ModelEvent::ToolCallStart { index: 2, call_id, name } if call_id == "call_1" && name == "Shell"
        )));
        let args: String = events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::ToolCallArgumentsDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(args, "{\"cmd\":\"ls\"}");
        assert_eq!(testing::finish_of(&events), Some(FinishReason::ToolUse));
    }

    #[tokio::test]
    async fn response_completed_rejects_function_call_missing_metadata() {
        let url = testing::sse_upstream(
            "/v1/responses",
            vec![json!({
                "type": "response.completed",
                "response": {
                    "output": [
                        {"type": "function_call", "name": "Shell", "arguments": "{}"}
                    ]
                }
            })],
        )
        .await;
        let provider = OpenAiResponsesProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::OpenAiResponses, url),
        );
        let error = testing::drain(provider.stream(
            testing::invocation("deepseek-flash"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .expect_err(
            "malformed function_call in response.completed must fail instead of silently dropping",
        );
        assert!(
            error.to_string().contains("missing call_id or name"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn response_completed_does_not_reemit_ended_tool_arguments() {
        let url = testing::sse_upstream(
            "/v1/responses",
            vec![
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": {"type": "function_call", "call_id": "call_1", "name": "Shell"}
                }),
                json!({
                    "type": "response.function_call_arguments.done",
                    "output_index": 0,
                    "arguments": "{\"cmd\": \"ls\"}"
                }),
                json!({
                    "type": "response.output_item.added",
                    "output_index": 1,
                    "item": {"type": "function_call", "call_id": "call_2", "name": "Read"}
                }),
                json!({
                    "type": "response.function_call_arguments.done",
                    "output_index": 1
                }),
                json!({
                    "type": "response.completed",
                    "response": {
                        "output": [
                            {"type": "function_call", "call_id": "call_1", "name": "Shell", "arguments": "{\"cmd\":\"ls\"}"},
                            {"type": "function_call", "call_id": "call_2", "name": "Read", "arguments": "{}"}
                        ]
                    }
                }),
            ],
        )
        .await;
        let provider = OpenAiResponsesProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::OpenAiResponses, url),
        );
        let events = testing::drain(provider.stream(
            testing::invocation("deepseek-flash"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .expect("ended tool calls must ignore later response.completed snapshots");
        assert_eq!(testing::finish_of(&events), Some(FinishReason::ToolUse));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ModelEvent::ToolCallEnd { .. }))
                .count(),
            2
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            ModelEvent::ToolCallArgumentsDelta { delta, .. } if delta == "{}"
        )));
    }

    #[tokio::test]
    async fn response_completed_does_not_duplicate_streamed_text_and_backfills_remaining_messages()
    {
        let url = testing::sse_upstream(
            "/v1/responses",
            vec![
                json!({"type": "response.output_text.delta", "delta": "hello"}),
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {"type": "message", "role": "assistant", "content": []}
                }),
                json!({
                    "type": "response.completed",
                    "response": {
                        "output": [
                            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hello"}]},
                            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "world"}]}
                        ]
                    }
                }),
            ],
        )
        .await;
        let provider = OpenAiResponsesProvider::new(
            crate::network::OutboundClient::fixed(reqwest::Client::new()),
            testing::provider_config(crate::config::ProviderKind::OpenAiResponses, url),
        );
        let events = testing::drain(provider.stream(
            testing::invocation("deepseek-flash"),
            tokio_util::sync::CancellationToken::new(),
        ))
        .await
        .expect("empty item.done must not erase streamed text or drop second message");
        assert_eq!(testing::text_of(&events), "helloworld");
    }
}
