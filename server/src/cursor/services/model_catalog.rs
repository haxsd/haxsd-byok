//! Publishes the configured model catalog to Cursor.
use axum::{
    body::{Body, Bytes},
    extract::{Extension, State},
    http::{header, HeaderValue, Request, Response, StatusCode},
};
use bytes::{BufMut, BytesMut};
use prost::Message;

use crate::{
    api::cursor::proxy::{self, CursorProxy},
    cursor::{protocol::proto::agent::v1 as agent, transport::TransportRegistry},
    local_app::CursorHarness,
    model::{format_token_count, parse_token_count, ModelConfig},
    plugin::PluginModelDescriptor,
    store::CursorMode,
    Error, Result,
};

#[derive(Clone, PartialEq, Message)]
struct AvailableModelsAddition {
    #[prost(string, repeated, tag = "1")]
    model_names: Vec<String>,
    #[prost(message, repeated, tag = "2")]
    models: Vec<AvailableModel>,
}

#[derive(Clone, PartialEq, Message)]
struct AvailableModel {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(bool, tag = "2")]
    default_on: bool,
    #[prost(bool, optional, tag = "5")]
    supports_agent: Option<bool>,
    #[prost(int32, optional, tag = "6")]
    degradation_status: Option<i32>,
    #[prost(message, optional, tag = "8")]
    tooltip_data: Option<TooltipData>,
    #[prost(bool, optional, tag = "9")]
    supports_thinking: Option<bool>,
    #[prost(bool, optional, tag = "10")]
    supports_images: Option<bool>,
    #[prost(bool, optional, tag = "14")]
    supports_max_mode: Option<bool>,
    #[prost(string, optional, tag = "17")]
    client_display_name: Option<String>,
    #[prost(string, optional, tag = "18")]
    server_model_name: Option<String>,
    #[prost(bool, optional, tag = "19")]
    supports_non_max_mode: Option<bool>,
    #[prost(message, optional, tag = "20")]
    tooltip_data_for_max_mode: Option<TooltipData>,
    #[prost(bool, optional, tag = "21")]
    is_recommended_for_background_composer: Option<bool>,
    #[prost(bool, optional, tag = "22")]
    supports_plan_mode: Option<bool>,
    #[prost(string, optional, tag = "24")]
    inputbox_short_model_name: Option<String>,
    #[prost(bool, optional, tag = "25")]
    supports_sandboxing: Option<bool>,
    #[prost(bool, optional, tag = "26")]
    supports_cmd_k: Option<bool>,
    #[prost(message, repeated, tag = "29")]
    parameter_definitions: Vec<ModelParameterDefinition>,
    #[prost(message, repeated, tag = "30")]
    variants: Vec<ModelVariant>,
    #[prost(string, repeated, tag = "36")]
    legacy_slugs: Vec<String>,
    #[prost(int32, optional, tag = "38")]
    named_model_section_index: Option<i32>,
    #[prost(string, optional, tag = "41")]
    vendor_name: Option<String>,
    #[prost(message, optional, tag = "42")]
    vendor: Option<AvailableModelVendor>,
    #[prost(message, repeated, tag = "48")]
    model_picker_badges: Vec<ModelPickerBadge>,
}

