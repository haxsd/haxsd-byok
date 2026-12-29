//! Claude 同协议原生透传：
//!
//! 客户端与上游都是 Anthropic Messages 协议时，只做最小改名（替换 `model`、必要时的
//! `max_tokens` 兜底/夹取、额外参数合并、跨协议 `redacted_thinking` 清理与中途 system
//! 兼容），其余字段、请求头与响应字节 1:1 透传；旁路只负责记录观测指标。

use std::time::Duration;

use axum::{
    body::{Body, Bytes},
    http::{header, HeaderMap, HeaderValue},
    response::{IntoResponse, Response},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::{
    model::{
        anthropic_fallback_max_output_tokens, CallClient, CallPurpose, ModelConfig, NewLlmCall,
        ProviderType, Usage,
    },
    network::OutboundClient,
    provider::{
        anthropic_usage, beta_header, custom_headers, effort_fallback::EffortField,
        merge_extra_params, merge_usage, redact_url, render_extra_params,
        trailing_turn_supports_thinking, CallRecorder, CancelOnDrop, FinishReason, ModelEvent,
    },
    store::VisionSettings,
    upstream::{self, JsonRequest, UpstreamCall},
    Error,
};

use super::{
    gateway::{client_anthropic_beta, set_request_id, ActiveRequest, ClaudeGateway},
    messages, models, ApiError, ClaudeSettings,
};

const MAX_RESPONSE_BODY: usize = 24 * 1024 * 1024;
const MAX_SIDE_PARSER_BUFFER: usize = 2 * 1024 * 1024;
const CROSS_REPLAY_B64_PREFIX: &str = "aGF4c2Qtb3BlbmFp";
const OPERATOR_NOTE: &str = "[operator note from the client]";

/// 解析目标模型；只有 Anthropic 协议内置模型且无需网关视觉降级时才返回 `Some`。
pub(super) async fn resolve_target(
    gateway: &ClaudeGateway,
    settings: &ClaudeSettings,
    body: &Value,
) -> Result<Option<ModelConfig>, ApiError> {
    let requested = body.get("model").and_then(Value::as_str).unwrap_or("");
    let model = models::resolve(gateway.store(), settings, requested).await?;
    if model.provider_type() != ProviderType::Anthropic
        || model
            .model_hash
            .starts_with(crate::plugin::ADAPTER_ID_PREFIX)
    {
        return Ok(None);
    }
    if !model.supports_images
        && body_has_image(body)
        && matches!(
            gateway
                .store()
                .vision_settings()
                .await
                .map_err(|error| ApiError::from_error(&error))?,
            VisionSettings::Model { .. }
        )
    {
        return Ok(None);
    }
    Ok(Some(model))
}

pub(super) async fn forward(
    gateway: &ClaudeGateway,
    headers: &HeaderMap,
    body: &Value,
    model: &ModelConfig,
    cancellation: CancellationToken,
    request_id: &str,
    active: ActiveRequest,
) -> Response {
    match forward_inner(
        gateway,
        headers,
        body,
        model,
        cancellation,
        request_id,
        active,
    )
    .await
    {
        Ok(response) => response,
        Err(error) => {
            gateway.record_error_for_passthrough(Some(error.message.clone()));
            error.into_response()
        }
    }
}

async fn forward_inner(
    gateway: &ClaudeGateway,
    headers: &HeaderMap,
    body: &Value,
    model: &ModelConfig,
    cancellation: CancellationToken,
    request_id: &str,
    active: ActiveRequest,
) -> Result<Response, ApiError> {
    let outgoing = body
        .as_object()
        .ok_or_else(|| ApiError::invalid("request body must be a JSON object"))?
        .clone();
    let mut outgoing_value = Value::Object(outgoing);
    outgoing_value["model"] = Value::String(model.model_id.clone());

    let thinking_enabled = matches!(
        outgoing_value
            .pointer("/thinking/type")
            .and_then(Value::as_str),
        Some("enabled" | "adaptive")
    );
    let client_max_tokens = outgoing_value
        .get("max_tokens")
        .and_then(Value::as_u64)
        .filter(|tokens| *tokens > 0);
    let (effective_max_tokens, max_tokens_fallback) = match model.max_output_tokens() {
        Some(limit) => (
            Some(client_max_tokens.map_or(limit, |value| value.min(limit))),
            false,
        ),
        None => match client_max_tokens {
            Some(value) => (Some(value), false),
            None => (
                Some(anthropic_fallback_max_output_tokens(
                    &model.model_id,
                    thinking_enabled,
                )),
                true,
            ),
        },
    };
    if let Some(max_tokens) = effective_max_tokens {
        outgoing_value["max_tokens"] = json!(max_tokens);
    }
    let thinking_disabled_by_budget =
        clamp_thinking_budget(&mut outgoing_value, effective_max_tokens);

    let stripped_cross_protocol_thinking =
        clean_cross_protocol_redacted_thinking(&mut outgoing_value);
    normalize_mid_system_messages(&mut outgoing_value);
    let missing_replay_signature = stripped_cross_protocol_thinking
        && suppress_thinking_without_replay_signature(&mut outgoing_value);

    let call_id = format!("claude-{}", uuid::Uuid::new_v4());
    let conversation_id = outgoing_value
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get("user_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| format!("claude:{value}"))
        .unwrap_or_else(|| call_id.clone());

    let rendered_extra = render_extra_params(model.extra_params(), &conversation_id);
    merge_extra_params(&mut outgoing_value, &rendered_extra)
        .map_err(|error| ApiError::from_error(&error))?;
    let mut extra_headers = if model.custom_headers_enabled {
        custom_headers(&model.custom_headers, &conversation_id)
            .map_err(|error| ApiError::from_error(&error))?
    } else {
        HeaderMap::new()
    };
    // 自定义头保留 authorization / x-api-key / cookie：部分中转站靠它们覆盖鉴权；
    // 只清掉 hop-by-hop 与由 reqwest 自动计算的头。
    for name in ["host", "connection", "content-length", "transfer-encoding"] {
        extra_headers.remove(name);
    }
    let custom_api_key = extra_headers.contains_key("x-api-key");

    let request_url = model
        .request_url()
        .map_err(|error| ApiError::from_error(&error))?;
    let stream = outgoing_value
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reasoning_effort = outgoing_value
        .pointer("/output_config/effort")
        .and_then(Value::as_str)
        .map(String::from);
    let message_count = outgoing_value
        .get("messages")
        .and_then(Value::as_array)
        .map_or(1, Vec::len);
    let tool_count = outgoing_value
        .get("tools")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    let request_timeout = gateway.request_timeout();
    let idle_timeout = gateway.stream_idle_timeout();
    let outbound = match OutboundClient::provider(gateway.clients().clone(), request_timeout).await
    {
        Ok(outbound) => outbound,
        Err(error) => {
            let (api, message) = sanitized_error(error, &call_id);
            gateway.record_error_for_passthrough(Some(message));
            return Err(api);
        }
    };

    let recorder = CallRecorder::start(
        gateway.store().clone(),
        NewLlmCall {
            purpose: CallPurpose::Chat,
            client_source: CallClient::Claude,
            call_id: call_id.clone(),
            run_id: call_id.clone(),
            conversation_id,
            provider_call_index: 0,
            model_hash: model.model_hash.clone(),
            provider_type: ProviderType::Anthropic,
            provider_url: redact_url(&request_url),
            request_type: ProviderType::Anthropic,
            request_url: redact_url(&request_url),
            model_id: model.model_id.clone(),
            display_name: model.display_name.clone(),
            reasoning_effort,
            fast: false,
            message_count,
            tool_count,
            detailed: false,
        },
    )
    .await
    .map_err(|error| ApiError::from_error(&error))?;
    if max_tokens_fallback {
        recorder.record_max_tokens_fallback();
    }
    if thinking_disabled_by_budget {
        recorder.record_thinking_degraded("budget_exceeds_max_tokens");
    }
    if missing_replay_signature {
        recorder.record_thinking_degraded("missing_replay_signature");
    }
    let guard = recorder.cancel_on_drop();

    let beta = client_anthropic_beta(headers);
    let anthropic_version = headers
        .get("anthropic-version")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "2023-06-01".into());
    let mut static_headers = vec![
        ("content-type", "application/json"),
        ("anthropic-version", anthropic_version.as_str()),
    ];
    if let Some(beta) = beta.as_deref() {
        static_headers.push(("anthropic-beta", beta));
    }
    let request_headers = recorded_headers_json(&static_headers, &extra_headers);
    if let Err(error) = recorder.request(request_headers, &outgoing_value).await {
        tracing::warn!(call_id = %call_id, %error, "failed to record passthrough request");
    }

    let response = match upstream::send_json(
        &UpstreamCall {
            label: "Anthropic",
            model: &model.model_id,
            url: &request_url,
        },
        &outbound,
        JsonRequest {
            body: &mut outgoing_value,
            effort: EffortField::Anthropic,
            timeout: request_timeout,
        },
        |client, body| {
            let mut client = client
                .post(&request_url)
                .header("anthropic-version", anthropic_version.as_str())
                .headers(beta_header(beta.as_deref()))
                .headers(extra_headers.clone());
            if !custom_api_key {
                client = client.header("x-api-key", model.api_key.as_str());
            }
            client.json(body)
        },
        &cancellation,
        Some(&recorder),
    )
    .await
    {
        Ok(Some(response)) => response,
        Ok(None) => {
            let _ = recorder.cancelled().await;
            return Err(ApiError::from_error(&Error::Cancelled));
        }
        Err(error) => {
            let _ = recorder.failed(&error).await;
            let (api, message) = sanitized_error(error, &call_id);
            gateway.record_error_for_passthrough(Some(message));
            return Err(api);
        }
    };
    gateway.record_error_for_passthrough(None);

    let context = ResponseContext {
        request_id: request_id.to_owned(),
        active,
        guard,
        recorder,
        cancellation,
        idle_timeout,
    };
    if stream {
        Ok(stream_response(gateway, response, context))
    } else {
        non_stream_response(gateway, response, context).await
    }
}

struct ResponseContext {
    request_id: String,
    active: ActiveRequest,
    guard: CancelOnDrop,
    recorder: CallRecorder,
    cancellation: CancellationToken,
    idle_timeout: Duration,
}

fn stream_response(
    gateway: &ClaudeGateway,
    response: reqwest::Response,
    context: ResponseContext,
) -> Response {
    let ResponseContext {
        request_id,
        active,
        guard,
        recorder,
        cancellation,
        idle_timeout,
    } = context;
    let upstream_bytes = response.bytes_stream();
    let gateway_for_stream = gateway.clone();
    let ping = messages::sse_bytes(&json!({"type": "ping"}));
    let output = async_stream::stream! {
        let _active = active;
        let _guard = guard;
        let mut upstream_bytes = Box::pin(upstream_bytes);
        let mut parser = SseSideParser::default();
        let mut last_data_at = tokio::time::Instant::now();
        let mut finished = false;
        loop {
            if finished {
                break;
            }
            let remaining = idle_timeout.saturating_sub(last_data_at.elapsed());
            let tick = messages::PING_INTERVAL.min(remaining);
            let next = tokio::select! {
                _ = cancellation.cancelled() => {
                    let _ = recorder.cancelled().await;
                    break;
                }
                item = upstream_bytes.next() => item,
                _ = tokio::time::sleep(tick) => {
                    if parser.is_frame_boundary() {
                        yield Ok::<Bytes, std::convert::Infallible>(ping.clone());
                    }
                    if last_data_at.elapsed() >= idle_timeout {
                        let raw = Error::Timeout(format!(
                            "Anthropic passthrough stream idle timeout after {} seconds",
                            idle_timeout.as_secs()
                        ));
                        let _ = recorder.failed(&raw).await;
                        let (_, message) = sanitized_error(raw, &recorder.call_id());
                        gateway_for_stream.record_error_for_passthrough(Some(message.clone()));
                        if !parser.is_frame_boundary() {
                            yield Ok::<Bytes, std::convert::Infallible>(Bytes::from_static(b"\n\n"));
                        }
                        yield Ok::<Bytes, std::convert::Infallible>(messages::sse_bytes(&json!({
                            "type": "error",
                            "error": {"type": "api_error", "message": message}
                        })));
                        break;
                    }
                    continue;
                }
            };
            match next {
                Some(Ok(chunk)) => {
                    last_data_at = tokio::time::Instant::now();
                    if let Err(error) = recorder.response_chunk(&chunk).await {
                        tracing::warn!(%error, "failed to record passthrough response chunk");
                    }
                    if let Some(terminal) = parser.push(&chunk, &recorder).await {
                        finished = terminal;
                    }
                    if let Some(message) = parser.gateway_error.take() {
                        gateway_for_stream.record_error_for_passthrough(Some(message));
                    }
                    yield Ok::<Bytes, std::convert::Infallible>(chunk);
                }
                Some(Err(error)) => {
                    let raw = Error::Provider(format!(
                        "Anthropic passthrough response body failed: {error}"
                    ));
                    let _ = recorder.failed(&raw).await;
                    let (_, message) = sanitized_error(raw, &recorder.call_id());
                    gateway_for_stream.record_error_for_passthrough(Some(message.clone()));
                    if !parser.is_frame_boundary() {
                        yield Ok::<Bytes, std::convert::Infallible>(Bytes::from_static(b"\n\n"));
                    }
                    yield Ok::<Bytes, std::convert::Infallible>(messages::sse_bytes(&json!({
                        "type": "error",
                        "error": {"type": "api_error", "message": message}
                    })));
                    break;
                }
                None => {
                    if let Some(error) = parser.finish(&recorder).await {
                        let (_, message) = sanitized_error(error, &recorder.call_id());
                        gateway_for_stream.record_error_for_passthrough(Some(message));
                    }
                    if let Some(message) = parser.gateway_error.take() {
                        gateway_for_stream.record_error_for_passthrough(Some(message));
                    }
                    break;
                }
            }
        }
    };
    let mut response = (
        [
            (
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/event-stream"),
            ),
            (
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-cache"),
            ),
        ],
        Body::from_stream(output),
    )
        .into_response();
    set_request_id(&mut response, &request_id);
    response
}

async fn non_stream_response(
    gateway: &ClaudeGateway,
    response: reqwest::Response,
    context: ResponseContext,
) -> Result<Response, ApiError> {
    let ResponseContext {
        request_id,
        active,
        guard,
        recorder,
        cancellation,
        idle_timeout,
    } = context;
    let _active = active;
    let _guard = guard;
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    let mut failure = None;
    loop {
        let next = tokio::select! {
            _ = cancellation.cancelled() => {
                let _ = recorder.cancelled().await;
                return Err(ApiError::from_error(&Error::Cancelled));
            }
            result = tokio::time::timeout(idle_timeout, stream.next()) => match result {
                Ok(item) => item,
                Err(_) => {
                    let error = Error::Timeout(format!(
                        "Anthropic passthrough response idle timeout after {} seconds",
                        idle_timeout.as_secs()
                    ));
                    let _ = recorder.failed(&error).await;
                    let (api, message) = sanitized_error(error, &recorder.call_id());
                    gateway.record_error_for_passthrough(Some(message));
                    return Err(api);
                }
            },
        };
        match next {
            Some(Ok(chunk)) => {
                if bytes.len() + chunk.len() > MAX_RESPONSE_BODY {
                    let raw =
                        Error::Provider("Anthropic passthrough response exceeds body limit".into());
                    let _ = recorder.failed(&raw).await;
                    let (api, message) = sanitized_error(raw, &recorder.call_id());
                    gateway.record_error_for_passthrough(Some(message));
                    return Err(api);
                }
                bytes.extend_from_slice(&chunk);
            }
            Some(Err(error)) => {
                let raw = Error::Provider(format!(
                    "Anthropic passthrough response body failed: {error}"
                ));
                let _ = recorder.failed(&raw).await;
                let (api, message) = sanitized_error(raw, &recorder.call_id());
                failure = Some((api, message));
                break;
            }
            None => break,
        }
    }
    if let Some((api, message)) = failure {
        gateway.record_error_for_passthrough(Some(message));
        return Err(api);
    }
    if let Err(error) = recorder.response_chunk(&bytes).await {
        tracing::warn!(%error, "failed to record passthrough response body");
    }
    if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
        if value.get("type").and_then(Value::as_str) == Some("error") {
            let message = value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("Anthropic upstream returned an error payload");
            let raw = Error::Provider(format!("Anthropic error: {message}"));
            let _ = recorder.failed(&raw).await;
            let (_, safe) = sanitized_error(raw, &recorder.call_id());
            gateway.record_error_for_passthrough(Some(safe));
        } else {
            if let Some(usage) = value.get("usage") {
                let _ = recorder.usage(anthropic_usage(usage)).await;
            }
            if let Some(blocks) = value
                .get("content")
                .and_then(Value::as_array)
                .filter(|blocks| !blocks.is_empty())
            {
                let mut recorded_any = false;
                for (index, block) in blocks.iter().enumerate() {
                    match block.get("type").and_then(Value::as_str) {
                        Some("thinking") => {
                            if let Some(thinking) = block
                                .get("thinking")
                                .and_then(Value::as_str)
                                .filter(|text| !text.is_empty())
                            {
                                recorded_any = true;
                                let _ = recorder
                                    .event(&ModelEvent::ThinkingDelta(thinking.to_owned()))
                                    .await;
                            }
                        }
                        Some("text") => {
                            if let Some(text) = block
                                .get("text")
                                .and_then(Value::as_str)
                                .filter(|text| !text.is_empty())
                            {
                                recorded_any = true;
                                let _ = recorder
                                    .event(&ModelEvent::TextDelta(text.to_owned()))
                                    .await;
                            }
                        }
                        Some("tool_use") => {
                            let call_id = block.get("id").and_then(Value::as_str).unwrap_or("");
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                            recorded_any = true;
                            let _ = recorder
                                .event(&ModelEvent::ToolCallStart {
                                    index,
                                    call_id: call_id.into(),
                                    name: name.into(),
                                })
                                .await;
                        }
                        _ => {}
                    }
                }
                if !recorded_any {
                    let _ = recorder.event(&ModelEvent::TextStart).await;
                }
            }
            let finish = value
                .get("stop_reason")
                .and_then(Value::as_str)
                .map(finish_reason_from_stop)
                .unwrap_or(FinishReason::Stop);
            let _ = recorder.completed(finish).await;
        }
    } else {
        let _ = recorder.completed(FinishReason::Stop).await;
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let mut response = (headers, Body::from(bytes)).into_response();
    set_request_id(&mut response, &request_id);
    Ok(response)
}

fn recorded_headers_json(defaults: &[(&str, &str)], custom: &HeaderMap) -> Value {
    let mut object = serde_json::Map::new();
    for (name, value) in defaults {
        object.insert((*name).into(), (*value).into());
    }
    for (name, value) in custom {
        if crate::model::is_sensitive_header(name.as_str()) {
            continue;
        }
        if let Ok(value) = value.to_str() {
            object.insert(name.as_str().into(), value.into());
        }
    }
    Value::Object(object)
}

fn finish_reason_from_stop(stop_reason: &str) -> FinishReason {
    match stop_reason {
        "tool_use" => FinishReason::ToolUse,
        "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
        _ => FinishReason::Stop,
    }
}

fn body_has_image(body: &Value) -> bool {
    fn walk(value: &Value) -> bool {
        match value {
            Value::Object(object) => {
                if object.get("type").and_then(Value::as_str) == Some("image") {
                    return true;
                }
                object.values().any(walk)
            }
            Value::Array(items) => items.iter().any(walk),
            _ => false,
        }
    }
    body.get("messages").is_some_and(walk)
}

fn is_cross_protocol_redacted_thinking(data: &str) -> bool {
    if data.starts_with(CROSS_REPLAY_B64_PREFIX) {
        return true;
    }
    STANDARD
        .decode(data)
        .is_ok_and(|raw| raw.starts_with(b"haxsd-openai-"))
}

fn sanitized_error(error: Error, reference: &str) -> (ApiError, String) {
    let code = error.code();
    let retry_after = error.retry_after_secs();
    let safe = error.conversation(reference);
    let message = safe.public_message();
    let mut api = ApiError::from_error(&safe);
    // `Conversation` 用稳定码而不是原始 Error 变体记录分类；这里按 code 恢复
    // 超时/流与网络的 504/502 与可重试性，上游 HTTP 状态由 `ApiError::from_error` 保留。
    match code {
        crate::error::code::TIMEOUT => {
            api.status = axum::http::StatusCode::GATEWAY_TIMEOUT;
            api.kind = "api_error";
            api.should_retry = true;
        }
        crate::error::code::STREAM | crate::error::code::NETWORK => {
            api.status = axum::http::StatusCode::BAD_GATEWAY;
            api.kind = "api_error";
            api.should_retry = true;
        }
        _ => {}
    }
    api.retry_after = retry_after;
    (api, message)
}

fn clamp_thinking_budget(body: &mut Value, max_tokens: Option<u64>) -> bool {
    if body.pointer("/thinking/type").and_then(Value::as_str) != Some("enabled") {
        return false;
    }
    if let Some(max_tokens) = max_tokens {
        if max_tokens <= 1024 {
            if let Some(object) = body.as_object_mut() {
                object.remove("thinking");
            }
            return true;
        }
        if let Some(budget) = body
            .pointer("/thinking/budget_tokens")
            .and_then(Value::as_u64)
        {
            let upper = max_tokens.saturating_sub(1);
            let clamped = budget.clamp(1024, upper.max(1024));
            if clamped != budget {
                body["thinking"]["budget_tokens"] = json!(clamped);
            }
        }
    }
    false
}

fn suppress_thinking_without_replay_signature(body: &mut Value) -> bool {
    let thinking = body.pointer("/thinking/type").and_then(Value::as_str);
    if !matches!(thinking, Some("enabled" | "adaptive")) {
        return false;
    }
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    if trailing_turn_supports_thinking(messages) {
        return false;
    }
    if let Some(object) = body.as_object_mut() {
        object.remove("thinking");
        if let Some(output_config) = object
            .get_mut("output_config")
            .and_then(Value::as_object_mut)
        {
            output_config.remove("effort");
            if output_config.is_empty() {
                object.remove("output_config");
            }
        }
    }
    true
}

fn clean_cross_protocol_redacted_thinking(body: &mut Value) -> bool {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return false;
    };
    let trailing_assistant_in_tool_loop = messages
        .iter()
        .rposition(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
        .filter(|&assistant_index| {
            !messages[assistant_index + 1..].iter().any(|message| {
                if message.get("role").and_then(Value::as_str) != Some("user") {
                    return false;
                }
                match message.get("content") {
                    Some(Value::String(text)) => !text.is_empty(),
                    Some(Value::Array(blocks)) => blocks.iter().any(|block| {
                        block.get("type").and_then(Value::as_str) != Some("tool_result")
                    }),
                    _ => false,
                }
            })
        });
    let mut stripped_trailing = false;
    for (index, message) in messages.iter_mut().enumerate() {
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let before = content.len();
        content.retain(|block| {
            if block.get("type").and_then(Value::as_str) != Some("redacted_thinking") {
                return true;
            }
            let remove = block
                .get("data")
                .and_then(Value::as_str)
                .is_some_and(is_cross_protocol_redacted_thinking);
            if remove && trailing_assistant_in_tool_loop == Some(index) {
                stripped_trailing = true;
            }
            !remove
        });
        // 整条 assistant 只剩被清掉的 redacted_thinking 时不能留空数组：上游会拒绝空 content。
        if before > 0 && content.is_empty() {
            content.push(json!({"type": "text", "text": "(thinking omitted)"}));
        }
    }
    stripped_trailing
}

fn text_blocks_of(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::String(text)) => {
            if text.is_empty() {
                Vec::new()
            } else {
                vec![json!({"type": "text", "text": text})]
            }
        }
        Some(Value::Array(blocks)) => blocks.clone(),
        _ => Vec::new(),
    }
}

