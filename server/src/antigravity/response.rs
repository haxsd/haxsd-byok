//! 宿主 `ModelEvent` 到 Gemini `GenerateContentResponse` 的转换。

use std::collections::BTreeMap;

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

use crate::model::Usage;
use crate::provider::{FinishReason, ModelEvent};

use super::wire::{Candidate, Content, FunctionCall, GenerateContentResponse, Part, UsageMetadata};

pub struct GeminiResponseState {
    text: String,
    thinking: String,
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
            ModelEvent::TextDelta(_)
            | ModelEvent::ThinkingDelta(_)
            | ModelEvent::TextStart
            | ModelEvent::TextEnd
            | ModelEvent::ThinkingStart
            | ModelEvent::ThinkingEnd
            | ModelEvent::ThinkingSignature(_)
            | ModelEvent::ToolCallEnd { .. }
            | ModelEvent::ProviderReplayState(_)
            | ModelEvent::ContextManagement(_)
            | ModelEvent::StopSequence(_) => Vec::new(),
        }
    }

    /// 流式响应的收尾 chunk：工具调用、结束原因与用量。
    pub fn finish(&mut self) -> Option<GenerateContentResponse> {
        let parts = self.tool_parts();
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

    /// 非流式响应：把累积的文本、思考与工具调用合成一个候选。
    pub fn into_response(self) -> GenerateContentResponse {
        let tool_parts = self.tool_parts();
        let usage = self.usage.as_ref().map(usage_metadata);
        let response_id = self.response_id.clone();
        let finish = self.finish;
        let mut parts = Vec::new();
        if !self.thinking.trim().is_empty() {
            parts.push(Part {
                text: Some(self.thinking),
                thought: Some(true),
                ..Default::default()
            });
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

    fn tool_parts(&self) -> Vec<Part> {
        self.tools
            .values()
            .filter(|tool| !tool.name.trim().is_empty())
            .map(|tool| Part {
                function_call: Some(FunctionCall {
                    name: tool.name.clone(),
                    args: Some(parse_arguments(&tool.arguments)),
                    id: (!tool.call_id.is_empty()).then(|| tool.call_id.clone()),
                }),
                thought_signature: Some(placeholder_signature()),
                ..Default::default()
            })
            .collect()
    }
}

fn parse_arguments(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(raw).unwrap_or_else(|_| json!({ "__invalid_json": raw }))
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
    let total = usage.total_tokens.or_else(|| {
        let input = usage.input_tokens?;
        let output = usage.output_tokens?;
        Some(input.saturating_add(output))
    });
    UsageMetadata {
        prompt_token_count: usage.input_tokens,
        candidates_token_count: candidates,
        total_token_count: total,
        cached_content_token_count: usage.cache_read_tokens,
        thoughts_token_count: usage.reasoning_tokens,
        tool_use_prompt_token_count: None,
    }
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
}