#[derive(Clone, PartialEq, Message)]
struct TooltipData {
    #[prost(string, optional, tag = "7")]
    markdown_content: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
struct ModelParameterDefinition {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(string, tag = "2")]
    name: String,
    #[prost(string, optional, tag = "3")]
    markdown_tooltip: Option<String>,
    #[prost(message, optional, tag = "4")]
    parameter_type: Option<ModelParameterType>,
    #[prost(bool, optional, tag = "5")]
    is_cycleable_by_hotkey: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
struct ModelParameterType {
    #[prost(message, optional, tag = "1")]
    boolean_parameter: Option<BooleanParameter>,
    #[prost(message, optional, tag = "2")]
    enum_parameter: Option<EnumParameter>,
}

#[derive(Clone, PartialEq, Message)]
struct BooleanParameter {
    #[prost(message, repeated, tag = "1")]
    values: Vec<BooleanParameterValue>,
}

#[derive(Clone, PartialEq, Message)]
struct BooleanParameterValue {
    #[prost(string, tag = "1")]
    value: String,
    #[prost(string, optional, tag = "2")]
    display_name: Option<String>,
    #[prost(bool, optional, tag = "3")]
    increases_model_cost: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
struct EnumParameter {
    #[prost(message, repeated, tag = "1")]
    values: Vec<EnumParameterValue>,
}

#[derive(Clone, PartialEq, Message)]
struct EnumParameterValue {
    #[prost(string, tag = "1")]
    value: String,
    #[prost(string, optional, tag = "2")]
    display_name: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
struct ModelVariant {
    #[prost(message, repeated, tag = "1")]
    parameter_values: Vec<ModelParameterValue>,
    #[prost(string, tag = "2")]
    display_name: String,
    #[prost(bool, tag = "3")]
    is_max_mode: bool,
    #[prost(bool, optional, tag = "4")]
    is_default_max_config: Option<bool>,
    #[prost(bool, optional, tag = "5")]
    is_default_non_max_config: Option<bool>,
    #[prost(message, optional, tag = "6")]
    tooltip_data: Option<TooltipData>,
    #[prost(string, optional, tag = "8")]
    display_name_outside_picker: Option<String>,
    #[prost(string, optional, tag = "9")]
    variant_string_representation: Option<String>,
    #[prost(string, optional, tag = "11")]
    legacy_slug: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
struct ModelParameterValue {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(string, tag = "2")]
    value: String,
}

#[derive(Clone, PartialEq, Message)]
struct ModelPickerBadge {
    #[prost(string, tag = "1")]
    label: String,
    #[prost(int32, tag = "2")]
    variant: i32,
    #[prost(bool, tag = "3")]
    dismiss_on_selection: bool,
}

#[derive(Clone, PartialEq, Message)]
struct AvailableModelVendor {
    #[prost(int32, tag = "1")]
    id: i32,
    #[prost(string, tag = "2")]
    display_name: String,
}

#[derive(Clone, PartialEq, Message)]
struct UsableModelsAddition {
    #[prost(message, repeated, tag = "1")]
    models: Vec<agent::ModelDetails>,
}

#[derive(Clone, PartialEq, Message)]
struct DefaultModelResponse {
    #[prost(string, tag = "1")]
    model: String,
    #[prost(string, tag = "2")]
    thinking_model: String,
    #[prost(bool, tag = "3")]
    max_mode: bool,
    #[prost(string, tag = "4")]
    next_default_set_date: String,
}

#[derive(Clone, PartialEq, Message)]
struct DefaultModelNudgeDataResponse {
    #[prost(string, tag = "1")]
    nudge_date: String,
    #[prost(bool, tag = "2")]
    should_default_switch_on_new_chat: bool,
    #[prost(string, repeated, tag = "3")]
    models_with_no_default_switch: Vec<String>,
    #[prost(string, tag = "4")]
    conversion_model_override: String,
}

const CLI_LOCAL_MODEL_API_KEY: &str = "cursor-byok-local";

const CONTEXTS: [(&str, &str); 5] = [
    ("200k", "200K"),
    ("356k", "356K"),
    ("500k", "500K"),
    ("800k", "800K"),
    ("1m", "1M"),
];
const EFFORTS: [(&str, &str); 5] = [
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra High"),
    ("max", "Max"),
];
/// 未配置窗口时的默认上下文档位（与历史行为一致）。
const DEFAULT_CONTEXT: &str = "200k";

/// 默认档位：模型配置了窗口就用窗口（匹配到标准名称则用标准名称），否则 200K。
///
/// 以前无论模型窗口多大默认都是 200K：32K/128K 模型的压缩阈值高于上游窗口，
/// 请求会被上游以超长拒绝。默认值与选项都必须从模型配置来。
fn default_context(context_window_tokens: Option<u64>) -> String {
    let Some(tokens) = context_window_tokens else {
        return DEFAULT_CONTEXT.to_owned();
    };
    CONTEXTS
        .iter()
        .find(|(value, _)| parse_token_count(value) == Some(tokens))
        .map_or_else(|| tokens.to_string(), |(value, _)| (*value).to_owned())
}

fn context_options(context_window_tokens: Option<u64>) -> Vec<(String, String)> {
    let mut contexts = CONTEXTS
        .iter()
        .filter(|(value, _)| {
            context_window_tokens.is_none_or(|tokens| {
                parse_token_count(value).is_none_or(|standard| standard <= tokens)
            })
        })
        .map(|(value, display_name)| ((*value).to_owned(), (*display_name).to_owned()))
        .collect::<Vec<_>>();
    if let Some(tokens) = context_window_tokens {
        let duplicate = contexts
            .iter()
            .any(|(existing, _)| parse_token_count(existing) == Some(tokens));
        if !duplicate {
            contexts.push((
                tokens.to_string(),
                format!("{} (Custom)", format_token_count(tokens)),
            ));
        }
    }
    contexts
}

pub async fn available_models(
    State(registry): State<TransportRegistry>,
    Extension(proxy): Extension<CursorProxy>,
    Extension(harness): Extension<CursorHarness>,
    request: Request<Body>,
) -> Result<Response<Body>> {
    let mode = registry.store().cursor_mode().await?;
    let models = registry.store().models().await?;
    let vision_fallback = match registry.store().vision_settings().await? {
        crate::store::VisionSettings::Model { model_hash } => models
            .iter()
            .any(|model| model.model_hash == model_hash && model.supports_images),
        crate::store::VisionSettings::Disabled => false,
    };
    let plugin_models = match registry.plugins() {
        Some(plugins) => plugins.configured_models().await,
        None => Vec::new(),
    };
    tracing::info!(
        model_count = models.len(),
        plugin_model_count = plugin_models.len(),
        "appending BYOK models to Cursor AvailableModels"
    );
    let mut available_models = models
        .iter()
        .map(|model| available_model(model, vision_fallback))
        .collect::<Vec<_>>();
    available_models.extend(plugin_models.iter().map(available_plugin_model));
    let local = AvailableModelsAddition {
        model_names: models
            .iter()
            .map(|model| model.model_hash.clone())
            .chain(plugin_models.iter().map(|model| model.id.clone()))
            .collect(),
        models: available_models,
    }
    .encode_to_vec();
    if !mode.includes_official_models() {
        // 本地模式：官方模型不进列表，也不再去上游取一次必然被拒的目录。
        return Ok(local_response(local));
    }
    match proxy::forward_buffered(&proxy, request).await {
        Ok(upstream) if upstream.status.is_success() => {
            harness.catalog_health().record_success();
            merge_response(upstream, local)
        }
        Ok(upstream) => {
            harness
                .catalog_health()
                .record_failure(format!("upstream returned {}", upstream.status));
            tracing::warn!(status = %upstream.status, "Cursor model catalog upstream rejected request; using local catalog");
            Ok(local_response(local))
        }
        Err(error) => {
            harness
                .catalog_health()
                .record_failure(format!("network: {error}"));
            tracing::warn!(%error, "Cursor AvailableModels upstream unavailable; using local catalog");
            Ok(local_response(local))
        }
    }
}

pub async fn usable_models(
    State(registry): State<TransportRegistry>,
    Extension(proxy): Extension<CursorProxy>,
    Extension(harness): Extension<CursorHarness>,
    request: Request<Body>,
) -> Result<Response<Body>> {
    let mode = registry.store().cursor_mode().await?;
    let models = registry.store().models().await?;
    let plugin_models = match registry.plugins() {
        Some(plugins) => plugins.configured_models().await,
        None => Vec::new(),
    };
    tracing::info!(
        model_count = models.len(),
        plugin_model_count = plugin_models.len(),
        "appending BYOK models to Cursor GetUsableModels"
    );
    let local = UsableModelsAddition {
        models: models
            .iter()
            .map(usable_model)
            .chain(plugin_models.iter().map(usable_plugin_model))
            .collect(),
    }
    .encode_to_vec();
    if !mode.includes_official_models() {
        return Ok(local_response(local));
    }
    match proxy::forward_buffered(&proxy, request).await {
        Ok(upstream) if upstream.status.is_success() => {
            harness.catalog_health().record_success();
            merge_response(upstream, local)
        }
        Ok(upstream) => {
            harness
                .catalog_health()
                .record_failure(format!("upstream returned {}", upstream.status));
            tracing::warn!(status = %upstream.status, "Cursor model catalog upstream rejected request; using local catalog");
            Ok(local_response(local))
        }
        Err(error) => {
            harness
                .catalog_health()
                .record_failure(format!("network: {error}"));
            tracing::warn!(%error, "Cursor GetUsableModels upstream unavailable; using local catalog");
            Ok(local_response(local))
        }
    }
}

pub async fn default_model_for_cli(
    State(registry): State<TransportRegistry>,
    Extension(proxy): Extension<CursorProxy>,
    request: Request<Body>,
) -> Result<Response<Body>> {
    let mode = registry.store().cursor_mode().await?;
    let models = registry.store().models().await?;
    let plugin_models = configured_plugin_models(&registry).await;
    if forwards_default_model(mode, &models, &plugin_models) {
        if let Some(response) =
            forward_default_model(&proxy, request, "GetDefaultModelForCli").await
        {
            return Ok(response);
        }
        // 上游答不了（不可达或被拒）时没有别的来源：本机确实一个模型都没有。
        return Ok(local_response(
            agent::GetDefaultModelForCliResponse { model: None }.encode_to_vec(),
        ));
    }
    Ok(local_response(
        agent::GetDefaultModelForCliResponse {
            model: default_model_details(&models, &plugin_models),
        }
        .encode_to_vec(),
    ))
}

pub async fn default_model(
    State(registry): State<TransportRegistry>,
    Extension(proxy): Extension<CursorProxy>,
    request: Request<Body>,
) -> Result<Response<Body>> {
    let mode = registry.store().cursor_mode().await?;
    let models = registry.store().models().await?;
    let plugin_models = configured_plugin_models(&registry).await;
    if forwards_default_model(mode, &models, &plugin_models) {
        if let Some(response) = forward_default_model(&proxy, request, "GetDefaultModel").await {
            return Ok(response);
        }
    }
    Ok(local_response(
        default_model_response(&models, &plugin_models).encode_to_vec(),
    ))
}

pub async fn default_model_nudge(
    State(registry): State<TransportRegistry>,
    Extension(proxy): Extension<CursorProxy>,
    request: Request<Body>,
) -> Result<Response<Body>> {
    let mode = registry.store().cursor_mode().await?;
    let models = registry.store().models().await?;
    let plugin_models = configured_plugin_models(&registry).await;
    if forwards_default_model(mode, &models, &plugin_models) {
        if let Some(response) =
            forward_default_model(&proxy, request, "GetDefaultModelNudgeData").await
        {
            return Ok(response);
        }
    }
    Ok(local_response(
        default_model_nudge_response(&models, &plugin_models).encode_to_vec(),
    ))
}

/// 默认模型该不该问上游。
///
/// 三个端点以前只在本机模型里挑第一个：Mixed/官方模式下用户没配任何 BYOK 模型时，它们
/// 会回一个空的默认模型 id，Cursor 客户端拿着空 id 去发起对话。本机（含插件）一个模型都
/// 没有、而模式又带着官方模型时，这个问题只有上游能回答；只要有本地模型，本地那份就是
/// 用户的显式选择，不必也不该问上游。
fn forwards_default_model(
    mode: CursorMode,
    models: &[ModelConfig],
    plugin_models: &[PluginModelDescriptor],
) -> bool {
    mode.includes_official_models() && models.is_empty() && plugin_models.is_empty()
}

/// 把默认模型请求原样交给上游。返回 `None` 表示上游没答上来（不可达、被拒），由调用方
/// 退回本地响应。
async fn forward_default_model(
    proxy: &CursorProxy,
    request: Request<Body>,
    endpoint: &str,
) -> Option<Response<Body>> {
    match proxy::forward_buffered(proxy, request).await {
        Ok(response) if response.status.is_success() => Some(response.into_response()),
        Ok(response) => {
            tracing::warn!(endpoint, status = %response.status, "Cursor default model upstream rejected request");
            None
        }
        Err(error) => {
            tracing::warn!(endpoint, %error, "Cursor default model upstream unavailable");
            None
        }
    }
}

async fn configured_plugin_models(registry: &TransportRegistry) -> Vec<PluginModelDescriptor> {
    match registry.plugins() {
        Some(plugins) => plugins.configured_models().await,
        None => Vec::new(),
    }
}

fn default_model_details(
    models: &[ModelConfig],
    plugin_models: &[PluginModelDescriptor],
) -> Option<agent::ModelDetails> {
    models
        .first()
        .map(usable_model)
        .or_else(|| plugin_models.first().map(usable_plugin_model))
}

fn default_model_id<'a>(
    models: &'a [ModelConfig],
    plugin_models: &'a [PluginModelDescriptor],
) -> &'a str {
    models
        .first()
        .map(|model| model.model_hash.as_str())
        .or_else(|| plugin_models.first().map(|model| model.id.as_str()))
        .unwrap_or_default()
}

fn default_model_response(
    models: &[ModelConfig],
    plugin_models: &[PluginModelDescriptor],
) -> DefaultModelResponse {
    let model = default_model_id(models, plugin_models).to_owned();
    DefaultModelResponse {
        thinking_model: model.clone(),
        model,
        max_mode: false,
        next_default_set_date: String::new(),
    }
}

fn default_model_nudge_response(
    models: &[ModelConfig],
    plugin_models: &[PluginModelDescriptor],
) -> DefaultModelNudgeDataResponse {
    DefaultModelNudgeDataResponse {
        nudge_date: "0".into(),
        should_default_switch_on_new_chat: false,
        models_with_no_default_switch: models
            .iter()
            .map(|model| model.model_hash.clone())
            .chain(plugin_models.iter().map(|model| model.id.clone()))
            .collect(),
        conversion_model_override: String::new(),
    }
}

/// 把本机模型追加到上游返回的目录后面。调用方已经确认上游是 2xx。
fn merge_response(upstream: proxy::BufferedResponse, extra: Vec<u8>) -> Result<Response<Body>> {
    let (framed, payload) = unary_payload(&upstream.body)?;
    let body = if framed {
        let mut merged = BytesMut::with_capacity(5 + payload.len() + extra.len());
        merged.put_u8(0);
        merged.put_u32((payload.len() + extra.len()) as u32);
        merged.extend_from_slice(payload);
        merged.extend_from_slice(&extra);
        merged.freeze()
    } else {
        let mut merged = BytesMut::with_capacity(payload.len() + extra.len());
        merged.extend_from_slice(payload);
        merged.extend_from_slice(&extra);
        merged.freeze()
    };
    Ok(upstream.with_body(body))
}

fn local_response(body: Vec<u8>) -> Response<Body> {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/proto"),
    );
    response
}