fn has_tool_result_block(content: &Value) -> bool {
    content.as_array().is_some_and(|blocks| {
        blocks
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
    })
}

fn push_merged_user(messages: &mut Vec<Value>, mut message: Value) {
    let message_is_user = message.get("role").and_then(Value::as_str) == Some("user");
    if message_is_user {
        if let Some(previous) = messages.last_mut() {
            if previous.get("role").and_then(Value::as_str) == Some("user") {
                if !matches!(message.get("content"), Some(Value::Array(_))) {
                    let blocks = text_blocks_of(message.get("content"));
                    if let Some(object) = message.as_object_mut() {
                        object.insert("content".into(), Value::Array(blocks));
                    }
                }
                let mut combined = text_blocks_of(previous.get("content"));
                combined.extend(text_blocks_of(message.get("content")));
                if let Some(object) = previous.as_object_mut() {
                    object.insert("content".into(), Value::Array(combined));
                }
                return;
            }
        }
    }
    messages.push(message);
}

fn flush_system_as_user(pending: &mut Vec<Value>, messages: &mut Vec<Value>) {
    if pending.is_empty() {
        return;
    }
    let blocks: Vec<Value> = pending
        .drain(..)
        .filter_map(|message| text_of_content(message.get("content")))
        .filter(|text| !text.is_empty())
        .map(|text| json!({"type": "text", "text": format!("{OPERATOR_NOTE}\n{text}")}))
        .collect();
    if blocks.is_empty() {
        return;
    }
    push_merged_user(messages, json!({"role": "user", "content": blocks}));
}

