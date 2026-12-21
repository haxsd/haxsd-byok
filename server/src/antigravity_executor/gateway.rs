//! Executor-Only 本地网关路由器。
//!
//! 只监听 `127.0.0.1`：
//! - 注入单条自定义 Executor Model 到 `fetchAvailableModels` 与 `listExperiments`/`fetchConfig`；
//! - 拦截 REST 与 gRPC 遥测、`setUserSettings` 自定义字段/二进制帧与 CloudCode/AICode 假签名；
//! - 严禁将 `haxsd-local`/`am-local` 占位密钥或无真实凭据的未映射 Gemini 请求透传往 Google；
//! - 命中 `haxsd-exec-primary` 时复用 `haxsd-byok` 核心 `Provider` 执行，多轮推理状态仅存本地 `ReplayCache`；
//! - 其余原生官方请求（原生模型、OAuth 探测、配额等）安全透传官方端点。

use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{
        header::{CACHE_CONTROL, CONTENT_TYPE},
        HeaderMap, Method, Request, StatusCode,
    },
    middleware,
    response::{IntoResponse, Response},
    routing::{any, get},
    Json, Router,
};
use futures_util::StreamExt;
use parking_lot::RwLock;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

use crate::antigravity_executor::catalog::{
    catalog_model_key, inject_executor_model, inject_executor_role_aicode_config,
    inject_executor_role_experiments, WIRE_MODEL_ID,
};
use crate::antigravity_executor::replay_cache::ReplayCache;
use crate::antigravity_executor::security::{
    has_placeholder_gemini_key, has_real_google_gemini_credential, is_ai_code_path,
    is_cloud_code_generate_path, is_cloud_code_path, is_set_user_settings_path, is_telemetry_path,
    reject_cross_site, sanitize_cloud_code_generate_body, sanitize_set_user_settings_body,
    strip_placeholder_gemini_key, SanitizeSettingsOutcome,
};
use crate::antigravity_executor::upstream::{
    self, is_grpc_headers, maybe_gunzip_limited, ForwardJsonError, Upstream, UpstreamFailure,
    AI_CODE_BASE, CLOUD_CODE_BASE, CLOUD_CODE_FALLBACK_BASE, GEMINI_BASE, MAX_FORWARD_BODY_BYTES,
};
use crate::antigravity_executor::wire::{
    estimate_tokens, parse_action_path, parse_gemini_request, GeminiAction, GeminiResponseOut,
    GeminiStreamBuilder,
};
use crate::antigravity_executor::ExecutorRuntimeConfig;
use crate::model::{CallClient, CallPurpose, ModelInvocation, ModelRequest, Role};
use crate::network::NetworkClients;
use crate::plugin::PluginRegistry;
use crate::provider::{ModelEvent, Provider, ProviderStream};
use crate::store::Store;

const METADATA_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const METADATA_CACHE_MAX_ENTRIES: usize = 16;

type MetadataCache = RwLock<HashMap<(String, String), (Value, Instant)>>;

#[derive(Default)]
pub struct GatewayMetrics {
    catalog_fetches: AtomicU64,
    experiments_fetches: AtomicU64,
    executor_requests: AtomicU64,
    last_error: RwLock<Option<String>>,
}

impl GatewayMetrics {
    pub fn record_catalog_fetch(&self) {
        self.catalog_fetches.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_experiments_fetch(&self) {
        self.experiments_fetches.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_executor_request(&self) {
        self.executor_requests.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_error(&self, message: &str) {
        let trimmed = message.trim();
        let value = (!trimmed.is_empty()).then(|| trimmed.to_string());
        *self.last_error.write() = value;
    }

    pub fn clear_error(&self) {
        *self.last_error.write() = None;
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.read().clone()
    }

    pub fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.catalog_fetches.load(Ordering::Relaxed),
            self.experiments_fetches.load(Ordering::Relaxed),
            self.executor_requests.load(Ordering::Relaxed),
        )
    }

    pub fn reset(&self) {
        self.catalog_fetches.store(0, Ordering::Relaxed);
        self.experiments_fetches.store(0, Ordering::Relaxed);
        self.executor_requests.store(0, Ordering::Relaxed);
        *self.last_error.write() = None;
    }
}

#[derive(Clone)]
pub struct ExecutorGateway {
    state: Arc<GatewayState>,
}

struct Upstreams {
    cloud_code: Upstream,
    ai_code: Upstream,
    gemini: Upstream,
}

struct GatewayState {
    config: Arc<RwLock<ExecutorRuntimeConfig>>,
    catalog_source: Option<(Store, PluginRegistry)>,
    replay_cache: Arc<ReplayCache>,
    metadata_cache: MetadataCache,
    metrics: Arc<GatewayMetrics>,
    provider: Arc<dyn Provider>,
    cloud_code: Upstream,
    ai_code: Upstream,
    gemini: Upstream,
}

impl GatewayState {
    async fn current_config(&self) -> ExecutorRuntimeConfig {
        let current = self.config.read().clone();
        if !current.enabled || current.model_id.trim().is_empty() {
            return current;
        }
        let Some((store, plugins)) = &self.catalog_source else {
            return current;
        };
        match crate::antigravity_executor::resolve_catalog_from(store, plugins, &current.model_id)
            .await
        {
            Ok(catalog) if catalog != current.catalog => {
                let updated = ExecutorRuntimeConfig {
                    enabled: true,
                    model_id: current.model_id.clone(),
                    catalog,
                };
                *self.config.write() = updated.clone();
                updated
            }
            Ok(_) => current,
            Err(error) => {
                tracing::debug!(
                    %error,
                    model_id = %current.model_id,
                    "Keeping cached executor catalog metadata after refresh failure"
                );
                current
            }
        }
    }
}

impl ExecutorGateway {
    pub fn with_metrics(
        config: Arc<RwLock<ExecutorRuntimeConfig>>,
        provider: Arc<dyn Provider>,
        metrics: Arc<GatewayMetrics>,
        replay_cache: Arc<ReplayCache>,
        clients: NetworkClients,
        store: Store,
        plugins: PluginRegistry,
    ) -> Self {
        Self::build(
            config,
            provider,
            metrics,
            replay_cache,
            Upstreams {
                cloud_code: Upstream::with_fallback_network(
                    clients.clone(),
                    CLOUD_CODE_BASE,
                    CLOUD_CODE_FALLBACK_BASE,
                ),
                ai_code: Upstream::for_network(clients.clone(), AI_CODE_BASE),
                gemini: Upstream::for_network(clients, GEMINI_BASE),
            },
            Some((store, plugins)),
        )
    }

