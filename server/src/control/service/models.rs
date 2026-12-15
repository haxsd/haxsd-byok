//! 控制面的模型域：模型 CRUD、发现与连通性测试。

use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use futures_util::StreamExt;
use reqwest::header::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{
    model::{
        CallPurpose, ContentPart, ModelConfig, ModelConfigInput, ModelInvocation, ModelRequest,
        ModelSpec, ModelType, ProjectedContent, ProjectedMessage, PromptSpec, ProviderType, Role,
    },
    provider::{is_valid_response_event, ModelEvent},
    store::Store,
    Error, Result,
};

use super::{ControlService, ModelTests};

/// 模型发现的整体上界:候选 URL 串行试、Anthropic 还要翻页,单个请求的上界盖不住总时长。
/// 超时按上游错误返回,让界面拿到真实原因,而不是自己的 15 秒超时。
const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Anthropic 模型列表翻页上限(每页 100 个):端点不守约时不能一圈圈打下去。
const ANTHROPIC_DISCOVERY_MAX_PAGES: usize = 20;

/// 一条连通性测试的登记：离开作用域（正常结束，或 handler future 被丢弃）时注销。
///
/// 过去注销语句写在 `await` 之后：页面关掉测试弹窗、前端先 abort 再 DELETE 时，handler
/// future 被丢弃，那条 `remove` 永远不会执行，条目就永久留在注册表里（而且之后的"取消"
/// 对已经断开的那次测试不再起作用）。RAII 让"断开"也走到注销。
struct TestRegistration {
    registry: ModelTests,
    test_id: String,
    cancellation: CancellationToken,
}

impl TestRegistration {
    fn register(registry: &ModelTests, test_id: &str) -> Self {
        let cancellation = CancellationToken::new();
        registry
            .lock()
            .expect("model test registry mutex poisoned")
            .insert(test_id.to_owned(), cancellation.clone());
        Self {
            registry: registry.clone(),
            test_id: test_id.to_owned(),
            cancellation,
        }
    }

    fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }
}

impl Drop for TestRegistration {
    fn drop(&mut self) {
        let Ok(mut tests) = self.registry.lock() else {
            // 锁中毒说明别处 panic 过：drop 里不能再抛，只能放弃这一次注销。
            return;
        };
        // 只删自己登记的那一条：同一个 test_id 被后来的调用顶替时，别把新的那条删掉。
        if tests
            .get(&self.test_id)
            .is_some_and(|cancellation| cancellation == &self.cancellation)
        {
            tests.remove(&self.test_id);
        }
    }
}

/// 取消一条正在跑的连通性测试。
///
/// 只查不建：对已经不存在的测试调用取消是正常竞态（前端先 abort 再 DELETE），过去这里用
/// `entry().or_default()` 会为已消失的 id 新建一个条目并取消它，那条永远没人清理。
fn cancel_registered_test(registry: &ModelTests, test_id: &str) {
    let cancellation = registry
        .lock()
        .expect("model test registry mutex poisoned")
        .get(test_id)
        .cloned();
    if let Some(cancellation) = cancellation {
        cancellation.cancel();
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct DiscoveredModels {
    pub models: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LegacyModelImportResult {
    pub imported: usize,
    pub skipped: usize,
    pub total: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct LegacyModelImportPreview {
    pub source: String,
    pub total: usize,
    pub new_models: usize,
    pub existing_models: usize,
    pub models: Vec<LegacyModelImportPreviewItem>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LegacyModelImportPreviewItem {
    pub model_hash: String,
    pub display_name: String,
    pub model_id: String,
    #[serde(rename = "type")]
    pub model_type: ModelType,
    pub existing: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ModelDiscoveryInput {
    #[serde(rename = "type")]
    pub model_type: ModelType,
    pub base_url: String,
    pub api_key: String,
    /// 编辑已有模型时表单不回填明文 key：留空并带上模型哈希，服务端沿用已存的凭据。
    #[serde(default)]
    pub model_hash: Option<String>,
    #[serde(default)]
    pub custom_headers_enabled: bool,
    #[serde(default = "empty_json_object")]
    pub custom_headers: serde_json::Value,
}

fn empty_json_object() -> serde_json::Value {
    serde_json::json!({})
}

fn empty_json_object_ref() -> &'static serde_json::Value {
    static EMPTY: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
    EMPTY.get_or_init(empty_json_object)
}

/// What the management UI needs to show whether Devin can already work. The
/// listening flag comes from the gateway itself, because those ports belong to a
/// different origin and answer no browser probe. Readiness additionally requires

#[derive(Clone, Debug, Serialize)]
pub struct ModelConnectivityResult {
    pub duration_ms: u64,
    pub first_valid_response_ms: Option<u64>,
    pub output_tokens: u64,
    pub tokens_per_second: f64,
    pub tokens_estimated: bool,
    pub output: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct CapabilityCheck {
    pub id: String,
    pub status: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
    pub detail: Option<String>,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ModelCapabilityProbeResult {
    pub model_hash: String,
    pub model_id: String,
    pub provider_type: ProviderType,
    pub duration_ms: u64,
    pub effective_max_output_tokens: Option<u64>,
    pub max_output_fallback: bool,
    pub checks: Vec<CapabilityCheck>,
}

/// 能力体检整体超时（超过后取消并返回错误）。
const CAPABILITY_PROBE_TIMEOUT: Duration = Duration::from_secs(90);
/// 单个网络探针超时。
const CAPABILITY_PROBE_STEP_TIMEOUT: Duration = Duration::from_secs(30);

struct ProbeTarget {
    model_hash: String,
    model_id: String,
    display_name: String,
    provider_type: ProviderType,
    family: crate::model::ModelFamily,
    explicit_max_output: Option<u64>,
    effective_max_output: Option<u64>,
    thinking_configured: bool,
    thinking_effort: Option<String>,
    thinking_budget_tokens: Option<u64>,
    max_output_fallback: bool,
}

enum ProbeStreamOutcome {
    Completed {
        thinking_chars: usize,
        reasoning_tokens: u64,
        output_text: String,
        usage: crate::model::Usage,
        tools: Vec<(String, String)>,
    },
}

fn probe_user_message(id: &str, text: &str) -> ProjectedMessage {
    ProjectedMessage {
        message_id: id.into(),
        role: Role::User,
        content: ProjectedContent::Parts(vec![ContentPart::Text { text: text.into() }]),
    }
}

fn probe_model_spec(target: &ProbeTarget) -> ModelSpec {
    let mut model = ModelSpec::new(&target.model_hash);
    if target.provider_type == ProviderType::Plugin {
        model.model_id = target.model_hash.clone();
    }
    model.display_name = Some(target.display_name.clone());
    model.family = target.family;
    model
}

fn probe_invocation(
    request: ModelRequest,
    conversation_id: String,
    call_id: String,
) -> ModelInvocation {
    ModelInvocation {
        purpose: CallPurpose::Chat,
        client_source: crate::model::CallClient::Internal,
        call_id: call_id.clone(),
        run_id: call_id,
        conversation_id,
        provider_call_index: 0,
        request,
    }
}

fn probe_tool_definitions() -> Vec<crate::model::ToolDefinition> {
    vec![
        crate::model::ToolDefinition {
            name: "get_weather".into(),
            description: "Get the weather for a city and unit.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "city": {"type": "string"},
                    "unit": {"type": "string", "enum": ["celsius", "fahrenheit"]}
                },
                "required": ["city", "unit"]
            }),
            metadata: Default::default(),
        },
        crate::model::ToolDefinition {
            name: "get_time".into(),
            description: "Get the local time for a location.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "location": {
                        "type": "object",
                        "properties": {
                            "city": {"type": "string"},
                            "utc_offset": {"type": "integer"}
                        },
                        "required": ["city", "utc_offset"]
                    }
                },
                "required": ["location"]
            }),
            metadata: Default::default(),
        },
    ]
}

fn probe_cache_instructions() -> String {
    let mut instructions = String::from(
        "You are a precise assistant used for capability verification. Follow these stable rules:\n",
    );
    for index in 0..240 {
        instructions.push_str(&format!(
            "Rule {index}: Always preserve exact formatting, do not omit requested labels, and keep reasoning concise.\n"
        ));
    }
    instructions
}

fn probe_thinking_configured(
    model_type: ModelType,
    family: crate::model::ModelFamily,
    model_id: &str,
    reasoning_effort: Option<&str>,
    anthropic_thinking_effort: Option<&str>,
    thinking_budget_tokens: Option<u64>,
) -> bool {
    match model_type {
        ModelType::Anthropic => {
            anthropic_thinking_effort.is_some() || thinking_budget_tokens.is_some()
        }
        ModelType::OpenAi => {
            if reasoning_effort.is_some_and(|effort| {
                !matches!(
                    effort.trim().to_ascii_lowercase().as_str(),
                    "" | "none" | "off" | "disabled"
                )
            }) {
                return true;
            }
            let lower = model_id.to_ascii_lowercase();
            let tokens: Vec<&str> = lower
                .split(['-', '_', '/', '.', ':'])
                .filter(|token| !token.is_empty())
                .collect();
            let reasoning_token = tokens
                .iter()
                .any(|token| matches!(*token, "o1" | "o3" | "o4" | "r1" | "reasoner" | "thinking"));
            if reasoning_token {
                return true;
            }
            (family == crate::model::ModelFamily::DeepSeek || lower.contains("deepseek"))
                && tokens.contains(&"flash")
        }
    }
}

async fn consume_probe_stream<S>(
    stream: S,
    cancellation: &CancellationToken,
    timeout: Duration,
) -> Result<ProbeStreamOutcome>
where
    S: futures_util::Stream<Item = Result<ModelEvent>>,
{
    if cancellation.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let result = tokio::time::timeout(timeout, async {
        futures_util::pin_mut!(stream);
        let mut thinking_chars = 0usize;
        let mut reasoning_tokens = 0u64;
        let mut output_text = String::new();
        let mut usage = crate::model::Usage::default();
        let mut tool_names: std::collections::BTreeMap<usize, String> =
            std::collections::BTreeMap::new();
        let mut tool_args: std::collections::BTreeMap<usize, String> =
            std::collections::BTreeMap::new();
        let mut done = false;
        loop {
            let next = tokio::select! {
                _ = cancellation.cancelled() => return Err(Error::Cancelled),
                next = stream.next() => next,
            };
            let Some(event) = next else {
                break;
            };
            if cancellation.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let event = event?;
            match event {
                ModelEvent::ThinkingDelta(delta) => {
                    thinking_chars += delta.chars().count();
                }
                ModelEvent::TextDelta(delta) => output_text.push_str(&delta),
                ModelEvent::Usage(update) => {
                    usage = update;
                    if let Some(tokens) = update.reasoning_tokens {
                        reasoning_tokens = reasoning_tokens.max(tokens);
                    }
                }
                ModelEvent::ToolCallStart { index, name, .. } => {
                    tool_names.insert(index, name);
                }
                ModelEvent::ToolCallArgumentsDelta { index, delta } => {
                    tool_args.entry(index).or_default().push_str(&delta);
                }
                ModelEvent::ToolCallEnd { .. } => {}
                ModelEvent::Done(_) => done = true,
                _ => {}
            }
        }
        if cancellation.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if !done {
            return Err(Error::Protocol(
                "provider stream ended without Done during capability probe".into(),
            ));
        }
        let tools = tool_names
            .into_iter()
            .map(|(index, name)| (name, tool_args.remove(&index).unwrap_or_default()))
            .collect();
        Ok(ProbeStreamOutcome::Completed {
            thinking_chars,
            reasoning_tokens,
            output_text,
            usage,
            tools,
        })
    })
    .await;
    match result {
        Ok(outcome) => outcome,
        Err(_) => Err(Error::Provider(format!(
            "model capability probe step timed out after {} seconds",
            timeout.as_secs()
        ))),
    }
}

