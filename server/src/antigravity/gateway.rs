//! Antigravity 网关。
//!
//! 独立的 loopback 监听器，面向 `CLOUD_CODE_URL` 重定向过来的客户端流量：
//! 目录与角色响应在上游官方数据上追加宿主模型（`fetchAvailableModels`、
//! `listExperiments`、`fetchConfig`）；宿主模型的生成请求由本机翻译并走宿主
//! Provider；其余请求原样透传给官方端点，客户端才能完成登录、配额与原生模型调用。

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Instant,
};

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{
        header::{CACHE_CONTROL, CONTENT_TYPE},
        HeaderValue, Method, Request, StatusCode,
    },
    middleware,
    response::{IntoResponse, Response},
    routing::{any, get},
    Json, Router,
};
use futures_util::StreamExt;
use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::{provider::Provider, Result};

use super::{
    catalog::inject_models,
    request::{self, MAX_BODY_BYTES},
    response::GeminiResponseState,
    roles::{inject_ai_code_config, inject_experiments},
    slots::SlotAllocator,
    upstream::{self, Upstream, AI_CODE_BASE, CLOUD_CODE_BASE, GEMINI_BASE},
    wire::{self, Action, GenerateContentRequest},
    AntigravityCatalog,
};

/// 独立监听器的默认端口；Devin 用 43110–43112，Anthropic 用 43121。
pub const DEFAULT_PORT: u16 = 43_122;

#[derive(Clone)]
pub struct AntigravityGateway {
    state: Arc<GatewayState>,
}

struct GatewayState {
    catalog: RwLock<AntigravityCatalog>,
    slots: Mutex<SlotAllocator>,
    provider: RwLock<Option<Arc<dyn Provider>>>,
    started_at: Instant,
    cloud_code: Upstream,
    ai_code: Upstream,
    gemini: Upstream,
}

impl AntigravityGateway {
    pub fn new(catalog: AntigravityCatalog) -> Self {
        Self::build(catalog, CLOUD_CODE_BASE, AI_CODE_BASE, GEMINI_BASE)
    }

    fn build(catalog: AntigravityCatalog, cloud_code: &str, ai_code: &str, gemini: &str) -> Self {
        Self {
            state: Arc::new(GatewayState {
                catalog: RwLock::new(catalog),
                slots: Mutex::new(SlotAllocator::default_range()),
                provider: RwLock::new(None),
                started_at: Instant::now(),
                cloud_code: Upstream::new(cloud_code),
                ai_code: Upstream::new(ai_code),
                gemini: Upstream::new(gemini),
            }),
        }
    }

    /// 测试用：三个上游指向同一个本地假服务。
    #[cfg(test)]
    fn for_test(catalog: AntigravityCatalog, base: &str) -> Self {
        Self::build(catalog, base, base, base)
    }

    /// 接上生成能力；未接时元数据仍可用，生成请求返回 503。
    pub fn with_provider(self, provider: Arc<dyn Provider>) -> Self {
        *self.state.provider.write() = Some(provider);
        self
    }

    /// 替换目录快照；槽位注册表保留，模型重启后仍拿到原来的槽位。
    pub fn set_catalog(&self, catalog: AntigravityCatalog) {
        *self.state.catalog.write() = catalog;
    }

    pub fn catalog(&self) -> AntigravityCatalog {
        self.state.catalog.read().clone()
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/healthz", get(health))
            .fallback(any(dispatch))
            .with_state(self.state.clone())
            // 与桌面管理面共用同一道来源准入：回环网关没有独立令牌，至少要挡住
            // 跨站页面与 DNS rebinding（Hub/官方客户端不带 Origin，照常放行）。
            .layer(middleware::from_fn(crate::control::reject_cross_site))
    }

    /// 只绑定回环地址；端口被占用时返回错误，由调用方决定是否禁用该集成。
    pub async fn serve(self, port: u16, shutdown: CancellationToken) -> Result<()> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
        self.serve_on(listener, shutdown).await
    }

    pub async fn serve_on(self, listener: TcpListener, shutdown: CancellationToken) -> Result<()> {
        let graceful = shutdown.clone();
        axum::serve(listener, self.router())
            .with_graceful_shutdown(async move { graceful.cancelled().await })
            .await?;
        Ok(())
    }
}