fn unary_payload(body: &Bytes) -> Result<(bool, &[u8])> {
    if body.len() < 5 {
        return Ok((false, body));
    }
    let flags = body[0];
    let length = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize;
    if length != body.len() - 5 {
        return Ok((false, body));
    }
    if flags != 0 {
        return Err(Error::Protocol(format!(
            "cannot merge compressed or terminal model catalog frame: flags={flags}"
        )));
    }
    Ok((true, &body[5..]))
}

const SERVICE_TIERS: [(&str, &str); 3] = [
    ("default", "Standard"),
    ("priority", "Fast"),
    ("ultrafast", "Ultrafast"),
];
const FAST_TOGGLE: [(&str, &str); 2] = [("false", ""), ("true", "Fast")];

fn configured_default_effort(model: &ModelConfig) -> &'static str {
    let raw = match model.model_type {
        crate::model::ModelType::Anthropic => model.anthropic_thinking_effort.as_deref(),
        crate::model::ModelType::OpenAi => model.reasoning_effort.as_deref(),
    };
    match raw
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("low") => "low",
        Some("medium") => "medium",
        Some("high") => "high",
        Some("xhigh") => "xhigh",
        Some("max") => "max",
        _ => "high",
    }
}

fn available_model(model: &ModelConfig, vision_fallback: bool) -> AvailableModel {
    let contexts = context_options(model.context_window_tokens);
    let default_context = default_context(model.context_window_tokens);
    let default_effort = configured_default_effort(model);
    let tooltip = model_tooltip(model);
    let ultrafast = model.uses_ultrafast_by_default();
    let variants = model_variants(
        &model.model_hash,
        &model.display_name,
        &tooltip,
        &contexts,
        &default_context,
        default_effort,
        true,
        ultrafast,
    );
    let legacy_slugs = variants
        .iter()
        .filter_map(|variant| variant.legacy_slug.clone())
        .collect();
    AvailableModel {
        name: model.model_hash.clone(),
        default_on: true,
        supports_agent: Some(true),
        degradation_status: Some(0),
        tooltip_data: Some(tooltip.clone()),
        supports_thinking: Some(true),
        supports_images: Some(model.supports_images || vision_fallback),
        supports_max_mode: Some(true),
        client_display_name: Some(model.display_name.clone()),
        server_model_name: Some(model.model_hash.clone()),
        supports_non_max_mode: Some(true),
        tooltip_data_for_max_mode: Some(tooltip),
        is_recommended_for_background_composer: Some(false),
        supports_plan_mode: Some(true),
        inputbox_short_model_name: Some(model.display_name.clone()),
        supports_sandboxing: Some(true),
        supports_cmd_k: Some(false),
        parameter_definitions: model_parameters(&contexts, true, ultrafast),
        variants,
        legacy_slugs,
        named_model_section_index: Some(1),
        vendor_name: Some("cursor".into()),
        vendor: Some(AvailableModelVendor {
            id: 6,
            display_name: "Cursor".into(),
        }),
        model_picker_badges: vec![ModelPickerBadge {
            label: model
                .group_name
                .clone()
                .unwrap_or_else(|| provider_host(&model.base_url)),
            variant: 1,
            dismiss_on_selection: false,
        }],
    }
}

