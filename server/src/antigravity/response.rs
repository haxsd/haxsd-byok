//! 宿主 `ModelEvent` 到 Gemini `GenerateContentResponse` 的转换。

use std::collections::BTreeMap;

use axum::http::StatusCode;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

use crate::model::{encode_replay_token, ProviderReplayState, Usage};
use crate::provider::{FinishReason, ModelEvent};

use super::wire::{Candidate, Content, FunctionCall, GenerateContentResponse, Part, UsageMetadata};

pub struct GeminiResponseState {
    text: String,
    thinking: String,
    thinking_signature: Option<String>,
    replay_state: Option<ProviderReplayState>,
    tools: BTreeMap<usize, ToolAccumulator>,
    usage: Option<Usage>,
    finish: FinishReason,
    response_id: Option<String>,
}

struct ToolAccumulator {
    call_id: String,
    name: String,
    arguments: String,
}

impl Default for GeminiResponseState {
    fn default() -> Self {
        Self {
            text: String::new(),
            thinking: String::new(),
            thinking_signature: None,
            replay_state: None,
            tools: BTreeMap::new(),
            usage: None,
            finish: FinishReason::Stop,
            response_id: None,
        }
    }
}

impl GeminiResponseState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 流式响应：文本/思考立即变成 chunk；工具参数在 `finish` 时一次性发出。
    pub fn apply(&mut self, event: ModelEvent) -> Vec<GenerateContentResponse> {
        match event {
            ModelEvent::Start { model_call_id } => {
                if !model_call_id.is_empty() {
                    self.response_id = Some(model_call_id);
                }
                Vec::new()
            }
            ModelEvent::TextDelta(text) if !text.is_empty() => {
                self.text.push_str(&text);
                vec![self.chunk(vec![Part {
                    text: Some(text),
                    ..Default::default()
                }])]
            }
            ModelEvent::ThinkingDelta(text) if !text.is_empty() => {
                self.thinking.push_str(&text);
                vec![self.chunk(vec![Part {
                    text: Some(text),
                    thought: Some(true),
                    ..Default::default()
                }])]
            }
            ModelEvent::ToolCallStart {
                index,
                call_id,
                name,
            } => {
                self.tools.insert(
                    index,
                    ToolAccumulator {
                        call_id,
                        name,
                        arguments: String::new(),
                    },
                );
                Vec::new()
            }
            ModelEvent::ToolCallArgumentsDelta { index, delta } => {
                if let Some(tool) = self.tools.get_mut(&index) {
                    tool.arguments.push_str(&delta);
                }
                Vec::new()
            }
            ModelEvent::Usage(usage) => {
                self.usage = Some(usage);
                Vec::new()
            }
            ModelEvent::Done(reason) => {
                self.finish = reason;
                Vec::new()
            }
            ModelEvent::ThinkingSignature(signature) if !signature.is_empty() => {
                self.thinking_signature = Some(signature);
                Vec::new()
            }
            ModelEvent::ProviderReplayState(state) => {
                self.replay_state = Some(match self.replay_state.take() {
                    Some(existing) => existing.merged_with(state),
                    None => state,
                });
                Vec::new()
            }
            ModelEvent::TextDelta(_)
            | ModelEvent::ThinkingDelta(_)
            | ModelEvent::TextStart
            | ModelEvent::TextEnd
            | ModelEvent::ThinkingStart
            | ModelEvent::ThinkingEnd
            | ModelEvent::ThinkingSignature(_)
            | ModelEvent::ToolCallEnd { .. }
            | ModelEvent::ContextManagement(_)
            | ModelEvent::StopSequence(_) => Vec::new(),
        }
    }

    /// 流式响应的收尾 chunk：工具调用、回放签名、结束原因与用量。
    pub fn finish(&mut self) -> Option<GenerateContentResponse> {
        let mut parts = self.tool_parts();
        if parts.is_empty() {
            if let Some(signature) = self.encoded_thought_signature() {
                parts.push(Part {
                    thought: Some(true),
                    thought_signature: Some(signature),
                    ..Default::default()
                });
            }
        }
        Some(GenerateContentResponse {
            candidates: vec![Candidate {
                content: Some(Content {
                    role: Some("model".into()),
                    parts,
                }),
                finish_reason: Some(finish_reason(self.finish).into()),
                index: 0,
                safety_ratings: None,
            }],
            usage_metadata: self.usage.as_ref().map(usage_metadata),
            model_version: None,
            response_id: self.response_id.clone(),
            prompt_feedback: None,
        })
    }

    /// 非流式响应：把累积的文本、思考、回放签名与工具调用合成一个候选。
    pub fn into_response(self) -> GenerateContentResponse {
        let encoded_signature = self.encoded_thought_signature();
        let tool_parts = self.tool_parts();
        let usage = self.usage.as_ref().map(usage_metadata);
        let response_id = self.response_id.clone();
        let finish = self.finish;
        let mut parts = Vec::new();
        let has_thinking = !self.thinking.trim().is_empty();
        if has_thinking {
            parts.push(Part {
                text: Some(self.thinking),
                thought: Some(true),
                thought_signature: if tool_parts.is_empty() {
                    encoded_signature.clone()
                } else {
                    None
                },
                ..Default::default()
            });
        } else if tool_parts.is_empty() {
            if let Some(signature) = encoded_signature {
                parts.push(Part {
                    thought: Some(true),
                    thought_signature: Some(signature),
                    ..Default::default()
                });
            }
        }
        if !self.text.is_empty() {
            parts.push(Part {
                text: Some(self.text),
                ..Default::default()
            });
        }
        parts.extend(tool_parts);
        GenerateContentResponse {
            candidates: vec![Candidate {
                content: Some(Content {
                    role: Some("model".into()),
                    parts,
                }),
                finish_reason: Some(finish_reason(finish).into()),
                index: 0,
                safety_ratings: None,
            }],
            usage_metadata: usage,
            model_version: None,
            response_id,
            prompt_feedback: None,
        }
    }

    fn chunk(&self, parts: Vec<Part>) -> GenerateContentResponse {
        GenerateContentResponse {
            candidates: vec![Candidate {
                content: Some(Content {
                    role: Some("model".into()),
                    parts,
                }),
                finish_reason: None,
                index: 0,
                safety_ratings: None,
            }],
            usage_metadata: None,
            model_version: None,
            response_id: self.response_id.clone(),
            prompt_feedback: None,
        }
    }

    fn encoded_thought_signature(&self) -> Option<String> {
        if let Some(state) = &self.replay_state {
            return Some(STANDARD.encode(encode_replay_token(state)));
        }
        if let Some(sig) = &self.thinking_signature {
            let state = ProviderReplayState {
                provider_kind: "anthropic".into(),
                value: json!({
                    "blocks": [{
                        "type": "thinking",
                        "thinking": self.thinking,
                        "signature": sig,
                    }]
                }),
            };
            return Some(STANDARD.encode(encode_replay_token(&state)));
        }
        None
    }

    fn tool_parts(&self) -> Vec<Part> {
        // 输出被截断时，最后一条工具调用的参数几乎必然是不完整的半截 JSON；上游
        // 客户端拿到它只会执行失败并回一段无法配对的工具结果。整轮按 MAX_TOKENS
        // 结束即可，不把截断的调用发给客户端。
        if self.finish == FinishReason::Length {
            return Vec::new();
        }
        let primary_signature = self.encoded_thought_signature();
        let mut emitted = 0usize;
        self.tools
            .values()
            .filter(|tool| !tool.name.trim().is_empty())
            .filter_map(|tool| {
                // 参数解析失败（半截 JSON）或不是对象（数组/标量）时丢弃该调用：
                // Gemini 的 `FunctionCall.args` 是 Struct，伪造 `__invalid_json` 只会
                // 让客户端把一个必然失败的调用当真执行。
                let args = parse_arguments(&tool.arguments)?;
                let thought_signature = if emitted == 0 {
                    primary_signature
                        .clone()
                        .unwrap_or_else(placeholder_signature)
                } else {
                    placeholder_signature()
                };
                emitted += 1;
                Some(Part {
                    function_call: Some(FunctionCall {
                        name: tool.name.clone(),
                        args: Some(args),
                        id: (!tool.call_id.is_empty()).then(|| tool.call_id.clone()),
                    }),
                    thought_signature: Some(thought_signature),
                    ..Default::default()
                })
            })
            .collect()
    }
}