async fn health(State(state): State<Arc<GatewayState>>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "uptimeSec": state.started_at.elapsed().as_secs(),
        "models": state.catalog.read().models.len(),
    }))
}

async fn dispatch(State(state): State<Arc<GatewayState>>, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();

    if method == Method::POST
        && matches!(
            path.as_str(),
            "/v1internal:fetchAvailableModels" | "/v1internal/fetchAvailableModels"
        )
    {
        return catalog_response(&state, request).await;
    }
    if method == Method::POST
        && matches!(
            path.as_str(),
            "/v1internal:listExperiments" | "/v1internal/listExperiments"
        )
    {
        return experiments_response(&state, request).await;
    }
    if matches!(
        path.as_str(),
        "/v1alpha:fetchConfig"
            | "/v1alpha/fetchConfig"
            | "/v1main:fetchConfig"
            | "/v1main/fetchConfig"
            | "/v1internal:fetchConfig"
            | "/v1internal/fetchConfig"
    ) {
        return config_response(&state, request).await;
    }
    if method == Method::POST {
        if let Some((model, action)) = wire::parse_action_path(&path) {
            let sse = request.uri().query().is_some_and(has_sse_alt);
            return generate(state, model, action, sse, request).await;
        }
    }

    if is_cloud_code_path(&path) {
        return passthrough(&state.cloud_code, request).await;
    }
    if is_ai_code_path(&path) {
        return passthrough(&state.ai_code, request).await;
    }
    if is_gemini_path(&path) {
        return passthrough(&state.gemini, request).await;
    }

    gemini_error(
        StatusCode::NOT_FOUND,
        format!("unsupported Antigravity request: {method} {path}"),
    )
}

fn is_cloud_code_path(path: &str) -> bool {
    path.starts_with("/v1internal:") || path.starts_with("/v1internal/")
}

fn is_ai_code_path(path: &str) -> bool {
    ["/v1alpha:", "/v1alpha/", "/v1main:", "/v1main/", "/v1beta:"]
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

fn is_gemini_path(path: &str) -> bool {
    path.starts_with("/v1beta/")
        || path.starts_with("/v1/")
        || path == "/models"
        || path == "/models/"
        || path.starts_with("/models/")
}

async fn generate(
    state: Arc<GatewayState>,
    model: String,
    action: Action,
    sse: bool,
    request: Request<Body>,
) -> Response {
    let (wire, _) = request::split_level(&model);
    let config = state
        .catalog
        .read()
        .configs
        .iter()
        .find(|config| config.model_hash == wire)
        .cloned();
    let Some(config) = config else {
        // 原生模型或未知模型：保持官方语义，转给 Google。
        return passthrough(&state.gemini, request).await;
    };
    let body = match axum::body::to_bytes(request.into_body(), MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => {
            return gemini_error(
                StatusCode::BAD_REQUEST,
                format!("cannot read Gemini request body: {error}"),
            )
        }
    };
    let parsed: GenerateContentRequest = match serde_json::from_slice(&body) {
        Ok(parsed) => parsed,
        Err(error) => {
            return gemini_error(
                StatusCode::BAD_REQUEST,
                format!("invalid Gemini JSON: {error}"),
            )
        }
    };
    if action == Action::CountTokens {
        return match request::estimate_tokens(&parsed) {
            Ok(tokens) => Json(json!({ "totalTokens": tokens.max(1) })).into_response(),
            Err(error) => request_error_response(error),
        };
    }
    let invocation = match request::build_invocation(&config, &model, parsed) {
        Ok(invocation) => invocation,
        Err(error) => return request_error_response(error),
    };
    let Some(provider) = state.provider.read().clone() else {
        return gemini_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Antigravity generation is not wired to a provider".into(),
        );
    };
    let cancellation = CancellationToken::new();
    let provider_stream = provider.stream(invocation, cancellation);
    match action {
        // 先等第一个上游事件再决定响应头：鉴权/限流/上下文错误必须能用非 2xx
        // 状态码表达，而不是先发 200 再塞一个 502 的 SSE 帧。
        Action::Stream if sse => stream_response(provider_stream).await,
        // Gemini REST 语义：没有 alt=sse 的流式接口返回 JSON 数组。
        Action::Stream => collected_stream_response(provider_stream).await,
        _ => collected_response(provider_stream).await,
    }
}