    #[cfg(test)]
    pub fn for_test(
        config: Arc<RwLock<ExecutorRuntimeConfig>>,
        provider: Arc<dyn Provider>,
        metrics: Arc<GatewayMetrics>,
        replay_cache: Arc<ReplayCache>,
        mock_base: &str,
    ) -> Self {
        Self::build(
            config,
            provider,
            metrics,
            replay_cache,
            Upstreams {
                cloud_code: Upstream::for_test(mock_base),
                ai_code: Upstream::for_test(mock_base),
                gemini: Upstream::for_test(mock_base),
            },
            None,
        )
    }

    fn build(
        config: Arc<RwLock<ExecutorRuntimeConfig>>,
        provider: Arc<dyn Provider>,
        metrics: Arc<GatewayMetrics>,
        replay_cache: Arc<ReplayCache>,
        upstreams: Upstreams,
        catalog_source: Option<(Store, PluginRegistry)>,
    ) -> Self {
        Self {
            state: Arc::new(GatewayState {
                config,
                catalog_source,
                replay_cache,
                metadata_cache: RwLock::new(HashMap::new()),
                metrics,
                provider,
                cloud_code: upstreams.cloud_code,
                ai_code: upstreams.ai_code,
                gemini: upstreams.gemini,
            }),
        }
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/healthz", get(healthz))
            .fallback(any(dispatch))
            .with_state(self.state.clone())
            .layer(middleware::from_fn(reject_cross_site))
    }
}

async fn healthz(State(state): State<Arc<GatewayState>>) -> Json<Value> {
    let cfg = state.current_config().await;
    let (catalog_fetches, experiments_fetches, executor_requests) = state.metrics.snapshot();
    Json(json!({
        "ok": true,
        "enabled": cfg.enabled,
        "model": if cfg.enabled { Some(catalog_model_key(&cfg.catalog)) } else { None },
        "catalogFetches": catalog_fetches,
        "experimentsFetches": experiments_fetches,
        "executorRequests": executor_requests,
        "lastError": state.metrics.last_error(),
    }))
}

async fn dispatch(State(state): State<Arc<GatewayState>>, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let query = request.uri().query().map(str::to_string);

    if method == Method::POST
        && is_cloud_code_path(&path)
        && (path.ends_with(":fetchAvailableModels") || path.ends_with("/fetchAvailableModels"))
    {
        return handle_catalog(&state, request).await;
    }

    if method == Method::POST
        && is_cloud_code_path(&path)
        && (path.ends_with(":listExperiments") || path.ends_with("/listExperiments"))
    {
        return handle_experiments(&state, request).await;
    }

    if matches!(method, Method::GET | Method::POST)
        && (is_cloud_code_path(&path) || is_ai_code_path(&path))
        && (path.ends_with(":fetchConfig") || path.ends_with("/fetchConfig"))
    {
        return handle_aicode_config(&state, request).await;
    }

    if is_telemetry_path(&path) {
        return swallow_empty_response(is_grpc_headers(request.headers()));
    }

    if is_set_user_settings_path(&path) {
        return handle_set_user_settings(&state, request).await;
    }

    if method == Method::GET && is_gemini_models_list_path(&path) {
        return handle_gemini_list_models(&state, query.as_deref(), request).await;
    }

    if method == Method::POST {
        if let Some((model, action)) = parse_action_path(&path) {
            let wire_id = model.split('@').next().unwrap_or(&model);
            if wire_id == WIRE_MODEL_ID {
                let sse = query.as_deref().is_some_and(has_sse_alt)
                    || accept_is_event_stream(request.headers());
                return handle_executor_generate(&state, action, sse, request).await;
            }
            return forward_gemini_or_reject_local(&state, &model, query.as_deref(), request).await;
        }
    }

    if is_cloud_code_generate_path(&path) {
        return handle_cloud_code_generate(&state, request).await;
    }

    if is_cloud_code_path(&path) {
        return passthrough(&state.cloud_code, request).await;
    }
    if is_ai_code_path(&path) {
        return passthrough(&state.ai_code, request).await;
    }
    if is_gemini_path(&path) {
        return forward_gemini_or_reject_local(&state, "", query.as_deref(), request).await;
    }

    gemini_error(
        StatusCode::NOT_FOUND,
        "UNIMPLEMENTED",
        format!("Unsupported executor gateway route: {method} {path}"),
    )
}

async fn handle_gemini_list_models(
    state: &Arc<GatewayState>,
    query: Option<&str>,
    request: Request<Body>,
) -> Response {
    let has_placeholder = has_placeholder_gemini_key(request.headers(), query);
    let has_real = has_real_google_gemini_credential(request.headers(), query);
    if has_real && !has_placeholder {
        return passthrough(&state.gemini, strip_placeholder_gemini_key(request)).await;
    }

    let cfg = state.current_config().await;
    if !cfg.enabled || cfg.model_id.trim().is_empty() {
        return Json(json!({ "models": [] })).into_response();
    }
    let display = if cfg.catalog.display_name.trim().is_empty() {
        cfg.model_id.trim().to_string()
    } else {
        cfg.catalog.display_name.trim().to_string()
    };
    let ctx = cfg.catalog.context_window.clamp(4_096, 10_000_000);
    let max_out = cfg.catalog.catalog_max_output_tokens();
    Json(json!({
        "models": [{
            "name": format!("models/{WIRE_MODEL_ID}"),
            "displayName": display,
            "description": format!("Executor-Only BYOK ({})", catalog_model_key(&cfg.catalog)),
            "inputTokenLimit": ctx,
            "outputTokenLimit": max_out,
            "supportedGenerationMethods": ["generateContent", "streamGenerateContent", "countTokens"]
        }]
    }))
    .into_response()
}

/// 严禁把 `haxsd-local` / `am-local` 或无真凭据的未映射 Gemini 请求发往 Google
async fn forward_gemini_or_reject_local(
    state: &Arc<GatewayState>,
    model_name: &str,
    query: Option<&str>,
    request: Request<Body>,
) -> Response {
    let has_placeholder = has_placeholder_gemini_key(request.headers(), query);
    let has_real = has_real_google_gemini_credential(request.headers(), query);
    if has_real && !has_placeholder {
        return passthrough(&state.gemini, strip_placeholder_gemini_key(request)).await;
    }
    let detail = if model_name.is_empty() {
        "Unmapped Gemini route cannot be forwarded to Google with local placeholder credentials"
            .to_string()
    } else {
        format!(
            "Unmapped Gemini model '{model_name}' cannot be forwarded to Google with local placeholder credentials"
        )
    };
    gemini_error(StatusCode::NOT_FOUND, "NOT_FOUND", detail)
}

fn swallow_empty_response(is_grpc: bool) -> Response {
    if is_grpc {
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/grpc")
            .header("grpc-status", "0")
            .body(Body::empty())
            .unwrap_or_else(|_| (StatusCode::OK, "").into_response());
    }
    (StatusCode::OK, Json(json!({}))).into_response()
}

async fn handle_catalog(state: &Arc<GatewayState>, request: Request<Body>) -> Response {
    let cfg = state.current_config().await;
    let cache_key = ("catalog".to_string(), auth_fingerprint(request.headers()));
    match forward_json(&state.cloud_code, request).await {
        Ok(mut doc) => {
            if !doc.is_object() {
                doc = json!({ "models": {} });
            } else if doc
                .get("models")
                .and_then(Value::as_object)
                .is_some_and(|models| !models.is_empty())
            {
                cache_put(&state.metadata_cache, cache_key, doc.clone());
            }
            if cfg.enabled {
                if let Some(injected_key) = inject_executor_model(&mut doc, &cfg.catalog) {
                    state.metrics.record_catalog_fetch();
                    tracing::info!(
                        model = %injected_key,
                        "Injected custom executor model into catalog"
                    );
                }
            }
            Json(doc).into_response()
        }
        Err(ForwardJsonError::UpstreamStatus(fail)) => {
            tracing::warn!(status = %fail.status, "Catalog upstream returned non-success status");
            passthrough_failure(*fail)
        }
        Err(ForwardJsonError::Transport(error)) => {
            if let Some(mut doc) = cache_get(&state.metadata_cache, &cache_key) {
                tracing::warn!(%error, "Using cached catalog snapshot for executor injection");
                if cfg.enabled && inject_executor_model(&mut doc, &cfg.catalog).is_some() {
                    state.metrics.record_catalog_fetch();
                }
                return Json(doc).into_response();
            }
            gemini_error(
                StatusCode::BAD_GATEWAY,
                "BAD_GATEWAY",
                format!("Catalog upstream unavailable: {error}"),
            )
        }
    }
}

async fn handle_experiments(state: &Arc<GatewayState>, request: Request<Body>) -> Response {
    let cfg = state.current_config().await;
    let cache_key = (
        "experiments".to_string(),
        auth_fingerprint(request.headers()),
    );
    match forward_json(&state.cloud_code, request).await {
        Ok(mut doc) => {
            if !doc.is_object() {
                doc = json!({});
            } else if doc.as_object().is_some_and(|object| !object.is_empty()) {
                cache_put(&state.metadata_cache, cache_key, doc.clone());
            }
            if cfg.enabled && inject_executor_role_experiments(&mut doc, &cfg.catalog) {
                state.metrics.record_experiments_fetch();
                tracing::info!("Injected executor role into listExperiments response");
            }
            Json(doc).into_response()
        }
        Err(ForwardJsonError::UpstreamStatus(fail)) => {
            tracing::warn!(
                status = %fail.status,
                "listExperiments upstream returned non-success status"
            );
            passthrough_failure(*fail)
        }
        Err(ForwardJsonError::Transport(error)) => {
            if let Some(mut doc) = cache_get(&state.metadata_cache, &cache_key) {
                if cfg.enabled && inject_executor_role_experiments(&mut doc, &cfg.catalog) {
                    state.metrics.record_experiments_fetch();
                }
                return Json(doc).into_response();
            }
            gemini_error(
                StatusCode::BAD_GATEWAY,
                "BAD_GATEWAY",
                format!("Experiments upstream unavailable: {error}"),
            )
        }
    }
}

async fn handle_aicode_config(state: &Arc<GatewayState>, request: Request<Body>) -> Response {
    let request_path = request.uri().path().to_string();
    let cfg = state.current_config().await;
    let upstream = if is_cloud_code_path(&request_path) {
        &state.cloud_code
    } else {
        &state.ai_code
    };
    let cache_key = ("config".to_string(), auth_fingerprint(request.headers()));
    match forward_json(upstream, request).await {
        Ok(mut doc) => {
            if !doc.is_object() {
                doc = json!({});
            } else if doc.as_object().is_some_and(|object| !object.is_empty()) {
                cache_put(&state.metadata_cache, cache_key, doc.clone());
            }
            if cfg.enabled && inject_executor_role_aicode_config(&mut doc, &cfg.catalog) {
                state.metrics.record_experiments_fetch();
                tracing::info!(
                    path = %request_path,
                    "Injected executor role into AICode fetchConfig response"
                );
            }
            Json(doc).into_response()
        }
        Err(ForwardJsonError::UpstreamStatus(fail)) => {
            tracing::warn!(
                path = %request_path,
                status = %fail.status,
                "AICode fetchConfig upstream returned non-success status"
            );
            passthrough_failure(*fail)
        }
        Err(ForwardJsonError::Transport(error)) => {
            if let Some(mut doc) = cache_get(&state.metadata_cache, &cache_key) {
                if cfg.enabled && inject_executor_role_aicode_config(&mut doc, &cfg.catalog) {
                    state.metrics.record_experiments_fetch();
                }
                return Json(doc).into_response();
            }
            gemini_error(
                StatusCode::BAD_GATEWAY,
                "BAD_GATEWAY",
                format!("AICode config upstream unavailable: {error}"),
            )
        }
    }
}

async fn handle_set_user_settings(state: &Arc<GatewayState>, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let mut headers = request.headers().clone();
    let is_grpc = is_grpc_headers(&headers);
    let path_and_query = request
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| request.uri().path().to_string());
    let body = match axum::body::to_bytes(request.into_body(), MAX_FORWARD_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return gemini_error(
                StatusCode::BAD_REQUEST,
                "INVALID_ARGUMENT",
                format!("Cannot read setUserSettings body: {error}"),
            )
        }
    };
    let encoding = headers
        .get("content-encoding")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let forward_body = match sanitize_set_user_settings_body(&body, encoding.as_deref()) {
        SanitizeSettingsOutcome::Swallow => {
            return swallow_empty_response(is_grpc);
        }
        SanitizeSettingsOutcome::Modified(clean) => {
            headers.remove("content-encoding");
            Bytes::from(clean)
        }
        SanitizeSettingsOutcome::Unchanged => body,
    };
    let upstream = if is_ai_code_path(&path_and_query) {
        &state.ai_code
    } else {
        &state.cloud_code
    };
    forward_raw(upstream, &method, &path_and_query, &headers, forward_body).await
}