fn normalize_mid_system_messages(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let has_system = messages
        .iter()
        .any(|message| message.get("role").and_then(Value::as_str) == Some("system"));
    if !has_system {
        return;
    }
    let mut leading_texts = Vec::new();
    let mut remaining = Vec::with_capacity(messages.len());
    let mut leading = true;
    let mut pending_system: Vec<Value> = Vec::new();
    for message in std::mem::take(messages) {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if role == "system" {
            if leading {
                if let Some(text) = text_of_content(message.get("content")) {
                    if !text.is_empty() {
                        leading_texts.push(text);
                    }
                }
            } else {
                pending_system.push(message);
            }
            continue;
        }
        leading = false;
        let is_tool_result = message.get("content").is_some_and(has_tool_result_block);
        if role == "user" && !is_tool_result {
            flush_system_as_user(&mut pending_system, &mut remaining);
            push_merged_user(&mut remaining, message);
            continue;
        }
        if is_tool_result {
            // tool_result 块必须保持在 content 首位；operator note 跟在它后面。
            push_merged_user(&mut remaining, message);
            flush_system_as_user(&mut pending_system, &mut remaining);
            continue;
        }
        flush_system_as_user(&mut pending_system, &mut remaining);
        push_merged_user(&mut remaining, message);
    }
    flush_system_as_user(&mut pending_system, &mut remaining);
    *messages = remaining;
    if !leading_texts.is_empty() {
        append_leading_system(body, leading_texts);
    }
}

