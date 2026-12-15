//! Codex 请求出网与观测；原生 Responses 不经过共享消息投影。
use super::{
    bridge::{
        decode_responses, encode_responses, strip_update_plan_instructions,
        translate_request_owned, BridgeStream, RequestOptions, ToolKind, ToolMap, UpstreamFormat,
        REPLAY_PREFIX,
    },
    gateway::{protocol_failure, protocol_failure_with_meta, ActiveRequest},
};
use crate::{
    model::{CallClient, ModelConfig, ModelFamily, NewLlmCall, ProviderType, Usage},
    network::{NetworkClients, OutboundClient},
    provider::{effort_fallback, CallRecorder, FinishReason, ModelEvent},
    store::Store,
    upstream, Error, Result,
};
use axum::{
    body::Body,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::time::Duration;

/// 自定义头：整表先校验，重试会把同一个请求原样重放，头部构造就不能留在每次尝试里。
/// 无效的头值因此变成发请求之前的配置错误，而不是发送阶段才暴露的传输层错误。
fn custom_headers(model: &ModelConfig) -> Result<reqwest::header::HeaderMap> {
    let mut headers = reqwest::header::HeaderMap::new();
    if !model.custom_headers_enabled {
        return Ok(headers);
    }
    for (name, value) in model
        .custom_headers
        .as_object()
        .ok_or_else(|| Error::Config("custom headers must be an object".into()))?
    {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| Error::Config(e.to_string()))?;
        if matches!(
            name.as_str(),
            "authorization"
                | "x-api-key"
                | "host"
                | "connection"
                | "content-length"
                | "transfer-encoding"
                | "cookie"
        ) {
            continue;
        }
        let value = value
            .as_str()
            .ok_or_else(|| Error::Config("header values must be strings".into()))?;
        headers.insert(
            name,
            reqwest::header::HeaderValue::from_str(value)
                .map_err(|e| Error::Config(e.to_string()))?,
        );
    }
    Ok(headers)
}

pub(super) struct RequestContext {
    pub model: ModelConfig,
    pub source: Value,
    pub timeout: Duration,
    pub idle: Duration,
    pub cancellation: tokio_util::sync::CancellationToken,
    pub thread_id: Option<String>,
    pub subagent: Option<String>,
}

pub(super) async fn respond(
    store: Store,
    clients: NetworkClients,
    context: RequestContext,
    active: ActiveRequest,
) -> Response {
    let reference = format!("codex:{}", uuid::Uuid::new_v4());
    match prepare(store, clients, context, active, reference.clone()).await {
        Ok(response) => response,
        Err(error) => {
            let status = if matches!(error, Error::Protocol(_) | Error::Config(_)) {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::BAD_GATEWAY
            };
            let error = error.conversation(&reference);
            tracing::warn!(reference, error = %error.diagnostic_message(), "Codex model request failed");
            protocol_failure(status, &error, None)
        }
    }
}