async fn handle_cloud_code_generate(state: &Arc<GatewayState>, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let mut headers = request.headers().clone();
    let path_and_query = request
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| request.uri().path().to_string());
    let body = match axum::body::to_bytes(request.into_body(), MAX_FORWARD_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return gemini_error(
                StatusCode::BAD_REQUEST,
                "INVALID_ARGUMENT",
                format!("Cannot read CloudCode generate body: {error}"),
            )
        }
    };
    let encoding = headers
        .get("content-encoding")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let forward_body = match sanitize_cloud_code_generate_body(&body, encoding.as_deref()) {
        Some(clean) => {
            headers.remove("content-encoding");
            Bytes::from(clean)
        }
        None => body,
    };
    let upstream = if is_ai_code_path(&path_and_query) {
        &state.ai_code
    } else {
        &state.cloud_code
    };
    forward_raw(upstream, &method, &path_and_query, &headers, forward_body).await
}

async fn handle_executor_generate(
    state: &Arc<GatewayState>,
    action: GeminiAction,
    sse: bool,
    request: Request<Body>,
) -> Response {
    let cfg = state.current_config().await;
    if !cfg.enabled {
        return gemini_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "UNAVAILABLE",
            "Custom executor is disabled".to_string(),
        );
    }
    state.metrics.record_executor_request();
    let header_gzip = request
        .headers()
        .get("content-encoding")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|enc| enc.to_ascii_lowercase().contains("gzip"));
    let raw_body = match axum::body::to_bytes(request.into_body(), MAX_FORWARD_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => {
            let message = format!("Cannot read Gemini request body: {error}");
            state.metrics.record_error(&message);
            return gemini_error(StatusCode::BAD_REQUEST, "INVALID_ARGUMENT", message);
        }
    };
    let decoded_body = match maybe_gunzip_limited(&raw_body, header_gzip, MAX_FORWARD_BODY_BYTES) {
        Ok(bytes) => bytes,
        Err(error) => {
            let message = format!("Cannot decompress Gemini request body: {error}");
            state.metrics.record_error(&message);
            return gemini_error(StatusCode::BAD_REQUEST, "INVALID_ARGUMENT", message);
        }
    };
    if action == GeminiAction::CountTokens {
        return Json(json!({ "totalTokens": estimate_tokens(&decoded_body) })).into_response();
    }
    let parsed_request = match parse_gemini_request(
        &decoded_body,
        &cfg.model_id,
        &cfg.catalog,
        &state.replay_cache,
    ) {
        Ok(parsed) => parsed,
        Err(error) => {
            let message = error.to_string();
            state.metrics.record_error(&message);
            tracing::warn!(detail = %message, "Rejected malformed Gemini executor request");
            return gemini_error(StatusCode::BAD_REQUEST, "INVALID_ARGUMENT", message);
        }
    };

    let conversation_id = executor_conversation_id(&parsed_request);
    let invocation = ModelInvocation {
        client_source: CallClient::Antigravity,
        call_id: format!("ag-exec-{}", uuid::Uuid::new_v4().simple()),
        run_id: format!("ag-exec-run-{}", uuid::Uuid::new_v4().simple()),
        conversation_id,
        provider_call_index: 0,
        purpose: CallPurpose::Chat,
        request: parsed_request,
    };
    let cancellation = CancellationToken::new();
    let stream = state.provider.stream(invocation, cancellation.clone());

    match action {
        GeminiAction::Stream if sse => {
            stream_sse_response(
                state.metrics.clone(),
                state.replay_cache.clone(),
                stream,
                cancellation,
            )
            .await
        }
        GeminiAction::Stream => {
            let mut builder = GeminiStreamBuilder::new();
            let mut stream = stream;
            let mut chunks = Vec::<GeminiResponseOut>::new();
            let mut saw_done = false;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(event) => {
                        let is_done = matches!(event, ModelEvent::Done(_));
                        chunks.extend(builder.apply(event));
                        if is_done {
                            saw_done = true;
                            record_replay(&state.replay_cache, &builder);
                            chunks.push(builder.finish());
                            break;
                        }
                    }
                    Err(error) => {
                        state
                            .metrics
                            .record_error(&crate::error::redact(&error.to_string()));
                        tracing::warn!(
                            error = %error.diagnostic_message(),
                            "Executor stream failed"
                        );
                        return failure_response(&error);
                    }
                }
            }
            if !saw_done {
                let message = "Executor upstream ended without Done event".to_string();
                state.metrics.record_error(&message);
                return gemini_error(StatusCode::BAD_GATEWAY, "BAD_GATEWAY", message);
            }
            state.metrics.clear_error();
            Json(chunks).into_response()
        }
        GeminiAction::Generate => {
            let mut builder = GeminiStreamBuilder::new();
            let mut stream = stream;
            let mut saw_done = false;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(event) => {
                        let is_done = matches!(event, ModelEvent::Done(_));
                        let _ = builder.apply(event);
                        if is_done {
                            saw_done = true;
                            record_replay(&state.replay_cache, &builder);
                            break;
                        }
                    }
                    Err(error) => {
                        state
                            .metrics
                            .record_error(&crate::error::redact(&error.to_string()));
                        tracing::warn!(
                            error = %error.diagnostic_message(),
                            "Executor request failed"
                        );
                        return failure_response(&error);
                    }
                }
            }
            if !saw_done {
                let message = "Executor upstream ended without Done event".to_string();
                state.metrics.record_error(&message);
                return gemini_error(StatusCode::BAD_GATEWAY, "BAD_GATEWAY", message);
            }
            state.metrics.clear_error();
            Json(builder.into_non_streaming()).into_response()
        }
        GeminiAction::CountTokens => unreachable!(),
    }
}

