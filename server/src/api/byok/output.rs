use std::{
    collections::{BTreeMap, HashSet},
    convert::Infallible,
};

use axum::{
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::{
    model::{ProviderReplayState, Usage},
    provider::{FinishReason, ModelEvent, ProviderStream},
    Error, Result,
};

use super::{protocol::Protocol, replay};

#[derive(Default)]
struct ToolOutput {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct Output {
    text: String,
    thinking: String,
    thinking_signature: Option<String>,
    replay_state: Option<ProviderReplayState>,
    tools: BTreeMap<usize, ToolOutput>,
    usage: Option<Usage>,
    finish: Option<FinishReason>,
}

impl Output {
    fn update(&mut self, event: &ModelEvent) {
        match event {
            ModelEvent::TextDelta(delta) => self.text.push_str(delta),
            ModelEvent::ThinkingDelta(delta) => self.thinking.push_str(delta),
            ModelEvent::ThinkingSignature(signature) if !signature.is_empty() => {
                self.thinking_signature = Some(signature.clone());
            }
            ModelEvent::ProviderReplayState(state) => {
                self.replay_state = Some(match self.replay_state.take() {
                    Some(existing) => existing.merged_with(state.clone()),
                    None => state.clone(),
                });
            }
            ModelEvent::ToolCallStart {
                index,
                call_id,
                name,
            } => {
                self.tools.insert(
                    *index,
                    ToolOutput {
                        id: call_id.clone(),
                        name: name.clone(),
                        arguments: String::new(),
                    },
                );
            }
            ModelEvent::ToolCallArgumentsDelta { index, delta } => {
                if let Some(tool) = self.tools.get_mut(index) {
                    tool.arguments.push_str(delta);
                }
            }
            ModelEvent::Usage(usage) => self.usage = Some(*usage),
            ModelEvent::Done(reason) => self.finish = Some(*reason),
            _ => {}
        }
    }

    fn json(&self, protocol: Protocol, id: &str, model: &str) -> Result<Value> {
        let created = chrono::Utc::now().timestamp();
        let usage = self.usage_json(protocol);
        let finish = match self.finish.unwrap_or(FinishReason::Stop) {
            FinishReason::Stop => "stop",
            FinishReason::Length => "length",
            FinishReason::ToolUse => "tool_calls",
        };
        Ok(match protocol {
            Protocol::Chat => {
                let mut message = json!({"role":"assistant","content":self.text});
                if !self.thinking.is_empty() {
                    message["reasoning_content"] = json!(self.thinking);
                }
                if !self.tools.is_empty() {
                    message["tool_calls"] = json!(self
                        .tools
                        .values()
                        .map(|tool| json!({"id":tool.id,"type":"function",
                            "function":{"name":tool.name,"arguments":tool.arguments}}))
                        .collect::<Vec<_>>());
                }
                json!({"id":id,"object":"chat.completion","created":created,"model":model,
                    "choices":[{"index":0,"message":message,"finish_reason":finish}],
                    "usage":usage})
            }
            // 工具参数在 Responses 里只是字符串，由客户端自己解析：这里不替它判死。
            Protocol::Responses => self.responses_json(id, model),
            Protocol::Messages => {
                let mut content = Vec::new();
                if let Some(blocks) = self
                    .replay_state
                    .as_ref()
                    .filter(|state| state.provider_kind == "anthropic")
                    .and_then(|state| state.value.get("blocks"))
                    .and_then(Value::as_array)
                    .filter(|blocks| !blocks.is_empty())
                {
                    content.extend(blocks.iter().cloned());
                } else if !self.thinking.is_empty() {
                    let signature = self
                        .replay_state
                        .as_ref()
                        .map(replay::encode_token)
                        .or_else(|| self.thinking_signature.clone())
                        .unwrap_or_else(|| crate::model::NO_REPLAY_SIGNATURE.to_owned());
                    content.push(json!({
                        "type": "thinking",
                        "thinking": self.thinking,
                        "signature": signature,
                    }));
                } else if let Some(state) = &self.replay_state {
                    content.push(json!({
                        "type": "redacted_thinking",
                        "data": replay::encode_token(state),
                    }));
                }
                if !self.text.is_empty() {
                    content.push(json!({"type":"text","text":self.text}));
                }
                // Anthropic 的 tool_use.input 是对象：把非法参数伪装成 `{}` 会把真实的
                // 协议错误（上游发了几块拼不起的 JSON）藏起来，客户端只会看到一次“空参数”
                // 工具调用。宁可这轮报错，也不交出错误内容。
                for tool in self.tools.values() {
                    let input = if tool.arguments.trim().is_empty() {
                        json!({})
                    } else {
                        match serde_json::from_str::<Value>(&tool.arguments) {
                            Ok(value @ Value::Object(_)) => value,
                            Ok(_) | Err(_) => {
                                return Err(Error::Provider(format!(
                                    "invalid tool arguments JSON for tool '{}'",
                                    tool.name
                                )));
                            }
                        }
                    };
                    content.push(json!({"type":"tool_use","id":tool.id,"name":tool.name,
                        "input":input}));
                }
                json!({"id":id,"type":"message","role":"assistant","model":model,"content":content,
                    "stop_reason":if self.tools.is_empty() { match self.finish { Some(FinishReason::Length) => "max_tokens", _ => "end_turn" } } else { "tool_use" },
                    "stop_sequence":null,"usage":usage})
            }
        })
    }

    /// Responses 的非流式与非增量事件共用这一份回包：它不报错，所以既给 `json` 用，
    /// 也给 `response.completed` 事件用。
    fn responses_json(&self, id: &str, model: &str) -> Value {
        self.responses_json_ordered(id, model, false, true)
    }

    fn responses_json_ordered(
        &self,
        id: &str,
        model: &str,
        align_streamed_thinking_id: bool,
        reasoning_first: bool,
    ) -> Value {
        let mut reasoning =
            replay::build_responses_reasoning_items(id, &self.thinking, self.replay_state.as_ref());
        if align_streamed_thinking_id {
            if let Some(first) = reasoning.first_mut().and_then(Value::as_object_mut) {
                first.insert("id".into(), Value::String(format!("rs_{id}")));
            }
        }
        let mut body_items = Vec::new();
        if !self.text.is_empty() {
            body_items.push(json!({"id":format!("msg_{id}"),"type":"message","status":"completed",
            "role":"assistant","content":[{"type":"output_text","text":self.text,"annotations":[]}]}));
        }
        body_items.extend(self.tools.values().map(|tool| {
            json!({"type":"function_call","id":format!("fc_{}",tool.id),
            "call_id":tool.id,"name":tool.name,"arguments":tool.arguments,"status":"completed"})
        }));
        let mut items = Vec::with_capacity(reasoning.len() + body_items.len());
        if reasoning_first {
            items.extend(reasoning);
            items.extend(body_items);
        } else {
            items.extend(body_items);
            items.extend(reasoning);
        }
        json!({"id":id,"object":"response","created_at":chrono::Utc::now().timestamp(),
            "status":"completed","model":model,"output":items,"output_text":self.text,
            "usage":self.usage_json(Protocol::Responses)})
    }

    fn usage_json(&self, protocol: Protocol) -> Value {
        let usage = self.usage.unwrap_or_default();
        let input = usage
            .context_input_tokens
            .or(usage.input_tokens)
            .unwrap_or(0);
        let output = usage.output_tokens.unwrap_or(0);
        match protocol {
            Protocol::Chat => {
                let mut value = json!({"prompt_tokens":input,"completion_tokens":output,
                    "total_tokens":usage.total_tokens.unwrap_or(input.saturating_add(output))});
                if let Some(cached) = usage.cache_read_tokens {
                    value["prompt_tokens_details"] = json!({"cached_tokens":cached});
                }
                if let Some(reasoning) = usage.reasoning_tokens {
                    value["completion_tokens_details"] = json!({"reasoning_tokens":reasoning});
                }
                value
            }
            Protocol::Responses => {
                let mut value = json!({"input_tokens":input,"output_tokens":output,
                    "total_tokens":usage.total_tokens.unwrap_or(input.saturating_add(output))});
                if let Some(cached) = usage.cache_read_tokens {
                    value["input_tokens_details"] = json!({"cached_tokens":cached});
                }
                if let Some(reasoning) = usage.reasoning_tokens {
                    value["output_tokens_details"] = json!({"reasoning_tokens":reasoning});
                }
                value
            }
            Protocol::Messages => {
                let uncached =
                    usage
                        .context_input_tokens
                        .map_or(usage.input_tokens.unwrap_or(0), |total| {
                            total
                                .saturating_sub(usage.cache_read_tokens.unwrap_or(0))
                                .saturating_sub(usage.cache_write_tokens.unwrap_or(0))
                        });
                let mut value = json!({"input_tokens":uncached,"output_tokens":output});
                if let Some(cached) = usage.cache_read_tokens {
                    value["cache_read_input_tokens"] = json!(cached);
                }
                if let Some(written) = usage.cache_write_tokens {
                    value["cache_creation_input_tokens"] = json!(written);
                }
                value
            }
        }
    }
}

pub(super) async fn complete(
    protocol: Protocol,
    mut stream: ProviderStream,
    id: &str,
    model: &str,
) -> Result<Json<Value>> {
    let mut output = Output::default();
    while let Some(event) = stream.next().await {
        output.update(&event?);
    }
    if output.finish.is_none() {
        return Err(Error::Provider(
            "model stream ended without completion".into(),
        ));
    }
    Ok(Json(output.json(protocol, id, model)?))
}

struct CancelOnDrop(CancellationToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Default)]
struct StreamIndices {
    next: usize,
    /// 当前打开的 thinking 块（Messages）或 reasoning 输出项（Responses）下标。
    thinking: Option<usize>,
    thinking_open: bool,
    thinking_streamed: bool,
    reasoning_item_done: bool,
    /// 当前打开的 text 块/输出项下标。
    text: Option<usize>,
    text_open: bool,
    text_streamed: bool,
    tools: BTreeMap<usize, usize>,
}

impl StreamIndices {
    fn ensure_thinking(&mut self) -> (usize, bool) {
        if let Some(index) = self.thinking {
            (index, false)
        } else {
            let index = self.next;
            self.next += 1;
            self.thinking = Some(index);
            self.thinking_streamed = true;
            (index, true)
        }
    }

    fn ensure_text(&mut self) -> (usize, bool) {
        if let Some(index) = self.text {
            (index, false)
        } else {
            let index = self.next;
            self.next += 1;
            self.text = Some(index);
            self.text_streamed = true;
            (index, true)
        }
    }

    fn ensure_tool(&mut self, tool_index: usize) -> usize {
        if let Some(&index) = self.tools.get(&tool_index) {
            index
        } else {
            let index = self.next;
            self.next += 1;
            self.tools.insert(tool_index, index);
            index
        }
    }
}

pub(super) fn streamed(
    protocol: Protocol,
    mut provider: ProviderStream,
    cancellation: CancellationToken,
    id: String,
    model: String,
) -> Response {
    let events = async_stream::stream! {
        let _cancel = CancelOnDrop(cancellation);
        let mut output = Output::default();
        if matches!(protocol, Protocol::Chat) {
            yield Ok::<Event, Infallible>(Event::default().data(chat_chunk(&id, &model, json!({"role":"assistant"}), Value::Null).to_string()));
        } else if matches!(protocol, Protocol::Responses) {
            yield Ok(Event::default().event("response.created").data(json!({"type":"response.created","response":{"id":id,"status":"in_progress","model":model}}).to_string()));
            yield Ok(Event::default().event("response.in_progress").data(json!({"type":"response.in_progress","response":{"id":id,"status":"in_progress","model":model}}).to_string()));
        } else {
            yield Ok(Event::default().event("message_start").data(json!({"type":"message_start","message":{"id":id,"type":"message","role":"assistant","model":model,"content":[],"usage":{"input_tokens":0,"output_tokens":0}}}).to_string()));
        }
        let mut indices = StreamIndices::default();
        let mut closed_tools = HashSet::new();
        while let Some(result) = provider.next().await {
            match result {
                Ok(event) => {
                    let closes_thinking = matches!(
                        event,
                        ModelEvent::TextStart
                            | ModelEvent::TextDelta(_)
                            | ModelEvent::ToolCallStart { .. }
                            | ModelEvent::ProviderReplayState(_)
                            | ModelEvent::Done(_)
                    );
                    if closes_thinking && indices.thinking_open {
                        for (name, value) in stream_events(protocol, &ModelEvent::ThinkingEnd, &id, &model, &output, &mut indices) {
                            yield Ok(Event::default().event(name).data(value.to_string()));
                        }
                    }
                    let closes_text = matches!(
                        event,
                        ModelEvent::ToolCallStart { .. }
                            | ModelEvent::ProviderReplayState(_)
                            | ModelEvent::Done(_)
                    );
                    if closes_text && indices.text_open {
                        for (name, value) in stream_events(protocol, &ModelEvent::TextEnd, &id, &model, &output, &mut indices) {
                            yield Ok(Event::default().event(name).data(value.to_string()));
                        }
                    }
                    if matches!(event, ModelEvent::Done(_)) {
                        for index in output.tools.keys().filter(|index| !closed_tools.contains(*index)).copied().collect::<Vec<_>>() {
                            for (name, value) in stream_events(protocol, &ModelEvent::ToolCallEnd { index }, &id, &model, &output, &mut indices) {
                                yield Ok(Event::default().event(name).data(value.to_string()));
                            }
                        }
                        if matches!(protocol, Protocol::Responses) && !indices.reasoning_item_done {
                            for (name, value) in finalize_responses_reasoning(&id, &output, &mut indices) {
                                yield Ok(Event::default().event(name).data(value.to_string()));
                            }
                        }
                    }
                    output.update(&event);
                    for (name, value) in stream_events(protocol, &event, &id, &model, &output, &mut indices) {
                        yield Ok(Event::default().event(name).data(value.to_string()));
                    }
                    if let ModelEvent::ToolCallEnd { index } = event {
                        closed_tools.insert(index);
                    }
                }
                Err(error) => {
                    let message = error.public_message();
                    tracing::warn!(
                        error = %crate::diagnostics::error_chain(&error),
                        "BYOK streaming upstream error"
                    );
                    for (name, value) in stream_error_events(protocol, &id, &model, "upstream_error", &message) {
                        yield Ok(Event::default().event(name).data(value.to_string()));
                    }
                    return;
                }
            }
        }
        // provider 安静地 EOF 而没有 `Done`：以前这里只是关掉 SSE，客户端永远等不到
        // 终止信号（Responses/Anthropic 甚至没有任何终止事件），调用记录与用户看到
        // 的状态对不上。三种协议统一给一个明确的 incomplete_stream 错误，Chat 也不能
        // 再补一个 `[DONE]` 把不完整的回答说成正常结束。
        if output.finish.is_none() {
            for (name, value) in stream_error_events(protocol, &id, &model, "incomplete_stream", "model stream ended without completion") {
                yield Ok(Event::default().event(name).data(value.to_string()));
            }
            return;
        }
        if matches!(protocol, Protocol::Chat) {
            yield Ok(Event::default().data("[DONE]"));
        }
    };
    Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// 流式路径上的错误事件。三种协议各有一套形状，但语义必须一致：客户端收到它就该
/// 认定这一轮失败了，而不是继续等一个永远不来的终止事件。
///
/// Responses 多给一条 `response.failed`：它按事件驱动状态机，只有 `error` 会让界面
/// 停在 `in_progress`。
fn stream_error_events(
    protocol: Protocol,
    id: &str,
    model: &str,
    error_type: &str,
    message: &str,
) -> Vec<(&'static str, Value)> {
    match protocol {
        Protocol::Chat => vec![(
            "error",
            json!({"error": {"message": message, "type": error_type}}),
        )],
        Protocol::Responses => vec![
            (
                "error",
                json!({"type": "error", "error": {"type": error_type, "message": message}}),
            ),
            (
                "response.failed",
                json!({"type": "response.failed", "response": {
                    "id": id,
                    "object": "response",
                    "status": "failed",
                    "model": model,
                    "error": {"code": error_type, "message": message},
                }}),
            ),
        ],
        Protocol::Messages => vec![(
            "error",
            json!({"type": "error", "error": {"type": error_type, "message": message}}),
        )],
    }
}

fn finalize_responses_reasoning(
    id: &str,
    output: &Output,
    indices: &mut StreamIndices,
) -> Vec<(&'static str, Value)> {
    indices.reasoning_item_done = true;
    let items =
        replay::build_responses_reasoning_items(id, &output.thinking, output.replay_state.as_ref());
    if items.is_empty() {
        return Vec::new();
    }
    let mut events = Vec::new();
    let mut iter = items.into_iter();
    if let Some(thinking_idx) = indices.thinking {
        if let Some(mut first) = iter.next() {
            if let Some(obj) = first.as_object_mut() {
                obj.insert("id".into(), Value::String(format!("rs_{id}")));
            }
            events.push((
                "response.output_item.done",
                json!({"type":"response.output_item.done","output_index":thinking_idx,"item":first}),
            ));
        }
    }
    for item in iter {
        let idx = indices.next;
        indices.next += 1;
        events.push((
            "response.output_item.added",
            json!({"type":"response.output_item.added","output_index":idx,"item":item}),
        ));
        events.push((
            "response.output_item.done",
            json!({"type":"response.output_item.done","output_index":idx,"item":item}),
        ));
    }
    events
}

fn chat_chunk(id: &str, model: &str, delta: Value, finish: Value) -> Value {
    json!({"id":id,"object":"chat.completion.chunk","created":chrono::Utc::now().timestamp(),"model":model,
        "choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
}

fn stream_events(
    protocol: Protocol,
    event: &ModelEvent,
    id: &str,
    model: &str,
    output: &Output,
    indices: &mut StreamIndices,
) -> Vec<(&'static str, Value)> {
    match protocol {
        Protocol::Chat => match event {
            ModelEvent::ThinkingDelta(delta) => vec![(
                "message",
                chat_chunk(id, model, json!({"reasoning_content":delta}), Value::Null),
            )],
            ModelEvent::TextDelta(delta) => vec![(
                "message",
                chat_chunk(id, model, json!({"content":delta}), Value::Null),
            )],
            ModelEvent::ToolCallStart {
                index,
                call_id,
                name,
            } => vec![(
                "message",
                chat_chunk(
                    id,
                    model,
                    json!({"tool_calls":[{"index":index,"id":call_id,"type":"function","function":{"name":name,"arguments":""}}]}),
                    Value::Null,
                ),
            )],
            ModelEvent::ToolCallArgumentsDelta { index, delta } => vec![(
                "message",
                chat_chunk(
                    id,
                    model,
                    json!({"tool_calls":[{"index":index,"function":{"arguments":delta}}]}),
                    Value::Null,
                ),
            )],
            ModelEvent::Done(reason) => {
                let finish = match reason {
                    FinishReason::Stop => "stop",
                    FinishReason::Length => "length",
                    FinishReason::ToolUse => "tool_calls",
                };
                let mut events = vec![("message", chat_chunk(id, model, json!({}), json!(finish)))];
                if output.usage.is_some() {
                    events.push((
                        "message",
                        json!({"id":id,"object":"chat.completion.chunk","created":chrono::Utc::now().timestamp(),"model":model,
                            "choices":[],"usage":output.usage_json(protocol)}),
                    ));
                }
                events
            }
            _ => Vec::new(),
        },
        Protocol::Responses => match event {
            ModelEvent::ThinkingStart => {
                if indices.thinking_open {
                    return Vec::new();
                }
                let (output_index, is_new) = indices.ensure_thinking();
                indices.thinking_open = true;
                if !is_new {
                    return Vec::new();
                }
                let item_id = format!("rs_{id}");
                vec![
                    (
                        "response.output_item.added",
                        json!({"type":"response.output_item.added","output_index":output_index,"item":{"id":item_id,"type":"reasoning","summary":[]}}),
                    ),
                    (
                        "response.reasoning_summary_part.added",
                        json!({"type":"response.reasoning_summary_part.added","item_id":item_id,"output_index":output_index,"summary_index":0,"part":{"type":"summary_text","text":""}}),
                    ),
                ]
            }
            ModelEvent::ThinkingDelta(delta) => {
                let (output_index, is_new) = indices.ensure_thinking();
                indices.thinking_open = true;
                let item_id = format!("rs_{id}");
                let mut events = Vec::new();
                if is_new {
                    events.push((
                        "response.output_item.added",
                        json!({"type":"response.output_item.added","output_index":output_index,"item":{"id":item_id,"type":"reasoning","summary":[]}}),
                    ));
                    events.push((
                        "response.reasoning_summary_part.added",
                        json!({"type":"response.reasoning_summary_part.added","item_id":item_id,"output_index":output_index,"summary_index":0,"part":{"type":"summary_text","text":""}}),
                    ));
                }
                events.push((
                    "response.reasoning_summary_text.delta",
                    json!({"type":"response.reasoning_summary_text.delta","item_id":item_id,"output_index":output_index,"summary_index":0,"delta":delta}),
                ));
                events
            }
            ModelEvent::ThinkingEnd => {
                if !indices.thinking_open {
                    return Vec::new();
                }
                let Some(output_index) = indices.thinking else {
                    indices.thinking_open = false;
                    return Vec::new();
                };
                indices.thinking_open = false;
                let item_id = format!("rs_{id}");
                vec![
                    (
                        "response.reasoning_summary_text.done",
                        json!({"type":"response.reasoning_summary_text.done","item_id":item_id,"output_index":output_index,"summary_index":0,"text":output.thinking}),
                    ),
                    (
                        "response.reasoning_summary_part.done",
                        json!({"type":"response.reasoning_summary_part.done","item_id":item_id,"output_index":output_index,"summary_index":0,"part":{"type":"summary_text","text":output.thinking}}),
                    ),
                ]
            }
            ModelEvent::TextStart => {
                if indices.text_open {
                    return Vec::new();
                }
                let (output_index, is_new) = indices.ensure_text();
                indices.text_open = true;
                if !is_new {
                    return Vec::new();
                }
                vec![
                    (
                        "response.output_item.added",
                        json!({"type":"response.output_item.added","output_index":output_index,"item":{"type":"message","id":format!("msg_{id}"),"status":"in_progress","role":"assistant","content":[]}}),
                    ),
                    (
                        "response.content_part.added",
                        json!({"type":"response.content_part.added","output_index":output_index,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
                    ),
                ]
            }
            ModelEvent::TextDelta(delta) => {
                let (output_index, is_new) = indices.ensure_text();
                indices.text_open = true;
                let mut events = Vec::new();
                if is_new {
                    events.push((
                        "response.output_item.added",
                        json!({"type":"response.output_item.added","output_index":output_index,"item":{"type":"message","id":format!("msg_{id}"),"status":"in_progress","role":"assistant","content":[]}}),
                    ));
                    events.push((
                        "response.content_part.added",
                        json!({"type":"response.content_part.added","output_index":output_index,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
                    ));
                }
                events.push((
                    "response.output_text.delta",
                    json!({"type":"response.output_text.delta","delta":delta,"output_index":output_index,"content_index":0}),
                ));
                events
            }
            ModelEvent::TextEnd => {
                if !indices.text_open {
                    return Vec::new();
                }
                let Some(output_index) = indices.text.take() else {
                    indices.text_open = false;
                    return Vec::new();
                };
                indices.text_open = false;
                vec![
                    (
                        "response.output_text.done",
                        json!({"type":"response.output_text.done","text":output.text,"output_index":output_index,"content_index":0}),
                    ),
                    (
                        "response.content_part.done",
                        json!({"type":"response.content_part.done","output_index":output_index,"content_index":0,"part":{"type":"output_text","text":output.text,"annotations":[]}}),
                    ),
                    (
                        "response.output_item.done",
                        json!({"type":"response.output_item.done","output_index":output_index,"item":{"type":"message","id":format!("msg_{id}"),"status":"completed","role":"assistant","content":[{"type":"output_text","text":output.text,"annotations":[]}]}}),
                    ),
                ]
            }
            ModelEvent::ToolCallStart {
                index,
                call_id,
                name,
            } => {
                let output_index = indices.ensure_tool(*index);
                vec![(
                    "response.output_item.added",
                    json!({"type":"response.output_item.added","output_index":output_index,"item":{"type":"function_call","id":format!("fc_{call_id}"),"call_id":call_id,"name":name,"arguments":"","status":"in_progress"}}),
                )]
            }
            ModelEvent::ToolCallArgumentsDelta { index, delta } => {
                let output_index = indices.ensure_tool(*index);
                vec![(
                    "response.function_call_arguments.delta",
                    json!({"type":"response.function_call_arguments.delta","output_index":output_index,"delta":delta}),
                )]
            }
            ModelEvent::ToolCallEnd { index } => {
                let output_index = indices.ensure_tool(*index);
                let tool = output.tools.get(index);
                let arguments = tool.map(|tool| tool.arguments.as_str()).unwrap_or_default();
                let call_id = tool.map(|tool| tool.id.as_str()).unwrap_or_default();
                vec![
                    (
                        "response.function_call_arguments.done",
                        json!({"type":"response.function_call_arguments.done","output_index":output_index,"arguments":arguments}),
                    ),
                    (
                        "response.output_item.done",
                        json!({"type":"response.output_item.done","output_index":output_index,"item":{"type":"function_call","id":format!("fc_{call_id}"),"call_id":call_id,"name":tool.map(|tool| tool.name.as_str()).unwrap_or("tool"),"arguments":arguments,"status":"completed"}}),
                    ),
                ]
            }
            ModelEvent::Done(_) => {
                let align_streamed_thinking_id = indices.thinking.is_some();
                let reasoning_first = indices.thinking.is_some()
                    || (!indices.text_streamed && indices.tools.is_empty());
                vec![(
                    "response.completed",
                    json!({"type":"response.completed","response":output.responses_json_ordered(
                        id,
                        model,
                        align_streamed_thinking_id,
                        reasoning_first,
                    )}),
                )]
            }
            _ => Vec::new(),
        },
        Protocol::Messages => match event {
            ModelEvent::ThinkingStart => {
                if indices.thinking_open {
                    return Vec::new();
                }
                let (block_index, is_new) = indices.ensure_thinking();
                indices.thinking_open = true;
                if !is_new {
                    return Vec::new();
                }
                vec![(
                    "content_block_start",
                    json!({"type":"content_block_start","index":block_index,"content_block":{"type":"thinking","thinking":""}}),
                )]
            }
            ModelEvent::ThinkingDelta(delta) => {
                let (block_index, is_new) = indices.ensure_thinking();
                indices.thinking_open = true;
                let mut events = Vec::new();
                if is_new {
                    events.push((
                        "content_block_start",
                        json!({"type":"content_block_start","index":block_index,"content_block":{"type":"thinking","thinking":""}}),
                    ));
                }
                events.push((
                    "content_block_delta",
                    json!({"type":"content_block_delta","index":block_index,"delta":{"type":"thinking_delta","thinking":delta}}),
                ));
                events
            }
            ModelEvent::ThinkingEnd => {
                if !indices.thinking_open {
                    return Vec::new();
                }
                let Some(block_index) = indices.thinking.take() else {
                    indices.thinking_open = false;
                    return Vec::new();
                };
                indices.thinking_open = false;
                let signature = output
                    .thinking_signature
                    .as_deref()
                    .unwrap_or(crate::model::NO_REPLAY_SIGNATURE);
                vec![
                    (
                        "content_block_delta",
                        json!({"type":"content_block_delta","index":block_index,"delta":{"type":"signature_delta","signature":signature}}),
                    ),
                    (
                        "content_block_stop",
                        json!({"type":"content_block_stop","index":block_index}),
                    ),
                ]
            }
            ModelEvent::TextStart => {
                if indices.text_open {
                    return Vec::new();
                }
                let (block_index, is_new) = indices.ensure_text();
                indices.text_open = true;
                if !is_new {
                    return Vec::new();
                }
                vec![(
                    "content_block_start",
                    json!({"type":"content_block_start","index":block_index,"content_block":{"type":"text","text":""}}),
                )]
            }
            ModelEvent::TextDelta(delta) => {
                let (block_index, is_new) = indices.ensure_text();
                indices.text_open = true;
                let mut events = Vec::new();
                if is_new {
                    events.push(("content_block_start",json!({"type":"content_block_start","index":block_index,"content_block":{"type":"text","text":""}})));
                }
                events.push(("content_block_delta",json!({"type":"content_block_delta","index":block_index,"delta":{"type":"text_delta","text":delta}})));
                events
            }
            ModelEvent::TextEnd => {
                if !indices.text_open {
                    return Vec::new();
                }
                let Some(block_index) = indices.text.take() else {
                    indices.text_open = false;
                    return Vec::new();
                };
                indices.text_open = false;
                vec![(
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":block_index}),
                )]
            }
            ModelEvent::ToolCallStart {
                index,
                call_id,
                name,
            } => {
                let block_index = indices.ensure_tool(*index);
                vec![(
                    "content_block_start",
                    json!({"type":"content_block_start","index":block_index,"content_block":{"type":"tool_use","id":call_id,"name":name,"input":{}}}),
                )]
            }
            ModelEvent::ToolCallArgumentsDelta { index, delta } => {
                let block_index = indices.ensure_tool(*index);
                vec![(
                    "content_block_delta",
                    json!({"type":"content_block_delta","index":block_index,"delta":{"type":"input_json_delta","partial_json":delta}}),
                )]
            }
            ModelEvent::ToolCallEnd { index } => {
                let block_index = indices.ensure_tool(*index);
                vec![(
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":block_index}),
                )]
            }
            ModelEvent::ProviderReplayState(replay_state) => {
                if replay_state.provider_kind == "anthropic" {
                    let mut events = Vec::new();
                    if let Some(blocks) = replay_state.value.get("blocks").and_then(Value::as_array)
                    {
                        for block in blocks {
                            if block.get("type").and_then(Value::as_str)
                                == Some("redacted_thinking")
                            {
                                let Some(data) = block.get("data").and_then(Value::as_str) else {
                                    continue;
                                };
                                let block_index = indices.next;
                                indices.next += 1;
                                events.push((
                                    "content_block_start",
                                    json!({"type":"content_block_start","index":block_index,"content_block":{"type":"redacted_thinking","data":data}}),
                                ));
                                events.push((
                                    "content_block_stop",
                                    json!({"type":"content_block_stop","index":block_index}),
                                ));
                            }
                        }
                    }
                    events
                } else if replay_state.provider_kind == "openai_chat" && indices.thinking_streamed {
                    Vec::new()
                } else {
                    let block_index = indices.next;
                    indices.next += 1;
                    let encoded = replay::encode_token(replay_state);
                    vec![
                        (
                            "content_block_start",
                            json!({"type":"content_block_start","index":block_index,"content_block":{"type":"redacted_thinking","data":encoded}}),
                        ),
                        (
                            "content_block_stop",
                            json!({"type":"content_block_stop","index":block_index}),
                        ),
                    ]
                }
            }
            ModelEvent::Done(reason) => {
                let stop = match reason {
                    FinishReason::Stop => "end_turn",
                    FinishReason::Length => "max_tokens",
                    FinishReason::ToolUse => "tool_use",
                };
                vec![
                    (
                        "message_delta",
                        json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":output.usage_json(protocol)}),
                    ),
                    ("message_stop", json!({"type":"message_stop"})),
                ]
            }
            _ => Vec::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(arguments: &str) -> Output {
        let mut output = Output {
            finish: Some(FinishReason::ToolUse),
            ..Default::default()
        };
        output.tools.insert(
            0,
            ToolOutput {
                id: "toolu_1".into(),
                name: "Bash".into(),
                arguments: arguments.into(),
            },
        );
        output
    }

    /// Anthropic 的 `tool_use.input` 是对象：拼不起的 JSON 必须报错，而不是伪装成 `{}`
    /// 让客户端以为模型调了一次空参数的工具。
    #[test]
    fn messages_rejects_tool_arguments_that_are_not_a_json_object() {
        for arguments in ["{not-json", "[1,2]", "\"text\"", "42"] {
            let error = tool(arguments)
                .json(Protocol::Messages, "msg_1", "claude-x")
                .expect_err("invalid tool arguments must fail");
            assert!(
                matches!(&error, Error::Provider(message) if message.contains("Bash")),
                "unexpected error for {arguments}: {error:?}"
            );
        }
    }

    #[test]
    fn responses_errors_carry_a_failed_response_event() {
        let events = stream_error_events(
            Protocol::Responses,
            "resp_1",
            "m",
            "incomplete_stream",
            "ended",
        );
        assert_eq!(events[0].0, "error");
        assert_eq!(events[0].1["error"]["type"], "incomplete_stream");
        assert_eq!(events[1].0, "response.failed");
        assert_eq!(events[1].1["response"]["status"], "failed");
        assert_eq!(events[1].1["response"]["id"], "resp_1");
    }

    /// 流式响应必须自己给出终止信号：正常结束走 `Done`，安静 EOF 与上游错误都必须是
    /// 显式错误事件，而不是把 SSE 关掉让客户端一直等。
    async fn collect_stream(protocol: Protocol, events: Vec<Result<ModelEvent>>) -> Vec<String> {
        let stream: ProviderStream = Box::pin(futures_util::stream::iter(events));
        let response = streamed(
            protocol,
            stream,
            CancellationToken::new(),
            "id_1".into(),
            "m".into(),
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes)
            .split("\n\n")
            .filter(|chunk| !chunk.trim().is_empty())
            .map(str::to_owned)
            .collect()
    }

    #[tokio::test]
    async fn eof_without_done_is_reported_as_an_incomplete_stream() {
        for protocol in [Protocol::Chat, Protocol::Responses, Protocol::Messages] {
            let chunks =
                collect_stream(protocol, vec![Ok(ModelEvent::TextDelta("hi".into()))]).await;
            let joined = chunks.join("\n\n");
            assert!(
                chunks
                    .iter()
                    .any(|chunk| chunk.contains("event: error")
                        && chunk.contains("incomplete_stream")),
                "missing incomplete_stream error: {joined}"
            );
            assert!(
                !joined.contains("[DONE]"),
                "不能把不完整的流说成正常结束: {joined}"
            );
        }
    }

    #[tokio::test]
    async fn a_completed_stream_terminates_without_an_error_event() {
        let chunks = collect_stream(
            Protocol::Chat,
            vec![
                Ok(ModelEvent::TextDelta("hi".into())),
                Ok(ModelEvent::Done(FinishReason::Stop)),
            ],
        )
        .await;
        let joined = chunks.join("\n\n");
        assert!(joined.contains("[DONE]"), "{joined}");
        assert!(!joined.contains("incomplete_stream"), "{joined}");
    }

    #[tokio::test]
    async fn an_upstream_error_becomes_a_protocol_native_error_event() {
        for (protocol, expected) in [
            (Protocol::Chat, "upstream_error"),
            (Protocol::Responses, "response.failed"),
            (Protocol::Messages, "upstream_error"),
        ] {
            let chunks = collect_stream(protocol, vec![Err(Error::Provider("boom".into()))]).await;
            let joined = chunks.join("\n\n");
            assert!(joined.contains(expected), "{protocol:?}: {joined}");
            assert!(
                joined.contains("the provider rejected the request"),
                "{protocol:?}: {joined}"
            );
            assert!(
                !joined.contains("boom"),
                "{protocol:?}: raw upstream detail leaked: {joined}"
            );
        }
    }

    #[test]
    fn messages_treats_empty_tool_arguments_as_an_empty_object() {
        let value = tool("   ")
            .json(Protocol::Messages, "msg_1", "claude-x")
            .unwrap();
        assert_eq!(value["content"][0]["input"], json!({}));
    }

    /// Chat 与 Responses 的 `arguments` 本来就是字符串，非法 JSON 由客户端自己解释，
    /// 这里不能替它判死。
    #[test]
    fn chat_and_responses_pass_tool_arguments_through_as_text() {
        let chat = tool("{not-json")
            .json(Protocol::Chat, "chat_1", "m")
            .unwrap();
        assert_eq!(
            chat["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            json!("{not-json")
        );

        let responses = tool("{not-json")
            .json(Protocol::Responses, "resp_1", "m")
            .unwrap();
        assert_eq!(responses["output"][0]["arguments"], json!("{not-json"));
    }

    #[test]
    fn responses_and_messages_output_round_trip_replay_state() {
        let state = ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: json!({
                "owner": { "upstream": "https://api.openai.com", "model": "gpt-5" },
                "items": [{ "id": "rs_orig", "encrypted_content": "cipher", "summary": [] }]
            }),
        };
        let mut output = Output {
            text: "ok".into(),
            thinking: "thought".into(),
            replay_state: Some(state.clone()),
            finish: Some(FinishReason::Stop),
            ..Default::default()
        };
        output.tools.insert(
            0,
            ToolOutput {
                id: "call_1".into(),
                name: "read".into(),
                arguments: "{}".into(),
            },
        );
        let resp = output.json(Protocol::Responses, "r1", "m").unwrap();
        let encrypted = resp["output"][0]["encrypted_content"].as_str().unwrap();
        assert_eq!(replay::decode_token(encrypted), Some(state.clone()));

        let msg = output.json(Protocol::Messages, "m1", "m").unwrap();
        let sig = msg["content"][0]["signature"].as_str().unwrap();
        assert_eq!(replay::decode_token(sig), Some(state));
    }

    #[tokio::test]
    async fn messages_stream_skips_redundant_redacted_thinking_for_anthropic_thinking() {
        let replay = ProviderReplayState {
            provider_kind: "anthropic".into(),
            value: json!({
                "blocks": [{ "type": "thinking", "thinking": "step", "signature": "sig_native" }]
            }),
        };
        let chunks = collect_stream(
            Protocol::Messages,
            vec![
                Ok(ModelEvent::ThinkingDelta("step".into())),
                Ok(ModelEvent::ThinkingSignature("sig_native".into())),
                Ok(ModelEvent::ThinkingEnd),
                Ok(ModelEvent::TextDelta("done".into())),
                Ok(ModelEvent::TextEnd),
                Ok(ModelEvent::ProviderReplayState(replay)),
                Ok(ModelEvent::Done(FinishReason::Stop)),
            ],
        )
        .await;
        let joined = chunks.join("\n\n");
        assert!(joined.contains("sig_native"));
        assert!(!joined.contains("redacted_thinking"), "{joined}");
    }

    #[tokio::test]
    async fn responses_stream_aligns_reasoning_item_id_with_added_event() {
        let replay = ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: json!({
                "owner": { "upstream": "https://api.openai.com", "model": "gpt-5" },
                "items": [{ "id": "rs_orig", "encrypted_content": "cipher", "summary": [] }]
            }),
        };
        let chunks = collect_stream(
            Protocol::Responses,
            vec![
                Ok(ModelEvent::ThinkingDelta("plan".into())),
                Ok(ModelEvent::ThinkingEnd),
                Ok(ModelEvent::TextDelta("hi".into())),
                Ok(ModelEvent::ProviderReplayState(replay)),
                Ok(ModelEvent::Done(FinishReason::Stop)),
            ],
        )
        .await;
        let joined = chunks.join("\n\n");
        assert!(joined.contains("\"id\":\"rs_id_1\""), "{joined}");
        assert!(
            !joined.contains("\"id\":\"rs_orig\""),
            "done item id must align with added item id: {joined}"
        );
    }

    fn sse_events(chunks: &[String]) -> Vec<(String, Value)> {
        chunks
            .iter()
            .filter_map(|chunk| {
                let mut event = String::new();
                let mut data = None;
                for line in chunk.lines() {
                    if let Some(value) = line.strip_prefix("event: ") {
                        event = value.to_owned();
                    } else if let Some(value) = line.strip_prefix("data: ") {
                        data = serde_json::from_str::<Value>(value).ok();
                    }
                }
                data.map(|data| (event, data))
            })
            .collect()
    }

    #[tokio::test]
    async fn messages_stream_closes_text_block_before_starting_tool_use() {
        let chunks = collect_stream(
            Protocol::Messages,
            vec![
                Ok(ModelEvent::TextDelta("hi".into())),
                Ok(ModelEvent::ToolCallStart {
                    index: 0,
                    call_id: "toolu_1".into(),
                    name: "Bash".into(),
                }),
                Ok(ModelEvent::ToolCallArgumentsDelta {
                    index: 0,
                    delta: "{}".into(),
                }),
                Ok(ModelEvent::Done(FinishReason::ToolUse)),
            ],
        )
        .await;
        let events = sse_events(&chunks);
        let stop = events
            .iter()
            .position(|(event, data)| event == "content_block_stop" && data["index"] == 0)
            .expect("text block must be closed before tool_use");
        let tool_start = events
            .iter()
            .position(|(event, data)| {
                event == "content_block_start"
                    && data["index"] == 1
                    && data["content_block"]["type"] == "tool_use"
            })
            .expect("tool_use must start at the next block index");
        assert!(stop < tool_start, "{chunks:?}");
        assert!(
            events
                .iter()
                .any(|(event, data)| event == "content_block_delta"
                    && data["index"] == 0
                    && data["delta"]["text"] == "hi"),
            "{chunks:?}"
        );
        assert!(
            events
                .iter()
                .any(|(event, data)| event == "content_block_stop" && data["index"] == 1),
            "{chunks:?}"
        );
    }

    #[tokio::test]
    async fn messages_stream_gives_each_thinking_block_a_fresh_index() {
        let chunks = collect_stream(
            Protocol::Messages,
            vec![
                Ok(ModelEvent::ThinkingStart),
                Ok(ModelEvent::ThinkingDelta("first".into())),
                Ok(ModelEvent::ThinkingEnd),
                Ok(ModelEvent::ThinkingStart),
                Ok(ModelEvent::ThinkingDelta("second".into())),
                Ok(ModelEvent::ThinkingEnd),
                Ok(ModelEvent::Done(FinishReason::Stop)),
            ],
        )
        .await;
        let events = sse_events(&chunks);
        let starts: Vec<_> = events
            .iter()
            .filter(|(event, data)| {
                event == "content_block_start" && data["content_block"]["type"] == "thinking"
            })
            .map(|(_, data)| data["index"].clone())
            .collect();
        let stops: Vec<_> = events
            .iter()
            .filter(|(event, data)| {
                event == "content_block_stop" && data["index"].as_u64().is_some()
            })
            .take(2)
            .map(|(_, data)| data["index"].clone())
            .collect();
        assert_eq!(starts, vec![json!(0), json!(1)], "{chunks:?}");
        assert_eq!(stops, vec![json!(0), json!(1)], "{chunks:?}");
    }
}