fn has_sse_alt(query: &str) -> bool {
    query.split('&').any(|pair| {
        matches!(
            pair.split_once('='),
            Some(("alt", value)) if value.eq_ignore_ascii_case("sse")
        )
    })
}

/// 把 provider 错误映射成 Gemini 客户端能理解的状态码与错误体。
///
/// 上游正文可能回显 key/私有地址，不能进客户端；只发 `public_message()`。
/// 分类与错误体统一由 `response::error_response` 负责，避免网关和学习层两套语义。
fn provider_error_response(error: &crate::Error) -> Response {
    let response = super::response::error_response(error);
    (response.status, Json(response.body)).into_response()
}

async fn stream_response(mut provider_stream: crate::provider::ProviderStream) -> Response {
    let first = match provider_stream.next().await {
        Some(Ok(event)) => event,
        Some(Err(error)) => return provider_error_response(&error),
        None => {
            return provider_error_response(&crate::Error::Provider(
                "provider stream ended without Done".into(),
            ))
        }
    };
    let stream = async_stream::stream! {
        let mut state = GeminiResponseState::new();
        let mut next = Some(Ok::<_, crate::Error>(first));
        loop {
            let event = match next.take() {
                Some(event) => event,
                None => match provider_stream.next().await {
                    Some(event) => event,
                    None => break,
                },
            };
            match event {
                Ok(event) => {
                    let done = matches!(event, crate::provider::ModelEvent::Done(_));
                    for chunk in state.apply(event) {
                        yield Ok::<Bytes, std::io::Error>(sse_chunk(&chunk));
                    }
                    if done {
                        if let Some(chunk) = state.finish() {
                            yield Ok::<Bytes, std::io::Error>(sse_chunk(&chunk));
                        }
                        return;
                    }
                }
                Err(error) => {
                    yield Ok::<Bytes, std::io::Error>(sse_error(&error));
                    return;
                }
            }
        }
        yield Ok::<Bytes, std::io::Error>(sse_error(&crate::Error::Provider(
            "provider stream ended without Done".into(),
        )));
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/event-stream")
        .header(CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .expect("stream response")
}

fn request_error_response(error: request::RequestError) -> Response {
    (error.http_status(), Json(error.gemini_body())).into_response()
}

async fn collected_response(mut provider_stream: crate::provider::ProviderStream) -> Response {
    let mut events = Vec::new();
    let mut saw_done = false;
    while let Some(event) = provider_stream.next().await {
        match event {
            Ok(event) => {
                saw_done |= matches!(event, crate::provider::ModelEvent::Done(_));
                events.push(event);
                if saw_done {
                    break;
                }
            }
            Err(error) => return provider_error_response(&error),
        }
    }
    if !saw_done {
        return provider_error_response(&crate::Error::Provider(
            "provider stream ended without Done".into(),
        ));
    }
    Json(super::response::aggregate_events(events)).into_response()
}

async fn collected_stream_response(
    mut provider_stream: crate::provider::ProviderStream,
) -> Response {
    let mut events = Vec::new();
    let mut saw_done = false;
    while let Some(event) = provider_stream.next().await {
        match event {
            Ok(event) => {
                saw_done = matches!(event, crate::provider::ModelEvent::Done(_));
                events.push(event);
                if saw_done {
                    break;
                }
            }
            Err(error) => return provider_error_response(&error),
        }
    }
    if !saw_done {
        return provider_error_response(&crate::Error::Provider(
            "provider stream ended without Done".into(),
        ));
    }
    Json(super::response::aggregate_chunks(events)).into_response()
}

fn sse_chunk(chunk: &wire::GenerateContentResponse) -> Bytes {
    let payload = serde_json::to_string(chunk).unwrap_or_else(|_| "{}".into());
    Bytes::from(format!("data: {payload}\n\n"))
}

fn sse_error(error: &crate::Error) -> Bytes {
    let response = super::response::error_response(error);
    let payload = response.body;
    Bytes::from(format!("data: {payload}\n\n"))
}

async fn catalog_response(state: &Arc<GatewayState>, request: Request<Body>) -> Response {
    let models = state.catalog.read().models.clone();
    match forwarded_json(&state.cloud_code, request).await {
        Ok(mut doc) => {
            if !doc.is_object() {
                doc = json!({ "models": {} });
            }
            let mut slots = state.slots.lock();
            inject_models(&mut doc, &models, &mut slots);
            Json(doc).into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "Antigravity catalog upstream unavailable; serving host models");
            let mut doc = json!({ "models": {} });
            let mut slots = state.slots.lock();
            inject_models(&mut doc, &models, &mut slots);
            degraded(Json(doc).into_response())
        }
    }
}

async fn experiments_response(state: &Arc<GatewayState>, request: Request<Body>) -> Response {
    let models = state.catalog.read().models.clone();
    match forwarded_json(&state.cloud_code, request).await {
        Ok(mut doc) => {
            if !doc.is_object() {
                doc = json!({});
            }
            inject_experiments(&mut doc, &models, true);
            Json(doc).into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "Antigravity experiments upstream unavailable; serving host roles");
            let mut doc = json!({ "flags": [] });
            inject_experiments(&mut doc, &models, true);
            degraded(Json(doc).into_response())
        }
    }
}