fn append_leading_system(body: &mut Value, texts: Vec<String>) {
    let blocks: Vec<Value> = texts
        .into_iter()
        .map(|text| json!({"type": "text", "text": text}))
        .collect();
    match body.get_mut("system") {
        None | Some(Value::Null) => {
            body["system"] = Value::Array(blocks);
        }
        Some(Value::String(existing)) => {
            let mut combined = Vec::new();
            if !existing.is_empty() {
                combined.push(json!({"type": "text", "text": existing.clone()}));
            }
            combined.extend(blocks);
            body["system"] = Value::Array(combined);
        }
        Some(Value::Array(existing)) => {
            existing.extend(blocks);
        }
        Some(_) => {
            body["system"] = Value::Array(blocks);
        }
    }
}

fn text_of_content(content: Option<&Value>) -> Option<String> {
    match content {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Array(blocks)) => {
            let mut out = String::new();
            for block in blocks {
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(text);
                    }
                }
            }
            Some(out)
        }
        _ => None,
    }
}

#[derive(Default)]
struct SseSideParser {
    buffer: Vec<u8>,
    usage: Usage,
    stop_reason: Option<String>,
    overflowed: bool,
    gateway_error: Option<String>,
}

impl SseSideParser {
    fn is_frame_boundary(&self) -> bool {
        self.buffer.is_empty() && !self.overflowed
    }