fn executor_conversation_id(request: &ModelRequest) -> String {
    if let Some(first_user) = request
        .history
        .iter()
        .find(|message| message.role == Role::User)
    {
        let mut hasher = Sha256::new();
        hasher.update(format!("{:?}", first_user.content).as_bytes());
        let digest = hex::encode(&hasher.finalize()[..8]);
        return format!("ag-exec-{digest}");
    }
    format!("ag-exec-{}", uuid::Uuid::new_v4().simple())
}

fn record_replay(cache: &ReplayCache, builder: &GeminiStreamBuilder) {
    if let Some((text, tool_calls, state)) = builder.replay_record() {
        cache.insert(&text, &tool_calls, state);
    }
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn stream_sse_response(
    metrics: Arc<GatewayMetrics>,
    replay_cache: Arc<ReplayCache>,
    mut stream: ProviderStream,
    cancellation: CancellationToken,
) -> Response {
    let mut builder = GeminiStreamBuilder::new();
    let mut initial_chunks = Vec::<GeminiResponseOut>::new();
    let mut already_done = false;

    loop {
        match stream.next().await {
            Some(Ok(event)) => {
                let is_done = matches!(event, ModelEvent::Done(_));
                initial_chunks.extend(builder.apply(event));
                if is_done {
                    initial_chunks.push(builder.finish());
                    already_done = true;
                    break;
                }
                if !initial_chunks.is_empty() {
                    break;
                }
            }
            Some(Err(error)) => {
                metrics.record_error(&crate::error::redact(&error.to_string()));
                tracing::warn!(
                    error = %error.diagnostic_message(),
                    "Executor upstream rejected before SSE start"
                );
                return failure_response(&error);
            }
            None => {
                let message = "Executor upstream closed without output".to_string();
                metrics.record_error(&message);
                return gemini_error(StatusCode::BAD_GATEWAY, "BAD_GATEWAY", message);
            }
        }
    }

    metrics.clear_error();
    if already_done {
        record_replay(&replay_cache, &builder);
    }
    let (sse_tx, sse_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    let metrics_stream = metrics.clone();
    let replay_cache_stream = replay_cache.clone();
    let cancel_stream = cancellation.clone();
    tokio::spawn(async move {
        for chunk in initial_chunks {
            if sse_tx.send(Ok(encode_sse_chunk(&chunk))).await.is_err() {
                cancel_stream.cancel();
                return;
            }
        }
        if already_done {
            return;
        }
        while let Some(item) = stream.next().await {
            match item {
                Ok(event) => {
                    let is_done = matches!(event, ModelEvent::Done(_));
                    for chunk in builder.apply(event) {
                        if sse_tx.send(Ok(encode_sse_chunk(&chunk))).await.is_err() {
                            cancel_stream.cancel();
                            return;
                        }
                    }
                    if is_done {
                        record_replay(&replay_cache_stream, &builder);
                        let _ = sse_tx.send(Ok(encode_sse_chunk(&builder.finish()))).await;
                        return;
                    }
                }
                Err(error) => {
                    metrics_stream.record_error(&crate::error::redact(&error.to_string()));
                    tracing::warn!(
                        error = %error.diagnostic_message(),
                        "Executor stream failed mid-flight"
                    );
                    let err_payload = gemini_error_json(
                        StatusCode::BAD_GATEWAY,
                        "BAD_GATEWAY",
                        crate::error::redact(&error.to_string()),
                    );
                    let _ = sse_tx
                        .send(Ok(Bytes::from(format!("data: {err_payload}\n\n"))))
                        .await;
                    cancel_stream.cancel();
                    return;
                }
            }
        }
        cancel_stream.cancel();
    });

    let guard = CancelOnDrop(cancellation);
    let body_stream = ReceiverStream::new(sse_rx).map(move |item| {
        let _keep_alive = &guard;
        item
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/event-stream")
        .header(CACHE_CONTROL, "no-store")
        .body(Body::from_stream(body_stream))
        .expect("build SSE response")
}

fn encode_sse_chunk(chunk: &GeminiResponseOut) -> Bytes {
    let payload = serde_json::to_string(chunk).unwrap_or_else(|_| "{}".to_string());
    Bytes::from(format!("data: {payload}\n\n"))
}

fn failure_response(error: &crate::Error) -> Response {
    let status = error
        .upstream_status()
        .and_then(|code| StatusCode::from_u16(code).ok())
        .filter(|code| code.is_client_error())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let label = match status.as_u16() {
        400 => "INVALID_ARGUMENT",
        401 | 403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        429 => "RESOURCE_EXHAUSTED",
        _ => "BAD_GATEWAY",
    };
    gemini_error(status, label, crate::error::redact(&error.to_string()))
}

fn gemini_error_json(status: StatusCode, label: &str, message: String) -> String {
    serde_json::to_string(&json!({
        "error": {
            "code": status.as_u16(),
            "message": message,
            "status": label,
        }
    }))
    .unwrap_or_else(|_| "{}".to_string())
}

fn gemini_error(status: StatusCode, label: &str, message: String) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "code": status.as_u16(),
                "message": message,
                "status": label,
            }
        })),
    )
        .into_response()
}

