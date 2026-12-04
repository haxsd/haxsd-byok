//! Gemini `generateContent` 请求到宿主 `ModelRequest` 的转换。

use std::collections::{HashMap, VecDeque};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    model::{
        CallClient, CallPurpose, ContentPart, ModelConfig, ModelInvocation, ModelRequest,
        ModelSpec, ProjectedContent, ProjectedMessage, PromptSpec, Role, ToolCallContent,
        ToolDefinition, ToolMetadata, ToolResultContent,
    },
    Error, Result,
};

use super::model::LevelDefinition;
use super::wire::{
    FunctionDeclaration, FunctionResponse, GenerateContentRequest, Part, ThinkingConfig,
};

/// 生成请求体上限；与文件网关的其它入口保持同一数量级。
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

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

pub fn build_invocation(
    config: &ModelConfig,
    requested_model: &str,
    body: GenerateContentRequest,
) -> Result<ModelInvocation> {
    let (wire, level) = split_level(requested_model);
    if !wire.is_empty() && wire != config.model_hash {
        return Err(Error::Protocol(format!(
            "Gemini model '{}' is not the bound model {}",
            requested_model, config.model_hash
        )));
    }

    let mut spec = ModelSpec::new(config.model_hash.clone());
    config.configure(&mut spec);
    apply_level(&mut spec, level);
    apply_generation_config(&mut spec, body.generation_config.as_ref());

    let (instructions, tools, history) = build_request(&body)?;
    if history.is_empty() {
        return Err(Error::Protocol(
            "Gemini request contains no user or assistant content".into(),
        ));
    }

    let call_id = format!("antigravity:{}", Uuid::new_v4());
    Ok(ModelInvocation {
        client_source: CallClient::Antigravity,
        run_id: call_id.clone(),
        conversation_id: call_id.clone(),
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

/// `countTokens` 的近似值；与目录里的预算估算使用同一套共享实现。
pub fn estimate_tokens(body: &GenerateContentRequest) -> Result<u64> {
    let (instructions, tools, history) = build_request(body)?;
    let prompt = PromptSpec {
        instructions,
        tools,
    };
    Ok(crate::model::estimate_context_tokens(&prompt, &history))
}

fn build_request(
    body: &GenerateContentRequest,
) -> Result<(String, Vec<ToolDefinition>, Vec<ProjectedMessage>)> {
    let mut instructions = String::new();
    if let Some(system) = &body.system_instruction {
        append_system_text(&mut instructions, &system.parts);
    }

    let mut pending_calls: HashMap<String, VecDeque<String>> = HashMap::new();
    let mut generated_call = 0usize;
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
            let mut calls = Vec::new();
            let mut results = Vec::new();
            for part in &content.parts {
                if let Some(call) = &part.function_call {
                    let call_id = call.id.clone().unwrap_or_else(|| {
                        generated_call += 1;
                        format!("call_{generated_call}")
                    });
                    pending_calls
                        .entry(call.name.clone())
                        .or_default()
                        .push_back(call_id.clone());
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
                    results.push(function_result(
                        response,
                        &mut pending_calls,
                        &mut generated_call,
                    ));
                    continue;
                }
                if let Some(text_part) = &part.text {
                    if part.thought == Some(true) {
                        thinking.push_str(text_part);
                    } else {
                        text.push_str(text_part);
                    }
                }
            }
            if !text.is_empty() || !thinking.is_empty() || !calls.is_empty() {
                history.push(ProjectedMessage {
                    message_id,
                    role: Role::Assistant,
                    content: ProjectedContent::Assistant {
                        text,
                        thinking,
                        replay_state: None,
                        calls,
                    },
                });
            }
            for result in results {
                history.push(ProjectedMessage {
                    message_id: format!("antigravity:{index}:tool"),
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
                results.push(function_result(
                    response,
                    &mut pending_calls,
                    &mut generated_call,
                ));
                continue;
            }
            if let Some(call) = &part.function_call {
                // 客户端把调用写在 user 内容里时仍然按 assistant 调用处理。
                let call_id = call.id.clone().unwrap_or_else(|| {
                    generated_call += 1;
                    format!("call_{generated_call}")
                });
                pending_calls
                    .entry(call.name.clone())
                    .or_default()
                    .push_back(call_id.clone());
                history.push(ProjectedMessage {
                    message_id: format!("{message_id}:call"),
                    role: Role::Assistant,
                    content: ProjectedContent::Assistant {
                        text: String::new(),
                        thinking: String::new(),
                        replay_state: None,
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
                return Err(Error::Protocol(format!(
                    "Gemini fileData is not supported for local models: {}",
                    file.file_uri
                )));
            }
            // thoughtSignature / 未知空 part 不进入宿主历史。
        }
        if !parts.is_empty() {
            history.push(ProjectedMessage {
                message_id,
                role: Role::User,
                content: ProjectedContent::Parts(parts),
            });
        }
        for result in results {
            history.push(ProjectedMessage {
                message_id: format!("antigravity:{index}:tool"),
                role: Role::Tool,
                content: ProjectedContent::ToolResult(result),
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

fn decode_inline_data(mime_type: &str, encoded: &str) -> Result<ContentPart> {
    let data = STANDARD
        .decode(encoded)
        .map_err(|error| Error::Protocol(format!("invalid Gemini inlineData: {error}")))?;
    let mime_type = mime_type.trim().to_ascii_lowercase();
    if mime_type.starts_with("image/") {
        return Ok(ContentPart::Image { mime_type, data });
    }
    if mime_type.starts_with("video/") || mime_type.starts_with("audio/") {
        return Err(Error::Protocol(format!(
            "Gemini inlineData type is not supported: {mime_type}"
        )));
    }
    Ok(ContentPart::Document {
        mime_type,
        data,
        title: None,
        cache_control: None,
    })
}

fn function_result(
    response: &FunctionResponse,
    pending_calls: &mut HashMap<String, VecDeque<String>>,
    generated_call: &mut usize,
) -> ToolResultContent {
    let call_id = response.id.clone().unwrap_or_else(|| {
        pending_calls
            .get_mut(&response.name)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| {
                *generated_call += 1;
                format!("call_{generated_call}")
            })
    });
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
    ToolResultContent {
        call_id,
        name: response.name.clone(),
        content,
        is_error,
        image: None,
        provider_parts: Vec::new(),
    }
}

fn tool_definition(declaration: &FunctionDeclaration) -> Option<ToolDefinition> {
    let name = declaration.name.trim();
    if name.is_empty() {
        return None;
    }
    let parameters = declaration
        .parameters
        .clone()
        .or_else(|| declaration.parameters_json_schema.clone())
        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
    Some(ToolDefinition {
        name: name.to_owned(),
        description: declaration.description.clone().unwrap_or_default(),
        parameters,
        metadata: ToolMetadata::default(),
    })
}

fn apply_level(spec: &mut ModelSpec, level: Option<&str>) {
    let Some(level) = level.and_then(LevelDefinition::normalize) else {
        return;
    };
    if level == "off" {
        spec.reasoning.enabled = Some(false);
        spec.reasoning.effort = None;
    } else {
        spec.reasoning.enabled = Some(true);
        spec.reasoning.effort = Some(level.to_owned());
    }
}

fn apply_generation_config(spec: &mut ModelSpec, config: Option<&super::wire::GenerationConfig>) {
    let Some(config) = config else {
        return;
    };
    if let Some(max_output) = config.max_output_tokens {
        spec.max_output_tokens = Some(u64::from(max_output));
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
    }
}

fn apply_thinking_config(spec: &mut ModelSpec, thinking: &ThinkingConfig) {
    if let Some(level) = thinking.thinking_level.as_deref() {
        apply_level(spec, Some(level));
    }
    match thinking.thinking_budget {
        Some(budget) if budget > 0 => {
            spec.reasoning.enabled = Some(true);
            spec.reasoning.thinking_budget_tokens = Some(budget as u64);
        }
        Some(0) => {
            spec.reasoning.enabled = Some(false);
        }
        Some(_) => {
            // -1 是 Gemini 的“动态预算”；保留开启，具体预算交给 provider。
            spec.reasoning.enabled = Some(true);
        }
        None => {}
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
    fn explicit_thinking_config_overrides_the_level() {
        let body: GenerateContentRequest = serde_json::from_value(json!({
            "contents": [{ "role": "user", "parts": [{ "text": "think" }] }],
            "generationConfig": { "thinkingConfig": { "thinkingLevel": "low", "thinkingBudget": 2048 } }
        }))
        .unwrap();
        let invocation =
            build_invocation(&test_config("abc", "Model A"), "abc-high", body).unwrap();
        assert_eq!(
            invocation.request.model.reasoning.effort.as_deref(),
            Some("low")
        );
        assert_eq!(
            invocation.request.model.reasoning.thinking_budget_tokens,
            Some(2_048)
        );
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
}