async fn config_response(state: &Arc<GatewayState>, request: Request<Body>) -> Response {
    let models = state.catalog.read().models.clone();
    let upstream = if is_cloud_code_path(request.uri().path()) {
        &state.cloud_code
    } else {
        &state.ai_code
    };
    match forwarded_json(upstream, request).await {
        Ok(mut doc) => {
            if !doc.is_object() {
                doc = json!({});
            }
            inject_ai_code_config(&mut doc, &models, true);
            Json(doc).into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "Antigravity config upstream unavailable; serving host roles");
            let mut doc = json!({ "experimentConfig": { "experimentFlags": [] } });
            inject_ai_code_config(&mut doc, &models, true);
            degraded(Json(doc).into_response())
        }
    }
}

/// 原样转发请求，响应（含 SSE）流式回传。
async fn passthrough(upstream: &Upstream, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let headers = request.headers().clone();
    let path_and_query = request
        .uri()
        .path_and_query()
        .map(|value| value.as_str().to_owned())
        .unwrap_or_else(|| request.uri().path().to_owned());
    let body = match axum::body::to_bytes(request.into_body(), MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => {
            return gemini_error(
                StatusCode::BAD_REQUEST,
                format!("cannot read Antigravity request body: {error}"),
            )
        }
    };
    match upstream
        .forward(&method, &path_and_query, &headers, body)
        .await
    {
        Ok(response) => {
            let builder =
                Response::builder().status(upstream::status_from_u16(response.status().as_u16()));
            let builder = upstream::response_headers(response.headers())
                .iter()
                .fold(builder, |builder, (name, value)| {
                    builder.header(name.clone(), value.clone())
                });
            let stream = response
                .bytes_stream()
                .map(|chunk| chunk.map_err(std::io::Error::other));
            builder
                .body(Body::from_stream(stream))
                .unwrap_or_else(|error| {
                    gemini_error(
                        StatusCode::BAD_GATEWAY,
                        format!("cannot build Antigravity response: {error}"),
                    )
                })
        }
        Err(error) => gemini_error(
            StatusCode::BAD_GATEWAY,
            crate::error::redact(&format!("Antigravity upstream request failed: {error}")),
        ),
    }
}

/// 转发并读取 JSON；失败只返回错误字符串，由调用方决定降级。
async fn forwarded_json(
    upstream: &Upstream,
    request: Request<Body>,
) -> std::result::Result<Value, String> {
    let method = request.method().clone();
    let headers = request.headers().clone();
    let path_and_query = request
        .uri()
        .path_and_query()
        .map(|value| value.as_str().to_owned())
        .unwrap_or_else(|| request.uri().path().to_owned());
    let body = axum::body::to_bytes(request.into_body(), MAX_BODY_BYTES)
        .await
        .map_err(|error| error.to_string())?;
    upstream
        .forward_json(&method, &path_and_query, &headers, body)
        .await
}

fn degraded(mut response: Response) -> Response {
    response.headers_mut().insert(
        "x-haxsd-degraded",
        HeaderValue::from_static("upstream-unavailable"),
    );
    response
}