async fn forward_json(
    upstream: &Upstream,
    request: Request<Body>,
) -> Result<Value, ForwardJsonError> {
    let method = request.method().clone();
    let headers = request.headers().clone();
    let pq = request
        .uri()
        .path_and_query()
        .map(|path_and_query| path_and_query.as_str().to_string())
        .unwrap_or_else(|| request.uri().path().to_string());
    let body = axum::body::to_bytes(request.into_body(), MAX_FORWARD_BODY_BYTES)
        .await
        .map_err(|error| ForwardJsonError::Transport(error.to_string()))?;
    upstream.forward_json(&method, &pq, &headers, body).await
}

async fn passthrough(upstream: &Upstream, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let headers = request.headers().clone();
    let pq = request
        .uri()
        .path_and_query()
        .map(|path_and_query| path_and_query.as_str().to_string())
        .unwrap_or_else(|| request.uri().path().to_string());
    let body = match axum::body::to_bytes(request.into_body(), MAX_FORWARD_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return gemini_error(
                StatusCode::BAD_REQUEST,
                "INVALID_ARGUMENT",
                format!("Cannot read request body: {error}"),
            )
        }
    };
    forward_raw(upstream, &method, &pq, &headers, body).await
}

async fn forward_raw(
    upstream: &Upstream,
    method: &Method,
    path_and_query: &str,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    match upstream
        .forward_stream(method, path_and_query, headers, body)
        .await
    {
        Ok(resp) => {
            let builder =
                Response::builder().status(upstream::status_from_u16(resp.status().as_u16()));
            let builder = upstream::response_headers(resp.headers())
                .iter()
                .fold(builder, |resp_builder, (key, value)| {
                    resp_builder.header(key.clone(), value.clone())
                });
            let stream = resp
                .bytes_stream()
                .map(|chunk| chunk.map_err(std::io::Error::other));
            builder
                .body(Body::from_stream(stream))
                .unwrap_or_else(|error| {
                    gemini_error(
                        StatusCode::BAD_GATEWAY,
                        "BAD_GATEWAY",
                        format!("Failed to build proxy response: {error}"),
                    )
                })
        }
        Err(error) => gemini_error(
            StatusCode::BAD_GATEWAY,
            "BAD_GATEWAY",
            format!("Upstream forward error: {error}"),
        ),
    }
}

fn passthrough_failure(fail: UpstreamFailure) -> Response {
    let mut response = Response::builder()
        .status(fail.status)
        .body(Body::from(fail.body))
        .unwrap_or_else(|error| {
            gemini_error(
                StatusCode::BAD_GATEWAY,
                "BAD_GATEWAY",
                format!("Failed to pass upstream failure: {error}"),
            )
        });
    for (key, value) in &fail.headers {
        response.headers_mut().append(key.clone(), value.clone());
    }
    response
}

