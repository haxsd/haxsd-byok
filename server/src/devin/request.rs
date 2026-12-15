use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;
use uuid::Uuid;

use crate::{
    devin::{
        wire::FieldValue, DevinModelBinding, ANTHROPIC_SIGNATURE_PREFIX, ANTHROPIC_SIGNATURE_TYPE,
        DEVIN_CALL_ID_PREFIX, DEVIN_EXECUTION_ID_PREFIX, RESPONSES_SIGNATURE_PREFIX,
        RESPONSES_SIGNATURE_TYPE,
    },
    model::{
        ClientRequestOptions, ComputerUseToolConfig, ContentPart, ModelConfig, ModelRequest,
        ModelSpec, ProjectedContent, ProjectedMessage, PromptSpec, ProviderReplayState, Role,
        ToolCallContent, ToolDefinition, ToolMetadata, ToolResultContent,
    },
    Error, Result,
};

const SOURCE_USER: u64 = 1;
const SOURCE_ASSISTANT: u64 = 2;
const SOURCE_ASSISTANT_ALT: u64 = 3;
const SOURCE_TOOL: u64 = 4;
const SOURCE_SYSTEM: u64 = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextTokenSource {
    Devin,
    Estimate,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DevinChatRequest {
    pub system: String,
    pub history: Vec<ProjectedMessage>,
    pub tools: Vec<ToolDefinition>,
    pub requested_model: String,
    pub cascade_id: String,
    pub session_id: String,
    pub prompt_id: String,
    pub execution_id: String,
    pub prompt_cache_key: String,
    pub context_tokens: u64,
    pub context_token_source: ContextTokenSource,
    /// Devin 的 `CompletionConfiguration.max_tokens`。模型库上限仍会再夹一次。
    pub max_output_tokens: Option<u64>,
    /// Devin 的 `CompletionConfiguration.stop_patterns`。
    pub stop_sequences: Vec<String>,
    /// Devin 的工具策略来自官方 `GetChatMessageRequest` 字段 11/12。
    pub client: ClientRequestOptions,
}

pub fn parse_chat_request(payload: &[u8]) -> Result<DevinChatRequest> {
    let fields = super::wire::parse_fields(payload)?;
    let mut system = string_field(&fields, 2)?;
    let mut history = Vec::new();
    let mut declared_context_tokens = 0u64;
    let mut leading = true;
    let mut pending_system: Vec<(String, Vec<ContentPart>)> = Vec::new();

    for field in super::wire::all_fields(&fields, 3) {
        let bytes = bytes_value(field)?;
        if let Some(message) = parse_message(bytes, &mut declared_context_tokens)? {
            if message.role == Role::System {
                if leading {
                    if !system.is_empty() {
                        system.push('\n');
                    }
                    if let ProjectedContent::Parts(parts) = message.content {
                        append_text_parts(&mut system, &parts);
                    }
                } else if let ProjectedContent::Parts(parts) = message.content {
                    if !parts.is_empty() {
                        pending_system.push((message.message_id, parts));
                    }
                }
            } else {
                leading = false;
                let is_tool_result = matches!(&message.content, ProjectedContent::ToolResult(_));
                if !is_tool_result {
                    flush_pending_system(&mut pending_system, &mut history);
                }
                history.push(message);
                if is_tool_result {
                    flush_pending_system(&mut pending_system, &mut history);
                }
            }
        }
    }
    flush_pending_system(&mut pending_system, &mut history);
    if history.is_empty() {
        history.push(ProjectedMessage {
            message_id: "devin:continue".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text {
                text: "Continue.".into(),
            }]),
        });
    }

    let tools = super::wire::all_fields(&fields, 10)
        .map(|field| parse_tool(bytes_value(field)?))
        .collect::<Result<Vec<_>>>()?;
    let mut client = parse_client_options(&fields)?;
    let (max_output_tokens, stop_sequences) = parse_completion_configuration(&fields, &mut client)?;
    let requested_model = string_field(&fields, 21)?;
    let cascade_id = string_field(&fields, 16)?;
    let session_id = string_field(&fields, 28)?;
    let prompt_id = string_field(&fields, 17)?;
    let execution_id = string_field(&fields, 22)?;
    let prompt_cache_key = string_field(&fields, 27)?;
    let context_token_source = if declared_context_tokens > 0 {
        ContextTokenSource::Devin
    } else {
        ContextTokenSource::Estimate
    };
    // Devin 没声明用量时按**共享**实现估算（`model::estimate_context_tokens`）：这里以前
    // 另有一份「序列化整段历史再除以 4」，于是同一个会话在 Cursor 与 Devin 两条路上会报出
    // 两个不同的上下文数，而且每轮都要序列化一遍历史。
    let prompt = PromptSpec {
        instructions: system,
        tools,
    };
    let context_tokens = if declared_context_tokens > 0 {
        declared_context_tokens
    } else {
        crate::model::estimate_context_tokens(&prompt, &history)
    };

    Ok(DevinChatRequest {
        system: prompt.instructions,
        history,
        tools: prompt.tools,
        requested_model,
        cascade_id,
        session_id,
        prompt_id,
        execution_id,
        prompt_cache_key,
        context_tokens,
        context_token_source,
        max_output_tokens,
        stop_sequences,
        client,
    })
}