/// 连通性测试的整体上界：超过它按"已取消"收尾（见 `collect_connectivity_stream`）。
const CONNECTIVITY_TEST_TIMEOUT: Duration = Duration::from_secs(45);

/// 一次连通性测试从流里采到的东西。
#[derive(Debug)]
struct ConnectivitySample {
    elapsed: Duration,
    first_valid_response_at: Option<Instant>,
    output_tokens: Option<u64>,
    output: String,
}

/// 在 `timeout` 内消费 provider 流，采出连通性测试要用的几个量。
///
/// 超时按 2026-10-16 的裁定收尾：取消这一轮后**立即**返回，不等流自然结束；调用记录
/// 交给 provider 流的 `CancelOnDrop` → recorder 写成"已取消"，控制面不再自己
/// `finish_llm_call`——过去这里写的是 `error/timeout`，两处抢同一行
/// （`WHERE status='running'`，先到者赢），同一个故障在调用列表里会出现两种原因。
/// 超时这个可读原因只由返回的错误文案给出（界面照文案显示）。
async fn collect_connectivity_stream<S>(
    stream: S,
    cancellation: CancellationToken,
    started: Instant,
    timeout: Duration,
) -> Result<ConnectivitySample>
where
    S: futures_util::Stream<Item = Result<ModelEvent>>,
{
    let mut first_valid_response_at = None;
    let mut output_tokens = None;
    let mut output = String::new();
    let completed = tokio::time::timeout(timeout, async {
        futures_util::pin_mut!(stream);
        let mut finished = false;
        while let Some(event) = stream.next().await {
            let event = event?;
            if first_valid_response_at.is_none() && is_valid_response_event(&event) {
                first_valid_response_at = Some(Instant::now());
            }
            match event {
                ModelEvent::TextDelta(delta) => {
                    output.push_str(&delta);
                }
                ModelEvent::Usage(usage) => {
                    if let Some(tokens) = usage.output_tokens.filter(|tokens| *tokens > 0) {
                        output_tokens =
                            Some(output_tokens.map_or(tokens, |current: u64| current.max(tokens)));
                    }
                }
                ModelEvent::Done(_) => finished = true,
                _ => {}
            }
        }
        if cancellation.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if !finished {
            return Err(Error::Protocol(
                "provider stream ended without Done during connectivity test".into(),
            ));
        }
        Ok(())
    })
    .await;
    match completed {
        Ok(result) => result?,
        Err(_) => {
            cancellation.cancel();
            return Err(connectivity_test_timeout_error(timeout));
        }
    }
    Ok(ConnectivitySample {
        elapsed: started.elapsed(),
        first_valid_response_at,
        output_tokens,
        output,
    })
}

/// 连通性测试超时的可读原因。
fn connectivity_test_timeout_error(timeout: Duration) -> Error {
    Error::Provider(format!(
        "model connectivity test timed out after {} seconds",
        timeout.as_secs()
    ))
}

/// 发现模型时用哪份 key：编辑已有模型且表单留空时沿用服务端保存的那一份。
///
/// 表单不回填明文 key，"留空 = 不修改"是这里唯一需要判断的事。模型已经被删掉时走的也是
/// `Store::require_model` 那条统一文案（审计 11/P3-5：过去这里回 `RunNotFound`，界面会弹
/// "run not found"，用户既不知道是模型没了、也不知道该刷新列表）。
async fn discovery_api_key(
    store: &Store,
    input: &ModelDiscoveryInput,
    target_base_url: &str,
) -> Result<String> {
    let Some(hash) = input
        .model_hash
        .as_deref()
        .filter(|_| input.api_key.trim().is_empty())
    else {
        return Ok(input.api_key.trim().to_owned());
    };
    let stored = store.require_model(hash).await?;
    let stored_base_url = crate::model::normalize_request_url(&stored.base_url)?;
    if !same_url_origin(&stored_base_url, target_base_url)? {
        return Err(Error::Config(
            "cannot reuse stored API key for a different base URL; please re-enter the API key"
                .into(),
        ));
    }
    Ok(stored.api_key)
}

fn same_url_origin(left: &str, right: &str) -> Result<bool> {
    let left = reqwest::Url::parse(left)
        .map_err(|error| Error::Config(format!("invalid base_url: {error}")))?;
    let right = reqwest::Url::parse(right)
        .map_err(|error| Error::Config(format!("invalid base_url: {error}")))?;
    Ok(left.origin() == right.origin())
}

impl ControlService {
    pub async fn models(&self) -> Result<Vec<ModelConfig>> {
        self.store.models().await
    }

    pub async fn create_models(&self, models: &[ModelConfigInput]) -> Result<Vec<ModelConfig>> {
        self.store.create_models(models).await
    }

    /// 复制一份模型配置：凭据留在服务端，由 `Store` 从源模型读回。
    pub async fn duplicate_model(
        &self,
        model_hash: &str,
        display_name: &str,
    ) -> Result<ModelConfig> {
        let source = self.store.require_model(model_hash).await?;
        let mut copy = self.store.duplicate_model(model_hash, display_name).await?;
        // 能力不在 `model_configs` 里，复制时要单独带过去，否则副本悄悄变回"支持图片"。
        self.set_model_supports_images(&mut copy, Some(source.supports_images))
            .await?;
        Ok(copy)
    }

    /// 写入一个模型的图片能力并同步到 `model`。`None` 表示请求没带这个开关：不改。
    pub async fn set_model_supports_images(
        &self,
        model: &mut ModelConfig,
        supports_images: Option<bool>,
    ) -> Result<()> {
        let Some(supports_images) = supports_images else {
            return Ok(());
        };
        if model.supports_images != supports_images {
            self.store
                .set_model_supports_images(&model.model_hash, supports_images)
                .await?;
            model.supports_images = supports_images;
        }
        Ok(())
    }

    pub async fn reorder_models(&self, model_hashes: &[String]) -> Result<Vec<ModelConfig>> {
        self.store.reorder_models(model_hashes).await
    }

    pub async fn delete_model(&self, model_hash: &str) -> Result<()> {
        self.store.delete_model(model_hash).await
    }

    pub async fn update_model(
        &self,
        model_hash: &str,
        input: &ModelConfigInput,
    ) -> Result<ModelConfig> {
        self.store.update_model(model_hash, input).await
    }

    pub async fn test_model(
        &self,
        model_hash: &str,
        test_id: &str,
    ) -> Result<ModelConnectivityResult> {
        // 登记与注销成对：`TestRegistration` 在这整个 future 结束（正常返回，或客户端
        // 断开导致 handler future 被丢弃）时注销这一条。
        let registration = TestRegistration::register(&self.model_tests, test_id);
        self.run_model_test(model_hash, registration.cancellation().clone())
            .await
    }

    pub fn cancel_model_test(&self, test_id: &str) {
        cancel_registered_test(&self.model_tests, test_id);
    }

    pub async fn probe_model(
        &self,
        model_hash: &str,
        test_id: &str,
    ) -> Result<ModelCapabilityProbeResult> {
        let registration = TestRegistration::register(&self.model_tests, test_id);
        self.run_model_probe(model_hash, registration.cancellation().clone())
            .await
    }