/// 徽章回退标签:base_url 的主机名。入库时已校验为带主机的 HTTP(S) URL,
/// 解析失败仅是理论分支,此时原样返回 base_url。
fn provider_host(base_url: &str) -> String {
    reqwest::Url::parse(base_url.trim())
        .ok()
        .and_then(|url| url.host_str().map(str::to_lowercase))
        .unwrap_or_else(|| base_url.trim().into())
}

fn model_parameters(
    contexts: &[(String, String)],
    thinking: bool,
    ultrafast: bool,
) -> Vec<ModelParameterDefinition> {
    let mut parameters = vec![ModelParameterDefinition {
        id: "context".into(),
        name: "Context".into(),
        markdown_tooltip: Some("Context size used to trigger conversation compaction.".into()),
        parameter_type: Some(ModelParameterType {
            boolean_parameter: None,
            enum_parameter: Some(EnumParameter {
                values: contexts
                    .iter()
                    .map(|(value, display_name)| EnumParameterValue {
                        value: value.clone(),
                        display_name: Some(display_name.clone()),
                    })
                    .collect(),
            }),
        }),
        is_cycleable_by_hotkey: Some(false),
    }];
    if thinking {
        parameters.push(ModelParameterDefinition {
            id: "reasoning".into(),
            name: "Effort".into(),
            markdown_tooltip: Some("Effort the model uses to generate its response.".into()),
            parameter_type: Some(ModelParameterType {
                boolean_parameter: None,
                enum_parameter: Some(EnumParameter {
                    values: EFFORTS
                        .into_iter()
                        .map(|(value, display_name)| EnumParameterValue {
                            value: value.into(),
                            display_name: Some(display_name.into()),
                        })
                        .collect(),
                }),
            }),
            is_cycleable_by_hotkey: Some(true),
        });
    }
    if ultrafast {
        parameters.push(ModelParameterDefinition {
            id: "service_tier".into(),
            name: "Speed".into(),
            markdown_tooltip: Some(
                "Ultrafast availability and pricing depend on the upstream model and account."
                    .into(),
            ),
            parameter_type: Some(ModelParameterType {
                boolean_parameter: None,
                enum_parameter: Some(EnumParameter {
                    values: SERVICE_TIERS
                        .iter()
                        .map(|(value, name)| EnumParameterValue {
                            value: (*value).into(),
                            display_name: Some((*name).into()),
                        })
                        .collect(),
                }),
            }),
            is_cycleable_by_hotkey: Some(false),
        });
        return parameters;
    }
    parameters.push(ModelParameterDefinition {
        id: "fast".into(),
        name: "Fast".into(),
        markdown_tooltip: Some("Significantly faster but consumes more usage".into()),
        parameter_type: Some(ModelParameterType {
            boolean_parameter: Some(BooleanParameter {
                values: vec![
                    BooleanParameterValue {
                        value: "false".into(),
                        display_name: None,
                        increases_model_cost: None,
                    },
                    BooleanParameterValue {
                        value: "true".into(),
                        display_name: Some("Fast".into()),
                        increases_model_cost: Some(true),
                    },
                ],
            }),
            enum_parameter: None,
        }),
        is_cycleable_by_hotkey: Some(false),
    });
    parameters
}