async fn prepare(
    store: Store,
    clients: NetworkClients,
    context: RequestContext,
    active: ActiveRequest,
    call_id: String,
) -> Result<Response> {
    let RequestContext {
        model,
        mut source,
        timeout,
        idle,
        cancellation,
        thread_id,
        subagent,
    } = context;
    if !source.is_object() {
        return Err(Error::Protocol("Codex request must be an object".into()));
    }
    let is_auxiliary_subagent = matches!(
        subagent.as_deref().map(str::trim),
        Some("compact" | "memory_consolidation")
    );
    let provider_type = model.provider_type();
    let url = model.request_url()?;
    let conversation_id = thread_id
        .as_deref()
        .or_else(|| {
            source
                .get("prompt_cache_key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .or_else(|| {
            source
                .pointer("/client_metadata/x-codex-thread-id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or(&call_id)
        .to_string();
    let deepseek = config_is_deepseek(&model, &url);
    let responses_compatible = is_openai_responses_compatible(&url, model.model_family);
    let explicit_thinking_disabled = reasoning_explicitly_disabled(&source);
    normalize_reasoning(
        &mut source,
        if is_auxiliary_subagent {
            None
        } else if provider_type == ProviderType::Anthropic {
            model.anthropic_thinking_effort.as_deref()
        } else {
            model.reasoning_effort.as_deref()
        },
        provider_type == ProviderType::OpenAiResponses && (responses_compatible || deepseek),
    )?;
    if let Some(limit) = model.max_output_tokens() {
        source["max_output_tokens"] = json!(source
            .get("max_output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(limit)
            .min(limit));
    }
    let streaming = source
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let format = match provider_type {
        ProviderType::OpenAiChat => Some(UpstreamFormat::Chat),
        ProviderType::Anthropic => Some(UpstreamFormat::Anthropic),
        ProviderType::OpenAiResponses => None,
        ProviderType::Plugin => {
            return Err(Error::Config(
                "Codex gateway requires a configured API model".into(),
            ))
        }
    };
    let max_tokens = model.max_output_tokens();
    let thinking_budget = (!is_auxiliary_subagent)
        .then_some(model.thinking_budget_tokens)
        .flatten();
    let owner = super::catalog::replay_owner(&model)?;
    let (mut body, bridge, mut responses_adapter) = if let Some(format) = format {
        let translated = translate_request_owned(
            &source,
            format,
            &model.model_id,
            RequestOptions {
                configured_max_tokens: max_tokens,
                thinking_budget_tokens: thinking_budget,
                explicit_thinking_disabled,
                deepseek,
                owner: &owner,
            },
        )?;
        (
            translated.body,
            Some(
                BridgeStream::new(format, model.model_id.clone(), translated.tools)
                    .with_replay_owner(owner),
            ),
            None,
        )
    } else {
        let (body, adapter) =
            prepare_responses_request(&source, &url, &model.model_id, model.model_family, owner)?;
        (body, None, Some(adapter))
    };
    let extra_params = crate::provider::render_extra_params(model.extra_params(), &conversation_id);
    for (key, value) in extra_params
        .as_object()
        .ok_or_else(|| Error::Config("model extra params must be an object".into()))?
    {
        if matches!(
            key.as_str(),
            "model"
                | "input"
                | "messages"
                | "tools"
                | "instructions"
                | "system"
                | "stream"
                | "tool_choice"
                | "parallel_tool_calls"
        ) {
            return Err(Error::Config(format!(
                "model extra params cannot replace {key}"
            )));
        }
        body[key] = value.clone();
    }
    // 夹取必须放在额外参数之后：extra params 可以改 `max_tokens`，先夹后改会留下
    // `budget_tokens >= max_tokens` 这种必然 400 的组合。
    if provider_type == ProviderType::Anthropic
        && body.pointer("/thinking/type").and_then(Value::as_str) == Some("enabled")
    {
        if let (Some(configured), Some(max_tokens)) =
            (model.thinking_budget_tokens, body["max_tokens"].as_u64())
        {
            match crate::provider::wire::anthropic::thinking_budget(Some(configured), max_tokens) {
                Some(budget) => body["thinking"]["budget_tokens"] = json!(budget),
                // 装不下合法预算：退回 adaptive，而不是发一个必然被拒的 enabled。
                None => body["thinking"] = json!({"type": "adaptive", "display": "summarized"}),
            }
        }
    }
    if format.is_some() {
        body["stream"] = json!(true);
    }
    let purpose = if is_auxiliary_subagent {
        crate::model::CallPurpose::CompactionSummary
    } else {
        crate::model::CallPurpose::Chat
    };
    let recorder = CallRecorder::start(
        store,
        NewLlmCall {
            purpose,
            client_source: CallClient::Codex,
            call_id: call_id.clone(),
            run_id: call_id.clone(),
            conversation_id,
            provider_call_index: 0,
            model_hash: model.model_hash.clone(),
            provider_type,
            provider_url: url.clone(),
            request_type: provider_type,
            request_url: url.clone(),
            model_id: model.model_id.clone(),
            display_name: model.display_name.clone(),
            reasoning_effort: source
                .pointer("/reasoning/effort")
                .and_then(Value::as_str)
                .map(String::from),
            fast: source
                .get("service_tier")
                .and_then(Value::as_str)
                .is_some_and(|s| matches!(s, "fast" | "priority")),
            message_count: source
                .get("input")
                .and_then(Value::as_array)
                .map_or(1, Vec::len),
            tool_count: source
                .get("tools")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
            detailed: false,
        },
    )
    .await?;
    let guard = recorder.cancel_on_drop();
    record_result(
        recorder
            .request(json!({"content-type":"application/json"}), &body)
            .await,
        &recorder,
    )
    .await?;
    let custom_headers = record_result(custom_headers(&model), &recorder).await?;
    let outbound =
        record_result(OutboundClient::provider(clients, timeout).await, &recorder).await?;
    let effort_field = match provider_type {
        ProviderType::OpenAiChat => effort_fallback::EffortField::Chat,
        ProviderType::OpenAiResponses => effort_fallback::EffortField::Responses,
        ProviderType::Anthropic | ProviderType::Plugin => effort_fallback::EffortField::Anthropic,
    };
    let sent = upstream::send_json(
        &upstream::UpstreamCall {
            label: "Codex Responses",
            model: &model.model_id,
            url: &url,
        },
        &outbound,
        upstream::JsonRequest {
            body: &mut body,
            effort: effort_field,
            timeout,
        },
        |client, body| {
            let request = client.post(&url).json(body).headers(custom_headers.clone());
            if provider_type == ProviderType::Anthropic {
                request
                    .header("x-api-key", model.api_key.as_str())
                    .header("anthropic-version", "2023-06-01")
            } else {
                request.bearer_auth(model.api_key.as_str())
            }
        },
        &cancellation,
        Some(&recorder),
    )
    .await;
    let upstream = match sent {
        Ok(Some(response)) => response,
        Ok(None) => {
            recorder.cancelled().await?;
            return Err(Error::Cancelled);
        }
        Err(error) => {
            let (error_code, error_type, retry_after) = extract_upstream_error_meta(&error);
            let error = error.conversation(&recorder.call_id());
            if let Err(record_error) = recorder.failed(&error).await {
                tracing::warn!(%record_error, "failed to record the model error");
            }
            if let Some(status) = error
                .upstream_status()
                .and_then(|status| StatusCode::from_u16(status).ok())
            {
                return Ok(protocol_failure_with_meta(
                    status,
                    &error,
                    None,
                    error_code.as_deref(),
                    error_type.as_deref(),
                    retry_after,
                ));
            }
            return Err(error);
        }
    };
    let is_sse = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| h.contains("text/event-stream"));
    if bridge.is_none() && !is_sse {
        if streaming {
            let error = Error::Provider(
                "upstream ignored the streaming request and returned a non-SSE response".into(),
            );
            recorder.failed(&error).await?;
            return Err(error);
        }
        let bytes = record_result(
            read_body(upstream, idle, &cancellation, SUCCESS_BODY_LIMIT).await,
            &recorder,
        )
        .await?;
        recorder.response_chunk(&bytes).await?;
        let mut value: Value = record_result(
            serde_json::from_slice(&bytes).map_err(|error| {
                Error::Provider(format!("invalid JSON in upstream response: {error}"))
            }),
            &recorder,
        )
        .await?;
        if !normalize_failure_event(&mut value, &recorder, &model.api_key).await {
            if let Some(adapter) = &mut responses_adapter {
                record_result(adapter.rewrite_response(&mut value), &recorder).await?;
            }
            record_response(&recorder, &value, provider_type).await?;
        }
        drop(active);
        drop(guard);
        return Ok(Json(value).into_response());
    }
    if !is_sse {
        recorder
            .failed(&Error::Provider(
                "upstream did not return an event stream".into(),
            ))
            .await?;
        return Err(Error::Provider(
            "upstream did not return an event stream".into(),
        ));
    }
    let mut failed_id = bridge
        .as_ref()
        .map(|bridge| bridge.response_id().to_string())
        .unwrap_or_else(|| format!("resp_{}", uuid::Uuid::new_v4().simple()));
    let mut bridge = bridge;
    let mut events = upstream.bytes_stream().eventsource();
    let recorder_on_error = recorder.clone();
    let output = async_stream::try_stream! {
        let _active = active;
        let mut terminal = false;
        loop {
            let waited = tokio::select! {
                _ = cancellation.cancelled() => None,
                result = tokio::time::timeout(idle, events.next()) => Some(result),
            };
            let waited = match waited {
                Some(waited) => waited,
                None => { recorder.cancelled().await?; Err(Error::Cancelled)?; unreachable!(); }
            };
            let next = match waited {
                Ok(next) => next,
                Err(_) => { let error = Error::Timeout("Codex upstream stream idle timeout".into()); recorder.failed(&error).await?; Err(error)?; unreachable!(); }
            };
            let Some(event) = next else { break; };
            let event = match event {
                Ok(event) => event,
                Err(error) => { let error = Error::Provider(format!("Codex upstream SSE error: {error}")); recorder.failed(&error).await?; Err(error)?; unreachable!(); }
            };
            if event.data == "[DONE]" { break; }
            let mut value: Value = serde_json::from_str(&event.data)
                .map_err(|error| Error::Provider(format!("invalid JSON in upstream event: {error}")))?;
            let failed_event = normalize_failure_event(&mut value, &recorder, &model.api_key).await;
            let raw = format!("event: {}\ndata: {}\n\n", event.event, value);
            recorder.response_chunk(raw.as_bytes()).await?;
            let generated = if let Some(bridge) = &mut bridge {
                bridge.push(&value)?
            } else if let Some(adapter) = &mut responses_adapter {
                if failed_event {
                    vec![value]
                } else {
                    adapter.rewrite_event(value)?
                }
            } else {
                vec![value]
            };
            for value in generated {
                if !failed_event { record_event(&recorder, &value).await?; }
                if let Some(response) = terminal_response(&value) {
                    if !failed_event { record_response(&recorder, response, provider_type).await?; }
                    terminal = true;
                }
                if failed_event { terminal = true; }
                yield sse_bytes(&value);
            }
            if terminal { break; }
        }
        if !terminal {
            if let Some(bridge) = &mut bridge {
                for value in bridge.finish()? {
                    record_event(&recorder, &value).await?;
                    if let Some(response) = terminal_response(&value) { record_response(&recorder, response, provider_type).await?; terminal = true; }
                    yield sse_bytes(&value);
                }
            }
        }
        if !terminal {
            let error = Error::Provider("Codex upstream stream ended without a terminal response".into());
            recorder.failed(&error).await?;
            Err(error)?;
        }
    };
    if streaming {
        // 把流内错误转为明确的 Responses failed 事件；长思考静默期间每 30s 发 SSE 注释心跳；
        // Body 丢弃仍触发 guard 取消。
        let mut output = Box::pin(output);
        let stream = async_stream::stream! {
            let _guard = guard;
            let mut sequence = 0;
            let mut heartbeat = tokio::time::interval(Duration::from_secs(30));
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            heartbeat.tick().await;
            loop {
                let next = tokio::select! {
                    item = output.next() => item,
                    _ = heartbeat.tick() => {
                        yield Ok::<_, std::convert::Infallible>(bytes::Bytes::from_static(b": keepalive\n\n"));
                        continue;
                    }
                };
                let Some(item) = next else {
                    break;
                };
                heartbeat.reset();
                match item {
                    Ok(bytes) => {
                        if let Ok(raw) = std::str::from_utf8(&bytes) {
                            if let Some(data) = raw.lines().find_map(|line| line.strip_prefix("data: ")) {
                                if let Ok(event) = serde_json::from_str::<Value>(data) {
                                    if let Some(id) = event.pointer("/response/id").and_then(Value::as_str) { failed_id = id.into(); }
                                    if let Some(last) = event.get("sequence_number").and_then(Value::as_u64) { sequence = last.saturating_add(1); }
                                }
                            }
                        }
                        yield Ok::<_, std::convert::Infallible>(bytes);
                    },
                    Err(error) => {
                        let error: Error = error;
                        let error = error.conversation(&recorder_on_error.call_id());
                        if error.code() == crate::error::code::CANCELLED {
                            let _ = recorder_on_error.cancelled().await;
                        } else if let Err(record_error) = recorder_on_error.failed(&error).await {
                            tracing::warn!(error = %record_error.diagnostic_message(), "Codex failure record failed");
                        }
                        yield Ok(sse_bytes(&json!({"type":"response.failed", "sequence_number":sequence, "response":{"id":failed_id,"object":"response","status":"failed","error":{"message":error.public_message(),"code":"upstream_error"},"output":[]}})));
                        break;
                    }
                }
            }
        };
        Ok((
            [
                (header::CONTENT_TYPE, "text/event-stream"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            Body::from_stream(stream),
        )
            .into_response())
    } else {
        let _guard = guard;
        futures_util::pin_mut!(output);
        let mut final_response = None;
        while let Some(bytes) = output.next().await {
            let bytes: bytes::Bytes = match bytes {
                Ok(bytes) => bytes,
                Err(error) => {
                    recorder_on_error.failed(&error).await?;
                    return Err(error);
                }
            };
            let raw = std::str::from_utf8(&bytes).map_err(|e| Error::Protocol(e.to_string()))?;
            if let Some(data) = raw.lines().find_map(|l| l.strip_prefix("data: ")) {
                let value: Value = serde_json::from_str(data)?;
                if let Some(response) = terminal_response(&value) {
                    final_response = Some(response.clone());
                }
            }
        }
        Ok(Json(
            final_response.ok_or_else(|| Error::Provider("missing final Codex response".into()))?,
        )
        .into_response())
    }
}

fn reasoning_explicitly_disabled(source: &Value) -> bool {
    source
        .pointer("/reasoning/effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .is_some_and(|effort| matches!(effort.as_str(), "none" | "off" | "disabled"))
}

/// 家族是 DeepSeek，或家族未指定时模型 ID/URL 带 deepseek 字样。
fn config_is_deepseek(model: &ModelConfig, url: &str) -> bool {
    match model.model_family {
        ModelFamily::DeepSeek => true,
        ModelFamily::Default => [model.model_id.as_str(), url]
            .iter()
            .any(|value| value.to_ascii_lowercase().contains("deepseek")),
        _ => false,
    }
}

/// Codex 把它界面里的“思考强度”原样发过来，其中 `none` 之类的值上游不一定接受
/// （例如只认 low…max 的模型会直接 400）。客户端明确选择优先，未指定才用模型默认值；
/// 显式关闭保持关闭，不得被模型默认强度重新开启。原生兼容的 Responses 上游认识
/// `reasoning.effort = "none"`，显式关闭时按 "none" 保留而不是把字段删掉。
fn normalize_reasoning(
    source: &mut Value,
    configured: Option<&str>,
    preserve_explicit_off: bool,
) -> Result<()> {
    let requested = source
        .pointer("/reasoning/effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let effective = if source.pointer("/reasoning/effort").is_some() {
        requested.clone()
    } else {
        configured
            .map(|value| value.trim().to_ascii_lowercase())
            .unwrap_or_default()
    };
    let object = source
        .as_object_mut()
        .ok_or_else(|| Error::Protocol("Codex request must be an object".into()))?;
    if matches!(effective.as_str(), "" | "none" | "off" | "disabled") {
        if preserve_explicit_off && matches!(requested.as_str(), "none" | "off" | "disabled") {
            match object.get_mut("reasoning") {
                Some(Value::Object(reasoning)) => {
                    reasoning.insert("effort".into(), json!("none"));
                }
                Some(value) if value.is_null() => {
                    *value = json!({"effort": "none"});
                }
                Some(_) => {
                    return Err(Error::Protocol("reasoning must be an object".into()));
                }
                None => {}
            }
            return Ok(());
        }
        let mut drop_reasoning = false;
        match object.get_mut("reasoning") {
            Some(Value::Object(reasoning)) => {
                reasoning.remove("effort");
                drop_reasoning = reasoning.is_empty();
            }
            Some(Value::Null) => drop_reasoning = true,
            Some(_) => {
                return Err(Error::Protocol("reasoning must be an object".into()));
            }
            None => {}
        }
        if drop_reasoning {
            object.remove("reasoning");
        }
        return Ok(());
    }
    match object.get_mut("reasoning") {
        Some(Value::Object(reasoning)) => {
            reasoning.insert("effort".into(), json!(effective));
        }
        Some(value) if value.is_null() => *value = json!({"effort": effective}),
        Some(_) => return Err(Error::Protocol("reasoning must be an object".into())),
        None => {
            object.insert("reasoning".into(), json!({"effort": effective}));
        }
    }
    Ok(())
}

struct SynthesizedReasoningSummary {
    output_index: u64,
    text: String,
    closed: bool,
}

struct ResponsesAdapter {
    owner: String,
    tools: Option<ToolMap>,
    custom_items: std::collections::HashSet<String>,
    project_reasoning_summary: bool,
    native_summary_items: std::collections::HashSet<String>,
    synthesized_summaries: std::collections::HashMap<String, SynthesizedReasoningSummary>,
}

impl ResponsesAdapter {
    fn rewrite_event(&mut self, mut event: Value) -> Result<Vec<Value>> {
        match event.get("type").and_then(Value::as_str) {
            Some("response.output_item.added") => {
                if let Some(item) = event.get_mut("item") {
                    if let Some(tools) = &self.tools {
                        rewrite_added_responses_tool_item(item, tools, &mut self.custom_items)?;
                    }
                }
                Ok(vec![event])
            }
            Some(
                "response.reasoning_summary_part.added"
                | "response.reasoning_summary_text.delta"
                | "response.reasoning_summary_text.done"
                | "response.reasoning_summary_part.done",
            ) => {
                if self.project_reasoning_summary {
                    if let Some(item_id) = event
                        .get("item_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                    {
                        self.native_summary_items.insert(item_id.to_owned());
                    }
                }
                Ok(vec![event])
            }
            Some("response.reasoning_text.delta") => {
                if !self.project_reasoning_summary {
                    return Ok(vec![event]);
                }
                let item_id = event
                    .get("item_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .unwrap_or("rs_synth")
                    .to_owned();
                let output_index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let delta = event
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let mut out = Vec::with_capacity(3);
                if !self.native_summary_items.contains(&item_id) && !delta.is_empty() {
                    if !self.synthesized_summaries.contains_key(&item_id) {
                        self.synthesized_summaries.insert(
                            item_id.clone(),
                            SynthesizedReasoningSummary {
                                output_index,
                                text: String::new(),
                                closed: false,
                            },
                        );
                        out.push(json!({
                            "type": "response.reasoning_summary_part.added",
                            "item_id": item_id,
                            "output_index": output_index,
                            "summary_index": 0,
                            "part": {"type": "summary_text", "text": ""},
                        }));
                    }
                    if let Some(entry) = self.synthesized_summaries.get_mut(&item_id) {
                        entry.text.push_str(&delta);
                    }
                    out.push(json!({
                        "type": "response.reasoning_summary_text.delta",
                        "item_id": item_id,
                        "output_index": output_index,
                        "summary_index": 0,
                        "delta": delta,
                    }));
                }
                out.push(event);
                Ok(out)
            }
            Some("response.reasoning_text.done") => {
                if !self.project_reasoning_summary {
                    return Ok(vec![event]);
                }
                let item_id = event
                    .get("item_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .unwrap_or("rs_synth")
                    .to_owned();
                let final_text = event.get("text").and_then(Value::as_str).map(str::to_owned);
                let mut out = Vec::with_capacity(3);
                if !self.native_summary_items.contains(&item_id) {
                    if let Some(entry) = self.synthesized_summaries.get_mut(&item_id) {
                        if !entry.closed {
                            if let Some(text) = final_text.filter(|text| !text.is_empty()) {
                                entry.text = text;
                            }
                            entry.closed = true;
                            let output_index = entry.output_index;
                            let summary_text = entry.text.clone();
                            out.push(json!({
                                "type": "response.reasoning_summary_text.done",
                                "item_id": item_id,
                                "output_index": output_index,
                                "summary_index": 0,
                                "text": summary_text,
                            }));
                            out.push(json!({
                                "type": "response.reasoning_summary_part.done",
                                "item_id": item_id,
                                "output_index": output_index,
                                "summary_index": 0,
                                "part": {"type": "summary_text", "text": entry.text},
                            }));
                        }
                    }
                }
                out.push(event);
                Ok(out)
            }
            Some(
                "response.function_call_arguments.delta" | "response.function_call_arguments.done",
            ) => {
                if event
                    .get("item_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| self.custom_items.contains(id))
                {
                    return Ok(Vec::new());
                }
                Ok(vec![event])
            }
            Some("response.output_item.done") => {
                let mut out = Vec::with_capacity(3);
                let mut custom_done = None;
                if let Some(item) = event.get_mut("item") {
                    if self.project_reasoning_summary
                        && item.get("type").and_then(Value::as_str) == Some("reasoning")
                    {
                        let item_id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|id| !id.is_empty())
                            .unwrap_or("")
                            .to_owned();
                        if !item_id.is_empty() && !self.native_summary_items.contains(&item_id) {
                            if let Some(entry) = self.synthesized_summaries.get_mut(&item_id) {
                                if !entry.closed {
                                    entry.closed = true;
                                    let output_index = entry.output_index;
                                    out.push(json!({
                                        "type": "response.reasoning_summary_text.done",
                                        "item_id": item_id,
                                        "output_index": output_index,
                                        "summary_index": 0,
                                        "text": entry.text,
                                    }));
                                    out.push(json!({
                                        "type": "response.reasoning_summary_part.done",
                                        "item_id": item_id,
                                        "output_index": output_index,
                                        "summary_index": 0,
                                        "part": {"type": "summary_text", "text": entry.text},
                                    }));
                                }
                            }
                        }
                    }
                    if let Some((item_id, input)) = self.rewrite_output_item(item)? {
                        let mut done = json!({
                            "type": "response.custom_tool_call_input.done",
                            "item_id": item_id,
                            "input": input,
                        });
                        if let Some(index) = event.get("output_index") {
                            done["output_index"] = index.clone();
                        }
                        custom_done = Some(done);
                    }
                }
                if let Some(done) = custom_done {
                    out.push(done);
                }
                out.push(event);
                Ok(out)
            }
            Some("response.completed" | "response.incomplete") => {
                if let Some(response) = event.get_mut("response") {
                    self.rewrite_response(response)?;
                }
                Ok(vec![event])
            }
            _ => Ok(vec![event]),
        }
    }

    fn rewrite_response(&self, response: &mut Value) -> Result<()> {
        if let Some(output) = response.get_mut("output").and_then(Value::as_array_mut) {
            for item in output {
                let _ = self.rewrite_output_item(item)?;
            }
        }
        Ok(())
    }

    fn rewrite_output_item(&self, item: &mut Value) -> Result<Option<(String, String)>> {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                if self.project_reasoning_summary {
                    let missing_summary = item
                        .get("summary")
                        .and_then(Value::as_array)
                        .is_none_or(Vec::is_empty);
                    if missing_summary {
                        let synthesized = item
                            .get("id")
                            .and_then(Value::as_str)
                            .and_then(|id| self.synthesized_summaries.get(id))
                            .map(|entry| entry.text.clone())
                            .filter(|text| !text.is_empty())
                            .or_else(|| reasoning_text_from_content(item));
                        if let Some(text) = synthesized {
                            item["summary"] = json!([{"type": "summary_text", "text": text}]);
                        }
                    }
                }
                if let Some(raw) = item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|raw| !raw.is_empty())
                    .map(str::to_string)
                {
                    if !raw.starts_with(REPLAY_PREFIX) {
                        item["encrypted_content"] = json!(encode_responses(&self.owner, &raw)?);
                    }
                }
                Ok(None)
            }
            Some("function_call") => {
                let Some(tools) = &self.tools else {
                    return Ok(None);
                };
                let Some(name) = item.get("name").and_then(Value::as_str) else {
                    return Ok(None);
                };
                if tools.spec_for(name).is_none() {
                    return Ok(None);
                }
                let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
                let arguments = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let item_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("fc_restored");
                let restored = tools.restore_call(name, call_id, arguments, item_id)?;
                let custom_done =
                    if restored.get("type").and_then(Value::as_str) == Some("custom_tool_call") {
                        Some((
                            item_id.to_string(),
                            restored
                                .get("input")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        ))
                    } else {
                        None
                    };
                *item = restored;
                Ok(custom_done)
            }
            _ => Ok(None),
        }
    }
}

fn reasoning_text_from_content(item: &Value) -> Option<String> {
    let parts = item.get("content")?.as_array()?;
    let combined = parts
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("reasoning_text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<String>();
    (!combined.is_empty()).then_some(combined)
}

fn rewrite_added_responses_tool_item(
    item: &mut Value,
    tools: &ToolMap,
    custom_items: &mut std::collections::HashSet<String>,
) -> Result<()> {
    if item.get("type").and_then(Value::as_str) != Some("function_call") {
        return Ok(());
    }
    let Some(name) = item.get("name").and_then(Value::as_str).map(str::to_string) else {
        return Ok(());
    };
    let Some(spec) = tools.spec_for(&name) else {
        return Ok(());
    };
    if spec.kind == ToolKind::Custom {
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !item_id.is_empty() {
            custom_items.insert(item_id);
        }
        item["type"] = json!("custom_tool_call");
        item["name"] = json!(spec.name);
        if let Some(object) = item.as_object_mut() {
            object.remove("arguments");
            object.insert("input".into(), json!(""));
            if let Some(namespace) = &spec.namespace {
                object.insert("namespace".into(), json!(namespace));
            }
        }
    } else {
        item["name"] = json!(spec.name);
        if let Some(namespace) = &spec.namespace {
            item["namespace"] = json!(namespace);
        }
    }
    Ok(())
}

fn is_official_openai_responses_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "api.openai.com"
        || host == "chatgpt.com"
        || host.ends_with(".openai.com")
        || host.ends_with(".chatgpt.com")
}

/// OpenAI 家族或官方域名上的 Responses 端点原生兼容 Codex Responses 协议
/// （custom/namespaced 工具、text.verbosity、include 等）；中转站只有显式标注
/// `openai` 家族时才按原生兼容处理。
fn is_openai_responses_compatible(url: &str, family: ModelFamily) -> bool {
    is_official_openai_responses_url(url) || family == ModelFamily::OpenAi
}

fn prepare_responses_request(
    source: &Value,
    url: &str,
    model_id: &str,
    family: ModelFamily,
    owner: String,
) -> Result<(Value, ResponsesAdapter)> {
    let mut body = source.clone();
    let object = body
        .as_object_mut()
        .ok_or_else(|| Error::Protocol("Codex request must be an object".into()))?;
    object.insert("model".into(), json!(model_id));
    let compatible = is_openai_responses_compatible(url, family);
    // ChatGPT/Codex 桌面私有字段不属于公开 Responses 协议，任何上游都不转发。
    for key in ["client_metadata", "stream_options", "access_programs"] {
        object.remove(key);
    }

    let tools_for_rewrite = if !compatible {
        if let Some(Value::Object(text)) = object.get_mut("text") {
            text.remove("verbosity");
            if text.is_empty() {
                object.remove("text");
            }
        }
        if let Some(Value::Array(include)) = object.get_mut("include") {
            include.retain(|value| value.as_str() != Some("output.encrypted_content"));
        }
        let tools = ToolMap::parse(object.get("tools"))?;
        if !tools.declares("update_plan") {
            if let Some(instructions) = object.get("instructions").and_then(Value::as_str) {
                let stripped = strip_update_plan_instructions(instructions);
                object.insert("instructions".into(), json!(stripped));
            }
        }
        if tools.has_custom_or_namespaced_tools() {
            object.insert("tools".into(), json!(tools.responses_definitions()));
            if let Some(choice) = object.get("tool_choice").and_then(Value::as_object) {
                if matches!(
                    choice.get("type").and_then(Value::as_str),
                    Some("function" | "custom")
                ) {
                    let choice_val = Value::Object(choice.clone());
                    let mapped = tools.upstream_name_for_tool_choice(&choice_val)?;
                    object.insert(
                        "tool_choice".into(),
                        json!({"type": "function", "name": mapped}),
                    );
                }
            }
            Some(tools)
        } else {
            None
        }
    } else {
        None
    };

    if let Some(Value::Array(items)) = object.get_mut("input") {
        for item in items {
            let kind = item
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("message")
                .to_string();
            match kind.as_str() {
                "reasoning" => {
                    if let Some(original) = decode_responses(item, &owner)? {
                        item["encrypted_content"] = json!(original);
                    } else if item
                        .get("encrypted_content")
                        .and_then(Value::as_str)
                        .is_some_and(|raw| !raw.trim().is_empty())
                    {
                        let raw = item["encrypted_content"].as_str().unwrap_or("");
                        if raw.trim_start().starts_with(REPLAY_PREFIX) || !compatible {
                            if let Some(item_obj) = item.as_object_mut() {
                                item_obj.remove("encrypted_content");
                            }
                        }
                    }
                }
                "custom_tool_call" => {
                    if let Some(tools) = &tools_for_rewrite {
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                        let ns = item.get("namespace").and_then(Value::as_str);
                        let upstream = tools.upstream_name(name, ns);
                        let input_text = item.get("input").and_then(Value::as_str).unwrap_or("");
                        let arguments = serde_json::to_string(&json!({"input": input_text}))?;
                        if let Some(item_obj) = item.as_object_mut() {
                            item_obj.insert("type".into(), json!("function_call"));
                            item_obj.insert("name".into(), json!(upstream));
                            item_obj.insert("arguments".into(), json!(arguments));
                            item_obj.remove("input");
                            item_obj.remove("namespace");
                        }
                    }
                }
                "custom_tool_call_output" if tools_for_rewrite.is_some() => {
                    item["type"] = json!("function_call_output");
                }
                "function_call" => {
                    if let Some(tools) = &tools_for_rewrite {
                        if let Some(name) = item.get("name").and_then(Value::as_str) {
                            let ns = item.get("namespace").and_then(Value::as_str);
                            let upstream = tools.upstream_name(name, ns);
                            if let Some(item_obj) = item.as_object_mut() {
                                item_obj.insert("name".into(), json!(upstream));
                                item_obj.remove("namespace");
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok((
        body,
        ResponsesAdapter {
            owner,
            tools: tools_for_rewrite,
            custom_items: std::collections::HashSet::new(),
            project_reasoning_summary: !compatible,
            native_summary_items: std::collections::HashSet::new(),
            synthesized_summaries: std::collections::HashMap::new(),
        },
    ))
}

fn extract_upstream_error_meta(error: &Error) -> (Option<String>, Option<String>, Option<u64>) {
    let Error::UpstreamRejected {
        body,
        retry_after_secs,
        ..
    } = error
    else {
        return (None, None, None);
    };
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return (None, None, *retry_after_secs);
    };
    let detail = value.get("error").unwrap_or(&value);
    let error_code = detail
        .get("code")
        .and_then(Value::as_str)
        .map(str::to_string);
    let error_type = detail
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_string);
    let retry_after = detail
        .get("retry_after")
        .or_else(|| value.get("retry_after"))
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_f64().filter(|n| *n > 0.0).map(|n| n.ceil() as u64))
        })
        .or(*retry_after_secs);
    (error_code, error_type, retry_after)
}

/// Keep the provider's response identity and envelope, but replace externally controlled error text.
async fn normalize_failure_event(value: &mut Value, recorder: &CallRecorder, secret: &str) -> bool {
    let failed = matches!(
        value.get("type").and_then(Value::as_str),
        Some("error" | "response.failed")
    ) || value.get("error").is_some_and(|error| !error.is_null())
        || value.get("status").and_then(Value::as_str) == Some("failed")
        || value.pointer("/response/status").and_then(Value::as_str) == Some("failed");
    if !failed {
        return false;
    }
    redact_value(value, secret);
    let detail = value
        .pointer("/response/error")
        .or_else(|| value.get("error"))
        .cloned()
        .unwrap_or_else(|| json!({"message":value.get("message"),"code":value.get("code")}));
    let error = Error::Provider(format!("upstream stream rejected the request: {detail}"))
        .conversation(&recorder.call_id());
    if let Err(record_error) = recorder.failed(&error).await {
        tracing::warn!(error = %record_error.diagnostic_message(), "failed to record the upstream event error");
    }
    let summary = error.public_message();
    let mut report = json!({"code":"upstream_error","message":summary});
    // Preserve protocol error categories, never externally supplied prose in those fields.
    for field in ["code", "type"] {
        if let Some(text) = detail.get(field).and_then(Value::as_str).filter(|text| {
            text.len() <= 64
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        }) {
            report[field] = json!(text);
        }
    }
    if let Some(response) = value.get_mut("response").filter(|value| value.is_object()) {
        response["error"] = report;
    } else if value.get("error").is_some()
        || value.get("status").and_then(Value::as_str) == Some("failed")
    {
        value["error"] = report;
    }
    if value.get("message").is_some() || value["type"] == "error" {
        value["message"] = json!(summary);
    }
    true
}

fn redact_value(value: &mut Value, secret: &str) {
    if secret.is_empty() {
        return;
    }
    match value {
        Value::String(text) => *text = text.replace(secret, "[REDACTED]"),
        Value::Array(items) => items.iter_mut().for_each(|item| redact_value(item, secret)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|item| redact_value(item, secret)),
        _ => {}
    }
}

/// Success bodies must be complete to parse; rejected bodies are bounded in the shared sender.
const SUCCESS_BODY_LIMIT: usize = 64 * 1024 * 1024;

fn take_chunk(body: &mut Vec<u8>, chunk: &[u8], limit: usize) -> Result<()> {
    if body.len().saturating_add(chunk.len()) > limit {
        return Err(Error::Provider(
            "Codex upstream response body exceeds size limit".into(),
        ));
    }
    body.extend_from_slice(chunk);
    Ok(())
}

async fn read_body(
    mut response: reqwest::Response,
    idle: Duration,
    cancellation: &tokio_util::sync::CancellationToken,
    limit: usize,
) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let chunk = tokio::select! {
            _=cancellation.cancelled()=>return Err(Error::Cancelled),
            result=tokio::time::timeout(idle,response.chunk())=>result.map_err(|_|Error::Timeout("Codex upstream response body idle timeout".into()))??,
        };
        let Some(chunk) = chunk else {
            break;
        };
        take_chunk(&mut body, &chunk, limit)?;
    }
    Ok(body)
}
async fn record_result<T>(result: Result<T>, recorder: &CallRecorder) -> Result<T> {
    if let Err(error) = &result {
        let recorded = if matches!(error, Error::Cancelled) {
            recorder.cancelled().await
        } else {
            recorder.failed(error).await
        };
        if let Err(record_error) = recorded {
            tracing::warn!(error = %record_error.diagnostic_message(), "failed to record the original Codex error");
        }
    }
    result
}

fn terminal_response(event: &Value) -> Option<&Value> {
    if matches!(
        event.get("type").and_then(Value::as_str),
        Some("response.completed" | "response.incomplete" | "response.failed")
    ) {
        event.get("response")
    } else {
        None
    }
}
fn sse_bytes(value: &Value) -> bytes::Bytes {
    format!(
        "event: {}\ndata: {}\n\n",
        value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("message"),
        value
    )
    .into()
}
async fn record_event(recorder: &CallRecorder, event: &Value) -> Result<()> {
    match event.get("type").and_then(Value::as_str) {
        Some("response.output_text.delta") => {
            recorder
                .event(&ModelEvent::TextDelta(
                    event
                        .get("delta")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                ))
                .await?
        }
        Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
            recorder
                .event(&ModelEvent::ThinkingDelta(
                    event
                        .get("delta")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                ))
                .await?
        }
        Some(
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta",
        ) => {
            recorder
                .event(&ModelEvent::ToolCallArgumentsDelta {
                    index: 0,
                    delta: String::new(),
                })
                .await?
        }
        Some("error") => {
            let error = Error::Provider(event.to_string());
            recorder.failed(&error).await?;
            return Err(error);
        }
        _ => {}
    }
    Ok(())
}
async fn record_response(
    recorder: &CallRecorder,
    response: &Value,
    provider: ProviderType,
) -> Result<()> {
    let usage = response.get("usage").unwrap_or(&Value::Null);
    let context_input = usage.get("input_tokens").and_then(Value::as_u64);
    let fresh_input = if provider == ProviderType::Anthropic {
        context_input.map(|input| {
            input
                .saturating_sub(
                    usage
                        .pointer("/input_tokens_details/cached_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                )
                .saturating_sub(
                    usage
                        .pointer("/input_tokens_details/cache_creation_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                )
        })
    } else {
        context_input
    };
    recorder
        .usage(Usage {
            input_tokens: fresh_input,
            context_input_tokens: context_input,
            output_tokens: usage.get("output_tokens").and_then(Value::as_u64),
            total_tokens: usage.get("total_tokens").and_then(Value::as_u64),
            cache_read_tokens: usage
                .pointer("/input_tokens_details/cached_tokens")
                .and_then(Value::as_u64),
            cache_write_tokens: usage
                .pointer("/input_tokens_details/cache_creation_tokens")
                .and_then(Value::as_u64),
            reasoning_tokens: usage
                .pointer("/output_tokens_details/reasoning_tokens")
                .and_then(Value::as_u64),
        })
        .await?;
    match response.get("status").and_then(Value::as_str) {
        Some("completed") => {
            let tool = response
                .get("output")
                .and_then(Value::as_array)
                .is_some_and(|a| {
                    a.iter().any(|v| {
                        matches!(
                            v.get("type").and_then(Value::as_str),
                            Some("function_call" | "custom_tool_call")
                        )
                    })
                });
            recorder
                .completed(if tool {
                    FinishReason::ToolUse
                } else {
                    FinishReason::Stop
                })
                .await
        }
        Some("incomplete") => recorder.completed(FinishReason::Length).await,
        _ => {
            let error = Error::Provider(format!(
                "Codex upstream returned no completed response: {response}"
            ));
            recorder.failed(&error).await?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 模型没有配置强度时，客户端界面里的占位值不进上游请求。
    #[test]
    fn a_placeholder_effort_is_never_sent_upstream() {
        for placeholder in ["none", "off", "disabled", "", "  "] {
            let mut source = json!({"input": "go", "reasoning": {"effort": placeholder}});
            normalize_reasoning(&mut source, None, false).unwrap();
            assert_eq!(source.get("reasoning"), None, "effort {placeholder:?}");
        }
    }

    /// 摘占位值只动 effort：同一 reasoning 对象里的其他字段继续转发。
    #[test]
    fn other_reasoning_fields_survive_placeholder_removal() {
        let mut source = json!({"reasoning": {"effort": "none", "summary": "auto"}});
        normalize_reasoning(&mut source, None, false).unwrap();
        assert_eq!(source["reasoning"], json!({"summary": "auto"}));
    }

    /// 原生兼容的 Responses 上游保留显式关闭（统一成 none），不能把字段删掉。
    #[test]
    fn explicitly_disabled_effort_is_preserved_as_none_for_compatible_responses() {
        for disabled in ["none", "off", "disabled"] {
            let mut source = json!({"reasoning": {"effort": disabled, "summary": "auto"}});
            normalize_reasoning(&mut source, None, true).unwrap();
            assert_eq!(source["reasoning"]["effort"], "none", "effort {disabled:?}");
            assert_eq!(source["reasoning"]["summary"], "auto");
        }
        // 模型默认 none 不是客户端显式关闭，仍按占位值摘除。
        let mut source = json!({"reasoning": {"summary": "auto"}});
        normalize_reasoning(&mut source, Some("none"), true).unwrap();
        assert!(source["reasoning"].get("effort").is_none());
        let mut source = json!({"reasoning": {"effort": "", "summary": "auto"}});
        normalize_reasoning(&mut source, None, true).unwrap();
        assert!(source["reasoning"].get("effort").is_none());
    }

    /// 显式客户端强度优先，只有未指定才使用模型默认值。
    #[test]
    fn the_client_effort_wins_over_the_configured_default() {
        let mut source = json!({"reasoning": {"effort": "low"}});
        normalize_reasoning(&mut source, Some(" high "), false).unwrap();
        assert_eq!(source["reasoning"]["effort"], "low");
        let mut source = json!({"input": "go"});
        normalize_reasoning(&mut source, Some("high"), false).unwrap();
        assert_eq!(source["reasoning"]["effort"], "high");
    }

    /// 没有配置强度时保留客户端可用的强度。
    #[test]
    fn the_client_effort_is_kept_when_no_effort_is_configured() {
        let mut source = json!({"reasoning": {"effort": " medium "}});
        normalize_reasoning(&mut source, Some(""), false).unwrap();
        assert_eq!(source["reasoning"]["effort"], "medium");
    }

    /// 畸形 reasoning 明确拒绝，而不是把上游必然拒绝的正文转出去。
    #[test]
    fn a_malformed_reasoning_field_is_rejected() {
        let mut source = json!({"reasoning": "none"});
        assert!(normalize_reasoning(&mut source, None, false).is_err());
        let mut source = json!({"reasoning": "low"});
        assert!(normalize_reasoning(&mut source, Some("high"), false).is_err());
    }

    #[test]
    fn openai_family_is_responses_compatible_on_third_party_relays() {
        assert!(is_openai_responses_compatible(
            "https://api.openai.com/v1/responses",
            ModelFamily::Default
        ));
        assert!(is_openai_responses_compatible(
            "https://relay.example.com/v1/responses",
            ModelFamily::OpenAi
        ));
        assert!(!is_openai_responses_compatible(
            "https://relay.example.com/v1/responses",
            ModelFamily::DeepSeek
        ));
        assert!(!is_openai_responses_compatible(
            "https://relay.example.com/v1/responses",
            ModelFamily::Default
        ));
    }

    #[test]
    fn oversized_success_bodies_are_refused_not_silently_truncated() {
        let mut body = b"1234".to_vec();
        assert!(take_chunk(&mut body, b"56", 5).is_err());
        assert_eq!(body, b"1234");
        take_chunk(&mut body, b"5", 5).unwrap();
        assert_eq!(body, b"12345");
    }

    #[test]
    fn third_party_responses_request_cleans_private_fields_rewrites_tools_and_isolates_reasoning() {
        let own_cipher = encode_responses("owner-a", "raw-upstream-cipher").unwrap();
        let other_cipher = encode_responses("owner-b", "wrong-owner-cipher").unwrap();
        let source = json!({
            "client_metadata": {"x-codex-turn": "1"},
            "stream_options": {"reasoning_summary_delivery": "auto"},
            "access_programs": ["codex"],
            "include": ["reasoning.encrypted_content", "output.encrypted_content"],
            "text": {"verbosity": "low", "format": {"type": "json_object"}},
            "instructions": "Base.\n\n## Planning\nUse update_plan.\n\n## Keep\nStay accurate.",
            "tools": [
                {"type": "custom", "name": "apply_patch", "description": "Patch files"},
                {"type": "namespace", "name": "ns", "tools": [{"type": "function", "name": "ping", "parameters": {"type": "object"}}]}
            ],
            "tool_choice": {"type": "custom", "name": "apply_patch"},
            "input": [
                {"type": "reasoning", "summary": [], "encrypted_content": own_cipher},
                {"type": "reasoning", "summary": [], "encrypted_content": other_cipher},
                {"type": "reasoning", "summary": [], "encrypted_content": "gAAAAAB-foreign-official"},
                {"type": "custom_tool_call", "call_id": "c1", "name": "apply_patch", "input": "*** Begin Patch"},
                {"type": "custom_tool_call_output", "call_id": "c1", "output": "ok"}
            ]
        });

        let (body, mut adapter) = prepare_responses_request(
            &source,
            "https://api.deepseek.com/v1/responses",
            "deepseek-chat",
            ModelFamily::DeepSeek,
            "owner-a".into(),
        )
        .unwrap();

        assert!(body.get("client_metadata").is_none());
        assert!(body.get("stream_options").is_none());
        assert!(body.get("access_programs").is_none());
        assert_eq!(body["text"], json!({"format": {"type": "json_object"}}));
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert!(!body["instructions"]
            .as_str()
            .unwrap()
            .contains("update_plan"));
        assert!(body["instructions"].as_str().unwrap().contains("## Keep"));
        assert_eq!(
            body["tools"],
            json!([
                {
                    "type": "function",
                    "name": "apply_patch",
                    "description": "Patch files",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "input": {"type": "string", "description": "Exact raw string input for the original Codex custom tool. Preserve the payload byte for byte."}
                        },
                        "required": ["input"]
                    }
                },
                {
                    "type": "function",
                    "name": "ns__ping",
                    "parameters": {"type": "object"}
                }
            ])
        );
        assert_eq!(
            body["tool_choice"],
            json!({"type": "function", "name": "apply_patch"})
        );
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["encrypted_content"], "raw-upstream-cipher");
        assert!(input[1].get("encrypted_content").is_none());
        assert!(input[2].get("encrypted_content").is_none());
        assert_eq!(input[3]["type"], "function_call");
        assert_eq!(input[3]["name"], "apply_patch");
        assert_eq!(input[4]["type"], "function_call_output");

        let added = adapter
            .rewrite_event(json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"id": "fc_1", "type": "function_call", "status": "in_progress", "call_id": "c2", "name": "apply_patch", "arguments": ""}
            }))
            .unwrap();
        assert_eq!(added[0]["item"]["type"], "custom_tool_call");
        let suppressed_delta = adapter
            .rewrite_event(json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "fc_1",
                "delta": "{\"input\":\"hi\"}"
            }))
            .unwrap();
        assert!(suppressed_delta.is_empty());

        let done_events = adapter
            .rewrite_event(json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {"id": "fc_1", "type": "function_call", "status": "completed", "call_id": "c2", "name": "apply_patch", "arguments": "{\"input\":\"*** End Patch\"}"}
            }))
            .unwrap();
        assert_eq!(
            done_events[0]["type"],
            "response.custom_tool_call_input.done"
        );
        assert_eq!(done_events[0]["input"], "*** End Patch");
        assert_eq!(done_events[1]["item"]["type"], "custom_tool_call");
        assert_eq!(done_events[1]["item"]["input"], "*** End Patch");

        let mut completed = json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "status": "completed",
                "output": [
                    {"id": "rs_1", "type": "reasoning", "summary": [], "encrypted_content": "new-upstream-cipher"},
                    {"id": "fc_2", "type": "function_call", "status": "completed", "call_id": "c3", "name": "ns__ping", "arguments": "{}"}
                ]
            }
        });
        completed = adapter.rewrite_event(completed).unwrap().pop().unwrap();
        let encoded_back = completed["response"]["output"][0]["encrypted_content"]
            .as_str()
            .unwrap();
        assert!(encoded_back.starts_with(REPLAY_PREFIX));
        assert_eq!(
            decode_responses(&completed["response"]["output"][0], "owner-a").unwrap(),
            Some("new-upstream-cipher".into())
        );
        assert_eq!(completed["response"]["output"][1]["name"], "ping");
        assert_eq!(completed["response"]["output"][1]["namespace"], "ns");
    }

    #[test]
    fn official_openai_responses_url_preserves_native_tools_and_unprefixed_reasoning() {
        let source = json!({
            "client_metadata": {"x": "1"},
            "tools": [{"type": "custom", "name": "apply_patch"}],
            "input": [{"type": "reasoning", "summary": [], "encrypted_content": "gAAAAAB-official"}]
        });
        let (body, adapter) = prepare_responses_request(
            &source,
            "https://api.openai.com/v1/responses",
            "gpt-6.2-sol",
            ModelFamily::Default,
            "owner-official".into(),
        )
        .unwrap();
        assert!(adapter.tools.is_none());
        assert!(body.get("client_metadata").is_none());
        assert_eq!(body["tools"], source["tools"]);
        assert_eq!(body["input"][0]["encrypted_content"], "gAAAAAB-official");
    }

    #[test]
    fn extract_upstream_error_meta_reads_code_type_and_retry_after() {
        let error = Error::UpstreamRejected {
            label: "Codex Responses".into(),
            status: 429,
            body: r#"{"error":{"message":"slow down","type":"rate_limit_error","code":"rate_limit_exceeded","retry_after":4.2}}"#.into(),
            retry_after_secs: Some(9),
        };
        let (code, kind, retry_after) = extract_upstream_error_meta(&error);
        assert_eq!(code.as_deref(), Some("rate_limit_exceeded"));
        assert_eq!(kind.as_deref(), Some("rate_limit_error"));
        assert_eq!(retry_after, Some(5));

        let header_only = Error::UpstreamRejected {
            label: "Codex Responses".into(),
            status: 429,
            body: "rate limited".into(),
            retry_after_secs: Some(15),
        };
        let (code, kind, retry_after) = extract_upstream_error_meta(&header_only);
        assert!(code.is_none());
        assert!(kind.is_none());
        assert_eq!(retry_after, Some(15));
    }

    #[test]
    fn third_party_responses_reasoning_text_projects_summary_events_and_item_summary() {
        let source = json!({"input": "solve puzzle"});
        let (_body, mut adapter) = prepare_responses_request(
            &source,
            "https://api.deepseek.com/v1/responses",
            "deepseek-chat",
            ModelFamily::DeepSeek,
            "owner-ds".into(),
        )
        .unwrap();

        let delta1 = adapter
            .rewrite_event(json!({
                "type": "response.reasoning_text.delta",
                "item_id": "rs_1",
                "output_index": 0,
                "content_index": 0,
                "delta": "step 1 "
            }))
            .unwrap();
        assert_eq!(delta1.len(), 3);
        assert_eq!(delta1[0]["type"], "response.reasoning_summary_part.added");
        assert_eq!(delta1[1]["type"], "response.reasoning_summary_text.delta");
        assert_eq!(delta1[1]["delta"], "step 1 ");
        assert_eq!(delta1[2]["type"], "response.reasoning_text.delta");

        let delta2 = adapter
            .rewrite_event(json!({
                "type": "response.reasoning_text.delta",
                "item_id": "rs_1",
                "output_index": 0,
                "content_index": 0,
                "delta": "step 2"
            }))
            .unwrap();
        assert_eq!(delta2.len(), 2);
        assert_eq!(delta2[0]["type"], "response.reasoning_summary_text.delta");
        assert_eq!(delta2[0]["delta"], "step 2");
        assert_eq!(delta2[1]["type"], "response.reasoning_text.delta");

        let done = adapter
            .rewrite_event(json!({
                "type": "response.reasoning_text.done",
                "item_id": "rs_1",
                "output_index": 0,
                "content_index": 0,
                "text": "step 1 step 2"
            }))
            .unwrap();
        assert_eq!(done.len(), 3);
        assert_eq!(done[0]["type"], "response.reasoning_summary_text.done");
        assert_eq!(done[0]["text"], "step 1 step 2");
        assert_eq!(done[1]["type"], "response.reasoning_summary_part.done");
        assert_eq!(done[2]["type"], "response.reasoning_text.done");

        let item_done = adapter
            .rewrite_event(json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {"id": "rs_1", "type": "reasoning", "summary": [], "content": [{"type": "reasoning_text", "text": "step 1 step 2"}]}
            }))
            .unwrap();
        assert_eq!(item_done.len(), 1);
        assert_eq!(
            item_done[0]["item"]["summary"],
            json!([{"type": "summary_text", "text": "step 1 step 2"}])
        );

        let completed = adapter
            .rewrite_event(json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_ds",
                    "status": "completed",
                    "output": [
                        {"id": "rs_1", "type": "reasoning", "summary": []}
                    ]
                }
            }))
            .unwrap();
        assert_eq!(
            completed[0]["response"]["output"][0]["summary"],
            json!([{"type": "summary_text", "text": "step 1 step 2"}])
        );
    }

    #[test]
    fn third_party_responses_with_native_summary_do_not_duplicate_synthesized_events() {
        let source = json!({"input": "solve"});
        let (_body, mut adapter) = prepare_responses_request(
            &source,
            "https://api.deepseek.com/v1/responses",
            "deepseek-chat",
            ModelFamily::DeepSeek,
            "owner-ds".into(),
        )
        .unwrap();

        let native = adapter
            .rewrite_event(json!({
                "type": "response.reasoning_summary_text.delta",
                "item_id": "rs_1",
                "output_index": 0,
                "summary_index": 0,
                "delta": "native summary"
            }))
            .unwrap();
        assert_eq!(native.len(), 1);

        let raw = adapter
            .rewrite_event(json!({
                "type": "response.reasoning_text.delta",
                "item_id": "rs_1",
                "output_index": 0,
                "content_index": 0,
                "delta": "raw reasoning"
            }))
            .unwrap();
        assert_eq!(raw.len(), 1);
        assert_eq!(raw[0]["type"], "response.reasoning_text.delta");
    }

    #[test]
    fn official_openai_responses_url_does_not_synthesize_summary_events() {
        let source = json!({"input": "solve"});
        let (_body, mut adapter) = prepare_responses_request(
            &source,
            "https://api.openai.com/v1/responses",
            "gpt-6.2-sol",
            ModelFamily::Default,
            "owner-official".into(),
        )
        .unwrap();

        let raw = adapter
            .rewrite_event(json!({
                "type": "response.reasoning_text.delta",
                "item_id": "rs_1",
                "output_index": 0,
                "content_index": 0,
                "delta": "raw"
            }))
            .unwrap();
        assert_eq!(raw.len(), 1);
        assert_eq!(raw[0]["type"], "response.reasoning_text.delta");
    }

    #[test]
    fn openai_family_relay_preserves_native_responses_options_while_dropping_private_fields() {
        let source = json!({
            "client_metadata": {"x": "1"},
            "stream_options": {"reasoning_summary_delivery": "auto"},
            "access_programs": ["codex"],
            "text": {"verbosity": "high", "format": {"type": "json_object"}},
            "include": ["reasoning.encrypted_content", "output.encrypted_content"],
            "instructions": "Base.\n\n## Planning\nUse update_plan.",
            "tools": [
                {"type": "custom", "name": "apply_patch", "description": "Patch files"},
                {"type": "function", "name": "strict_fn", "strict": true, "parameters": {"type": "object"}}
            ],
            "tool_choice": {"type": "custom", "name": "apply_patch"},
            "input": [
                {"type": "reasoning", "summary": [], "encrypted_content": "gAAAAAB-foreign"},
                {"type": "custom_tool_call", "call_id": "c1", "name": "apply_patch", "input": "*** Begin Patch"}
            ]
        });
        let (body, adapter) = prepare_responses_request(
            &source,
            "https://relay.example.com/v1/responses",
            "gpt-6.2-sol",
            ModelFamily::OpenAi,
            "owner-openai".into(),
        )
        .unwrap();
        assert!(adapter.tools.is_none());
        assert!(body.get("client_metadata").is_none());
        assert!(body.get("stream_options").is_none());
        assert!(body.get("access_programs").is_none());
        assert_eq!(body["text"]["verbosity"], "high");
        assert_eq!(body["text"]["format"], source["text"]["format"]);
        assert_eq!(body["include"], source["include"]);
        assert_eq!(body["instructions"], source["instructions"]);
        assert_eq!(body["tools"], source["tools"]);
        assert_eq!(body["tool_choice"], source["tool_choice"]);
        assert_eq!(body["input"][0]["encrypted_content"], "gAAAAAB-foreign");
        assert_eq!(body["input"][1]["type"], "custom_tool_call");
    }
}