    /// Returns `Some(true)` once a terminal event (`message_stop` or `error`) was observed.
    async fn push(&mut self, chunk: &[u8], recorder: &CallRecorder) -> Option<bool> {
        if self.overflowed {
            return None;
        }
        self.buffer.extend_from_slice(chunk);
        if self.buffer.len() > MAX_SIDE_PARSER_BUFFER {
            // 旁路解析不能无界占内存：超限后只停止观测，原始字节仍透传给客户端。
            self.buffer.clear();
            self.overflowed = true;
            return None;
        }
        let mut finished = false;
        while let Some((frame, consumed)) = next_sse_frame(&self.buffer) {
            self.buffer.drain(..consumed);
            if self.handle_frame(&frame, recorder).await {
                finished = true;
            }
        }
        finished.then_some(true)
    }

    async fn handle_frame(&mut self, frame: &[u8], recorder: &CallRecorder) -> bool {
        let text = String::from_utf8_lossy(frame);
        let mut event_name = None;
        let mut data_lines = Vec::new();
        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            if let Some(rest) = line.strip_prefix("event:") {
                event_name = Some(rest.trim().to_owned());
            } else if let Some(rest) = line.strip_prefix("data:") {
                data_lines.push(rest.trim_start().to_owned());
            }
        }
        if data_lines.is_empty() {
            return false;
        }
        let data = data_lines.join("\n");
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            return false;
        };
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .or(event_name.as_deref())
            .unwrap_or_default();
        match kind {
            "message_start" => {
                if let Some(usage) = value.pointer("/message/usage") {
                    merge_usage(&mut self.usage, anthropic_usage(usage));
                    if let Err(error) = recorder.usage(self.usage).await {
                        tracing::warn!(%error, "failed to record passthrough usage");
                    }
                }
            }
            "content_block_start" => {
                let block = value.get("content_block").unwrap_or(&Value::Null);
                match block.get("type").and_then(Value::as_str) {
                    Some("thinking") => {
                        let _ = recorder.event(&ModelEvent::ThinkingStart).await;
                        if let Some(thinking) = block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                        {
                            let _ = recorder
                                .event(&ModelEvent::ThinkingDelta(thinking.to_owned()))
                                .await;
                        }
                    }
                    Some("text") => {
                        let _ = recorder.event(&ModelEvent::TextStart).await;
                        if let Some(text) = block
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                        {
                            let _ = recorder
                                .event(&ModelEvent::TextDelta(text.to_owned()))
                                .await;
                        }
                    }
                    Some("tool_use") => {
                        let call_id = block.get("id").and_then(Value::as_str).unwrap_or("");
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                        let _ = recorder
                            .event(&ModelEvent::ToolCallStart {
                                index: value.get("index").and_then(Value::as_u64).unwrap_or(0)
                                    as usize,
                                call_id: call_id.into(),
                                name: name.into(),
                            })
                            .await;
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let delta = value.get("delta").unwrap_or(&Value::Null);
                match delta.get("type").and_then(Value::as_str) {
                    Some("thinking_delta") => {
                        if let Some(thinking) = delta.get("thinking").and_then(Value::as_str) {
                            let _ = recorder
                                .event(&ModelEvent::ThinkingDelta(thinking.to_owned()))
                                .await;
                        }
                    }
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            let _ = recorder
                                .event(&ModelEvent::TextDelta(text.to_owned()))
                                .await;
                        }
                    }
                    Some("input_json_delta") => {
                        let index =
                            value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let partial = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let _ = recorder
                            .event(&ModelEvent::ToolCallArgumentsDelta {
                                index,
                                delta: partial,
                            })
                            .await;
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(usage) = value.get("usage") {
                    merge_usage(&mut self.usage, anthropic_usage(usage));
                    if let Err(error) = recorder.usage(self.usage).await {
                        tracing::warn!(%error, "failed to record passthrough usage");
                    }
                }
                if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(reason.to_owned());
                }
            }
            "message_stop" => {
                let finish = self
                    .stop_reason
                    .as_deref()
                    .map(finish_reason_from_stop)
                    .unwrap_or(FinishReason::Stop);
                let _ = recorder.completed(finish).await;
                return true;
            }
            "error" => {
                let message = value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic upstream returned an error event");
                let raw = Error::Provider(format!("Anthropic error: {message}"));
                let _ = recorder.failed(&raw).await;
                let safe = raw.conversation(&recorder.call_id());
                self.gateway_error = Some(safe.public_message());
                return true;
            }
            _ => {}
        }
        false
    }

    async fn finish(&mut self, recorder: &CallRecorder) -> Option<Error> {
        if self.overflowed {
            // 已停止旁路解析：原始字节已全部透传，只收尾不留协议错误。
            if !recorder.is_finished() {
                let _ = recorder.completed(FinishReason::Stop).await;
            }
            return None;
        }
        if !self.buffer.is_empty() {
            let leftover = std::mem::take(&mut self.buffer);
            let _ = self.handle_frame(&leftover, recorder).await;
        }
        if recorder.is_finished() {
            return None;
        }
        let error =
            Error::Provider("Anthropic passthrough stream ended without message_stop".into());
        let _ = recorder.failed(&error).await;
        Some(error)
    }
}

fn next_sse_frame(buffer: &[u8]) -> Option<(Vec<u8>, usize)> {
    let crlf = buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| (index, 4));
    let lf = buffer
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|index| (index, 2));
    let (index, delimiter_len) = match (crlf, lf) {
        (Some(left), Some(right)) => {
            if left.0 <= right.0 {
                left
            } else {
                right
            }
        }
        (Some(found), None) | (None, Some(found)) => found,
        (None, None) => return None,
    };
    let end = index + delimiter_len;
    Some((buffer[..end].to_vec(), end))
}

impl ClaudeGateway {
    pub(super) fn record_error_for_passthrough(&self, error: Option<String>) {
        self.record_error(error);
    }
}