#[allow(clippy::too_many_arguments)]
fn model_variants(
    name: &str,
    display_name: &str,
    tooltip: &TooltipData,
    contexts: &[(String, String)],
    default_context: &str,
    default_effort: &str,
    thinking: bool,
    ultrafast: bool,
) -> Vec<ModelVariant> {
    let (speed_id, speeds, default_speed) = if ultrafast {
        ("service_tier", SERVICE_TIERS.as_slice(), "ultrafast")
    } else {
        ("fast", FAST_TOGGLE.as_slice(), "false")
    };
    // 非思考模型没有 Effort 轴,变体网格只剩 Context × Speed。
    let efforts: &[Option<(&str, &str)>] = if thinking {
        &[
            Some(EFFORTS[0]),
            Some(EFFORTS[1]),
            Some(EFFORTS[2]),
            Some(EFFORTS[3]),
            Some(EFFORTS[4]),
        ]
    } else {
        &[None]
    };
    let mut variants = Vec::with_capacity(contexts.len() * efforts.len() * speeds.len());
    for (context, context_name) in contexts {
        for effort in efforts {
            for (speed_value, speed_name) in speeds {
                variants.push(model_variant(
                    name,
                    display_name,
                    tooltip,
                    context,
                    context_name,
                    default_context,
                    *effort,
                    (speed_id, speed_value, speed_name),
                    context == default_context
                        && *speed_value == default_speed
                        && effort.is_none_or(|(effort, _)| effort == default_effort),
                ));
            }
        }
    }
    variants
}