pub fn to_invocation(
    mut request: DevinChatRequest,
    binding: &DevinModelBinding,
    model: &ModelConfig,
    // 压缩轮会继承会话开始时的模型选择，而绑定可能已经换过模型：
    // 这时 model 是按会话选择查出来的，不能再用绑定当前的 hash 去校验。
    allow_binding_drift: bool,
) -> Result<crate::model::ModelInvocation> {
    let requested = request.requested_model.trim();
    let selected = if requested == binding.model_uid.trim() {
        None
    } else {
        super::variants::model_variants(&binding.model_uid, model, binding.context_window_tokens)
            .into_iter()
            .find(|variant| variant.uid == requested)
    };
    if requested != binding.model_uid.trim() && selected.is_none() {
        // 变体 UID 是"某一刻配置"的函数（`~effort~context`）。配置改过之后，旧会话
        // 手里还拿着旧变体名；它仍然指同一个绑定模型，按基础模型继续，不能因为配置
        // 漂移把整轮拒掉。真正不属于这个绑定的 UID 仍然拒绝。
        if super::variants::base_model_uid(requested) == binding.model_uid.trim() {
            tracing::warn!(
                requested,
                binding = %binding.model_uid,
                "stale Devin model variant; falling back to the bound model's current config"
            );
        } else {
            return Err(Error::Protocol(format!(
                "Devin model '{}' is not assigned to this router binding",
                request.requested_model
            )));
        }
    }
    // 压缩轮会继承会话开始时的模型选择，而绑定可能已经换过模型：
    // 这时 model 是按会话选择查出来的，不能再用绑定当前的 hash 去校验。
    let model_hash = binding.effective_model_hash();
    if !allow_binding_drift && model_hash != model.model_hash {
        return Err(Error::Config(format!(
            "the model bound to Devin model {} is no longer in the model library; \
             re-select it on the Devin page",
            binding.model_uid
        )));
    }

    // 每次请求都要有自己的一行调用记录：`call_id` 是 `llm_calls` 的主键，而客户端的
    // execution 会在重试、断线续跑、用户再点一次时重复出现——直接拿 execution_id 当
    // call_id，第二次就撞主键、整轮失败。执行身份照旧留在 `run_id` 里（界面按它归组），
    // call_id 在执行身份后面接一个每次请求唯一的后缀。
    let call_id = if request.execution_id.is_empty() {
        format!("{DEVIN_CALL_ID_PREFIX}{}", Uuid::new_v4())
    } else {
        format!(
            "{DEVIN_EXECUTION_ID_PREFIX}{}:{}",
            request.execution_id,
            Uuid::new_v4().simple()
        )
    };
    let conversation_id = if !request.prompt_cache_key.trim().is_empty() {
        format!(
            "{DEVIN_EXECUTION_ID_PREFIX}{}",
            request.prompt_cache_key.trim()
        )
    } else if !request.cascade_id.trim().is_empty() {
        format!("{DEVIN_EXECUTION_ID_PREFIX}{}", request.cascade_id.trim())
    } else if !request.session_id.trim().is_empty() {
        format!("{DEVIN_EXECUTION_ID_PREFIX}{}", request.session_id.trim())
    } else {
        call_id.clone()
    };
    let mut model_spec = ModelSpec::new(model.model_hash.clone());
    model_spec.display_name = Some(model.display_name.clone())
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            (!binding.display_name.trim().is_empty()).then(|| binding.display_name.clone())
        });
    model_spec.max_output_tokens = model.max_output_tokens();
    if let Some(requested) = request.max_output_tokens {
        model_spec.max_output_tokens = Some(
            model_spec
                .max_output_tokens
                .map_or(requested, |limit| requested.min(limit)),
        );
    }
    model_spec.stop_sequences = request.stop_sequences;
    model_spec.context_window_tokens = model
        .context_window_tokens
        .or(binding.context_window_tokens);
    model_spec.reasoning.effort = match model.model_type {
        crate::model::ModelType::OpenAi => model.reasoning_effort.clone(),
        crate::model::ModelType::Anthropic => model.anthropic_thinking_effort.clone(),
    };
    if let Some(selected) = selected {
        model_spec.context_window_tokens = selected.context_window_tokens;
        match selected.reasoning_effort {
            Some(effort) => {
                model_spec.reasoning.enabled = Some(true);
                model_spec.reasoning.effort = Some(effort);
                // 用户在 Devin 里明确选了档位：不能用模型配置的固定预算把 effort 压掉。
                model_spec.reasoning.prefer_effort = true;
            }
            None => {
                // "Provider default" 是没表态，交给模型配置兜底，不能误写成显式关闭。
                model_spec.reasoning.enabled = None;
                model_spec.reasoning.effort = None;
            }
        }
    }
    model_spec.client = Box::new(request.client);

    replay_thinking(&mut request.history, model);

    Ok(crate::model::ModelInvocation {
        purpose: crate::model::CallPurpose::Chat,
        client_source: crate::model::CallClient::Devin,
        call_id,
        run_id: if request.execution_id.is_empty() {
            "devin:anonymous".into()
        } else {
            format!("{DEVIN_EXECUTION_ID_PREFIX}{}", request.execution_id)
        },
        conversation_id,
        provider_call_index: 0,
        request: ModelRequest {
            prompt: PromptSpec {
                instructions: request.system,
                tools: request.tools,
            },
            model: model_spec,
            history: request.history,
        },
    })
}

/// 客户端回传的思考块带着 Anthropic 的签名（见 `parse_message`）。绑定到别的协议时那段
/// 签名没法回放：`openai_chat` 只认 `provider_kind == "openai_chat"` 的
/// `reasoning_content`，于是每轮工具循环都要重新思考一遍。思考文本本来就在消息里，按绑定
/// 的协议重写一次回放状态即可。Responses 协议需要的是推理 item 的 id，这里没有，保持原样。
fn replay_thinking(history: &mut [ProjectedMessage], model: &ModelConfig) {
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
        *replay_state = if thinking.is_empty() {
            None
        } else {
            Some(ProviderReplayState {
                provider_kind: "openai_chat".into(),
                value: json!({ "reasoning_content": thinking }),
            })
        };
    }
}

/// Devin 的 `GetChatMessageRequest` 工具策略。
///
/// 字段 11 是 `disable_parallel_tool_calls`，字段 12 是 `ChatToolChoice`
/// (`option_name` 或 `tool_name`)。共享请求层使用 Anthropic 形状，所以在这里
/// 一次转换；两个 OpenAI 适配器都已经知道如何把它转成各自的上游字段。
fn parse_client_options(fields: &[super::wire::Field]) -> Result<ClientRequestOptions> {
    let disable_parallel = varint_field(fields, 11)?.unwrap_or_default() != 0;
    let mut tool_choice = None;
    if let Some(field) = super::wire::first_field(fields, 12) {
        if let FieldValue::Bytes(bytes) = &field.value {
            if let Ok(choice) = super::wire::parse_fields(bytes) {
                let option = string_field(&choice, 1).unwrap_or_default();
                let tool_name = string_field(&choice, 2).unwrap_or_default();
                tool_choice = if !tool_name.is_empty() {
                    Some(json!({ "type": "tool", "name": tool_name }))
                } else {
                    match option.as_str() {
                        "auto" => Some(json!({ "type": "auto" })),
                        "any" | "required" => Some(json!({ "type": "any" })),
                        "none" => Some(json!({ "type": "none" })),
                        _ => None,
                    }
                };
            }
        }
    }
    if disable_parallel {
        let mut choice = tool_choice.unwrap_or_else(|| json!({ "type": "auto" }));
        if let Some(object) = choice.as_object_mut() {
            object.insert("disable_parallel_tool_use".into(), json!(true));
        }
        tool_choice = Some(choice);
    }
    Ok(ClientRequestOptions {
        tool_choice,
        ..ClientRequestOptions::default()
    })
}