/// 非流式 `generateContent`：把整轮事件折叠成一个完整响应。
///
/// 网关在 `ProviderStream` 上收集 `Ok` 事件后调用。非流式协议只有一个 JSON 对象，
/// 文本/思考/工具/用量都要出现在同一个候选里。
pub(crate) fn aggregate_events<I>(events: I) -> GenerateContentResponse
where
    I: IntoIterator<Item = ModelEvent>,
{
    let mut state = GeminiResponseState::new();
    for event in events {
        let _ = state.apply(event);
    }
    state.into_response()
}

/// 无 `alt=sse` 的 `streamGenerateContent`：Gemini REST 返回响应对象数组。
///
/// 与 SSE 路径同序：每个增量事件一个响应对象，`Done` 之后补收尾对象（工具调用、
/// 结束原因、用量）。`Done` 之后不再消费事件。
pub(crate) fn aggregate_chunks<I>(events: I) -> Vec<GenerateContentResponse>
where
    I: IntoIterator<Item = ModelEvent>,
{
    let mut state = GeminiResponseState::new();
    let mut chunks = Vec::new();
    for event in events {
        let done = matches!(event, ModelEvent::Done(_));
        chunks.extend(state.apply(event));
        if done {
            break;
        }
    }
    chunks.extend(state.finish());
    chunks
}