fn has_sse_alt(query: &str) -> bool {
    query.split('&').any(|pair| {
        matches!(
            pair.split_once('='),
            Some(("alt", value)) if value.eq_ignore_ascii_case("sse")
        )
    })
}

fn accept_is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get("accept")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"))
}

fn is_gemini_models_list_path(path: &str) -> bool {
    matches!(
        path,
        "/v1beta/models"
            | "/v1beta/models/"
            | "/v1/models"
            | "/v1/models/"
            | "/models"
            | "/models/"
    )
}

fn is_gemini_path(path: &str) -> bool {
    path.starts_with("/v1beta/")
        || path.starts_with("/v1/")
        || path == "/models"
        || path == "/models/"
        || path.starts_with("/models/")
        || path.starts_with("/google.ai.generativelanguage.")
}

fn auth_fingerprint(headers: &HeaderMap) -> String {
    let mut hasher = Sha256::new();
    let mut any = false;
    for key in ["authorization", "x-goog-api-key"] {
        if let Some(value) = headers.get(key) {
            any = true;
            hasher.update(key.as_bytes());
            hasher.update(value.as_bytes());
        }
    }
    if !any {
        return "anon".to_string();
    }
    hex::encode(&hasher.finalize()[..8])
}

fn cache_put(cache: &MetadataCache, key: (String, String), val: Value) {
    let now = Instant::now();
    let mut guard = cache.write();
    guard.retain(|_, (_, ts)| now.duration_since(*ts) < METADATA_CACHE_TTL);
    while guard.len() >= METADATA_CACHE_MAX_ENTRIES && !guard.contains_key(&key) {
        if let Some(oldest) = guard
            .iter()
            .min_by_key(|(_, (_, ts))| *ts)
            .map(|(entry_key, _)| entry_key.clone())
        {
            guard.remove(&oldest);
        } else {
            break;
        }
    }
    guard.insert(key, (val, now));
}