/// Devin `GetChatMessageRequest.configuration`（field 8）里的官方采样参数。
///
/// `CompletionConfiguration` 的字段号来自官方扩展的 protobuf descriptor：
/// 2 max_tokens、3 max_newlines、4 min_log_probability、5 temperature、
/// 7 top_k、8 top_p、9 stop_patterns、17 service_tier。这里只映射共享请求层
/// 能表达的参数；不支持的字段不会被猜成别的含义。
fn parse_completion_configuration(
    fields: &[super::wire::Field],
    client: &mut ClientRequestOptions,
) -> Result<(Option<u64>, Vec<String>)> {
    let Some(configuration) = super::wire::first_field(fields, 8) else {
        return Ok((None, Vec::new()));
    };
    let FieldValue::Bytes(bytes) = &configuration.value else {
        return Err(Error::Protocol(
            "Devin configuration must be a nested message".into(),
        ));
    };
    let config = super::wire::parse_fields(bytes)?;
    let max_output_tokens = varint_field(&config, 2)?.filter(|value| *value > 0);
    if let Some(value) = double_field(&config, 5)? {
        client.temperature = Some(value);
    }
    if let Some(value) = varint_field(&config, 7)? {
        // protobuf 的 0 表示未设置；官方客户端不会用 0 表达“禁用采样”。
        if value > 0 {
            client.top_k = Some(value);
        }
    }
    if let Some(value) = double_field(&config, 8)? {
        if !(0.0..=1.0).contains(&value) {
            return Err(Error::Protocol(
                "Devin configuration.top_p must be between 0 and 1".into(),
            ));
        }
        client.top_p = Some(value);
    }
    let stop_sequences = super::wire::all_fields(&config, 9)
        .map(|field| match &field.value {
            FieldValue::Bytes(bytes) => String::from_utf8(bytes.clone())
                .map_err(|_| Error::Protocol("Devin stop_patterns must be UTF-8".into())),
            _ => Err(Error::Protocol(
                "Devin stop_patterns must be string fields".into(),
            )),
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(|sequence| !sequence.is_empty())
        .collect::<Vec<_>>();
    let service_tier = string_field(&config, 17)?;
    let service_tier = service_tier.trim();
    if !service_tier.is_empty() {
        client.service_tier = Some(service_tier.to_owned());
    }
    Ok((max_output_tokens, stop_sequences))
}

fn double_field(fields: &[super::wire::Field], number: u32) -> Result<Option<f64>> {
    let Some(field) = super::wire::first_field(fields, number) else {
        return Ok(None);
    };
    let FieldValue::Fixed64(bytes) = &field.value else {
        return Err(Error::Protocol(format!(
            "Devin protobuf field {number} must be a fixed64 double"
        )));
    };
    Ok(Some(f64::from_le_bytes(*bytes)))
}

fn parse_message(
    bytes: &[u8],
    declared_context_tokens: &mut u64,
) -> Result<Option<ProjectedMessage>> {
    let fields = super::wire::parse_fields(bytes)?;
    if varint_field(&fields, 24)?.unwrap_or_default() != 0 {
        return Ok(None);
    }
    let message_id = string_field(&fields, 1)?;
    let source = varint_field(&fields, 2)?.unwrap_or(SOURCE_USER);
    if let Some(tokens) = varint_field(&fields, 4)? {
        *declared_context_tokens = declared_context_tokens.saturating_add(tokens);
    }
    let text = string_field(&fields, 3)?;
    let images = super::wire::all_fields(&fields, 10)
        .map(|field| parse_image(bytes_value(field)?))
        .collect::<Result<Vec<_>>>()?;

    match source {
        SOURCE_SYSTEM | SOURCE_USER => {
            let mut parts = Vec::new();
            parts.extend(images);
            if !text.is_empty() {
                parts.push(ContentPart::Text { text });
            }
            Ok(Some(ProjectedMessage {
                message_id,
                role: if source == SOURCE_SYSTEM {
                    Role::System
                } else {
                    Role::User
                },
                content: ProjectedContent::Parts(parts),
            }))
        }
        SOURCE_ASSISTANT | SOURCE_ASSISTANT_ALT => {
            let calls = super::wire::all_fields(&fields, 6)
                .enumerate()
                .map(|(index, field)| parse_tool_call(bytes_value(field)?, index))
                .collect::<Result<Vec<_>>>()?;
            let thinking = string_field(&fields, 11)?;
            let signature = string_field(&fields, 12)?;
            let signature_type = string_field(&fields, 18)?;
            let replay_state =
                if let Some(encoded) = signature.strip_prefix(RESPONSES_SIGNATURE_PREFIX) {
                    serde_json::from_str::<serde_json::Value>(encoded)
                        .ok()
                        .map(|value| ProviderReplayState {
                            provider_kind: "openai_responses".into(),
                            value,
                        })
                } else if signature_type == RESPONSES_SIGNATURE_TYPE && !signature.is_empty() {
                    serde_json::from_str::<serde_json::Value>(&signature)
                        .ok()
                        .map(|value| ProviderReplayState {
                            provider_kind: "openai_responses".into(),
                            value,
                        })
                } else if let Some(encoded) = signature.strip_prefix(ANTHROPIC_SIGNATURE_PREFIX) {
                    serde_json::from_str::<serde_json::Value>(encoded)
                        .ok()
                        .map(|value| ProviderReplayState {
                            provider_kind: "anthropic".into(),
                            value,
                        })
                } else if signature_type == ANTHROPIC_SIGNATURE_TYPE && !signature.is_empty() {
                    serde_json::from_str::<serde_json::Value>(&signature)
                        .ok()
                        .map(|value| ProviderReplayState {
                            provider_kind: "anthropic".into(),
                            value,
                        })
                } else if thinking.is_empty() || signature.is_empty() {
                    None
                } else {
                    Some(ProviderReplayState {
                        provider_kind: "anthropic".into(),
                        value: json!({
                            "blocks": [{
                                "type": "thinking",
                                "thinking": thinking,
                                "signature": signature,
                            }]
                        }),
                    })
                };
            Ok(Some(ProjectedMessage {
                message_id,
                role: Role::Assistant,
                content: ProjectedContent::Assistant {
                    text,
                    thinking,
                    replay_state,
                    calls,
                },
            }))
        }
        SOURCE_TOOL => Ok(Some(ProjectedMessage {
            message_id,
            role: Role::Tool,
            content: ProjectedContent::ToolResult(ToolResultContent {
                call_id: string_field(&fields, 7)?,
                name: "_".into(),
                content: text,
                is_error: varint_field(&fields, 9)?.unwrap_or_default() != 0,
                image: None,
                provider_parts: images,
            }),
        })),
        other => Err(Error::Protocol(format!(
            "unsupported Devin message source {other}"
        ))),
    }
}

fn parse_tool_call(bytes: &[u8], index: usize) -> Result<ToolCallContent> {
    let fields = super::wire::parse_fields(bytes)?;
    let call_id = string_field(&fields, 1)?;
    let arguments = string_field(&fields, 3)?;
    // 参数不是合法 JSON 时以前静默换成 `{}`，于是一个解析不了的工具调用会被当成"没有
    // 参数"重放给模型：模型看到自己上一轮什么都没要，接着重试同一个空调用。宁可让这一轮
    // 失败并指明是哪个调用，也不要伪造一个空参数。
    let arguments = if arguments.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&arguments).map_err(|error| {
            Error::Protocol(format!(
                "Devin tool call {call_id} has arguments that are not valid JSON: {error}"
            ))
        })?
    };
    Ok(ToolCallContent {
        index,
        call_id,
        name: string_field(&fields, 2)?,
        arguments,
    })
}