#[allow(clippy::too_many_arguments)]
fn model_variant(
    name: &str,
    display_name: &str,
    tooltip: &TooltipData,
    context: &str,
    context_name: &str,
    default_context: &str,
    effort: Option<(&str, &str)>,
    speed: (&str, &str, &str),
    is_default: bool,
) -> ModelVariant {
    let (speed_id, speed_value, speed_name) = speed;
    let mut suffix = Vec::with_capacity(3);
    if context != default_context {
        suffix.push(context_name);
    }
    if let Some((_, effort_name)) = effort {
        suffix.push(effort_name);
    }
    if !speed_name.is_empty() {
        suffix.push(speed_name);
    }
    let suffix = suffix.join(" ");
    let display_name = if suffix.is_empty() {
        display_name.to_owned()
    } else {
        format!(
            "{display_name} <span style=\"color: var(--cursor-text-tertiary);\">{suffix}</span>"
        )
    };
    let mut parameter_values = vec![ModelParameterValue {
        id: "context".into(),
        value: context.into(),
    }];
    if let Some((effort, _)) = effort {
        parameter_values.push(ModelParameterValue {
            id: "reasoning".into(),
            value: effort.into(),
        });
    }
    parameter_values.push(ModelParameterValue {
        id: speed_id.into(),
        value: speed_value.into(),
    });
    ModelVariant {
        parameter_values,
        display_name: display_name.clone(),
        is_max_mode: false,
        is_default_max_config: is_default.then_some(true),
        is_default_non_max_config: is_default.then_some(true),
        tooltip_data: Some(tooltip.clone()),
        display_name_outside_picker: Some(display_name),
        variant_string_representation: Some(match effort {
            Some((effort, _)) => {
                format!("{name}[context={context},reasoning={effort},{speed_id}={speed_value}]")
            }
            None => format!("{name}[context={context},{speed_id}={speed_value}]"),
        }),
        legacy_slug: Some(format!(
            "{name}-{context}{}{}",
            effort
                .map(|(effort, _)| format!("-{effort}"))
                .unwrap_or_default(),
            match speed_value {
                "true" | "priority" => "-fast",
                "ultrafast" => "-ultrafast",
                _ => "",
            }
        )),
    }
}

fn model_tooltip(model: &ModelConfig) -> TooltipData {
    TooltipData {
        markdown_content: Some(model.tooltip_data.clone()),
    }
}

fn available_plugin_model(model: &PluginModelDescriptor) -> AvailableModel {
    let tooltip = TooltipData {
        markdown_content: model.description.clone(),
    };
    // Effort 与上下文档位由宿主统一提供,与内置模型一致;插件不再声明这两项。
    let contexts = context_options(None);
    let variants = model_variants(
        &model.id,
        &model.display_name,
        &tooltip,
        &contexts,
        DEFAULT_CONTEXT,
        "high",
        true,
        false,
    );
    let legacy_slugs = variants
        .iter()
        .filter_map(|variant| variant.legacy_slug.clone())
        .collect();
    AvailableModel {
        name: model.id.clone(),
        default_on: true,
        supports_agent: Some(true),
        degradation_status: Some(0),
        tooltip_data: Some(tooltip.clone()),
        supports_thinking: Some(true),
        supports_images: Some(model.images),
        supports_max_mode: Some(false),
        client_display_name: Some(model.display_name.clone()),
        server_model_name: Some(model.id.clone()),
        supports_non_max_mode: Some(true),
        tooltip_data_for_max_mode: Some(tooltip.clone()),
        is_recommended_for_background_composer: Some(false),
        supports_plan_mode: Some(true),
        inputbox_short_model_name: Some(model.display_name.clone()),
        supports_sandboxing: Some(true),
        supports_cmd_k: Some(false),
        parameter_definitions: model_parameters(&contexts, true, false),
        variants,
        legacy_slugs,
        named_model_section_index: Some(1),
        vendor_name: Some(model.provider_type.clone()),
        vendor: Some(AvailableModelVendor {
            id: 6,
            display_name: model.provider_type.clone(),
        }),
        model_picker_badges: vec![ModelPickerBadge {
            label: model.plugin_name.clone(),
            variant: 1,
            dismiss_on_selection: false,
        }],
    }
}