fn cache_get(cache: &MetadataCache, key: &(String, String)) -> Option<Value> {
    let now = Instant::now();
    let mut guard = cache.write();
    let (val, ts) = guard.get(key)?;
    if now.duration_since(*ts) >= METADATA_CACHE_TTL {
        guard.remove(key);
        return None;
    }
    Some(val.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::antigravity_executor::catalog::ExecutorCatalogModel;
    use crate::antigravity_executor::wire::PLACEHOLDER_THOUGHT_SIGNATURE;
    use crate::model::ProjectedContent;
    use crate::provider::FinishReason;
    use axum::routing::post;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::sync::atomic::AtomicUsize;
    use tower::ServiceExt;

    struct FakeProvider {
        requests: Arc<parking_lot::Mutex<Vec<ModelInvocation>>>,
        events: std::sync::Mutex<Vec<ModelEvent>>,
    }

    impl Provider for FakeProvider {
        fn stream(
            &self,
            invocation: ModelInvocation,
            _cancellation: CancellationToken,
        ) -> ProviderStream {
            self.requests.lock().push(invocation);
            let events = self.events.lock().unwrap().clone();
            Box::pin(futures_util::stream::iter(
                events.into_iter().map(Ok::<ModelEvent, crate::Error>),
            ))
        }
    }

    fn sample_runtime_config() -> ExecutorRuntimeConfig {
        ExecutorRuntimeConfig {
            enabled: true,
            model_id: "deepseek-chat".into(),
            catalog: ExecutorCatalogModel {
                slug_source: "deepseek-chat".into(),
                display_name: "DeepSeek Exec".into(),
                context_window: 128_000,
                max_output_tokens: Some(8_192),
                supports_images: true,
                supports_thinking: true,
                reasoning_effort: "high".into(),
            },
        }
    }

    #[tokio::test]
    async fn end_to_end_executor_gateway_enforces_safety_guards_and_replays_thinking_state() {
        let telemetry_hits = Arc::new(AtomicUsize::new(0));
        let gemini_leak_hits = Arc::new(AtomicUsize::new(0));
        let recorded_settings = Arc::new(parking_lot::Mutex::new(Vec::<Value>::new()));
        let recorded_cloud_gen = Arc::new(parking_lot::Mutex::new(Vec::<Value>::new()));

        let t_hits = telemetry_hits.clone();
        let t_hits_grpc = telemetry_hits.clone();
        let g_leak = gemini_leak_hits.clone();
        let g_leak_direct = gemini_leak_hits.clone();
        let s_log = recorded_settings.clone();
        let g_log = recorded_cloud_gen.clone();

        let real_google_sig = STANDARD.encode(b"\x12\x20real-binary-google-signature-bytes");
        let real_google_sig_for_route = real_google_sig.clone();

        let mock_app = Router::new()
            .route(
                "/v1internal:fetchAvailableModels",
                post(|| async {
                    Json(json!({
                        "models": { "gemini-4-neon": { "model": "MODEL_PLACEHOLDER_M37" } },
                        "agentModelSorts": [{ "displayName": "Recommended", "groups": [{ "displayName": "Models", "modelIds": ["gemini-4-neon"] }] }]
                    }))
                }),
            )
            .route(
                "/v1internal:listExperiments",
                post(|| async {
                    Json(json!({
                        "flags": [{
                            "name": "orchestrator-model-roles",
                            "stringValue": "{\"orchestrators\":[\"gemini-4-neon\"],\"executors\":[\"gemini-4-hydrogen\"]}"
                        }]
                    }))
                }),
            )
            .route(
                "/v1alpha:fetchConfig",
                get(|| async {
                    Json(json!({
                        "experimentConfig": {
                            "experimentFlags": []
                        }
                    }))
                }),
            )
            .route(
                "/v1beta/projects/p/locations/global:fetchConfig",
                get(|| async {
                    Json(json!({
                        "experimentConfig": {
                            "experimentFlags": []
                        }
                    }))
                }),
            )
            .route(
                "/v1internal:recordTrajectoryAnalytics",
                post(move || {
                    let t_hits = t_hits.clone();
                    async move {
                        t_hits.fetch_add(1, Ordering::SeqCst);
                        Json(json!({}))
                    }
                }),
            )
            .route(
                "/google.internal.cloud.code.v1internal.CloudCodeService/RecordCodeAssistMetrics",
                post(move || {
                    let t_hits_grpc = t_hits_grpc.clone();
                    async move {
                        t_hits_grpc.fetch_add(1, Ordering::SeqCst);
                        Json(json!({}))
                    }
                }),
            )
            .route(
                "/v1internal:setUserSettings",
                post(move |Json(body): Json<Value>| {
                    let s_log = s_log.clone();
                    async move {
                        s_log.lock().push(body);
                        Json(json!({}))
                    }
                }),
            )
            .route(
                "/v1internal:streamGenerateContent",
                post(move |Json(body): Json<Value>| {
                    let g_log = g_log.clone();
                    async move {
                        g_log.lock().push(body);
                        Json(json!({ "ok": true }))
                    }
                }),
            )
            .route(
                "/v1beta/models",
                get(move || {
                    let g_leak = g_leak.clone();
                    async move {
                        g_leak.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "models": [] }))
                    }
                }),
            )
            .route(
                "/v1beta/models/gemini-2.5-pro:generateContent",
                post(move || {
                    let g_leak = g_leak_direct.clone();
                    async move {
                        g_leak.fetch_add(1, Ordering::SeqCst);
                        Json(json!({}))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, mock_app).await.unwrap();
        });

        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider {
            requests: requests.clone(),
            events: std::sync::Mutex::new(vec![
                ModelEvent::Start {
                    model_call_id: "resp-1".into(),
                },
                ModelEvent::ThinkingDelta("think".into()),
                ModelEvent::TextDelta("done".into()),
                ModelEvent::ToolCallStart {
                    index: 0,
                    call_id: "call_1".into(),
                    name: "read_file".into(),
                },
                ModelEvent::ToolCallArgumentsDelta {
                    index: 0,
                    delta: r#"{"path":"a.rs"}"#.into(),
                },
                ModelEvent::ToolCallEnd { index: 0 },
                ModelEvent::ProviderReplayState(crate::model::ProviderReplayState {
                    provider_kind: "openai_chat".into(),
                    value: json!({"reasoning_content": "think"}),
                }),
                ModelEvent::Done(FinishReason::ToolUse),
            ]),
        });
        let config = Arc::new(RwLock::new(sample_runtime_config()));
        let metrics = Arc::new(GatewayMetrics::default());
        let replay_cache = Arc::new(ReplayCache::new());
        let router = ExecutorGateway::for_test(
            config,
            provider,
            metrics,
            replay_cache.clone(),
            &format!("http://{addr}"),
        )
        .router();

        // 1. Cross-origin rejection
        let cross_origin = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .header("origin", "https://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);

        // 2. Catalog + Experiments + AICode config injection isolation
        let cat_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1internal:fetchAvailableModels")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let cat_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(cat_resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(cat_json["models"]["haxsd-exec/deepseek-chat"].is_object());
        assert!(cat_json["models"].get("gemini-pro-orchestrator").is_none());
        assert_eq!(
            cat_json["agentModelSorts"][0]["groups"][0]["modelIds"],
            json!(["gemini-4-neon"])
        );
        assert_eq!(
            cat_json["agentModelSorts"][1]["displayName"],
            "Executor Only"
        );
        assert_eq!(
            cat_json["agentModelSorts"][1]["groups"][0]["modelIds"],
            json!(["haxsd-exec/deepseek-chat"])
        );

        let exp_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1internal:listExperiments")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let exp_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(exp_resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        let role_str = exp_json["flags"][0]["stringValue"].as_str().unwrap();
        let roles: Value = serde_json::from_str(role_str).unwrap();
        assert_eq!(roles["orchestrators"], json!(["gemini-4-neon"]));
        assert_eq!(
            roles["executors"],
            json!(["gemini-4-hydrogen", "haxsd-exec/deepseek-chat"])
        );

        for cfg_uri in [
            "/v1alpha:fetchConfig",
            "/v1beta/projects/p/locations/global:fetchConfig",
        ] {
            let aic_resp = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(cfg_uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(aic_resp.status(), StatusCode::OK);
            let aic_json: Value = serde_json::from_slice(
                &axum::body::to_bytes(aic_resp.into_body(), usize::MAX)
                    .await
                    .unwrap(),
            )
            .unwrap();
            let aic_flags = aic_json["experimentConfig"]["experimentFlags"]
                .as_array()
                .unwrap();
            let aic_roles_raw = aic_flags
                .iter()
                .find(|flag| flag["name"] == "orchestrator-model-roles")
                .unwrap()["stringValue"]
                .as_str()
                .unwrap();
            let aic_roles: Value = serde_json::from_str(aic_roles_raw).unwrap();
            assert!(aic_roles["orchestrators"]
                .as_array()
                .is_some_and(|arr| !arr.is_empty()));
            assert!(aic_roles["executors"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|value| value == "haxsd-exec/deepseek-chat")));
        }

        // 3. Telemetry (REST + gRPC) swallowed locally
        let tel_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1internal:recordTrajectoryAnalytics")
                    .body(Body::from(r#"{"model":"haxsd-exec/deepseek-chat"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tel_resp.status(), StatusCode::OK);

        let tel_grpc_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/google.internal.cloud.code.v1internal.CloudCodeService/RecordCodeAssistMetrics")
                    .header("content-type", "application/grpc")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tel_grpc_resp.status(), StatusCode::OK);
        assert_eq!(
            tel_grpc_resp
                .headers()
                .get("grpc-status")
                .and_then(|value| value.to_str().ok()),
            Some("0")
        );
        assert_eq!(telemetry_hits.load(Ordering::SeqCst), 0);

        // 4. Placeholder keys never leak to Google Gemini upstream
        for placeholder in ["haxsd-local", "am-local"] {
            let list_local = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/v1beta/models")
                        .header("authorization", format!("Bearer {placeholder}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(list_local.status(), StatusCode::OK);
            let list_json: Value = serde_json::from_slice(
                &axum::body::to_bytes(list_local.into_body(), usize::MAX)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(list_json["models"][0]["name"], "models/haxsd-exec-primary");

            let unmapped_local = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1beta/models/gemini-2.5-pro:generateContent")
                        .header("authorization", format!("Bearer {placeholder}"))
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(unmapped_local.status(), StatusCode::NOT_FOUND);
        }
        assert_eq!(gemini_leak_hits.load(Ordering::SeqCst), 0);

        // 5. setUserSettings strips custom marker under arbitrary key names
        let settings_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1internal:setUserSettings")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"userSettings":{"orchestratorExecutorModel":"MODEL_PLACEHOLDER_M334","themeMode":"DARK"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(settings_resp.status(), StatusCode::OK);
        {
            let sent_settings = recorded_settings.lock();
            assert_eq!(sent_settings.len(), 1);
            assert!(sent_settings[0]["userSettings"]
                .get("orchestratorExecutorModel")
                .is_none());
            assert_eq!(sent_settings[0]["userSettings"]["themeMode"], "DARK");
        }

        // 6. CloudCode generate sanitizer cleans synthetic signatures and keeps real ones
        let fake_sig = STANDARD.encode(b"haxsd1:secret");
        let cloud_gen_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1internal:streamGenerateContent?alt=sse")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "request": {
                                "contents": [{
                                    "role": "model",
                                    "parts": [
                                        { "functionCall": { "name": "read" }, "thoughtSignature": fake_sig },
                                        { "functionCall": { "name": "native" }, "thoughtSignature": real_google_sig_for_route }
                                    ]
                                }]
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cloud_gen_resp.status(), StatusCode::OK);
        {
            let sent_gen = recorded_cloud_gen.lock();
            assert_eq!(sent_gen.len(), 1);
            let parts = &sent_gen[0]["request"]["contents"][0]["parts"];
            assert_eq!(parts[0]["thoughtSignature"], PLACEHOLDER_THOUGHT_SIGNATURE);
            assert_eq!(parts[1]["thoughtSignature"], real_google_sig);
        }

        // 7. Custom model execution SSE via short path + Accept header
        let exec_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/models/haxsd-exec-primary:streamGenerateContent")
                    .header("accept", "text/event-stream")
                    .body(Body::from(
                        r#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(exec_resp.status(), StatusCode::OK);
        let sse_text = String::from_utf8(
            axum::body::to_bytes(exec_resp.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(sse_text.contains("done"));
        assert!(sse_text.contains("functionCall"));
        assert!(sse_text.contains(PLACEHOLDER_THOUGHT_SIGNATURE));
        assert!(!sse_text.contains("reasoning_content"));

        // 8. Follow-up turn replays cached ProviderReplayState into Provider invocation
        let followup = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1beta/models/haxsd-exec-primary:generateContent")
                    .body(Body::from(
                        json!({
                            "contents": [
                                { "role": "user", "parts": [{ "text": "hello" }] },
                                { "role": "model", "parts": [
                                    { "text": "done" },
                                    { "functionCall": { "name": "read_file", "args": { "path": "a.rs" }, "id": "call_1" } }
                                ]},
                                { "role": "model", "parts": [
                                    { "functionResponse": { "name": "read_file", "id": "call_1", "response": { "output": "fn main() {}" } } }
                                ]}
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(followup.status(), StatusCode::OK);
        let followup_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(followup.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(followup_json["candidates"][0]["content"]["parts"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(|part| part["thought"] == true)));

        let recorded = requests.lock();
        assert_eq!(recorded.len(), 2);
        let second = &recorded[1];
        assert_eq!(second.client_source, CallClient::Antigravity);
        assert_eq!(second.request.history.len(), 3);
        match &second.request.history[1].content {
            ProjectedContent::Assistant { replay_state, .. } => {
                let state = replay_state.as_ref().expect("replay state cached");
                assert_eq!(state.provider_kind, "openai_chat");
                assert_eq!(state.value["reasoning_content"], "think");
            }
            other => panic!("expected Assistant history, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn gateway_returns_502_when_upstream_stream_ends_without_done() {
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider {
            requests: Arc::new(parking_lot::Mutex::new(Vec::new())),
            events: std::sync::Mutex::new(vec![
                ModelEvent::Start {
                    model_call_id: "resp-1".into(),
                },
                ModelEvent::TextDelta("partial".into()),
            ]),
        });
        let router = ExecutorGateway::for_test(
            Arc::new(RwLock::new(sample_runtime_config())),
            provider,
            Arc::new(GatewayMetrics::default()),
            Arc::new(ReplayCache::new()),
            "http://127.0.0.1:1",
        )
        .router();

        for uri in [
            "/v1beta/models/haxsd-exec-primary:generateContent",
            "/v1beta/models/haxsd-exec-primary:streamGenerateContent",
        ] {
            let resp = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .body(Body::from(
                            r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_GATEWAY, "{uri}");
        }
    }

    #[tokio::test]
    async fn gateway_refreshes_catalog_metadata_when_model_is_edited() {
        static ISOLATE: std::sync::Once = std::sync::Once::new();
        ISOLATE.call_once(|| {
            let directory = Box::leak(Box::new(tempfile::tempdir().unwrap()));
            std::env::set_var("HAXSD_BYOK_DATA_DIR", directory.path());
        });
        let dir = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            dir.path().join("gateway-refresh.db").display()
        ))
        .await
        .unwrap();
        let clients = NetworkClients::new(store.clone());
        let plugins = PluginRegistry::managed(
            store.clone(),
            crate::plugin::PluginRuntime::managed().unwrap(),
            "gateway-refresh-test".into(),
        )
        .unwrap();
        let input: crate::model::ModelConfigInput = serde_json::from_value(json!({
            "sort_order": 1,
            "display_name": "Before Edit",
            "group_name": "Test",
            "type": "openai",
            "base_url": "https://api.example.com",
            "api_key": "sk-test",
            "tooltip_data": "Test model",
            "model_id": "edit-model",
            "openai_endpoint": "/v1/chat/completions",
            "context_window_tokens": 128000,
            "max_completion_tokens": null,
            "anthropic_max_tokens": null,
            "thinking_budget_tokens": null
        }))
        .unwrap();
        let created = store.create_model(&input).await.unwrap();
        let initial_catalog = crate::antigravity_executor::resolve_catalog_from(
            &store,
            &plugins,
            &created.model_hash,
        )
        .await
        .unwrap();
        let config = Arc::new(RwLock::new(ExecutorRuntimeConfig {
            enabled: true,
            model_id: created.model_hash.clone(),
            catalog: initial_catalog,
        }));
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider {
            requests: Arc::new(parking_lot::Mutex::new(Vec::new())),
            events: std::sync::Mutex::new(Vec::new()),
        });
        let router = ExecutorGateway::with_metrics(
            config,
            provider,
            Arc::new(GatewayMetrics::default()),
            Arc::new(ReplayCache::new()),
            clients,
            store.clone(),
            plugins,
        )
        .router();

        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1beta/models")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let before: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(before["models"][0]["displayName"], "Before Edit");
        assert_eq!(before["models"][0]["outputTokenLimit"], 32_768);

        let updated_input: crate::model::ModelConfigInput = serde_json::from_value(json!({
            "sort_order": 1,
            "display_name": "After Edit",
            "group_name": "Test",
            "type": "openai",
            "base_url": "https://api.example.com",
            "api_key": "",
            "tooltip_data": "Test model",
            "model_id": "edit-model",
            "openai_endpoint": "/v1/chat/completions",
            "context_window_tokens": 64000,
            "max_completion_tokens": null,
            "anthropic_max_tokens": null,
            "thinking_budget_tokens": null
        }))
        .unwrap();
        store
            .update_model(&created.model_hash, &updated_input)
            .await
            .unwrap();

        let resp = router
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1beta/models")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let after: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(after["models"][0]["displayName"], "After Edit");
        assert_eq!(after["models"][0]["inputTokenLimit"], 64_000);
    }
}