fn parse_tool(bytes: &[u8]) -> Result<ToolDefinition> {
    let fields = super::wire::parse_fields(bytes)?;
    let parameters = string_field(&fields, 3)?;
    let metadata = ToolMetadata {
        attribution_field_names: super::wire::all_fields(&fields, 5)
            .map(|field| {
                String::from_utf8(bytes_value(field)?.to_vec())
                    .map_err(|_| Error::Protocol("Devin tool attribution must be UTF-8".into()))
            })
            .collect::<Result<Vec<_>>>()?,
        server_name: optional_string_field(&fields, 6)?,
        read_only_hint: bool_field(&fields, 7)?,
        computer_use_config: parse_computer_use_config(&fields)?,
        is_custom_tool: bool_field(&fields, 9)?,
        custom_tool_grammar: optional_string_field(&fields, 10)?,
        custom_tool_grammar_syntax: optional_string_field(&fields, 11)?,
        cache_control: None,
        strict: varint_field(&fields, 12)?.unwrap_or_default() != 0,
    };
    Ok(ToolDefinition {
        name: string_field(&fields, 1)?,
        description: string_field(&fields, 2)?,
        parameters: if parameters.is_empty() {
            json!({})
        } else {
            serde_json::from_str(&parameters)
                .map_err(|error| Error::Protocol(format!("invalid Devin tool schema: {error}")))?
        },
        metadata,
    })
}

fn parse_computer_use_config(
    fields: &[super::wire::Field],
) -> Result<Option<ComputerUseToolConfig>> {
    let Some(field) = super::wire::first_field(fields, 8) else {
        return Ok(None);
    };
    let config = super::wire::parse_fields(bytes_value(field)?)?;
    Ok(Some(ComputerUseToolConfig {
        display_width_px: u32_field(&config, 1)?,
        display_height_px: u32_field(&config, 2)?,
        display_number: u32_field(&config, 3)?,
    }))
}

fn u32_field(fields: &[super::wire::Field], number: u32) -> Result<u32> {
    let Some(value) = varint_field(fields, number)? else {
        return Ok(0);
    };
    u32::try_from(value)
        .map_err(|_| Error::Protocol(format!("Devin protobuf field {number} does not fit in u32")))
}

fn bool_field(fields: &[super::wire::Field], number: u32) -> Result<Option<bool>> {
    Ok(varint_field(fields, number)?.map(|value| value != 0))
}

fn optional_string_field(fields: &[super::wire::Field], number: u32) -> Result<Option<String>> {
    match super::wire::first_field(fields, number) {
        Some(field) => Ok(Some(
            String::from_utf8_lossy(bytes_value(field)?).into_owned(),
        )),
        None => Ok(None),
    }
}

fn parse_image(bytes: &[u8]) -> Result<ContentPart> {
    let fields = super::wire::parse_fields(bytes)?;
    let encoded = string_field(&fields, 1)?;
    let mime_type = string_field(&fields, 2)?.if_empty_then("image/png");
    let data = STANDARD
        .decode(encoded)
        .map_err(|error| Error::Protocol(format!("invalid Devin image data: {error}")))?;
    Ok(ContentPart::Image { mime_type, data })
}

fn flush_pending_system(
    pending: &mut Vec<(String, Vec<ContentPart>)>,
    history: &mut Vec<ProjectedMessage>,
) {
    if pending.is_empty() {
        return;
    }
    let message_id = pending[0].0.clone();
    let mut parts = Vec::new();
    for (_, item_parts) in pending.drain(..) {
        parts.extend(item_parts);
    }
    if !parts.is_empty() {
        history.push(ProjectedMessage {
            message_id,
            role: Role::User,
            content: ProjectedContent::Parts(parts),
        });
    }
}

fn append_text_parts(output: &mut String, parts: &[ContentPart]) {
    for part in parts {
        if let ContentPart::Text { text } = part {
            output.push_str(text);
        }
    }
}

fn bytes_value(field: &super::wire::Field) -> Result<&[u8]> {
    match &field.value {
        FieldValue::Bytes(value) => Ok(value),
        _ => Err(Error::Protocol(format!(
            "Devin field {} must be bytes",
            field.number
        ))),
    }
}

pub(super) fn string_field(fields: &[super::wire::Field], number: u32) -> Result<String> {
    match super::wire::first_field(fields, number) {
        Some(field) => Ok(String::from_utf8_lossy(bytes_value(field)?).into_owned()),
        None => Ok(String::new()),
    }
}

fn varint_field(fields: &[super::wire::Field], number: u32) -> Result<Option<u64>> {
    super::wire::first_field(fields, number)
        .map(|field| match &field.value {
            FieldValue::Varint(value) => Ok(*value),
            _ => Err(Error::Protocol(format!(
                "Devin field {number} must be a varint"
            ))),
        })
        .transpose()
}

trait EmptyStringExt {
    fn if_empty_then(self, fallback: &str) -> String;
}