/// 工具参数归一化成 Gemini 的 `Struct`。`None` 表示该调用不可发布。
///
/// 空参数与 `null` 都表示"没有参数"，归一成 `{}`；数组、标量和非法 JSON 不是
/// Struct，不能靠编造字段糊过去，直接丢弃。
fn parse_arguments(raw: &str) -> Option<Value> {
    if raw.trim().is_empty() {
        return Some(json!({}));
    }
    match serde_json::from_str(raw).ok()? {
        Value::Object(fields) => Some(Value::Object(fields)),
        Value::Null => Some(json!({})),
        _ => None,
    }
}

/// Antigravity 要求工具调用带合法 base64 的 `thoughtSignature`；这是官方接受的占位值。
fn placeholder_signature() -> String {
    STANDARD.encode("skip_thought_signature_validator")
}

fn finish_reason(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop | FinishReason::ToolUse => "STOP",
        FinishReason::Length => "MAX_TOKENS",
    }
}

fn usage_metadata(usage: &Usage) -> UsageMetadata {
    let candidates = usage
        .output_tokens
        .map(|output| output.saturating_sub(usage.reasoning_tokens.unwrap_or(0)));
    let cached = usage.cache_read_tokens.unwrap_or(0);
    let prompt = usage
        .context_input_tokens
        .or(usage.input_tokens)
        .map(|prompt| prompt.max(cached));
    let total = usage
        .total_tokens
        .or_else(|| Some(prompt?.saturating_add(usage.output_tokens?)))
        .map(|total| {
            let accounted = prompt
                .unwrap_or_default()
                .saturating_add(usage.output_tokens.unwrap_or_default());
            total.max(accounted)
        });
    UsageMetadata {
        prompt_token_count: prompt,
        candidates_token_count: candidates,
        total_token_count: total,
        cached_content_token_count: usage.cache_read_tokens,
        thoughts_token_count: usage.reasoning_tokens,
        tool_use_prompt_token_count: None,
    }
}

/// Gemini 错误响应的 HTTP 状态、协议状态名与安全错误体。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GeminiErrorResponse {
    pub(crate) status: StatusCode,
    /// 协议状态名；`body.error.status` 已包含同一份值，保留字段供调用方/测试读取。
    #[allow(dead_code)]
    pub(crate) label: &'static str,
    pub(crate) body: Value,
}