fn gemini_error(status: StatusCode, message: String) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "code": status.as_u16(),
                "message": message,
                "status": status.canonical_reason().unwrap_or("ERROR"),
            }
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::antigravity::source::test_config;
    use crate::antigravity::{AntigravityModel, ThinkingLevels};
    use crate::model::ModelInvocation;
    use crate::provider::{ModelEvent, Provider, ProviderStream};
    use axum::body::to_bytes;
    use tower::ServiceExt;

    fn model(wire: &str, display: &str) -> AntigravityModel {
        AntigravityModel {
            wire_id: wire.into(),
            display_name: display.into(),
            context_window_tokens: Some(200_000),
            max_output_tokens: Some(8_192),
            supports_images: true,
            supports_video: false,
            supports_pdf: false,
            thinking: Some(ThinkingLevels::new(["low", "high"], Some("high"))),
            orchestrator: true,
            executor: true,
        }
    }

    /// 没有上游的地址：连接立即被拒绝，用于验证本地降级和纯本地模型。
    const OFFLINE: &str = "http://127.0.0.1:1";

    fn gateway() -> AntigravityGateway {
        AntigravityGateway::for_test(
            AntigravityCatalog {
                models: vec![model("aaa", "Model A"), model("bbb", "Model B")],
                configs: Vec::new(),
            },
            OFFLINE,
        )
    }

    async fn post(gateway: &AntigravityGateway, path: &str) -> (StatusCode, Value) {
        let response = gateway
            .router()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// 本地假上游：模拟官方 CloudCode/AICode 的响应，并回显 Authorization。
    async fn fake_upstream() -> String {
        async fn handler(request: Request<Body>) -> Response {
            let path = request.uri().path().to_owned();
            let auth = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            match path.as_str() {
                "/v1internal:fetchAvailableModels" => Json(json!({
                    "models": {
                        "gemini-native": {
                            "model": "MODEL_PLACEHOLDER_M10",
                            "displayName": "Gemini Native"
                        }
                    },
                    "groupedModels": {},
                }))
                .into_response(),
                "/v1internal:listExperiments" => Json(json!({
                    "experimentIds": [7],
                    "flags": [{ "name": "native-flag", "boolValue": true }],
                }))
                .into_response(),
                "/v1internal:loadCodeAssist" => Json(json!({
                    "currentTier": { "id": "free-tier" },
                    "seenAuthorization": auth,
                }))
                .into_response(),
                "/v1alpha:fetchConfig" => Json(json!({
                    "experimentConfig": {
                        "experimentFlags": [{ "name": "native-flag", "boolValue": true }]
                    }
                }))
                .into_response(),
                _ => (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": { "code": 404 } })),
                )
                    .into_response(),
            }
        }

        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, Router::new().fallback(handler)).await;
        });
        format!("http://{address}")
    }

    fn catalog_only() -> AntigravityCatalog {
        AntigravityCatalog {
            models: vec![model("aaa", "Model A")],
            configs: Vec::new(),
        }
    }

    async fn send(
        gateway: &AntigravityGateway,
        method: Method,
        path: &str,
        authorization: Option<&str>,
        body: &str,
    ) -> Response {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(CONTENT_TYPE, "application/json");
        if let Some(value) = authorization {
            builder = builder.header("authorization", value);
        }
        gateway
            .router()
            .oneshot(builder.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn rejects_cross_site_origins_and_non_loopback_hosts() {
        let gateway = gateway();
        let request = |headers: &[(&str, &str)]| {
            let mut builder = Request::builder().method(Method::GET).uri("/healthz");
            for (name, value) in headers {
                builder = builder.header(*name, *value);
            }
            builder.body(Body::empty()).unwrap()
        };
        let cross_site = gateway
            .router()
            .oneshot(request(&[("origin", "https://evil.example")]))
            .await
            .unwrap();
        assert_eq!(cross_site.status(), StatusCode::FORBIDDEN);

        let rebinding = gateway
            .router()
            .oneshot(request(&[("host", "attacker.example:43122")]))
            .await
            .unwrap();
        assert_eq!(rebinding.status(), StatusCode::FORBIDDEN);

        let official = gateway
            .router()
            .oneshot(request(&[("host", "127.0.0.1:43122")]))
            .await
            .unwrap();
        assert_eq!(official.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn catalog_exposes_models_with_stable_unique_slots() {
        let gateway = gateway();
        let (status, first) = post(&gateway, "/v1internal:fetchAvailableModels").await;
        assert_eq!(status, StatusCode::OK);
        let models = first["models"].as_object().unwrap();
        for key in [
            "haxsd/aaa-high",
            "haxsd/aaa-low",
            "haxsd/bbb-high",
            "haxsd/bbb-low",
            "gemini-pro-orchestrator",
        ] {
            assert!(models.contains_key(key), "missing {key}");
        }
        let mut slots: Vec<&str> = models
            .values()
            .map(|entry| entry["model"].as_str().unwrap())
            .collect();
        slots.sort_unstable();
        let unique: std::collections::HashSet<_> = slots.iter().collect();
        assert_eq!(slots.len(), unique.len(), "槽位不能重复");

        let (_, second) = post(&gateway, "/v1internal:fetchAvailableModels").await;
        assert_eq!(
            first["models"]["haxsd/aaa-high"]["model"],
            second["models"]["haxsd/aaa-high"]["model"]
        );
        assert_eq!(
            first["groupedModels"]["haxsd/aaa"]["defaultThinkingSuffix"],
            "high"
        );
    }

    #[tokio::test]
    async fn experiments_and_fetch_config_carry_roles() {
        let gateway = gateway();
        let (status, experiments) = post(&gateway, "/v1internal:listExperiments").await;
        assert_eq!(status, StatusCode::OK);
        let raw = experiments["flags"][0]["stringValue"].as_str().unwrap();
        let roles: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(roles["orchestrators"][0], "haxsd/aaa");
        assert_eq!(roles["executors"][1], "haxsd/bbb");

        let response = gateway
            .router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1alpha:fetchConfig")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let config: Value = serde_json::from_slice(&bytes).unwrap();
        let raw = config["experimentConfig"]["experimentFlags"][0]["stringValue"]
            .as_str()
            .unwrap();
        let roles: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(roles["executors"][0], "haxsd/aaa");
    }

    #[tokio::test]
    async fn unknown_paths_return_a_gemini_error() {
        let (status, body) = post(&gateway(), "/unrelated-path").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], 404);
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unsupported"));
    }

    #[tokio::test]
    async fn cloudcode_requests_are_proxied_with_client_credentials() {
        let base = fake_upstream().await;
        let gateway = AntigravityGateway::for_test(catalog_only(), &base);
        let response = send(
            &gateway,
            Method::POST,
            "/v1internal:loadCodeAssist",
            Some("Bearer client-token"),
            "{}",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["currentTier"]["id"], "free-tier");
        assert_eq!(body["seenAuthorization"], "Bearer client-token");
    }

    #[tokio::test]
    async fn catalog_merges_upstream_entries() {
        let base = fake_upstream().await;
        let gateway = AntigravityGateway::for_test(catalog_only(), &base);
        let (status, body) = post(&gateway, "/v1internal:fetchAvailableModels").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body["models"]["gemini-native"].is_object(),
            "原生目录必须保留"
        );
        assert!(
            body["models"]["haxsd/aaa-high"].is_object(),
            "宿主模型必须注入"
        );
    }

    #[tokio::test]
    async fn experiments_keep_native_flags_and_add_roles() {
        let base = fake_upstream().await;
        let gateway = AntigravityGateway::for_test(catalog_only(), &base);
        let (status, body) = post(&gateway, "/v1internal:listExperiments").await;
        assert_eq!(status, StatusCode::OK);
        let flags = body["flags"].as_array().unwrap();
        assert!(flags.iter().any(|flag| flag["name"] == "native-flag"));
        let roles_flag = flags
            .iter()
            .find(|flag| flag["name"] == "orchestrator-model-roles")
            .expect("角色开关必须注入");
        let roles: Value =
            serde_json::from_str(roles_flag["stringValue"].as_str().unwrap()).unwrap();
        assert_eq!(roles["orchestrators"][0], "haxsd/aaa");
    }

    #[tokio::test]
    async fn fetch_config_keeps_native_flags_and_adds_roles() {
        let base = fake_upstream().await;
        let gateway = AntigravityGateway::for_test(catalog_only(), &base);
        let response = send(&gateway, Method::GET, "/v1alpha:fetchConfig", None, "").await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let flags = body["experimentConfig"]["experimentFlags"]
            .as_array()
            .unwrap();
        assert!(flags.iter().any(|flag| flag["name"] == "native-flag"));
        assert!(flags
            .iter()
            .any(|flag| flag["name"] == "orchestrator-model-roles"));
    }

    #[tokio::test]
    async fn catalog_falls_back_when_upstream_is_unavailable() {
        let gateway = gateway();
        let response = send(
            &gateway,
            Method::POST,
            "/v1internal:fetchAvailableModels",
            None,
            "{}",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["x-haxsd-degraded"],
            "upstream-unavailable"
        );
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body["models"]["haxsd/aaa-high"].is_object());
    }

    #[tokio::test]
    async fn replacing_the_catalog_keeps_the_slot_registry() {
        let gateway = gateway();
        let (_, first) = post(&gateway, "/v1internal:fetchAvailableModels").await;
        gateway.set_catalog(AntigravityCatalog::default());
        let (_, empty) = post(&gateway, "/v1internal:fetchAvailableModels").await;
        assert!(empty["models"].as_object().unwrap().is_empty());

        gateway.set_catalog(AntigravityCatalog {
            models: vec![model("aaa", "Model A")],
            configs: Vec::new(),
        });
        let (_, restored) = post(&gateway, "/v1internal:fetchAvailableModels").await;
        assert_eq!(
            first["models"]["haxsd/aaa-high"]["model"],
            restored["models"]["haxsd/aaa-high"]["model"]
        );
    }

    struct FakeProvider {
        events: Vec<ModelEvent>,
    }

    impl Provider for FakeProvider {
        fn stream(
            &self,
            _invocation: ModelInvocation,
            _cancellation: CancellationToken,
        ) -> ProviderStream {
            let events = self.events.clone();
            Box::pin(futures_util::stream::iter(
                events.into_iter().map(Ok::<_, crate::Error>),
            ))
        }
    }

    /// 按脚本返回事件/错误的假上游，用来覆盖“首个事件前失败”和“流中失败”。
    struct ScriptedProvider {
        items: Arc<std::sync::Mutex<Vec<std::result::Result<ModelEvent, crate::Error>>>>,
    }

    impl Provider for ScriptedProvider {
        fn stream(
            &self,
            _invocation: ModelInvocation,
            _cancellation: CancellationToken,
        ) -> ProviderStream {
            let items = std::mem::take(&mut *self.items.lock().expect("scripted provider"));
            Box::pin(futures_util::stream::iter(items))
        }
    }

    fn scripted_gateway(
        items: Vec<std::result::Result<ModelEvent, crate::Error>>,
    ) -> AntigravityGateway {
        let catalog = AntigravityCatalog::from_configs(&[test_config("abc", "Model A")], &[]);
        AntigravityGateway::for_test(catalog, OFFLINE).with_provider(Arc::new(ScriptedProvider {
            items: Arc::new(std::sync::Mutex::new(items)),
        }))
    }

    fn upstream_error(status: u16) -> crate::Error {
        crate::Error::UpstreamRejected {
            label: "test-upstream".into(),
            status,
            body: "secret-body sk-live-should-not-leak".into(),
            retry_after_secs: None,
        }
    }

    fn generation_gateway(events: Vec<ModelEvent>) -> AntigravityGateway {
        let catalog = AntigravityCatalog::from_configs(&[test_config("abc", "Model A")], &[]);
        AntigravityGateway::for_test(catalog, OFFLINE)
            .with_provider(Arc::new(FakeProvider { events }))
    }

    async fn send_json(
        gateway: &AntigravityGateway,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let response = gateway
            .router()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    fn text_request() -> Value {
        json!({ "contents": [{ "role": "user", "parts": [{ "text": "hello" }] }] })
    }

    #[tokio::test]
    async fn generate_content_returns_a_folded_response() {
        let gateway = generation_gateway(vec![
            ModelEvent::Start {
                model_call_id: "call-1".into(),
            },
            ModelEvent::TextDelta("Hello".into()),
            ModelEvent::Done(crate::provider::FinishReason::Stop),
        ]);
        let (status, body) = send_json(
            &gateway,
            "/v1beta/models/abc-high:generateContent",
            text_request(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["candidates"][0]["content"]["parts"][0]["text"],
            "Hello"
        );
        assert_eq!(body["candidates"][0]["finishReason"], "STOP");
    }

    #[tokio::test]
    async fn stream_generate_content_uses_sse() {
        let gateway = generation_gateway(vec![
            ModelEvent::TextDelta("Hel".into()),
            ModelEvent::TextDelta("lo".into()),
            ModelEvent::Done(crate::provider::FinishReason::Stop),
        ]);
        let response = gateway
            .router()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1beta/models/abc:streamGenerateContent?alt=sse")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(text_request().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_TYPE], "text/event-stream");
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("data:"));
        assert!(text.contains("Hel"));
        assert!(text.contains("lo"));
        assert!(text.contains("\"finishReason\":\"STOP\""));
    }

    #[tokio::test]
    async fn stream_generate_content_without_alt_returns_a_json_array() {
        let gateway = generation_gateway(vec![
            ModelEvent::TextDelta("Hel".into()),
            ModelEvent::TextDelta("lo".into()),
            ModelEvent::Done(crate::provider::FinishReason::Stop),
        ]);
        let (status, body) = send_json(
            &gateway,
            "/v1beta/models/abc:streamGenerateContent",
            text_request(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let chunks = body.as_array().expect("无 alt=sse 时应返回 JSON 数组");
        let text = chunks
            .iter()
            .filter_map(|chunk| chunk["candidates"][0]["content"]["parts"][0]["text"].as_str())
            .collect::<String>();
        assert_eq!(text, "Hello");
    }

    #[tokio::test]
    async fn upstream_error_before_the_first_event_keeps_its_status_without_leaking_body() {
        let gateway = scripted_gateway(vec![Err(upstream_error(429))]);
        let (status, body) = send_json(
            &gateway,
            "/v1beta/models/abc:streamGenerateContent?alt=sse",
            text_request(),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"]["code"], 429);
        assert_eq!(body["error"]["status"], "RESOURCE_EXHAUSTED");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(
            !message.contains("secret-body"),
            "上游正文不能泄漏: {message}"
        );
    }

    #[tokio::test]
    async fn upstream_error_after_the_first_event_becomes_a_sanitized_sse_error() {
        let gateway = scripted_gateway(vec![
            Ok(ModelEvent::TextDelta("Hi".into())),
            Err(upstream_error(401)),
        ]);
        let response = gateway
            .router()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1beta/models/abc:streamGenerateContent?alt=sse")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(text_request().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("\"code\":401"), "{text}");
        assert!(!text.contains("secret-body"), "上游正文不能泄漏: {text}");
    }

    #[tokio::test]
    async fn unknown_models_are_forwarded_and_missing_providers_fail_closed() {
        let gateway = generation_gateway(Vec::new());
        let (status, body) = send_json(
            &gateway,
            "/v1beta/models/missing:generateContent",
            text_request(),
        )
        .await;
        // 未知模型保持官方语义：转给 Gemini 上游；测试上游离线所以是 502。
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"]["code"], 502);

        let catalog = AntigravityCatalog::from_configs(&[test_config("abc", "Model A")], &[]);
        let gateway = AntigravityGateway::for_test(catalog, OFFLINE);
        let (status, body) = send_json(
            &gateway,
            "/v1beta/models/abc:generateContent",
            text_request(),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], 503);
    }

    #[tokio::test]
    async fn file_data_references_report_unimplemented_instead_of_invalid_argument() {
        let gateway = generation_gateway(Vec::new());
        let body = json!({
            "contents": [{
                "role": "user",
                "parts": [{
                    "fileData": {
                        "mimeType": "application/pdf",
                        "fileUri": "https://generativelanguage.googleapis.com/v1beta/files/abc"
                    }
                }]
            }]
        });
        let (status, body) = send_json(&gateway, "/v1beta/models/abc:generateContent", body).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body["error"]["status"], "UNIMPLEMENTED");
    }

    #[tokio::test]
    async fn count_tokens_uses_the_shared_estimator() {
        let gateway = generation_gateway(Vec::new());
        let (status, body) =
            send_json(&gateway, "/v1beta/models/abc:countTokens", text_request()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["totalTokens"].as_u64().unwrap() >= 1);
    }
}