fn cli_local_model_credentials() -> agent::model_details::Credentials {
    agent::model_details::Credentials::ApiKeyCredentials(agent::ApiKeyCredentials {
        api_key: CLI_LOCAL_MODEL_API_KEY.into(),
        base_url: None,
    })
}

fn usable_plugin_model(model: &PluginModelDescriptor) -> agent::ModelDetails {
    agent::ModelDetails {
        model_id: model.id.clone(),
        display_model_id: model.id.clone(),
        display_name: model.display_name.clone(),
        display_name_short: model.display_name.clone(),
        thinking_details: Some(agent::ThinkingDetails::default()),
        credentials: Some(cli_local_model_credentials()),
        ..Default::default()
    }
}

fn usable_model(model: &ModelConfig) -> agent::ModelDetails {
    agent::ModelDetails {
        model_id: model.model_hash.clone(),
        display_model_id: model.model_hash.clone(),
        display_name: model.display_name.clone(),
        display_name_short: model.display_name.clone(),
        thinking_details: Some(agent::ThinkingDetails::default()),
        credentials: Some(cli_local_model_credentials()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ModelType, OPENAI_CHAT_ENDPOINT};

    fn model() -> ModelConfig {
        ModelConfig {
            model_hash: "local-model-hash".into(),
            sort_order: 0,
            display_name: "Local Model".into(),
            group_name: None,
            model_type: ModelType::OpenAi,
            model_family: Default::default(),
            base_url: "https://provider.example/v1/chat/completions".into(),
            use_full_url: true,
            api_key: "provider-secret".into(),
            tooltip_data: "Local Model".into(),
            model_id: "upstream-model".into(),
            reasoning_effort: None,
            openai_endpoint: OPENAI_CHAT_ENDPOINT.into(),
            openai_extra_params_enabled: false,
            openai_extra_params: serde_json::json!({}),
            custom_headers_enabled: false,
            custom_headers: serde_json::json!({}),
            anthropic_extra_params_enabled: false,
            anthropic_extra_params: serde_json::json!({}),
            context_window_tokens: None,
            max_completion_tokens: None,
            anthropic_max_tokens: None,
            anthropic_thinking_effort: None,
            thinking_budget_tokens: None,
            supports_images: true,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn ultrafast_responses_models_expose_a_speed_axis_and_default_to_it() {
        use crate::model::OPENAI_RESPONSES_ENDPOINT;
        let mut model = model();
        model.openai_endpoint = OPENAI_RESPONSES_ENDPOINT.into();
        model.openai_extra_params_enabled = true;
        model.openai_extra_params = serde_json::json!({"service_tier":"ultrafast"});
        let available = available_model(&model, false);
        let speed = available
            .parameter_definitions
            .iter()
            .find(|parameter| parameter.id == "service_tier")
            .expect("ultrafast Responses model should expose Speed");
        let values = speed
            .parameter_type
            .as_ref()
            .and_then(|kind| kind.enum_parameter.as_ref())
            .expect("Speed must be an enum")
            .values
            .iter()
            .map(|value| value.value.as_str())
            .collect::<Vec<_>>();
        assert_eq!(values, ["default", "priority", "ultrafast"]);
        assert!(available.variants.iter().any(|variant| {
            variant.is_default_max_config == Some(true)
                && variant
                    .parameter_values
                    .iter()
                    .any(|value| value.id == "service_tier" && value.value == "ultrafast")
        }));
        assert!(available
            .parameter_definitions
            .iter()
            .all(|p| p.id != "fast"));
    }

    #[test]
    fn regular_models_keep_the_fast_toggle() {
        let mut model = model();
        model.supports_images = false;
        let available = available_model(&model, true);
        assert_eq!(available.supports_images, Some(true));
        assert!(available
            .parameter_definitions
            .iter()
            .any(|p| p.id == "fast"));
        assert!(available
            .parameter_definitions
            .iter()
            .all(|p| p.id != "service_tier"));
        assert!(available.variants.iter().any(|variant| {
            variant
                .parameter_values
                .iter()
                .any(|value| value.id == "fast" && value.value == "true")
        }));
    }

    #[test]
    fn cli_model_details_use_local_routing_credentials() {
        let details = usable_model(&model());
        assert_eq!(details.model_id, "local-model-hash");
        assert_eq!(details.display_name, "Local Model");
        let agent::model_details::Credentials::ApiKeyCredentials(credentials) =
            details.credentials.expect("API credentials")
        else {
            panic!("expected API key credentials");
        };
        assert_eq!(credentials.api_key, CLI_LOCAL_MODEL_API_KEY);
        assert_eq!(credentials.base_url, None);
        assert_ne!(credentials.api_key, "provider-secret");
    }

    #[test]
    fn cli_plugin_model_details_use_local_routing_credentials() {
        let details = usable_plugin_model(&PluginModelDescriptor {
            id: "plugin:test/provider/model".into(),
            plugin_id: "plugin:test".into(),
            plugin_name: "Test Plugin".into(),
            provider_id: "provider".into(),
            model_id: "model".into(),
            display_name: "Plugin Model".into(),
            description: None,
            icon: String::new(),
            provider_type: "test".into(),
            max_output_tokens: None,
            images: false,
            enabled: true,
        });
        assert_eq!(details.model_id, "plugin:test/provider/model");
        let agent::model_details::Credentials::ApiKeyCredentials(credentials) =
            details.credentials.expect("API credentials")
        else {
            panic!("expected API key credentials");
        };
        assert_eq!(credentials.api_key, CLI_LOCAL_MODEL_API_KEY);
        assert_eq!(credentials.base_url, None);
    }

    #[test]
    fn cli_default_responses_use_the_local_model_hash() {
        let models = vec![model()];
        let details = default_model_details(&models, &[]).expect("default model");
        assert_eq!(details.model_id, "local-model-hash");

        let response = default_model_response(&models, &[]);
        assert_eq!(response.model, "local-model-hash");
        assert_eq!(response.thinking_model, "local-model-hash");

        let nudge = default_model_nudge_response(&models, &[]);
        assert_eq!(
            nudge.models_with_no_default_switch,
            vec!["local-model-hash"]
        );
    }

    /// 本机（含插件）一个模型都没有、模式又带官方模型时，默认模型只能由上游回答；只要有
    /// 本地模型就用本地那份，本地模式下更是绝不问上游。以前三条端点一律只挑本地第一个，
    /// Mixed 模式没配模型时返回空 id。
    #[test]
    fn default_model_endpoints_forward_only_when_nothing_is_local() {
        let models = vec![model()];
        let plugin_models = vec![PluginModelDescriptor {
            id: "plugin:test/provider/model".into(),
            plugin_id: "plugin:test".into(),
            plugin_name: "Test Plugin".into(),
            provider_id: "provider".into(),
            model_id: "model".into(),
            display_name: "Plugin Model".into(),
            description: None,
            icon: String::new(),
            provider_type: "test".into(),
            max_output_tokens: None,
            images: false,
            enabled: true,
        }];

        assert!(
            forwards_default_model(CursorMode::Mixed, &[], &[]),
            "Mixed 模式没配模型时问上游"
        );
        assert!(
            forwards_default_model(CursorMode::Official, &[], &[]),
            "官方目录模式同理"
        );
        assert!(!forwards_default_model(CursorMode::Local, &[], &[]));
        assert!(
            !forwards_default_model(CursorMode::Mixed, &models, &[]),
            "有本地模型就不问上游"
        );
        assert!(
            !forwards_default_model(CursorMode::Mixed, &[], &plugin_models),
            "插件模型也算本地模型"
        );
    }
    /// F-03：默认上下文档位跟随模型配置的窗口，选项也不能超过窗口。
    #[test]
    fn context_defaults_and_options_follow_the_configured_window() {
        assert_eq!(default_context(None), "200k");
        assert_eq!(default_context(Some(500_000)), "500k");
        assert_eq!(default_context(Some(131_072)), "131072");

        let small: Vec<String> = context_options(Some(131_072))
            .into_iter()
            .map(|(value, _)| value)
            .collect();
        assert_eq!(
            small,
            vec!["131072"],
            "small-window models must not offer 200K+"
        );

        let middle: Vec<String> = context_options(Some(500_000))
            .into_iter()
            .map(|(value, _)| value)
            .collect();
        assert_eq!(middle, vec!["200k", "356k", "500k"]);

        assert_eq!(context_options(None).len(), CONTEXTS.len());
    }

    #[test]
    fn configured_reasoning_effort_sets_matching_variant_as_default() {
        let mut model = model();
        model.reasoning_effort = Some("max".into());
        let entry = available_model(&model, false);
        assert!(entry.variants.iter().any(|variant| {
            variant.is_default_max_config == Some(true)
                && variant
                    .parameter_values
                    .iter()
                    .any(|value| value.id == "reasoning" && value.value == "max")
        }));

        model.reasoning_effort = Some("medium".into());
        let medium_entry = available_model(&model, false);
        assert!(medium_entry.variants.iter().any(|variant| {
            variant.is_default_non_max_config == Some(true)
                && variant
                    .parameter_values
                    .iter()
                    .any(|value| value.id == "reasoning" && value.value == "medium")
        }));
    }
}