impl EmptyStringExt for String {
    fn if_empty_then(self, fallback: &str) -> String {
        if self.is_empty() {
            fallback.into()
        } else {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        devin::wire::{serialize_fields, Field},
        model::{ModelConfig, ModelType, ProjectedContent, Role, OPENAI_CHAT_ENDPOINT},
    };

    fn model_config(model_hash: &str) -> ModelConfig {
        ModelConfig {
            model_hash: model_hash.into(),
            sort_order: 0,
            display_name: "Cursor Sonnet".into(),
            group_name: None,
            model_type: ModelType::OpenAi,
            model_family: Default::default(),
            base_url: "http://127.0.0.1:9000".into(),
            use_full_url: false,
            api_key: "secret-must-stay-in-store".into(),
            tooltip_data: String::new(),
            model_id: "sonnet".into(),
            reasoning_effort: None,
            openai_endpoint: OPENAI_CHAT_ENDPOINT.into(),
            openai_extra_params_enabled: false,
            openai_extra_params: serde_json::json!({}),
            custom_headers_enabled: false,
            custom_headers: serde_json::json!({}),
            anthropic_extra_params_enabled: false,
            anthropic_extra_params: serde_json::json!({}),
            context_window_tokens: Some(128_000),
            max_completion_tokens: Some(8_192),
            anthropic_max_tokens: None,
            anthropic_thinking_effort: None,
            thinking_budget_tokens: None,
            supports_images: true,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    fn message(fields: Vec<Field>) -> Field {
        Field::bytes(3, serialize_fields(&fields).unwrap())
    }

    fn fixture() -> Vec<u8> {
        let assistant_tool_call = serialize_fields(&[
            Field::bytes(1, b"call-1"),
            Field::bytes(2, b"read_file"),
            Field::bytes(3, br#"{"path":"README.md"}"#),
        ])
        .unwrap();
        serialize_fields(&[
            Field::bytes(2, b"system instructions"),
            message(vec![
                Field::bytes(1, b"system-1"),
                Field::varint(2, 5),
                Field::bytes(3, b"system message"),
            ]),
            message(vec![
                Field::bytes(1, b"user-1"),
                Field::varint(2, 1),
                Field::bytes(3, b"hello"),
                Field::varint(4, 4),
            ]),
            message(vec![
                Field::bytes(1, b"assistant-1"),
                Field::varint(2, 2),
                Field::bytes(3, b"I will inspect the file."),
                Field::bytes(6, assistant_tool_call),
                Field::bytes(11, b"thinking"),
                Field::bytes(12, b"signature"),
            ]),
            message(vec![
                Field::bytes(1, b"tool-1"),
                Field::varint(2, 4),
                Field::bytes(3, b"file contents"),
                Field::bytes(7, b"call-1"),
                Field::varint(9, 0),
            ]),
            Field::bytes(
                10,
                serialize_fields(&[
                    Field::bytes(1, b"read_file"),
                    Field::bytes(2, b"Read a file"),
                    Field::bytes(3, br#"{"type":"object","properties":{}}"#),
                ])
                .unwrap(),
            ),
            Field::bytes(16, b"cascade-1"),
            Field::bytes(21, b"MODEL_CLAUDE_4_SONNET_BYOK"),
            Field::bytes(22, b"exec-1"),
        ])
        .unwrap()
    }

    #[test]
    fn parses_messages_tools_and_request_identity() {
        let request = parse_chat_request(&fixture()).unwrap();

        assert_eq!(request.system, "system instructions\nsystem message");
        assert_eq!(request.requested_model, "MODEL_CLAUDE_4_SONNET_BYOK");
        assert_eq!(request.cascade_id, "cascade-1");
        assert_eq!(request.execution_id, "exec-1");
        assert_eq!(request.context_tokens, 4);
        assert_eq!(request.tools[0].name, "read_file");
        assert_eq!(request.history.len(), 3);
        assert_eq!(request.history[0].role, Role::User);
        assert!(matches!(
            request.history[1].content,
            ProjectedContent::Assistant { .. }
        ));
        assert!(matches!(
            request.history[2].content,
            ProjectedContent::ToolResult(_)
        ));
    }

    #[test]
    fn parses_official_tool_metadata() {
        let computer_use = serialize_fields(&[
            Field::varint(1, 1_200),
            Field::varint(2, 800),
            Field::varint(3, 2),
        ])
        .unwrap();
        let tool = serialize_fields(&[
            Field::bytes(1, b"read_file"),
            Field::bytes(2, b"Read a file"),
            Field::bytes(3, br#"{"type":"object","properties":{}}"#),
            Field::bytes(5, b"path"),
            Field::bytes(5, b"line"),
            Field::bytes(6, b"filesystem"),
            Field::varint(7, 1),
            Field::bytes(8, computer_use),
            Field::varint(9, 1),
            Field::bytes(10, b"start: \"read_file\" end"),
            Field::bytes(11, b"lark"),
            Field::varint(12, 1),
        ])
        .unwrap();
        let payload = serialize_fields(&[
            Field::bytes(2, b"system instructions"),
            message(vec![
                Field::bytes(1, b"user-1"),
                Field::varint(2, 1),
                Field::bytes(3, b"hello"),
            ]),
            Field::bytes(10, tool),
            Field::bytes(21, b"MODEL_CLAUDE_4_SONNET_BYOK"),
        ])
        .unwrap();

        let request = parse_chat_request(&payload).unwrap();
        let metadata = &request.tools[0].metadata;
        assert_eq!(metadata.attribution_field_names, vec!["path", "line"]);
        assert_eq!(metadata.server_name.as_deref(), Some("filesystem"));
        assert_eq!(metadata.read_only_hint, Some(true));
        assert_eq!(
            metadata.computer_use_config,
            Some(ComputerUseToolConfig {
                display_width_px: 1_200,
                display_height_px: 800,
                display_number: 2,
            })
        );
        assert_eq!(metadata.is_custom_tool, Some(true));
        assert_eq!(
            metadata.custom_tool_grammar.as_deref(),
            Some("start: \"read_file\" end")
        );
        assert_eq!(metadata.custom_tool_grammar_syntax.as_deref(), Some("lark"));
        assert!(metadata.strict);
    }

    #[test]
    fn parses_official_tool_policy_fields() {
        let choice = serialize_fields(&[Field::bytes(1, b"any")]).unwrap();
        let payload = serialize_fields(&[
            Field::bytes(2, b"system instructions"),
            message(vec![
                Field::bytes(1, b"user-1"),
                Field::varint(2, 1),
                Field::bytes(3, b"hello"),
            ]),
            Field::varint(11, 1),
            Field::bytes(12, choice),
            Field::bytes(21, b"MODEL_CLAUDE_4_SONNET_BYOK"),
        ])
        .unwrap();

        let request = parse_chat_request(&payload).unwrap();
        assert_eq!(
            request.client.tool_choice,
            Some(json!({
                "type": "any",
                "disable_parallel_tool_use": true
            }))
        );
    }

    #[test]
    fn parses_official_completion_configuration() {
        // 官方 exa.codeium_common_pb.CompletionConfiguration 把 temperature/top_p
        // 声明为 protobuf double（wire type fixed64），不是 fixed32 float。
        let configuration = serialize_fields(&[
            Field::varint(2, 4_096),
            Field::fixed64(5, 0.2f64.to_le_bytes()),
            Field::varint(7, 40),
            Field::fixed64(8, 0.9f64.to_le_bytes()),
            Field::bytes(9, b"STOP"),
            Field::bytes(17, b"standard"),
        ])
        .unwrap();
        let payload = serialize_fields(&[
            Field::bytes(2, b"system instructions"),
            message(vec![
                Field::bytes(1, b"user-1"),
                Field::varint(2, 1),
                Field::bytes(3, b"hello"),
            ]),
            Field::bytes(8, configuration),
            Field::bytes(21, b"MODEL_CLAUDE_4_SONNET_BYOK"),
        ])
        .unwrap();

        let request = parse_chat_request(&payload).unwrap();
        assert_eq!(request.max_output_tokens, Some(4_096));
        assert_eq!(request.stop_sequences, vec!["STOP"]);
        assert_eq!(request.client.temperature, Some(0.2));
        assert_eq!(request.client.top_k, Some(40));
        assert_eq!(request.client.top_p, Some(0.9));
        assert_eq!(request.client.service_tier.as_deref(), Some("standard"));
    }

    #[test]
    fn a_named_tool_choice_keeps_its_tool_name() {
        let choice = serialize_fields(&[Field::bytes(2, b"read_file")]).unwrap();
        let payload = serialize_fields(&[
            Field::bytes(2, b"system instructions"),
            message(vec![
                Field::bytes(1, b"user-1"),
                Field::varint(2, 1),
                Field::bytes(3, b"hello"),
            ]),
            Field::bytes(12, choice),
            Field::bytes(21, b"MODEL_CLAUDE_4_SONNET_BYOK"),
        ])
        .unwrap();

        let request = parse_chat_request(&payload).unwrap();
        assert_eq!(
            request.client.tool_choice,
            Some(json!({ "type": "tool", "name": "read_file" }))
        );
    }

    #[test]
    fn maps_request_to_the_existing_model_hash_without_copying_credentials() {
        let request = parse_chat_request(&fixture()).unwrap();
        let binding = DevinModelBinding {
            model_uid: "MODEL_CLAUDE_4_SONNET_BYOK".into(),
            model_hash: "0123abcd".into(),
            display_name: "Devin Sonnet".into(),
            context_window_tokens: Some(200_000),
            enabled: true,
        };
        let model = model_config("0123abcd");

        let invocation = to_invocation(request, &binding, &model, false).unwrap();

        assert_eq!(invocation.request.model.model_id, "0123abcd");
        assert_eq!(
            invocation.request.model.context_window_tokens,
            Some(128_000)
        );
        assert_eq!(
            invocation.request.model.display_name.as_deref(),
            Some("Cursor Sonnet")
        );
        assert_eq!(
            invocation.request.prompt.instructions,
            "system instructions\nsystem message"
        );
        assert_eq!(invocation.run_id, "devin:exec-1");
        assert_eq!(invocation.conversation_id, "devin:cascade-1");
        assert!(!serde_json::to_string(&invocation)
            .unwrap()
            .contains("secret-must-stay"));

        let anonymous_request = parse_chat_request(
            &serialize_fields(&[Field::bytes(21, b"MODEL_CLAUDE_4_SONNET_BYOK")]).unwrap(),
        )
        .unwrap();
        let first = to_invocation(anonymous_request.clone(), &binding, &model, false).unwrap();
        let second = to_invocation(anonymous_request, &binding, &model, false).unwrap();
        assert_ne!(first.call_id, second.call_id);
    }

    /// Call records are recognised as Devin by their prefix. Producing and counting
    /// them once used two separate literals that drifted apart, which left the Devin
    /// page reporting that no Devin call had ever been recorded.
    #[test]
    fn stamps_generated_ids_with_the_devin_prefixes() {
        let request = parse_chat_request(&fixture()).unwrap();
        let binding = DevinModelBinding {
            model_uid: "MODEL_CLAUDE_4_SONNET_BYOK".into(),
            model_hash: "0123abcd".into(),
            enabled: true,
            ..DevinModelBinding::new("", "")
        };
        let model = model_config("0123abcd");

        let named = to_invocation(request.clone(), &binding, &model, false).unwrap();
        assert!(
            named
                .call_id
                .starts_with(&format!("{DEVIN_EXECUTION_ID_PREFIX}exec-1:")),
            "执行身份仍要能从 call_id 前缀认出来: {}",
            named.call_id
        );
        // 同一次执行重发（客户端重试、断线续跑）：run 还是同一个，但每次请求都必须
        // 是独立的一行调用记录，否则第二次 start_llm_call 直接撞主键。
        let resent = to_invocation(request, &binding, &model, false).unwrap();
        assert_eq!(resent.run_id, named.run_id);
        assert_eq!(resent.conversation_id, named.conversation_id);
        assert_ne!(
            resent.call_id, named.call_id,
            "重发同一 execution 不能复用同一个 call_id"
        );
        let mut ids = std::collections::HashSet::new();
        let source = parse_chat_request(&fixture()).unwrap();
        for _ in 0..32 {
            let invocation = to_invocation(source.clone(), &binding, &model, false).unwrap();
            assert!(ids.insert(invocation.call_id), "call_id 必须每次请求唯一");
        }

        let anonymous = parse_chat_request(
            &serialize_fields(&[Field::bytes(21, b"MODEL_CLAUDE_4_SONNET_BYOK")]).unwrap(),
        )
        .unwrap();
        let anonymous = to_invocation(anonymous, &binding, &model, false).unwrap();
        assert!(anonymous.call_id.starts_with(DEVIN_CALL_ID_PREFIX));
        assert!(anonymous.conversation_id.starts_with(DEVIN_CALL_ID_PREFIX));
    }

    /// 回传的思考文本与签名（字段 11/12）必须重新拼成 Anthropic 的回放状态，否则带
    /// 工具的思考轮次没有签名块可续，每轮都要重新生成思考。
    ///
    /// 注意字段号：请求方向的 `ChatMessage` 用 11/12，网关发出的 `ChatMessageDelta`
    /// 用 9/10（见 `response::thinking_delta`）。两侧是不同的消息类型，真实客户端把
    /// delta 落到哪个字段上只有抓包能确认，所以这里只锁"读侧读到什么就拼出什么"。
    #[test]
    fn a_replayed_assistant_message_keeps_its_thinking_signature() {
        let request = parse_chat_request(&fixture()).unwrap();
        let ProjectedContent::Assistant {
            thinking,
            replay_state,
            ..
        } = &request.history[1].content
        else {
            panic!("assistant message must stay an assistant message");
        };
        assert_eq!(thinking, "thinking");
        let replay = replay_state.as_ref().expect("签名齐全时必须给出回放状态");
        assert_eq!(replay.provider_kind, "anthropic");
        assert_eq!(
            replay.value["blocks"][0],
            json!({"type": "thinking", "thinking": "thinking", "signature": "signature"})
        );

        // 只有思考没有签名：不能冒充可回放的 thinking 块。
        let unsigned = parse_chat_request(
            &serialize_fields(&[
                Field::bytes(2, b"system instructions"),
                message(vec![
                    Field::bytes(1, b"assistant-1"),
                    Field::varint(2, 2),
                    Field::bytes(3, b"text"),
                    Field::bytes(11, b"thinking"),
                ]),
                Field::bytes(21, b"MODEL_CLAUDE_4_SONNET_BYOK"),
            ])
            .unwrap(),
        )
        .unwrap();
        let ProjectedContent::Assistant { replay_state, .. } = &unsigned.history[0].content else {
            panic!("assistant message must stay an assistant message");
        };
        assert!(replay_state.is_none());
    }

    #[test]
    fn anthropic_multi_block_replay_signature_round_trips() {
        let value = json!({
            "blocks": [
                {"type": "thinking", "thinking": "first", "signature": "sig-1"},
                {"type": "redacted_thinking", "data": "opaque"}
            ]
        });
        let signature = format!(
            "{ANTHROPIC_SIGNATURE_PREFIX}{}",
            serde_json::to_string(&value).unwrap()
        );
        let payload = serialize_fields(&[
            Field::bytes(2, b"system instructions"),
            message(vec![
                Field::bytes(1, b"assistant-multi"),
                Field::varint(2, 2),
                Field::bytes(3, b"text"),
                Field::bytes(11, b"first"),
                Field::bytes(12, signature.as_bytes()),
                Field::bytes(18, ANTHROPIC_SIGNATURE_TYPE.as_bytes()),
            ]),
            Field::bytes(21, b"MODEL_CLAUDE_4_SONNET_BYOK"),
        ])
        .unwrap();
        let request = parse_chat_request(&payload).unwrap();
        let ProjectedContent::Assistant { replay_state, .. } = &request.history[0].content else {
            panic!("assistant message must stay an assistant message");
        };
        let replay = replay_state
            .as_ref()
            .expect("multi-block state must restore");
        assert_eq!(replay.provider_kind, "anthropic");
        assert_eq!(replay.value, value);
    }

    #[test]
    fn provider_default_variant_leaves_reasoning_undecided_and_explicit_effort_prefers_effort() {
        let mut request = parse_chat_request(&fixture()).unwrap();
        let binding = DevinModelBinding::new("haxsd-byok:model-a", "hash-a");
        let mut configured = model_config("hash-a");
        configured.context_window_tokens = Some(500_000);

        request.requested_model = "haxsd-byok:model-a~default~128000".into();
        let invocation = to_invocation(request.clone(), &binding, &configured, false).unwrap();
        assert_eq!(invocation.request.model.reasoning.enabled, None);
        assert_eq!(invocation.request.model.reasoning.effort, None);
        assert!(!invocation.request.model.reasoning.prefer_effort);

        request.requested_model = "haxsd-byok:model-a~high~128000".into();
        let invocation = to_invocation(request, &binding, &configured, false).unwrap();
        assert_eq!(invocation.request.model.reasoning.enabled, Some(true));
        assert_eq!(
            invocation.request.model.reasoning.effort.as_deref(),
            Some("high")
        );
        assert!(invocation.request.model.reasoning.prefer_effort);
    }

    #[test]
    fn responses_reasoning_state_is_restored_from_the_devin_signature() {
        let value = json!({
            "items": [{"type": "reasoning", "id": "reason-1", "encrypted_content": "opaque"}],
            "owner": {"upstream": "https://api.deepseek.com", "model": "deepseek-flash"}
        });
        let signature = format!(
            "{RESPONSES_SIGNATURE_PREFIX}{}",
            serde_json::to_string(&value).unwrap()
        );
        let payload = serialize_fields(&[
            Field::bytes(2, b"system instructions"),
            message(vec![
                Field::bytes(1, b"assistant-responses"),
                Field::varint(2, 2),
                Field::bytes(3, b"text"),
                Field::bytes(12, signature.as_bytes()),
            ]),
            Field::bytes(21, b"deepseek-flash"),
        ])
        .unwrap();
        let request = parse_chat_request(&payload).unwrap();
        let ProjectedContent::Assistant { replay_state, .. } = &request.history[0].content else {
            panic!("assistant message must stay an assistant message");
        };
        let replay = replay_state.as_ref().expect("Responses 状态必须恢复");
        assert_eq!(replay.provider_kind, "openai_responses");
        assert_eq!(replay.value, value);
    }

    #[test]
    fn invocation_uses_the_primary_binding_hash() {
        let request = parse_chat_request(&fixture()).unwrap();
        let binding = DevinModelBinding::new("MODEL_CLAUDE_4_SONNET_BYOK", "primary-hash");

        let invocation = to_invocation(
            request.clone(),
            &binding,
            &model_config("primary-hash"),
            false,
        )
        .unwrap();
        assert_eq!(invocation.request.model.model_id, "primary-hash");
        assert!(to_invocation(
            request.clone(),
            &binding,
            &model_config("other-hash"),
            false
        )
        .is_err());

        // 压缩轮会继承会话模型；绑定 hash 可能已经变化，只要调用方随后覆盖模型即可。
        let inherited_request = parse_chat_request(&fixture()).unwrap();
        assert!(
            to_invocation(
                inherited_request,
                &binding,
                &model_config("other-hash"),
                true
            )
            .is_ok(),
            "inherited compaction must tolerate a changed binding hash"
        );
    }

    /// Devin 不声明用量时走**共享**估算（`model::estimate_context_tokens`），不再有自己的
    /// 第二套实现：同一个会话在 Cursor 与 Devin 两条路上报出的上下文数必须一致。
    #[test]
    fn the_context_estimate_comes_from_the_shared_implementation() {
        // 与 fixture 相同，但去掉消息字段 4（Devin 声明的已用 token）。
        let payload = fixture();
        let fields = super::super::wire::parse_fields(&payload).unwrap();
        let without_declared = fields
            .into_iter()
            .map(|field| match (field.number, field.value) {
                (3, super::super::wire::FieldValue::Bytes(inner)) => {
                    let kept = super::super::wire::parse_fields(&inner)
                        .unwrap()
                        .into_iter()
                        .filter(|nested| nested.number != 4)
                        .collect::<Vec<_>>();
                    Field::bytes(3, serialize_fields(&kept).unwrap())
                }
                (number, value) => super::super::wire::Field { number, value },
            })
            .collect::<Vec<_>>();
        let payload = serialize_fields(&without_declared).unwrap();

        let request = parse_chat_request(&payload).unwrap();

        assert_eq!(request.context_token_source, ContextTokenSource::Estimate);
        let expected = crate::model::estimate_context_tokens(
            &PromptSpec {
                instructions: request.system.clone(),
                tools: request.tools.clone(),
            },
            &request.history,
        );
        assert_eq!(request.context_tokens, expected);
        assert!(request.context_tokens > 0);
    }

    #[test]
    fn native_selected_parameters_are_frozen_into_the_invocation() {
        let mut request = parse_chat_request(&fixture()).unwrap();
        request.requested_model = "haxsd-byok:model-a~low~128000".into();
        let binding = DevinModelBinding::new("haxsd-byok:model-a", "hash-a");
        let mut configured = model_config("hash-a");
        configured.context_window_tokens = Some(500_000);
        configured.reasoning_effort = Some("max".into());
        let invocation = to_invocation(request.clone(), &binding, &configured, false).unwrap();
        assert_eq!(
            invocation.request.model.reasoning.effort.as_deref(),
            Some("low")
        );
        assert_eq!(
            invocation.request.model.context_window_tokens,
            Some(128_000)
        );
        configured.reasoning_effort = Some("high".into());
        configured.context_window_tokens = Some(256_000);
        assert_eq!(
            invocation.request.model.reasoning.effort.as_deref(),
            Some("low")
        );
        assert_eq!(
            invocation.request.model.context_window_tokens,
            Some(128_000)
        );
        request.requested_model = "haxsd-byok:model-a~max~1000000".into();
        // 配置改过之后旧变体名不再出现在列表里：它仍然指同一个绑定模型，按当前
        // 配置继续，而不是把整轮拒掉。
        let drifted = to_invocation(request.clone(), &binding, &configured, false).unwrap();
        assert_eq!(
            drifted.request.model.reasoning.effort.as_deref(),
            Some("high")
        );
        assert_eq!(drifted.request.model.context_window_tokens, Some(256_000));
        // 真正不属于这个绑定的 UID 仍然拒绝。
        request.requested_model = "haxsd-byok:model-b~low~128000".into();
        assert!(to_invocation(request, &binding, &configured, false).is_err());
    }

    #[test]
    fn native_explicit_efforts_are_not_replaced_by_the_model_default() {
        let binding = DevinModelBinding::new("haxsd-byok:model-a", "hash-a");
        let mut configured = model_config("hash-a");
        configured.context_window_tokens = Some(500_000);
        configured.reasoning_effort = Some("high".into());
        for effort in ["low", "medium", "high", "xhigh", "max"] {
            let mut request = parse_chat_request(&fixture()).unwrap();
            request.requested_model = format!("haxsd-byok:model-a~{effort}~128000");
            let invocation = to_invocation(request, &binding, &configured, false).unwrap();
            assert_eq!(
                invocation.request.model.reasoning.effort.as_deref(),
                Some(effort)
            );
        }
    }

    #[test]
    fn native_default_uses_the_configured_provider_effort() {
        let mut request = parse_chat_request(&fixture()).unwrap();
        request.requested_model = "haxsd-byok:model-a".into();
        let binding = DevinModelBinding::new("haxsd-byok:model-a", "hash-a");
        let mut configured = model_config("hash-a");
        configured.model_type = ModelType::Anthropic;
        configured.reasoning_effort = Some("max".into());
        configured.anthropic_thinking_effort = Some("low".into());
        let invocation = to_invocation(request, &binding, &configured, false).unwrap();
        assert_eq!(
            invocation.request.model.reasoning.effort.as_deref(),
            Some("low")
        );
    }

    /// 参数拼坏时以前静默换成 `{}`，模型会看到自己上一轮没要任何参数，然后重试同一个
    /// 空调用。现在让这一轮失败，并指明是哪个调用。
    #[test]
    fn invalid_tool_arguments_fail_instead_of_becoming_an_empty_object() {
        let call = serialize_fields(&[
            Field::bytes(1, b"call-1"),
            Field::bytes(2, b"todo_write"),
            Field::bytes(3, br#"[content":""#),
        ])
        .unwrap();
        let payload = serialize_fields(&[
            Field::bytes(2, b"system instructions"),
            message(vec![
                Field::bytes(1, b"assistant-1"),
                Field::varint(2, 2),
                Field::bytes(3, b"text"),
                Field::bytes(6, call),
            ]),
            Field::bytes(21, b"MODEL_CLAUDE_4_SONNET_BYOK"),
        ])
        .unwrap();

        let error = parse_chat_request(&payload).unwrap_err().to_string();
        assert!(
            error.contains("call-1"),
            "错误里要能认出错在哪个调用: {error}"
        );
    }

    /// 字段 12（tool choice）没有可核对的编码，也没有对应的模型请求字段。以前它让整轮
    /// 对话失败，现在只被忽略。
    #[test]
    fn an_unmodelled_tool_choice_field_does_not_fail_the_turn() {
        let payload = serialize_fields(&[
            Field::bytes(2, b"system instructions"),
            message(vec![
                Field::bytes(1, b"user-1"),
                Field::varint(2, 1),
                Field::bytes(3, b"hello"),
            ]),
            Field::bytes(12, b"read_file"),
            Field::bytes(21, b"MODEL_CLAUDE_4_SONNET_BYOK"),
        ])
        .unwrap();

        let request = parse_chat_request(&payload).unwrap();
        assert_eq!(request.history.len(), 1);
    }

    /// 回传的思考块带的是 Anthropic 签名。绑定 OpenAI Chat 协议时那段签名无法回放，
    /// 以前 `openai_chat` 按 `provider_kind` 过滤掉，于是每轮工具循环都重新思考一遍。
    #[test]
    fn thinking_is_replayed_in_the_protocol_of_the_bound_model() {
        let request = parse_chat_request(&fixture()).unwrap();
        let binding = DevinModelBinding {
            model_uid: "MODEL_CLAUDE_4_SONNET_BYOK".into(),
            model_hash: "0123abcd".into(),
            enabled: true,
            ..DevinModelBinding::new("", "")
        };

        let mut anthropic_model = model_config("0123abcd");
        anthropic_model.model_type = ModelType::Anthropic;
        let anthropic = to_invocation(request.clone(), &binding, &anthropic_model, false).unwrap();
        let ProjectedContent::Assistant { replay_state, .. } =
            &anthropic.request.history[1].content
        else {
            panic!("assistant message must stay an assistant message");
        };
        assert_eq!(replay_state.as_ref().unwrap().provider_kind, "anthropic");

        let openai = to_invocation(request, &binding, &model_config("0123abcd"), false).unwrap();
        let ProjectedContent::Assistant { replay_state, .. } = &openai.request.history[1].content
        else {
            panic!("assistant message must stay an assistant message");
        };
        let replay = replay_state
            .as_ref()
            .expect("OpenAI 绑定时要按 reasoning_content 回放");
        assert_eq!(replay.provider_kind, "openai_chat");
        assert_eq!(replay.value["reasoning_content"], json!("thinking"));
    }

    #[test]
    fn expired_and_mid_conversation_system_messages_preserve_prefix_stability() {
        let payload = serialize_fields(&[
            Field::bytes(2, b"base system"),
            message(vec![
                Field::bytes(1, b"sys-lead"),
                Field::varint(2, SOURCE_SYSTEM),
                Field::bytes(3, b"lead instruction"),
            ]),
            message(vec![
                Field::bytes(1, b"user-1"),
                Field::varint(2, SOURCE_USER),
                Field::bytes(3, b"hello"),
            ]),
            message(vec![
                Field::bytes(1, b"sys-expired"),
                Field::varint(2, SOURCE_SYSTEM),
                Field::bytes(3, b"expired note"),
                Field::varint(24, 1),
            ]),
            message(vec![
                Field::bytes(1, b"assistant-1"),
                Field::varint(2, SOURCE_ASSISTANT),
                Field::bytes(
                    6,
                    serialize_fields(&[
                        Field::bytes(1, b"call-1"),
                        Field::bytes(2, b"read_file"),
                        Field::bytes(3, b"{}"),
                    ])
                    .unwrap(),
                ),
            ]),
            message(vec![
                Field::bytes(1, b"sys-mid"),
                Field::varint(2, SOURCE_SYSTEM),
                Field::bytes(3, b"mid turn reminder"),
            ]),
            message(vec![
                Field::bytes(1, b"tool-1"),
                Field::varint(2, SOURCE_TOOL),
                Field::bytes(3, b"file ok"),
                Field::bytes(7, b"call-1"),
            ]),
            Field::bytes(21, b"haxsd-byok:a"),
            Field::bytes(27, b"cache-key-27"),
            Field::bytes(28, b"session-28"),
        ])
        .unwrap();

        let request = parse_chat_request(&payload).unwrap();
        assert_eq!(request.system, "base system\nlead instruction");
        assert_eq!(request.history.len(), 4);
        assert_eq!(request.history[0].role, Role::User);
        assert_eq!(request.history[1].role, Role::Assistant);
        assert_eq!(request.history[2].role, Role::Tool);
        assert_eq!(request.history[3].role, Role::User);
        assert_eq!(request.prompt_cache_key, "cache-key-27");

        let binding = DevinModelBinding::new("haxsd-byok:a", "hash-a");
        let invocation = to_invocation(request, &binding, &model_config("hash-a"), false).unwrap();
        assert_eq!(invocation.conversation_id, "devin:cache-key-27");
    }

    #[test]
    fn conversation_id_falls_back_to_session_id_when_cascade_id_is_empty() {
        let payload = serialize_fields(&[
            Field::bytes(2, b"sys"),
            message(vec![
                Field::bytes(1, b"u1"),
                Field::varint(2, SOURCE_USER),
                Field::bytes(3, b"hi"),
            ]),
            Field::bytes(21, b"haxsd-byok:a"),
            Field::bytes(28, b"acp-session-1"),
        ])
        .unwrap();
        let request = parse_chat_request(&payload).unwrap();
        let binding = DevinModelBinding::new("haxsd-byok:a", "hash-a");
        let invocation = to_invocation(request, &binding, &model_config("hash-a"), false).unwrap();
        assert_eq!(invocation.conversation_id, "devin:acp-session-1");
    }
}