/// 把 provider 失败分类成 Gemini 错误状态并生成安全错误体。
///
/// 分类依据只有真实 HTTP 状态与本地诊断文本：401 → UNAUTHENTICATED、
/// 429 → RESOURCE_EXHAUSTED、上下文超限 → INVALID_ARGUMENT、其余 → BAD_GATEWAY。
/// 客户端可见文本只取 `public_message()`，上游正文、请求 URL、密钥和请求头都不外泄。
pub(crate) fn error_response(error: &crate::Error) -> GeminiErrorResponse {
    let (status, label) = match error.upstream_status() {
        Some(401) => (StatusCode::UNAUTHORIZED, "UNAUTHENTICATED"),
        Some(429) => (StatusCode::TOO_MANY_REQUESTS, "RESOURCE_EXHAUSTED"),
        _ if is_context_overflow(error) => (StatusCode::BAD_REQUEST, "INVALID_ARGUMENT"),
        _ => (StatusCode::BAD_GATEWAY, "BAD_GATEWAY"),
    };
    let message = error.public_message();
    GeminiErrorResponse {
        status,
        label,
        body: json!({
            "error": {
                "code": status.as_u16(),
                "message": message,
                "status": label,
            }
        }),
    }
}

/// 上下文超限的本地判定词：provider 用自然语言报告，没有结构化字段可用。
///
/// 与 `run::compaction` 的词表保持同源语义；这里只用于错误分类，不参与预算计算。
fn is_context_overflow(error: &crate::Error) -> bool {
    const MARKERS: [&str; 8] = [
        "context_length_exceeded",
        "maximum context length",
        "context length exceeded",
        "context window exceeded",
        "model_context_window_exceeded",
        "prompt is too long",
        "exceeds the maximum context",
        "maximum context window",
    ];
    let message = error.diagnostic_message().to_ascii_lowercase();
    MARKERS.iter().any(|marker| message.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_events() -> Vec<ModelEvent> {
        vec![
            ModelEvent::Start {
                model_call_id: "call-1".into(),
            },
            ModelEvent::TextStart,
            ModelEvent::TextDelta("Hel".into()),
            ModelEvent::ThinkingDelta("why".into()),
            ModelEvent::TextDelta("lo".into()),
            ModelEvent::Usage(Usage {
                input_tokens: Some(10),
                output_tokens: Some(6),
                total_tokens: None,
                reasoning_tokens: Some(2),
                cache_read_tokens: Some(3),
                ..Usage::default()
            }),
            ModelEvent::Done(FinishReason::Stop),
        ]
    }

    #[test]
    fn folds_non_streaming_text_thinking_and_usage() {
        let mut state = GeminiResponseState::new();
        for event in text_events() {
            let _ = state.apply(event);
        }
        let response = state.into_response();
        let candidate = &response.candidates[0];
        assert_eq!(candidate.finish_reason.as_deref(), Some("STOP"));
        let parts = &candidate.content.as_ref().unwrap().parts;
        assert_eq!(parts[0].text.as_deref(), Some("why"));
        assert_eq!(parts[0].thought, Some(true));
        assert_eq!(parts[1].text.as_deref(), Some("Hello"));
        let usage = response.usage_metadata.unwrap();
        assert_eq!(usage.prompt_token_count, Some(10));
        assert_eq!(usage.candidates_token_count, Some(4));
        assert_eq!(usage.thoughts_token_count, Some(2));
        assert_eq!(usage.total_token_count, Some(16));
        assert_eq!(usage.cached_content_token_count, Some(3));
    }

    #[test]
    fn cached_input_tokens_are_included_in_prompt_and_total() {
        let usage = usage_metadata(&Usage {
            input_tokens: Some(10),
            context_input_tokens: Some(1_010),
            output_tokens: Some(20),
            total_tokens: Some(30),
            cache_read_tokens: Some(1_000),
            cache_write_tokens: Some(0),
            reasoning_tokens: Some(5),
        });
        assert_eq!(usage.prompt_token_count, Some(1_010));
        assert_eq!(
            usage.total_token_count,
            Some(1_030),
            "total must include cached input and never be smaller than prompt + candidates"
        );
        assert_eq!(usage.cached_content_token_count, Some(1_000));
    }

    #[test]
    fn streams_text_chunks_and_emits_tools_at_the_end() {
        let mut state = GeminiResponseState::new();
        let mut chunks = Vec::new();
        for event in text_events() {
            chunks.extend(state.apply(event));
        }
        assert_eq!(chunks.len(), 3);
        assert!(state
            .apply(ModelEvent::ToolCallStart {
                index: 0,
                call_id: "call-1".into(),
                name: "read".into(),
            })
            .is_empty());
        state.apply(ModelEvent::ToolCallArgumentsDelta {
            index: 0,
            delta: "{\"path\":\"a.txt\"}".into(),
        });
        state.apply(ModelEvent::Done(FinishReason::ToolUse));
        let final_chunk = state.finish().unwrap();
        let parts = &final_chunk.candidates[0].content.as_ref().unwrap().parts;
        let call = parts[0].function_call.as_ref().unwrap();
        assert_eq!(call.name, "read");
        assert_eq!(call.args.as_ref().unwrap()["path"], "a.txt");
        assert_eq!(
            parts[0].thought_signature.as_deref(),
            Some(placeholder_signature().as_str())
        );
    }

    #[test]
    fn maps_length_finish_reason() {
        let mut state = GeminiResponseState::new();
        state.apply(ModelEvent::Done(FinishReason::Length));
        assert_eq!(
            state.into_response().candidates[0].finish_reason.as_deref(),
            Some("MAX_TOKENS")
        );
    }

    /// 一轮工具调用：`args` 是每个调用的原始参数增量；`None` 表示没有参数增量。
    fn tool_events(finish: FinishReason, calls: &[(&str, Option<&str>)]) -> Vec<ModelEvent> {
        let mut events = Vec::new();
        for (index, (name, arguments)) in calls.iter().enumerate() {
            events.push(ModelEvent::ToolCallStart {
                index,
                call_id: format!("call-{index}"),
                name: (*name).into(),
            });
            if let Some(arguments) = arguments {
                events.push(ModelEvent::ToolCallArgumentsDelta {
                    index,
                    delta: (*arguments).into(),
                });
            }
        }
        events.push(ModelEvent::Done(finish));
        events
    }

    fn function_calls(response: &GenerateContentResponse) -> Vec<&FunctionCall> {
        response.candidates[0]
            .content
            .as_ref()
            .unwrap()
            .parts
            .iter()
            .filter_map(|part| part.function_call.as_ref())
            .collect()
    }

    #[test]
    fn drops_every_tool_call_when_the_output_is_truncated() {
        let events = tool_events(
            FinishReason::Length,
            &[
                ("read", Some("{\"path\":\"a.txt\"}")),
                ("grep", Some("{\"pattern\":\"half")),
            ],
        );
        let response = aggregate_events(events.clone());
        assert_eq!(
            response.candidates[0].finish_reason.as_deref(),
            Some("MAX_TOKENS")
        );
        assert!(
            function_calls(&response).is_empty(),
            "截断轮的工具参数不完整，整轮只回 MAX_TOKENS"
        );

        let mut state = GeminiResponseState::new();
        for event in events {
            state.apply(event);
        }
        let chunk = state.finish().unwrap();
        assert!(function_calls(&chunk).is_empty());
    }

    #[test]
    fn drops_unparseable_and_non_object_arguments_but_keeps_valid_calls() {
        let response = aggregate_events(tool_events(
            FinishReason::ToolUse,
            &[
                ("read", Some("{\"path\":\"a.txt\"}")),
                ("broken", Some("{\"path\":")),
                ("null_args", Some("null")),
                ("array_args", Some("[1,2]")),
            ],
        ));
        let calls = function_calls(&response);
        assert_eq!(
            calls
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>(),
            ["read", "null_args"],
            "半截 JSON 与数组参数不能发布"
        );
        assert_eq!(calls[0].args.as_ref().unwrap()["path"], "a.txt");
        assert_eq!(calls[1].args.as_ref().unwrap(), &json!({}));
        let serialized = serde_json::to_string(&response).unwrap();
        assert!(!serialized.contains("__invalid_json"));
    }

    #[test]
    fn a_missing_argument_delta_is_published_as_an_empty_object() {
        let response = aggregate_events(tool_events(FinishReason::ToolUse, &[("no_args", None)]));
        let calls = function_calls(&response);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].args.as_ref().unwrap(), &json!({}));
    }

    #[test]
    fn folds_events_into_one_non_streaming_response() {
        let response = aggregate_events(text_events());
        let candidate = &response.candidates[0];
        assert_eq!(candidate.finish_reason.as_deref(), Some("STOP"));
        let parts = &candidate.content.as_ref().unwrap().parts;
        assert_eq!(parts[0].text.as_deref(), Some("why"));
        assert_eq!(parts[1].text.as_deref(), Some("Hello"));
        assert_eq!(
            response.usage_metadata.as_ref().unwrap().total_token_count,
            Some(16)
        );
    }

    #[test]
    fn collects_events_into_the_json_array_shape_used_without_alt_sse() {
        let chunks = aggregate_chunks(text_events());
        assert_eq!(chunks.len(), 4, "3 个增量 chunk + 1 个收尾 chunk");
        assert!(chunks[..3]
            .iter()
            .all(|chunk| chunk.candidates[0].finish_reason.is_none()));
        let last = &chunks[3];
        assert_eq!(last.candidates[0].finish_reason.as_deref(), Some("STOP"));
        assert_eq!(
            last.usage_metadata.as_ref().unwrap().total_token_count,
            Some(16)
        );
        let serialized = serde_json::to_value(&chunks).unwrap();
        assert!(serialized.is_array());
    }

    fn upstream_rejected(status: u16, body: &str) -> crate::Error {
        crate::Error::UpstreamRejected {
            label: "Test Provider".into(),
            status,
            body: body.into(),
            retry_after_secs: None,
        }
    }

    #[test]
    fn classifies_provider_failures_into_gemini_error_statuses() {
        let unauthorized = error_response(&upstream_rejected(401, "bad key"));
        assert_eq!(unauthorized.status, StatusCode::UNAUTHORIZED);
        assert_eq!(unauthorized.label, "UNAUTHENTICATED");
        assert_eq!(unauthorized.body["error"]["code"], 401);

        let limited = error_response(&upstream_rejected(429, "slow down"));
        assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limited.label, "RESOURCE_EXHAUSTED");

        let overflow = error_response(&upstream_rejected(
            400,
            "This model's maximum context length is 128000 tokens",
        ));
        assert_eq!(overflow.status, StatusCode::BAD_REQUEST);
        assert_eq!(overflow.label, "INVALID_ARGUMENT");

        let broken = error_response(&crate::Error::Provider("boom".into()));
        assert_eq!(broken.status, StatusCode::BAD_GATEWAY);
        assert_eq!(broken.label, "BAD_GATEWAY");
        assert_eq!(broken.body["error"]["code"], 502);
    }

    #[test]
    fn provider_error_bodies_expose_no_upstream_body_url_or_secret() {
        let error = upstream_rejected(
            401,
            "invalid key sk-live-secret-123 for https://user:pass@example.com/v1",
        );
        let response = error_response(&error);
        let message = response.body["error"]["message"].as_str().unwrap();
        assert_eq!(message, error.public_message());
        for leaked in ["sk-live-secret-123", "https://", "user:pass", "invalid key"] {
            assert!(!message.contains(leaked), "leaked {leaked}: {message}");
        }
    }

    #[test]
    fn carries_and_decodes_provider_replay_state_via_thought_signature() {
        let replay = ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: json!({
                "owner": { "upstream": "https://api.openai.com", "model": "gpt-5" },
                "items": [{ "id": "rs_1", "encrypted_content": "cipher" }]
            }),
        };
        let mut state = GeminiResponseState::new();
        state.apply(ModelEvent::ThinkingDelta("plan".into()));
        state.apply(ModelEvent::ProviderReplayState(replay.clone()));
        state.apply(ModelEvent::ToolCallStart {
            index: 0,
            call_id: "c1".into(),
            name: "read".into(),
        });
        state.apply(ModelEvent::ToolCallArgumentsDelta {
            index: 0,
            delta: "{}".into(),
        });
        state.apply(ModelEvent::Done(FinishReason::ToolUse));
        let chunk = state.finish().unwrap();
        let sig = chunk.candidates[0].content.as_ref().unwrap().parts[0]
            .thought_signature
            .as_deref()
            .unwrap();
        let raw = STANDARD.decode(sig).unwrap();
        let decoded = crate::model::decode_replay_token(std::str::from_utf8(&raw).unwrap());
        assert_eq!(decoded, Some(replay));
    }
}