    async fn run_model_probe(
        &self,
        model_hash: &str,
        cancellation: CancellationToken,
    ) -> Result<ModelCapabilityProbeResult> {
        let started = Instant::now();
        let outer = tokio::time::timeout(CAPABILITY_PROBE_TIMEOUT, async {
            let target = self.resolve_probe_target(model_hash).await?;
            let mut checks = Vec::new();
            if cancellation.is_cancelled() {
                return Err(Error::Cancelled);
            }
            checks.push(self.probe_output_limit(&target)?);
            if cancellation.is_cancelled() {
                return Err(Error::Cancelled);
            }
            checks.push(self.probe_thinking(&target, &cancellation).await?);
            if cancellation.is_cancelled() {
                return Err(Error::Cancelled);
            }
            checks.push(self.probe_tools(&target, &cancellation).await?);
            if cancellation.is_cancelled() {
                return Err(Error::Cancelled);
            }
            checks.push(self.probe_cache(&target, &cancellation).await?);
            if cancellation.is_cancelled() {
                return Err(Error::Cancelled);
            }
            Ok((target, checks))
        })
        .await;
        match outer {
            Ok(Ok((target, checks))) => Ok(ModelCapabilityProbeResult {
                model_hash: target.model_hash,
                model_id: target.model_id,
                provider_type: target.provider_type,
                duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                effective_max_output_tokens: target.effective_max_output,
                max_output_fallback: target.max_output_fallback,
                checks,
            }),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                cancellation.cancel();
                Err(Error::Provider(format!(
                    "model capability probe timed out after {} seconds",
                    CAPABILITY_PROBE_TIMEOUT.as_secs()
                )))
            }
        }
    }

    fn probe_output_limit(&self, target: &ProbeTarget) -> Result<CapabilityCheck> {
        let started = Instant::now();
        let (status, code, meta, summary, detail) = match target.provider_type {
            ProviderType::Anthropic => {
                let effective = target.effective_max_output.unwrap_or_else(|| {
                    crate::model::anthropic_fallback_max_output_tokens(
                        &target.model_id,
                        target.thinking_configured,
                    )
                });
                if target.max_output_fallback {
                    (
                        "warn",
                        "anthropic_max_output_fallback",
                        serde_json::json!({
                            "tokens": effective,
                            "thinking_configured": target.thinking_configured
                        }),
                        format!("未配置 Anthropic max_output_tokens，将使用兜底值 {effective}"),
                        Some(format!(
                            "thinking_configured={}",
                            target.thinking_configured
                        )),
                    )
                } else if effective < 8_192 {
                    (
                        "warn",
                        "anthropic_output_limit_low",
                        serde_json::json!({"tokens": effective}),
                        format!("Anthropic 输出上限 {effective} 低于 8192"),
                        Some("输出上限低于 8192 可能导致长回答被截断或思考预算被夹紧".into()),
                    )
                } else {
                    (
                        "pass",
                        "anthropic_output_limit_pass",
                        serde_json::json!({"tokens": effective}),
                        format!("生效 Anthropic max_output_tokens={effective}"),
                        None,
                    )
                }
            }
            ProviderType::OpenAiChat | ProviderType::OpenAiResponses | ProviderType::Plugin => {
                match target.explicit_max_output {
                    Some(limit) if limit < 4_096 => (
                        "warn",
                        "output_limit_low",
                        serde_json::json!({"tokens": limit}),
                        format!("输出上限 {limit} 低于 4096"),
                        None,
                    ),
                    Some(limit) => (
                        "pass",
                        "output_limit_configured",
                        serde_json::json!({"tokens": limit}),
                        format!("使用输出上限 {limit}"),
                        None,
                    ),
                    None => (
                        "pass",
                        "output_limit_provider_default",
                        serde_json::json!({}),
                        "未配置显式输出上限（使用 provider 默认）".into(),
                        None,
                    ),
                }
            }
        };
        Ok(CapabilityCheck {
            id: "output_limit".into(),
            status: status.into(),
            summary,
            code: Some(code.into()),
            meta: Some(meta),
            detail,
            duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
        })
    }

    async fn probe_thinking(
        &self,
        target: &ProbeTarget,
        cancellation: &CancellationToken,
    ) -> Result<CapabilityCheck> {
        let started = Instant::now();
        if target.provider_type != ProviderType::Plugin && !target.thinking_configured {
            return Ok(CapabilityCheck {
                id: "thinking".into(),
                status: "skipped".into(),
                summary: "未配置思考/推理参数，跳过思考能力探测".into(),
                code: Some("thinking_skipped".into()),
                meta: Some(serde_json::json!({})),
                detail: None,
                duration_ms: 0,
            });
        }
        let mut model = probe_model_spec(target);
        if target.provider_type == ProviderType::Anthropic {
            let limit = target.effective_max_output.unwrap_or(16_384).min(4_096);
            model.max_output_tokens = Some(limit);
            model.reasoning.enabled = Some(true);
            if let Some(effort) = &target.thinking_effort {
                model.reasoning.effort = Some(effort.clone());
            }
            if let Some(budget) = target.thinking_budget_tokens {
                model.reasoning.thinking_budget_tokens = Some(budget);
            }
        } else {
            model.reasoning.enabled = Some(true);
            if let Some(effort) = &target.thinking_effort {
                model.reasoning.effort = Some(effort.clone());
            }
            if let Some(budget) = target.thinking_budget_tokens {
                model.reasoning.thinking_budget_tokens = Some(budget);
            }
        }
        let call_id = format!("model-probe-thinking-{}", uuid::Uuid::new_v4());
        let invocation = probe_invocation(
            ModelRequest {
                prompt: PromptSpec {
                    instructions: String::new(),
                    tools: Vec::new(),
                },
                model,
                history: vec![probe_user_message(
                    "probe-thinking",
                    "What is 17 * 23? Think briefly and reply with only the number.",
                )],
            },
            call_id.clone(),
            call_id.clone(),
        );
        let outcome = consume_probe_stream(
            self.provider.stream(invocation, cancellation.clone()),
            cancellation,
            CAPABILITY_PROBE_STEP_TIMEOUT,
        )
        .await;
        let ProbeStreamOutcome::Completed {
            thinking_chars,
            reasoning_tokens,
            ..
        } = match outcome {
            Ok(outcome) => outcome,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error) => {
                return Ok(CapabilityCheck {
                    id: "thinking".into(),
                    status: "fail".into(),
                    summary: format!("思考能力探测失败: {error}"),
                    code: Some("thinking_probe_failed".into()),
                    meta: Some(serde_json::json!({"error": error.to_string()})),
                    detail: None,
                    duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                });
            }
        };
        let degraded = self
            .store
            .llm_call(&call_id)
            .await
            .ok()
            .flatten()
            .and_then(|call| {
                let degraded = call
                    .thinking_degraded
                    .unwrap_or_default()
                    .split(',')
                    .map(str::trim)
                    .filter(|reason| {
                        !reason.is_empty()
                            && !matches!(
                                *reason,
                                "prompt_cache_key_removed" | "cached_prompt_cache_key_removed"
                            )
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                let retries = call.effort_fallback_retries;
                (retries > 0 || !degraded.is_empty()).then_some((degraded, retries))
            });
        let mut details = Vec::new();
        if thinking_chars > 0 {
            details.push(format!("观测到 thinking_chars={thinking_chars}"));
        }
        if reasoning_tokens > 0 {
            details.push(format!("观测到 reasoning_tokens={reasoning_tokens}"));
        }
        if let Some((degraded, retries)) = degraded {
            if !degraded.is_empty() {
                details.push(format!("thinking_degraded={degraded}"));
            }
            if retries > 0 {
                details.push(format!("effort_fallback_retries={retries}"));
            }
            return Ok(CapabilityCheck {
                id: "thinking".into(),
                status: "warn".into(),
                summary: "思考请求发生自动降级".into(),
                code: Some("thinking_degraded".into()),
                meta: Some(serde_json::json!({
                    "degraded": degraded,
                    "retries": retries,
                    "thinking_chars": thinking_chars,
                    "reasoning_tokens": reasoning_tokens
                })),
                detail: (!details.is_empty()).then(|| details.join("; ")),
                duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            });
        }
        if thinking_chars > 0 || reasoning_tokens > 0 {
            Ok(CapabilityCheck {
                id: "thinking".into(),
                status: "pass".into(),
                summary: "已观测到思考输出".into(),
                code: Some("thinking_observed".into()),
                meta: Some(serde_json::json!({
                    "thinking_chars": thinking_chars,
                    "reasoning_tokens": reasoning_tokens
                })),
                detail: (!details.is_empty()).then(|| details.join("; ")),
                duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            })
        } else {
            Ok(CapabilityCheck {
                id: "thinking".into(),
                status: "warn".into(),
                summary: "请求成功但未观测到思考内容或 reasoning_tokens".into(),
                code: Some("thinking_not_observed".into()),
                meta: Some(serde_json::json!({})),
                detail: None,
                duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            })
        }
    }

    async fn probe_tools(
        &self,
        target: &ProbeTarget,
        cancellation: &CancellationToken,
    ) -> Result<CapabilityCheck> {
        let started = Instant::now();
        let mut model = probe_model_spec(target);
        model.reasoning.enabled = Some(false);
        let call_id = format!("model-probe-tools-{}", uuid::Uuid::new_v4());
        let invocation = probe_invocation(
            ModelRequest {
                prompt: PromptSpec {
                    instructions: "You must call tools when requested.".into(),
                    tools: probe_tool_definitions(),
                },
                model,
                history: vec![probe_user_message(
                    "probe-tools",
                    "Call both get_weather (city='Beijing', unit='celsius') and get_time (location={city:'Beijing', utc_offset:8}) in parallel right now.",
                )],
            },
            call_id.clone(),
            call_id,
        );
        let tools = match consume_probe_stream(
            self.provider.stream(invocation, cancellation.clone()),
            cancellation,
            CAPABILITY_PROBE_STEP_TIMEOUT,
        )
        .await
        {
            Ok(ProbeStreamOutcome::Completed { tools, .. }) => tools,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error) => {
                return Ok(CapabilityCheck {
                    id: "tools".into(),
                    status: "fail".into(),
                    summary: format!("工具调用探测失败: {error}"),
                    code: Some("tools_probe_failed".into()),
                    meta: Some(serde_json::json!({"error": error.to_string()})),
                    detail: None,
                    duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                });
            }
        };
        let mut valid_tools = Vec::new();
        let mut invalid = Vec::new();
        for (name, args) in tools {
            match serde_json::from_str::<serde_json::Value>(&args) {
                Ok(serde_json::Value::Object(_)) => valid_tools.push(name),
                _ => invalid.push(name),
            }
        }
        let has_weather = valid_tools.iter().any(|name| name == "get_weather");
        let has_time = valid_tools.iter().any(|name| name == "get_time");
        let detail =
            (!invalid.is_empty()).then(|| format!("invalid_json_arguments={}", invalid.join(",")));
        if has_weather && has_time && invalid.is_empty() {
            Ok(CapabilityCheck {
                id: "tools".into(),
                status: "pass".into(),
                summary: "成功并行生成两个合法工具调用".into(),
                code: Some("tools_parallel_pass".into()),
                meta: Some(serde_json::json!({"tools": valid_tools.clone()})),
                detail: (!valid_tools.is_empty())
                    .then(|| format!("tools={}", valid_tools.join(","))),
                duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            })
        } else if valid_tools.len() == 1 && invalid.is_empty() {
            Ok(CapabilityCheck {
                id: "tools".into(),
                status: "warn".into(),
                summary: format!("仅观测到 1 个合法工具调用: {}", valid_tools[0]),
                code: Some("tools_single".into()),
                meta: Some(serde_json::json!({"tool": valid_tools[0]})),
                detail,
                duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            })
        } else {
            let valid_count = valid_tools.len();
            Ok(CapabilityCheck {
                id: "tools".into(),
                status: "fail".into(),
                summary: format!("工具调用不完整或参数非法（合法 {valid_count} 个）"),
                code: Some("tools_incomplete".into()),
                meta: Some(serde_json::json!({
                    "valid_count": valid_count,
                    "valid": valid_tools,
                    "invalid": invalid
                })),
                detail: Some(format!(
                    "valid=[{}]; invalid=[{}]",
                    valid_tools.join(","),
                    invalid.join(",")
                )),
                duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            })
        }
    }

    async fn probe_cache(
        &self,
        target: &ProbeTarget,
        cancellation: &CancellationToken,
    ) -> Result<CapabilityCheck> {
        let started = Instant::now();
        let conversation_id = format!("model-probe-cache-{}", uuid::Uuid::new_v4());
        let instructions = probe_cache_instructions();
        let mut model = probe_model_spec(target);
        if target.provider_type == ProviderType::Anthropic
            && model.family == crate::model::ModelFamily::Default
        {
            model.family = crate::model::ModelFamily::Claude;
        }
        model.max_output_tokens = Some(64);
        model.reasoning.enabled = Some(false);
        let call1 = format!("model-probe-cache-1-{}", uuid::Uuid::new_v4());
        let first_history = vec![probe_user_message(
            "probe-cache-1",
            "Reply with exactly: OK",
        )];
        let first = consume_probe_stream(
            self.provider.stream(
                probe_invocation(
                    ModelRequest {
                        prompt: PromptSpec {
                            instructions: instructions.clone(),
                            tools: Vec::new(),
                        },
                        model: model.clone(),
                        history: first_history.clone(),
                    },
                    conversation_id.clone(),
                    call1.clone(),
                ),
                cancellation.clone(),
            ),
            cancellation,
            CAPABILITY_PROBE_STEP_TIMEOUT,
        )
        .await;
        let first_text = match first {
            Ok(ProbeStreamOutcome::Completed { output_text, .. }) => output_text,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error) => {
                return Ok(CapabilityCheck {
                    id: "cache".into(),
                    status: "fail".into(),
                    summary: format!("提示缓存第 1 轮探测失败: {error}"),
                    code: Some("cache_first_probe_failed".into()),
                    meta: Some(serde_json::json!({"error": error.to_string()})),
                    detail: None,
                    duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                });
            }
        };
        let assistant_text = if first_text.trim().is_empty() {
            "OK".to_owned()
        } else {
            first_text.trim().to_owned()
        };
        let mut history = first_history;
        history.push(ProjectedMessage {
            message_id: "probe-cache-assistant".into(),
            role: Role::Assistant,
            content: ProjectedContent::Assistant {
                text: assistant_text,
                thinking: String::new(),
                replay_state: None,
                calls: Vec::new(),
            },
        });
        history.push(probe_user_message(
            "probe-cache-2",
            "Reply with exactly: DONE",
        ));
        let call2 = format!("model-probe-cache-2-{}", uuid::Uuid::new_v4());
        let second = consume_probe_stream(
            self.provider.stream(
                probe_invocation(
                    ModelRequest {
                        prompt: PromptSpec {
                            instructions,
                            tools: Vec::new(),
                        },
                        model,
                        history,
                    },
                    conversation_id,
                    call2.clone(),
                ),
                cancellation.clone(),
            ),
            cancellation,
            CAPABILITY_PROBE_STEP_TIMEOUT,
        )
        .await;
        let usage = match second {
            Ok(ProbeStreamOutcome::Completed { usage, .. }) => usage,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error) => {
                return Ok(CapabilityCheck {
                    id: "cache".into(),
                    status: "fail".into(),
                    summary: format!("提示缓存第 2 轮探测失败: {error}"),
                    code: Some("cache_second_probe_failed".into()),
                    meta: Some(serde_json::json!({"error": error.to_string()})),
                    detail: None,
                    duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                });
            }
        };
        let cache_read = usage.cache_read_tokens.unwrap_or(0);
        let cache_write = usage.cache_write_tokens.unwrap_or(0);
        let detail = Some(format!(
            "cache_read_tokens={cache_read}; cache_write_tokens={cache_write}"
        ));
        if cache_read > 0 {
            Ok(CapabilityCheck {
                id: "cache".into(),
                status: "pass".into(),
                summary: format!("第 2 轮命中提示缓存（cache_read_tokens={cache_read}）"),
                code: Some("cache_hit".into()),
                meta: Some(serde_json::json!({
                    "cache_read_tokens": cache_read,
                    "cache_write_tokens": cache_write
                })),
                detail,
                duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            })
        } else {
            Ok(CapabilityCheck {
                id: "cache".into(),
                status: "warn".into(),
                summary: "第 2 轮未观测到 cache_read_tokens".into(),
                code: Some("cache_miss".into()),
                meta: Some(serde_json::json!({
                    "cache_read_tokens": cache_read,
                    "cache_write_tokens": cache_write
                })),
                detail,
                duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            })
        }
    }

    async fn resolve_probe_target(&self, model_hash: &str) -> Result<ProbeTarget> {
        if model_hash.starts_with(crate::plugin::ADAPTER_ID_PREFIX) {
            let descriptor = self.plugins.model_descriptor(model_hash).await?;
            let max_output_tokens = descriptor.max_output_tokens;
            return Ok(ProbeTarget {
                model_hash: model_hash.to_owned(),
                model_id: descriptor.model_id.clone(),
                display_name: descriptor.display_name,
                provider_type: ProviderType::Plugin,
                family: crate::model::ModelFamily::Default,
                explicit_max_output: max_output_tokens,
                effective_max_output: max_output_tokens,
                thinking_configured: true,
                thinking_effort: None,
                thinking_budget_tokens: None,
                max_output_fallback: false,
            });
        }
        let configured = self.store.require_model(model_hash).await?;
        let provider_type = configured.provider_type();
        let thinking_configured = probe_thinking_configured(
            configured.model_type,
            configured.model_family,
            &configured.model_id,
            configured.reasoning_effort.as_deref(),
            configured.anthropic_thinking_effort.as_deref(),
            configured.thinking_budget_tokens,
        );
        let explicit_max_output = configured.max_output_tokens();
        let (effective_max_output, max_output_fallback) = match provider_type {
            ProviderType::Anthropic => {
                if let Some(limit) = configured
                    .anthropic_max_tokens
                    .or(configured.max_completion_tokens)
                {
                    (Some(limit), false)
                } else if crate::model::known_anthropic_max_output_tokens(&configured.model_id)
                    .is_some()
                {
                    (configured.max_output_tokens(), false)
                } else {
                    (
                        Some(crate::model::anthropic_fallback_max_output_tokens(
                            &configured.model_id,
                            thinking_configured,
                        )),
                        true,
                    )
                }
            }
            ProviderType::OpenAiChat | ProviderType::OpenAiResponses => {
                (configured.max_output_tokens(), false)
            }
            ProviderType::Plugin => (None, false),
        };
        let thinking_effort = match configured.model_type {
            ModelType::Anthropic => configured.anthropic_thinking_effort.clone(),
            ModelType::OpenAi => configured.reasoning_effort.clone(),
        };
        Ok(ProbeTarget {
            model_hash: configured.model_hash.clone(),
            model_id: configured.model_id.clone(),
            display_name: configured.display_name.clone(),
            provider_type,
            family: configured.model_family,
            explicit_max_output,
            effective_max_output,
            thinking_configured,
            thinking_effort,
            thinking_budget_tokens: configured.thinking_budget_tokens,
            max_output_fallback,
        })
    }

    async fn run_model_test(
        &self,
        model_hash: &str,
        cancellation: CancellationToken,
    ) -> Result<ModelConnectivityResult> {
        const TEST_PROMPT: &str = "Output the numbers 1 through 120 separated by a single space. No commas, no newlines, no explanation.";

        let mut model = ModelSpec::new(model_hash);
        if model_hash.starts_with(crate::plugin::ADAPTER_ID_PREFIX) {
            let descriptor = self.plugins.model_descriptor(model_hash).await?;
            model.display_name = Some(descriptor.display_name);
            model.max_output_tokens = Some(descriptor.max_output_tokens.unwrap_or(65_536));
        } else {
            let configured = self.store.require_model(model_hash).await?;
            configured.configure(&mut model);
            model.max_output_tokens = Some(configured.max_output_tokens().unwrap_or(65_536));
        }
        let call_id = format!("model-test-{}", uuid::Uuid::new_v4());
        let invocation = ModelInvocation {
            purpose: crate::model::CallPurpose::Chat,
            client_source: crate::model::CallClient::Internal,
            call_id: call_id.clone(),
            run_id: call_id.clone(),
            conversation_id: call_id.clone(),
            provider_call_index: 0,
            request: ModelRequest {
                prompt: PromptSpec {
                    instructions: String::new(),
                    tools: Vec::new(),
                },
                model,
                history: vec![ProjectedMessage {
                    message_id: "connectivity-test".into(),
                    role: Role::User,
                    content: ProjectedContent::Parts(vec![ContentPart::Text {
                        text: TEST_PROMPT.into(),
                    }]),
                }],
            },
        };
        let started = Instant::now();
        let sample = collect_connectivity_stream(
            self.provider.stream(invocation, cancellation.clone()),
            cancellation,
            started,
            CONNECTIVITY_TEST_TIMEOUT,
        )
        .await?;
        let elapsed = sample.elapsed;
        let output = sample.output.trim().to_string();
        if sample.first_valid_response_at.is_none() {
            return Err(Error::Provider(
                "model connectivity test received no valid response".into(),
            ));
        }
        let tokens_estimated = sample.output_tokens.is_none();
        let output_tokens = sample
            .output_tokens
            .unwrap_or_else(|| estimate_output_tokens(&output));
        Ok(ModelConnectivityResult {
            duration_ms: elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
            first_valid_response_ms: sample.first_valid_response_at.map(|first| {
                first
                    .duration_since(started)
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64
            }),
            output_tokens,
            tokens_per_second: if elapsed.is_zero() {
                0.0
            } else {
                output_tokens as f64 / elapsed.as_secs_f64()
            },
            tokens_estimated,
            output,
        })
    }

    pub async fn discover_models(&self, input: &ModelDiscoveryInput) -> Result<DiscoveredModels> {
        let outbound = crate::network::OutboundClient::default_client(self.clients.clone()).await?;
        let base_url = crate::model::normalize_request_url(&input.base_url)?;
        let api_key = discovery_api_key(&self.store, input, &base_url).await?;
        let discovery = discover_models_from_endpoint(
            &outbound,
            match input.model_type {
                ModelType::OpenAi => ProviderType::OpenAiResponses,
                ModelType::Anthropic => ProviderType::Anthropic,
            },
            &base_url,
            &api_key,
            if input.custom_headers_enabled {
                &input.custom_headers
            } else {
                empty_json_object_ref()
            },
        );
        tokio::time::timeout(MODEL_DISCOVERY_TIMEOUT, discovery)
            .await
            .map_err(|_| {
                Error::Provider(format!(
                    "model discovery timed out after {MODEL_DISCOVERY_TIMEOUT:?}"
                ))
            })?
    }

    pub async fn import_v0049_models(&self) -> Result<LegacyModelImportResult> {
        let path = crate::config::v0049_config_path()?;
        let outcome = self.store.import_v0049_model_config(&path).await?;
        Ok(LegacyModelImportResult {
            imported: outcome.imported,
            skipped: outcome.skipped,
            total: outcome.total,
        })
    }

    pub async fn preview_v0049_models(&self) -> Result<LegacyModelImportPreview> {
        let path = crate::config::v0049_config_path()?;
        let plan = self.store.preview_v0049_model_config(&path).await?;
        let total = plan.models.len();
        let existing_models = plan.models.iter().filter(|model| model.existing).count();
        Ok(LegacyModelImportPreview {
            source: path.display().to_string(),
            total,
            new_models: total - existing_models,
            existing_models,
            models: plan
                .models
                .into_iter()
                .map(|model| LegacyModelImportPreviewItem {
                    model_hash: model.model_hash,
                    display_name: model.input.display_name,
                    model_id: model.input.model_id,
                    model_type: model.input.model_type,
                    existing: model.existing,
                })
                .collect(),
        })
    }
}

async fn discover_models_from_endpoint(
    outbound: &crate::network::OutboundClient,
    provider_type: ProviderType,
    base_url: &str,
    api_key: &str,
    custom_headers: &serde_json::Value,
) -> Result<DiscoveredModels> {
    let mut models = match provider_type {
        ProviderType::OpenAiChat | ProviderType::OpenAiResponses => {
            openai_models(outbound, base_url, api_key, custom_headers).await?
        }
        ProviderType::Anthropic => {
            anthropic_models(outbound, base_url, api_key, custom_headers).await?
        }
        ProviderType::Plugin => {
            return Err(Error::Config(
                "plugin providers discover models through their plugin".into(),
            ))
        }
    };
    models.sort();
    models.dedup();
    Ok(DiscoveredModels { models })
}

fn model_discovery_url(base_url: &str) -> Result<Url> {
    let mut url = Url::parse(base_url)
        .map_err(|error| Error::Config(format!("invalid model request URL: {error}")))?;
    if url.host_str().is_none() {
        return Err(Error::Config(
            "model request URL must contain a host".into(),
        ));
    }
    // 在现有路径上追加，而不是整段替换：多数编程套餐的 API 挂在子路径下
    // （/api/anthropic、/coding、/api/paas/v4 等），直接 set_path("/v1/models")
    // 会把这些前缀吃掉，发现请求必然 404
    let path = url.path().trim_end_matches('/');
    let last = path.rsplit('/').next().unwrap_or("");
    let versioned = last.len() > 1
        && last.starts_with('v')
        && last[1..].bytes().all(|byte| byte.is_ascii_digit());
    let new_path = if let Some(parent) = path.strip_suffix("/chat/completions") {
        // 完整请求 URL：剥掉端点段（chat/completions 是两段），换成 models
        format!("{parent}/models")
    } else if let Some(parent) = path
        .strip_suffix("/responses")
        .or_else(|| path.strip_suffix("/messages"))
        .or_else(|| path.strip_suffix("/completions"))
    {
        format!("{parent}/models")
    } else if path.is_empty() {
        "/v1/models".to_string()
    } else if versioned {
        // 已带版本段（/v1、/api/v3、/api/paas/v4）：只补 models
        format!("{path}/models")
    } else {
        format!("{path}/v1/models")
    };
    url.set_path(&new_path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

fn model_discovery_urls(base_url: &str) -> Result<Vec<Url>> {
    let mut configured = Url::parse(base_url)
        .map_err(|error| Error::Config(format!("invalid model request URL: {error}")))?;
    let path = configured.path().trim_end_matches('/');
    let tail = path.rsplit('/').next().unwrap_or_default();
    if matches!(tail.to_ascii_lowercase().as_str(), "model" | "models") {
        configured.set_query(None);
        configured.set_fragment(None);
        return Ok(vec![configured]);
    }

    let primary = model_discovery_url(base_url)?;
    let versioned = tail.len() > 1
        && tail.starts_with('v')
        && tail[1..].bytes().all(|byte| byte.is_ascii_digit());
    let complete_request_url = [
        "/chat/completions",
        "/responses",
        "/messages",
        "/completions",
    ]
    .iter()
    .any(|suffix| path.to_ascii_lowercase().ends_with(suffix));
    if versioned || complete_request_url {
        return Ok(vec![primary]);
    }

    let Some(prefix) = primary.path().strip_suffix("/v1/models") else {
        return Ok(vec![primary]);
    };
    let mut fallback = primary.clone();
    fallback.set_path(&format!("{prefix}/models"));
    Ok(vec![primary, fallback])
}

async fn openai_models(
    outbound: &crate::network::OutboundClient,
    base_url: &str,
    api_key: &str,
    custom_headers: &serde_json::Value,
) -> Result<Vec<String>> {
    let mut discovery = DiscoveryClient::new(outbound.clone());
    let mut last_error = None;
    for url in model_discovery_urls(base_url)? {
        match openai_models_at(&mut discovery, url, api_key, custom_headers).await {
            Ok(models) => return Ok(models),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| Error::Provider("no model discovery URL available".into())))
}

struct DiscoveryClient {
    outbound: crate::network::OutboundClient,
    current: reqwest::Client,
}

impl DiscoveryClient {
    fn new(outbound: crate::network::OutboundClient) -> Self {
        let current = outbound.client().clone();
        Self { outbound, current }
    }
}

async fn send_discovery_request(
    discovery: &mut DiscoveryClient,
    build: impl Fn(&reqwest::Client) -> Result<reqwest::RequestBuilder>,
) -> Result<reqwest::Response> {
    match build(&discovery.current)?.send().await {
        Ok(response) => Ok(response),
        Err(error) if error.is_connect() => {
            if let Some(client) = discovery.outbound.rebuild_after(&error).await {
                discovery.current = client.clone();
                build(&client)?.send().await.map_err(Error::Http)
            } else {
                Err(Error::Http(error))
            }
        }
        Err(error) => {
            // 超时等非连接类错误不重发，但同样刷新缓存路由，避免后续请求继续复用过期客户端。
            let _ = discovery.outbound.rebuild_after(&error).await;
            Err(Error::Http(error))
        }
    }
}

async fn openai_models_at(
    discovery: &mut DiscoveryClient,
    url: Url,
    api_key: &str,
    custom_headers: &serde_json::Value,
) -> Result<Vec<String>> {
    let response = send_discovery_request(discovery, |client| {
        let mut request = client.get(url.clone());
        if !api_key.is_empty() {
            request = request.bearer_auth(api_key);
        }
        apply_discovery_headers(request, custom_headers)
    })
    .await?;
    let (status, body) = read_discovery_body(response).await?;
    if !status.is_success() {
        return Err(Error::Provider(format!(
            "model discovery failed ({status}): {body}"
        )));
    }
    Ok(model_ids(body.get("data").unwrap_or(&body)))
}

/// 读一次模型发现响应：先拿状态码与原始字节，再按需解析 JSON。
///
/// 端点回 HTML 404、网关错误页或空体时，`response.json()` 会先失败——状态码与真实正文
/// 一起丢掉，报错退化成 `http error: error decoding response body`，而"404 + 上游正文"
/// 恰恰是排查 base_url 填错/被反代挡住最有用的信息（审计 11/P3-3）。
async fn read_discovery_body(
    response: reqwest::Response,
) -> Result<(reqwest::StatusCode, serde_json::Value)> {
    let status = response.status();
    let bytes = response.bytes().await?;
    decode_discovery_body(status, &bytes)
}

/// 正文解码：成功给 JSON，失败给"状态码 + 正文前缀"的可读错误。
fn decode_discovery_body(
    status: reqwest::StatusCode,
    bytes: &[u8],
) -> Result<(reqwest::StatusCode, serde_json::Value)> {
    match serde_json::from_slice::<serde_json::Value>(bytes) {
        Ok(body) => Ok((status, body)),
        Err(error) => Err(Error::Provider(format!(
            "model discovery failed ({status}): {error}; body starts with {}",
            body_prefix(bytes)
        ))),
    }
}

/// 错误正文的前若干字符：要能看出上游到底回了什么，又不把整页 HTML 搬进界面与日志。
fn body_prefix(bytes: &[u8]) -> String {
    const PREFIX_CHARS: usize = 200;
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "<empty body>".to_string();
    }
    let prefix = trimmed.chars().take(PREFIX_CHARS).collect::<String>();
    if trimmed.chars().count() > PREFIX_CHARS {
        format!("{prefix}…")
    } else {
        prefix
    }
}

async fn anthropic_models(
    outbound: &crate::network::OutboundClient,
    base_url: &str,
    api_key: &str,
    custom_headers: &serde_json::Value,
) -> Result<Vec<String>> {
    let mut discovery = DiscoveryClient::new(outbound.clone());
    let mut last_error = None;
    for url in model_discovery_urls(base_url)? {
        match anthropic_models_at(&mut discovery, url, api_key, custom_headers).await {
            Ok(models) => return Ok(models),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| Error::Provider("no model discovery URL available".into())))
}

async fn anthropic_models_at(
    discovery: &mut DiscoveryClient,
    url: Url,
    api_key: &str,
    custom_headers: &serde_json::Value,
) -> Result<Vec<String>> {
    let mut after_id = None::<String>;
    let mut found = BTreeSet::new();
    let mut pages = 0usize;
    loop {
        pages += 1;
        let response = send_discovery_request(discovery, |client| {
            let mut request = client
                .get(url.clone())
                .query(&[("limit", "100")])
                .header("anthropic-version", "2023-06-01");
            if !api_key.is_empty() {
                request = request.header("x-api-key", api_key);
            }
            if let Some(after_id) = &after_id {
                request = request.query(&[("after_id", after_id)]);
            }
            apply_discovery_headers(request, custom_headers)
        })
        .await?;
        let (status, body) = read_discovery_body(response).await?;
        if !status.is_success() {
            return Err(Error::Provider(format!(
                "model discovery failed ({status}): {body}"
            )));
        }
        found.extend(model_ids(body.get("data").unwrap_or(&body)));
        let Some(next) = next_anthropic_page(&body, after_id.as_deref(), pages)? else {
            break;
        };
        after_id = Some(next);
    }
    Ok(found.into_iter().collect())
}

/// 一页之后要不要继续翻。端点不守约时(一直 `has_more`、`last_id` 不前进、翻过页数上限)
/// 直接报错:否则每一圈都是一次真实上游请求,发现模型这个接口永远不返回。
fn next_anthropic_page(
    body: &serde_json::Value,
    after_id: Option<&str>,
    pages: usize,
) -> Result<Option<String>> {
    if body.get("has_more").and_then(serde_json::Value::as_bool) != Some(true) {
        return Ok(None);
    }
    if pages >= ANTHROPIC_DISCOVERY_MAX_PAGES {
        return Err(Error::Provider(format!(
            "Anthropic model discovery exceeded {ANTHROPIC_DISCOVERY_MAX_PAGES} pages"
        )));
    }
    let Some(next) = body.get("last_id").and_then(serde_json::Value::as_str) else {
        return Err(Error::Provider(
            "Anthropic model response has_more without last_id".into(),
        ));
    };
    if after_id == Some(next) {
        return Err(Error::Provider(
            "Anthropic model discovery did not advance last_id".into(),
        ));
    }
    Ok(Some(next.to_owned()))
}

fn model_ids(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| match item {
            serde_json::Value::String(id) => Some(id.clone()),
            serde_json::Value::Object(object) => object
                .get("id")
                .or_else(|| object.get("name"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            _ => None,
        })
        .collect()
}

fn estimate_output_tokens(output: &str) -> u64 {
    let words = output.split_whitespace().count() as u64;
    if words > 0 {
        words
    } else if output.is_empty() {
        0
    } else {
        (output.chars().count() as u64).div_ceil(4)
    }
}

fn apply_discovery_headers(
    mut request: reqwest::RequestBuilder,
    headers: &serde_json::Value,
) -> Result<reqwest::RequestBuilder> {
    let object = headers
        .as_object()
        .ok_or_else(|| Error::Config("custom headers must be an object".into()))?;
    for (name, value) in object {
        if name.eq_ignore_ascii_case("user-agent") {
            continue;
        }
        let value = value
            .as_str()
            .ok_or_else(|| Error::Config(format!("custom header {name} must be a string")))?;
        let name = HeaderName::try_from(name)
            .map_err(|error| Error::Config(format!("invalid header name: {error}")))?;
        let value = HeaderValue::try_from(value)
            .map_err(|error| Error::Config(format!("invalid header value: {error}")))?;
        request = request.header(name, value);
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn page(has_more: bool, last_id: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "data": [{"id": "claude-sonnet-4"}],
            "has_more": has_more,
            "last_id": last_id,
        })
    }

    /// 端点不守约时翻页必须自己收住,否则发现模型永远不返回。
    #[test]
    fn anthropic_pagination_refuses_an_endpoint_that_never_advances() {
        // 最后一页。
        assert_eq!(
            next_anthropic_page(&page(false, None), None, 1).unwrap(),
            None
        );
        // 正常翻页。
        assert_eq!(
            next_anthropic_page(&page(true, Some("b")), Some("a"), 2).unwrap(),
            Some("b".to_owned())
        );
        // 回了 has_more 却不给 last_id。
        assert!(next_anthropic_page(&page(true, None), Some("a"), 2).is_err());
        // last_id 不前进:再翻就是打同一个端点。
        assert!(next_anthropic_page(&page(true, Some("a")), Some("a"), 2).is_err());
        // 翻过页数上限。
        assert!(next_anthropic_page(
            &page(true, Some("b")),
            Some("a"),
            ANTHROPIC_DISCOVERY_MAX_PAGES
        )
        .is_err());
    }

    /// 调用详情必须有两道闸门：条目数与总字节，并且如实报告截断。
    ///
    /// 旧行为是把单次请求的全部轨迹工件与响应分片无上限地塞进一个响应，前端拿到之后
    /// 还要再序列化两遍（见 `CALL_DETAIL_BUDGET` 的说明）。
    /// 连通性测试的登记必须跟着 future 走：客户端断开（handler future 被丢弃）时也要注销。
    ///
    /// 这就是审计 11/P3-1 要的"客户端中途断开"夹具——`tokio::spawn` 出来的任务被 abort
    /// 时，它的 future 在挂起点被丢弃，和 hyper 在连接关闭时丢弃 handler future 是同一个
    /// 动作。登记用一次握手确认（不靠"让出若干次调度"这种猜测），注销靠 join 收尾确认，
    /// 每一步都只碰自己这份 registry，并行跑多少用例都不影响它。
    #[tokio::test]
    async fn dropping_the_handler_future_unregisters_the_test() {
        let tests = ModelTests::default();
        let (registered, wait_registered) = tokio::sync::oneshot::channel::<()>();
        let handler = tokio::spawn({
            let tests = tests.clone();
            async move {
                let _registration = TestRegistration::register(&tests, "aborted-test");
                let _ = registered.send(());
                // 卡在挂起点：只有被丢弃才会离开这里。
                futures_util::future::pending::<()>().await;
            }
        });
        wait_registered.await.expect("handler 必须先完成登记");
        assert_eq!(
            tests.lock().unwrap().keys().collect::<Vec<_>>(),
            vec!["aborted-test"],
            "登记应当已经建立"
        );

        handler.abort();
        // join 收尾即任务与它的守卫都已经 drop，不能只 abort 不等。
        let _ = handler.await;
        assert!(
            tests.lock().unwrap().is_empty(),
            "断开之后注册表必须回到空，不能留下永久条目"
        );
    }

    /// 登记守卫只注销自己那一条：同一个 test_id 被后来的调用顶替时，旧守卫不许删掉新的。
    #[test]
    fn the_registration_guard_only_removes_its_own_entry() {
        let tests = ModelTests::default();
        let first = TestRegistration::register(&tests, "same-id");
        assert_eq!(tests.lock().unwrap().len(), 1);
        drop(first);
        assert!(tests.lock().unwrap().is_empty(), "离开作用域即注销自己那条");

        let stale = TestRegistration::register(&tests, "same-id");
        let replacement = TestRegistration::register(&tests, "same-id");
        let replacement_token = replacement.cancellation().clone();
        // 显式按"旧的先 drop"来验证：守卫认的是自己手里的令牌，而不是这个 id。
        drop(stale);
        assert_eq!(
            tests
                .lock()
                .unwrap()
                .get("same-id")
                .cloned()
                .map(|token| token == replacement_token),
            Some(true),
            "顶替上来的那条必须还在"
        );
        drop(replacement);
        assert!(
            tests.lock().unwrap().is_empty(),
            "最后一条离开作用域后注册表必须清空"
        );
    }

    /// 取消只查不建：对已经不存在的测试调用取消是正常竞态，不能凭空登记一条。
    #[test]
    fn cancelling_a_test_only_touches_an_existing_registration() {
        let tests = ModelTests::default();
        cancel_registered_test(&tests, "never-registered");
        assert!(tests.lock().unwrap().is_empty(), "取消未知 id 不该留下条目");

        let registration = TestRegistration::register(&tests, "live-test");
        cancel_registered_test(&tests, "live-test");
        assert!(registration.cancellation().is_cancelled());
    }

    /// 裁定（11/P3-2）：超时按"已取消"收尾——控制面不写调用记录、立即返回、文案里带超时。
    ///
    /// 这里用真实的 recorder（它自己会建那条 running 记录）加一条永不产出事件的流：过去
    /// 超时分支会抢在 recorder 前面把记录写成 `error/timeout`，而且还要等流自然结束。
    #[tokio::test]
    async fn a_timed_out_connectivity_test_leaves_the_record_to_the_recorder() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        let call_id = "model-test-timeout".to_owned();
        let recorder = crate::provider::CallRecorder::start(
            store.clone(),
            crate::model::NewLlmCall {
                purpose: crate::model::CallPurpose::Chat,
                client_source: crate::model::CallClient::Internal,
                call_id: call_id.clone(),
                run_id: call_id.clone(),
                conversation_id: call_id.clone(),
                provider_call_index: 0,
                model_hash: "test-model".into(),
                provider_type: ProviderType::OpenAiChat,
                provider_url: "http://127.0.0.1:1".into(),
                request_type: ProviderType::OpenAiChat,
                request_url: "http://127.0.0.1:1/v1/chat/completions".into(),
                model_id: "test-model".into(),
                display_name: "test-model".into(),
                reasoning_effort: None,
                fast: false,
                message_count: 1,
                tool_count: 0,
                detailed: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            store.llm_call(&call_id).await.unwrap().unwrap().status,
            "running"
        );

        let cancellation = CancellationToken::new();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            collect_connectivity_stream(
                futures_util::stream::pending::<Result<ModelEvent>>(),
                cancellation.clone(),
                Instant::now(),
                Duration::from_millis(50),
            ),
        )
        .await
        .expect("超时必须收尾，不能等流自然结束")
        .unwrap_err();
        assert!(
            error.to_string().contains("timed out after 0 seconds")
                || error.to_string().contains("timed out after"),
            "可读原因必须带超时: {error}"
        );
        assert!(cancellation.is_cancelled(), "超时必须取消这一轮");
        assert_eq!(
            store.llm_call(&call_id).await.unwrap().unwrap().status,
            "running",
            "控制面不再写第二次记录，这条留给 recorder 收尾"
        );

        // recorder 的 CancelOnDrop 走的就是这个入口，落库结果是"已取消"。
        assert!(!recorder.is_finished());
        recorder.cancelled().await.unwrap();
        let recorded = store.llm_call(&call_id).await.unwrap().unwrap();
        assert_eq!(recorded.status, "cancelled");
    }

    /// 成功路径照旧：采样带出首字时间、token 数与正文。
    #[tokio::test]
    async fn a_completed_connectivity_test_samples_the_stream() {
        let events = vec![
            Ok(ModelEvent::TextDelta("1 2 3".into())),
            Ok(ModelEvent::Usage(crate::model::Usage {
                output_tokens: Some(3),
                ..Default::default()
            })),
            Ok(ModelEvent::Done(crate::provider::FinishReason::Stop)),
        ];
        let sample = collect_connectivity_stream(
            futures_util::stream::iter(events),
            CancellationToken::new(),
            Instant::now(),
            CONNECTIVITY_TEST_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(sample.output, "1 2 3");
        assert_eq!(sample.output_tokens, Some(3));
        assert!(sample.first_valid_response_at.is_some());
    }

    /// 流没给 Done 就结束仍然是协议错误，不能当成测试成功。
    #[tokio::test]
    async fn a_stream_without_done_stays_a_protocol_error() {
        let events = vec![Ok(ModelEvent::TextDelta("1 2 3".into()))];
        let error = collect_connectivity_stream(
            futures_util::stream::iter(events),
            CancellationToken::new(),
            Instant::now(),
            CONNECTIVITY_TEST_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("without Done"), "{error}");
    }

    /// 发现模型时回填凭据（审计 11/P3-5）：留空沿用已存的那份；模型没了要报"配置问题 +
    /// 刷新模型列表"，不能是 `run not found`（界面会把 RunNotFound 原样弹出来）。
    #[tokio::test]
    async fn the_discovery_key_falls_back_to_the_saved_one_and_reports_a_missing_model() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("discovery.db").display()
        ))
        .await
        .unwrap();
        let model = store
            .create_model(&ModelConfigInput {
                sort_order: 0,
                display_name: "Discovery".into(),
                group_name: None,
                model_type: ModelType::OpenAi,
                model_family: Default::default(),
                base_url: "https://example.com/v1/chat/completions".into(),
                use_full_url: true,
                api_key: "saved-key".into(),
                tooltip_data: "Discovery".into(),
                model_id: "discovery".into(),
                reasoning_effort: None,
                openai_endpoint: crate::model::OPENAI_CHAT_ENDPOINT.into(),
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
            })
            .await
            .unwrap();
        let input = |api_key: &str, model_hash: Option<&str>| ModelDiscoveryInput {
            model_type: ModelType::OpenAi,
            base_url: "https://api.example.com/v1".into(),
            api_key: api_key.into(),
            model_hash: model_hash.map(str::to_owned),
            custom_headers_enabled: false,
            custom_headers: serde_json::json!({}),
        };

        // 留空 + 带哈希：沿用服务端保存的那份（表单不回填明文 key）。
        assert_eq!(
            discovery_api_key(
                &store,
                &input("", Some(&model.model_hash)),
                "https://example.com/v1/chat/completions"
            )
            .await
            .unwrap(),
            "saved-key"
        );
        // 表单给了 key：用它，不去查库。
        assert_eq!(
            discovery_api_key(
                &store,
                &input(" typed-key ", Some(&model.model_hash)),
                "https://example.com/v1/chat/completions"
            )
            .await
            .unwrap(),
            "typed-key"
        );
        // 新建（没有哈希）：空 key 就是空。
        assert_eq!(
            discovery_api_key(
                &store,
                &input("", None),
                "https://example.com/v1/chat/completions"
            )
            .await
            .unwrap(),
            ""
        );
        // 跨 origin 留空复用 key：必须拒绝。
        let cross_origin = discovery_api_key(
            &store,
            &input("", Some(&model.model_hash)),
            "https://evil.example.com/v1",
        )
        .await
        .unwrap_err();
        assert!(matches!(cross_origin, Error::Config(_)), "{cross_origin:?}");
        // 模型没了：统一的配置问题文案，界面能给出下一步。
        let error = discovery_api_key(
            &store,
            &input("", Some("gone-model")),
            "https://example.com/v1/chat/completions",
        )
        .await
        .unwrap_err();
        assert!(matches!(error, Error::Config(_)), "{error:?}");
        let message = error.to_string();
        assert!(message.contains("gone-model"), "{message}");
        assert!(message.contains("reload the model list"), "{message}");
        assert!(!message.contains("run not found"), "{message}");
    }

    /// 发现 URL 的构造与回退（审计 11/P3-7）：子路径、版本段、完整端点、无路径、带 query。
    #[test]
    fn the_discovery_url_follows_the_configured_base_path() {
        for (base, expected) in [
            // 无路径：补 /v1/models。
            (
                "https://api.example.com",
                "https://api.example.com/v1/models",
            ),
            // 已带版本段：只补 models。
            (
                "https://api.example.com/v1",
                "https://api.example.com/v1/models",
            ),
            // 编程套餐的子路径必须保留。
            (
                "https://api.example.com/api/anthropic",
                "https://api.example.com/api/anthropic/v1/models",
            ),
            (
                "https://api.example.com/api/paas/v4/",
                "https://api.example.com/api/paas/v4/models",
            ),
            // 完整请求端点：剥掉端点段换成 models。
            (
                "https://api.example.com/v1/chat/completions",
                "https://api.example.com/v1/models",
            ),
            (
                "https://api.example.com/v1/messages",
                "https://api.example.com/v1/models",
            ),
            (
                "https://api.example.com/v1/responses",
                "https://api.example.com/v1/models",
            ),
            // query/fragment 不进发现请求。
            (
                "https://api.example.com/v1?key=1#frag",
                "https://api.example.com/v1/models",
            ),
        ] {
            assert_eq!(
                model_discovery_url(base).unwrap().as_str(),
                expected,
                "{base}"
            );
        }
        assert!(model_discovery_url("not a url").is_err());
        assert!(model_discovery_url("file:///tmp/models").is_err());
    }

    /// 候选顺序与回退：只有"没有版本段也没有完整端点"时才补试一次不带 /v1 的路径。
    #[test]
    fn the_discovery_candidates_fall_back_only_for_a_bare_base_url() {
        let candidates = |base: &str| {
            model_discovery_urls(base)
                .unwrap()
                .into_iter()
                .map(|url| url.as_str().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            candidates("https://api.example.com"),
            vec![
                "https://api.example.com/v1/models".to_owned(),
                "https://api.example.com/models".to_owned(),
            ]
        );
        assert_eq!(
            candidates("https://api.example.com/v1"),
            vec!["https://api.example.com/v1/models".to_owned()]
        );
        assert_eq!(
            candidates("https://api.example.com/v1/chat/completions"),
            vec!["https://api.example.com/v1/models".to_owned()]
        );
        // 配置本身就是 models 端点：原样使用，不动 query 之外的任何东西。
        assert_eq!(
            candidates("https://api.example.com/v1/models?x=1"),
            vec!["https://api.example.com/v1/models".to_owned()]
        );
    }

    /// 非 JSON 正文不能把状态码吞掉（审计 11/P3-3）：错误里要有状态码与正文前缀。
    #[test]
    fn a_non_json_discovery_body_keeps_its_status_and_prefix() {
        let cases = [
            (
                reqwest::StatusCode::NOT_FOUND,
                b"<!DOCTYPE html><html><body>404 Not Found</body></html>".as_slice(),
                "404",
            ),
            (
                reqwest::StatusCode::BAD_GATEWAY,
                b"<html>bad gateway</html>".as_slice(),
                "502",
            ),
            (
                reqwest::StatusCode::OK,
                b"not json at all".as_slice(),
                "200",
            ),
            (reqwest::StatusCode::UNAUTHORIZED, b"".as_slice(), "401"),
        ];
        for (status, body, expected_status) in cases {
            let error = decode_discovery_body(status, body).unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains(expected_status),
                "{expected_status} 必须留在错误里: {message}"
            );
            assert!(
                message.contains("body starts with"),
                "要带上正文前缀: {message}"
            );
            if body.is_empty() {
                assert!(message.contains("<empty body>"), "{message}");
            } else {
                assert!(
                    message.contains("404 Not Found")
                        || message.contains("bad gateway")
                        || message.contains("not json at all"),
                    "要走正文前 200 字符: {message}"
                );
            }
        }
        // 合法 JSON：状态码原样带出，交给调用方判成功与否。
        let (status, body) =
            decode_discovery_body(reqwest::StatusCode::OK, br#"{"data":[{"id":"m"}]}"#).unwrap();
        assert_eq!(status, reqwest::StatusCode::OK);
        assert_eq!(body["data"][0]["id"], "m");
    }

    /// 端到端：端点回 HTML 错误页时，错误里必须带着状态码与正文（审计 11/P3-3 的夹具）。
    ///
    /// 这条走真实的 reqwest → `openai_models_at`：过去 `response.json()` 先失败，报错退化成
    /// 一句解码错误，404 与上游正文一起丢掉。
    #[tokio::test]
    async fn model_discovery_reports_the_status_of_an_html_error_page() {
        use axum::{http::StatusCode, routing::get, Router};

        let app = Router::new()
            .route(
                "/v1/models",
                get(|| async {
                    (
                        StatusCode::NOT_FOUND,
                        [("content-type", "text/html")],
                        "<!DOCTYPE html><html><body>404 page not found</body></html>",
                    )
                }),
            )
            .route(
                "/ok/v1/models",
                get(|| async { axum::Json(serde_json::json!({"data": [{"id": "m1"}]})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        // 本地回环请求不经过系统代理。
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut discovery = DiscoveryClient::new(crate::network::OutboundClient::fixed(client));
        let headers = serde_json::json!({});

        let error = openai_models_at(
            &mut discovery,
            Url::parse(&format!("{base}/v1/models")).unwrap(),
            "test-key",
            &headers,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("404"), "状态码必须留在错误里: {error}");
        assert!(
            error.contains("404 page not found"),
            "上游正文前缀必须留在错误里: {error}"
        );

        let models = openai_models_at(
            &mut discovery,
            Url::parse(&format!("{base}/ok/v1/models")).unwrap(),
            "test-key",
            &headers,
        )
        .await
        .unwrap();
        assert_eq!(models, vec!["m1".to_owned()]);
    }

    #[test]
    fn the_body_prefix_is_bounded_and_marks_truncation() {
        assert_eq!(body_prefix(b"   \n\t "), "<empty body>");
        assert_eq!(body_prefix(b"short"), "short");
        let long = "x".repeat(500);
        let prefix = body_prefix(long.as_bytes());
        assert_eq!(prefix.chars().count(), 201, "200 字符 + 省略号");
        assert!(prefix.ends_with('…'));
    }

    /// 输出 token 估算：按空白切词，全是空白时退回字符数/4，空串为 0。
    #[test]
    fn output_tokens_are_estimated_from_words_then_characters() {
        assert_eq!(estimate_output_tokens(""), 0);
        assert_eq!(estimate_output_tokens("1 2 3 4 5"), 5);
        // 全是空白：一个词都没有，按字符数估（5 / 4 向上取整）。
        assert_eq!(estimate_output_tokens("     "), 2);
        // 没有空格的 CJK 串按定义就是一个"词"。
        assert_eq!(estimate_output_tokens("一二三四五六七八"), 1);
    }

    /// 模型 id 的抽取：数组元素可以是字符串，也可以是带 id/name 的对象。
    #[test]
    fn model_ids_accept_both_shapes() {
        assert_eq!(
            model_ids(&serde_json::json!(["a", "b"])),
            vec!["a".to_owned(), "b".to_owned()]
        );
        assert_eq!(
            model_ids(&serde_json::json!([{"id": "a"}, {"name": "b"}, {"other": "c"}, 7])),
            vec!["a".to_owned(), "b".to_owned()]
        );
        assert!(model_ids(&serde_json::json!({"object": "list"})).is_empty());
    }

    fn build_probe_service(
        store: Store,
    ) -> (
        ControlService,
        Arc<crate::provider::ProviderRouter>,
        crate::network::NetworkClients,
    ) {
        let clients = crate::network::NetworkClients::new(store.clone());
        let plugins = crate::plugin::PluginRegistry::managed(
            store.clone(),
            crate::plugin::PluginRuntime::managed().unwrap(),
            "probe-test".into(),
        )
        .unwrap();
        let router = Arc::new(crate::provider::ProviderRouter::new(
            store.clone(),
            plugins.clone(),
            clients.clone(),
            Duration::from_secs(30),
            Duration::from_secs(30),
        ));
        let antigravity = crate::antigravity::AntigravityService::new(
            store.clone(),
            router.clone(),
            clients.clone(),
        );
        let service = ControlService::new(
            store,
            router.clone(),
            crate::plugin::PluginRuntime::managed().unwrap(),
            plugins,
            clients.clone(),
            crate::devin::gateway::DevinListening::default(),
            antigravity,
        )
        .unwrap();
        (service, router, clients)
    }

    async fn probe_store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Direct,
                ..Default::default()
            })
            .await
            .unwrap();
        (directory, store)
    }

    #[test]
    fn probe_thinking_configured_uses_token_boundaries_and_ignores_disabled_effort() {
        use crate::model::ModelFamily;
        let openai = ModelType::OpenAi;
        assert!(!probe_thinking_configured(
            openai,
            ModelFamily::Default,
            "pro1",
            None,
            None,
            None,
        ));
        assert!(!probe_thinking_configured(
            openai,
            ModelFamily::Default,
            "coder1",
            None,
            None,
            None,
        ));
        assert!(!probe_thinking_configured(
            openai,
            ModelFamily::DeepSeek,
            "deepseek-chat",
            None,
            None,
            None,
        ));
        assert!(!probe_thinking_configured(
            openai,
            ModelFamily::Claude,
            "claude-sonnet-4",
            None,
            None,
            None,
        ));
        for id in [
            "deepseek-reasoner",
            "deepseek-r1-0528",
            "deepseek-v3.1-flash",
            "o1",
            "o3-mini",
            "openai/o4-mini",
            "foo:thinking",
        ] {
            assert!(
                probe_thinking_configured(openai, ModelFamily::Default, id, None, None, None),
                "{id} 应被视为推理模型"
            );
        }
        for effort in [
            None,
            Some(""),
            Some(" none "),
            Some("OFF"),
            Some("disabled"),
        ] {
            assert!(!probe_thinking_configured(
                openai,
                ModelFamily::Default,
                "plain-model",
                effort,
                None,
                None,
            ));
        }
        assert!(probe_thinking_configured(
            openai,
            ModelFamily::Default,
            "plain-model",
            Some(" high "),
            None,
            None,
        ));
    }

    #[tokio::test]
    async fn capability_probe_all_checks_pass_on_explicit_anthropic_model() {
        use axum::{response::IntoResponse, routing::post, Router};
        let (_dir, store) = probe_store().await;
        let captured = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let capture = captured.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move |axum::extract::Json(body): axum::extract::Json<serde_json::Value>| {
                let capture = capture.clone();
                async move {
                    capture.lock().unwrap().push(body.clone());
                    let has_tools = body
                        .get("tools")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|tools| !tools.is_empty());
                    let messages = body
                        .get("messages")
                        .and_then(serde_json::Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let is_cache_second = !has_tools && messages.len() >= 3;
                    let is_cache_first = !has_tools
                        && body.get("thinking").is_none()
                        && messages.len() == 1;
                    let sse = if has_tools {
                        concat!(
                            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10}}}\n\n",
                            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"get_weather\",\"input\":{}}}\n\n",
                            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"city\\\":\\\"Beijing\\\",\\\"unit\\\":\\\"celsius\\\"}\"}}\n\n",
                            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t2\",\"name\":\"get_time\",\"input\":{}}}\n\n",
                            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"location\\\":{\\\"city\\\":\\\"Beijing\\\",\\\"utc_offset\\\":8}}\"}}\n\n",
                            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":12}}\n\n",
                            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                        )
                    } else if is_cache_first {
                        concat!(
                            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1000,\"cache_creation_input_tokens\":1500}}}\n\n",
                            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"OK\"}}\n\n",
                            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                        )
                    } else if is_cache_second {
                        concat!(
                            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":20,\"cache_read_input_tokens\":1500}}}\n\n",
                            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"DONE\"}}\n\n",
                            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                        )
                    } else {
                        concat!(
                            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":20}}}\n\n",
                            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"17*23=391\"}}\n\n",
                            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"391\"}}\n\n",
                            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":10}}\n\n",
                            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                        )
                    };
                    ([(reqwest::header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base_url = format!("http://{address}");
        let model = store
            .create_model(&ModelConfigInput {
                sort_order: 0,
                display_name: "Probe Claude".into(),
                group_name: None,
                model_type: ModelType::Anthropic,
                model_family: Default::default(),
                base_url,
                use_full_url: false,
                api_key: "sk-test".into(),
                tooltip_data: "probe".into(),
                model_id: "claude-sonnet-4-20250514".into(),
                reasoning_effort: None,
                openai_endpoint: String::new(),
                openai_extra_params_enabled: false,
                openai_extra_params: serde_json::json!({}),
                custom_headers_enabled: false,
                custom_headers: serde_json::json!({}),
                anthropic_extra_params_enabled: false,
                anthropic_extra_params: serde_json::json!({}),
                context_window_tokens: Some(200_000),
                max_completion_tokens: None,
                anthropic_max_tokens: Some(16_384),
                anthropic_thinking_effort: Some("high".into()),
                thinking_budget_tokens: None,
            })
            .await
            .unwrap();
        let (service, _router, _clients) = build_probe_service(store);
        let result = service
            .probe_model(&model.model_hash, "probe-all-pass")
            .await
            .expect("probe should succeed");
        assert_eq!(result.provider_type, ProviderType::Anthropic);
        assert_eq!(result.effective_max_output_tokens, Some(16_384));
        assert!(!result.max_output_fallback);
        let statuses: Vec<(&str, &str)> = result
            .checks
            .iter()
            .map(|check| (check.id.as_str(), check.status.as_str()))
            .collect();
        assert_eq!(
            statuses,
            vec![
                ("output_limit", "pass"),
                ("thinking", "pass"),
                ("tools", "pass"),
                ("cache", "pass"),
            ]
        );
    }

    #[tokio::test]
    async fn capability_probe_warns_on_fallback_and_skips_thinking() {
        use axum::{response::IntoResponse, routing::post, Router};
        let (_dir, store) = probe_store().await;
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |axum::extract::Json(body): axum::extract::Json<serde_json::Value>| async move {
                let has_tools = body
                    .get("tools")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|tools| !tools.is_empty());
                if has_tools {
                    let sse = concat!(
                        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"t1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\\\"Beijing\\\",\\\"unit\\\":\\\"celsius\\\"}\"}},{\"index\":1,\"id\":\"t2\",\"type\":\"function\",\"function\":{\"name\":\"get_time\",\"arguments\":\"{\\\"location\\\":{\\\"city\\\":\\\"Beijing\\\",\\\"utc_offset\\\":8}}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n",
                    );
                    return ([(reqwest::header::CONTENT_TYPE, "text/event-stream")], sse).into_response();
                }
                let sse = concat!(
                    "data: {\"id\":\"c2\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"OK\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}\n\n",
                    "data: [DONE]\n\n",
                );
                ([(reqwest::header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let model = store
            .create_model(&ModelConfigInput {
                sort_order: 0,
                display_name: "Probe OpenAI".into(),
                group_name: None,
                model_type: ModelType::OpenAi,
                model_family: Default::default(),
                base_url: format!("http://{address}/v1/chat/completions"),
                use_full_url: true,
                api_key: "sk-test".into(),
                tooltip_data: "probe".into(),
                model_id: "plain-chat-model".into(),
                reasoning_effort: None,
                openai_endpoint: crate::model::OPENAI_CHAT_ENDPOINT.into(),
                openai_extra_params_enabled: false,
                openai_extra_params: serde_json::json!({}),
                custom_headers_enabled: false,
                custom_headers: serde_json::json!({}),
                anthropic_extra_params_enabled: false,
                anthropic_extra_params: serde_json::json!({}),
                context_window_tokens: Some(128_000),
                max_completion_tokens: Some(4_096),
                anthropic_max_tokens: None,
                anthropic_thinking_effort: None,
                thinking_budget_tokens: None,
            })
            .await
            .unwrap();
        let (service, _router, _clients) = build_probe_service(store);
        let result = service
            .probe_model(&model.model_hash, "probe-warn")
            .await
            .expect("probe should succeed");
        let thinking = result.checks.iter().find(|c| c.id == "thinking").unwrap();
        assert_eq!(thinking.status, "skipped");
        let cache = result.checks.iter().find(|c| c.id == "cache").unwrap();
        assert_eq!(cache.status, "warn");
    }

    #[tokio::test]
    async fn capability_probe_warns_when_anthropic_max_output_falls_back() {
        let (_dir, store) = probe_store().await;
        let model = store
            .create_model(&ModelConfigInput {
                sort_order: 0,
                display_name: "Probe Unknown Claude".into(),
                group_name: None,
                model_type: ModelType::Anthropic,
                model_family: Default::default(),
                base_url: "http://127.0.0.1:9".into(),
                use_full_url: false,
                api_key: "sk-test".into(),
                tooltip_data: "probe".into(),
                model_id: "unknown-claude-alias".into(),
                reasoning_effort: None,
                openai_endpoint: String::new(),
                openai_extra_params_enabled: false,
                openai_extra_params: serde_json::json!({}),
                custom_headers_enabled: false,
                custom_headers: serde_json::json!({}),
                anthropic_extra_params_enabled: false,
                anthropic_extra_params: serde_json::json!({}),
                context_window_tokens: Some(200_000),
                max_completion_tokens: None,
                anthropic_max_tokens: None,
                anthropic_thinking_effort: Some("high".into()),
                thinking_budget_tokens: None,
            })
            .await
            .unwrap();
        let (service, _router, _clients) = build_probe_service(store);
        let target = service
            .resolve_probe_target(&model.model_hash)
            .await
            .expect("probe target should resolve");
        assert!(target.max_output_fallback);
        assert_eq!(target.effective_max_output, Some(16_384));
        let check = service.probe_output_limit(&target).unwrap();
        assert_eq!(check.id, "output_limit");
        assert_eq!(check.status, "warn");
    }

    #[tokio::test]
    async fn capability_probe_can_be_cancelled_immediately() {
        use axum::{routing::post, Router};
        let (_dir, store) = probe_store().await;
        let started = Arc::new(tokio::sync::Notify::new());
        let notify = started.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(
                move |axum::extract::Json(_body): axum::extract::Json<serde_json::Value>| {
                    let notify = notify.clone();
                    async move {
                        notify.notify_one();
                        futures_util::future::pending::<&'static str>().await
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let model = store
            .create_model(&ModelConfigInput {
                sort_order: 0,
                display_name: "Probe Hang".into(),
                group_name: None,
                model_type: ModelType::OpenAi,
                model_family: Default::default(),
                base_url: format!("http://{address}/v1/chat/completions"),
                use_full_url: true,
                api_key: "sk-test".into(),
                tooltip_data: "probe".into(),
                model_id: "hang-model".into(),
                reasoning_effort: None,
                openai_endpoint: crate::model::OPENAI_CHAT_ENDPOINT.into(),
                openai_extra_params_enabled: false,
                openai_extra_params: serde_json::json!({}),
                custom_headers_enabled: false,
                custom_headers: serde_json::json!({}),
                anthropic_extra_params_enabled: false,
                anthropic_extra_params: serde_json::json!({}),
                context_window_tokens: Some(128_000),
                max_completion_tokens: Some(4_096),
                anthropic_max_tokens: None,
                anthropic_thinking_effort: None,
                thinking_budget_tokens: None,
            })
            .await
            .unwrap();
        let (service, _router, _clients) = build_probe_service(store);
        let service_clone = service.clone();
        let model_hash = model.model_hash.clone();
        let handle =
            tokio::spawn(
                async move { service_clone.probe_model(&model_hash, "probe-cancel").await },
            );
        started.notified().await;
        service.cancel_model_test("probe-cancel");
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("cancellation must resolve promptly")
            .unwrap();
        assert!(matches!(outcome, Err(Error::Cancelled)), "got {outcome:?}");
        assert!(service.model_tests.lock().unwrap().is_empty());
    }
}
