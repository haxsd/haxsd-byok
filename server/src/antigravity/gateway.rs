//! Antigravity 网关。
//!
//! 独立的 loopback 监听器，面向 `CLOUD_CODE_URL` 重定向过来的客户端流量：
//! 目录与角色响应在上游官方数据上追加宿主模型（`fetchAvailableModels`、
//! `listExperiments`、`fetchConfig`）；宿主模型的生成请求由本机翻译并走宿主
//! Provider；其余请求原样透传给官方端点，客户端才能完成登录、配额与原生模型调用。

use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicI64, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{
        header::{CACHE_CONTROL, CONTENT_TYPE},
        HeaderValue, Method, Request, StatusCode, Uri,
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

use crate::{provider::Provider, store::Store, Result};

use super::{
    catalog::inject_models,
    host,
    request::{self, MAX_BODY_BYTES},
    response::GeminiResponseState,
    roles::{inject_ai_code_config, inject_experiments},
    slots::SlotAllocator,
    upstream::{
        self, ForwardJsonError, Upstream, UpstreamFailure, AI_CODE_BASE, CLOUD_CODE_BASE,
        GEMINI_BASE,
    },
    wire::{self, Action, GenerateContentRequest},
    AntigravityCatalog,
};

/// 独立监听器的默认端口；Devin 用 43110–43112，Anthropic 用 43121。
pub const DEFAULT_PORT: u16 = 43_122;

#[derive(Clone)]
pub struct AntigravityGateway {
    state: Arc<GatewayState>,
}

/// 元数据快照的存活时长：过了这个时间就不再当作降级兜底。
///
/// 上游抖动时用旧快照续命是对的，但不能无限期：账号被改权限、被切到别的端点、
/// 官方下架模型，都会让一个几小时前的目录继续对外宣称不存在的模型。
const METADATA_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
/// 单项缓存的字节上限：一个畸形的超大 JSON 不该长期占着内存。
const METADATA_CACHE_MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;
/// 全部元数据快照的总字节上限。
const METADATA_CACHE_MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;
/// 缓存条目个数上限（三个上游 × 三类文档 × 少量账号已经够用）。
const METADATA_CACHE_MAX_ENTRIES: usize = 16;

/// 最近一次干净的官方上游元数据快照，仅在注入宿主条目之前捕获。
///
/// 上游短暂抖动或超限时，有缓存则基于官方快照继续追加宿主模型/角色；
/// 冷启动尚无官方快照时禁止构造仅含宿主条目的 200 空壳，以免客户端覆盖本地官方目录。
///
/// 缓存按 (文档类型, 上游基址, 凭据指纹) 隔离：用户切号后不能拿到上一个账号的目录，
/// CloudCode 与 AICode 的 `fetchConfig` 也不能互相顶替（它们本就是不同端点）。
/// 凭据只以短哈希形式参与键，不保存任何明文 token。
#[derive(Default)]
struct MetadataCache {
    entries: HashMap<MetadataKey, MetadataCacheEntry>,
    total_bytes: usize,
    ttl: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum MetadataKind {
    Catalog,
    Experiments,
    Config,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MetadataKey {
    kind: MetadataKind,
    /// 上游角色（CloudCode / AICode / Gemini）。测试构造里三个上游可能共用同一个
    /// 基址，因此不能只靠 `upstream_base` 区分它们。
    upstream_slot: &'static str,
    upstream_base: String,
    auth_fingerprint: String,
}

struct MetadataCacheEntry {
    value: Value,
    inserted_at: Instant,
    byte_size: usize,
}

impl MetadataCache {
    fn new() -> Self {
        Self {
            ttl: METADATA_CACHE_TTL,
            ..Self::default()
        }
    }

    fn evict_expired(&mut self, now: Instant) {
        let ttl = self.ttl;
        let (expired, kept): (Vec<_>, Vec<_>) = self
            .entries
            .drain()
            .partition(|(_, entry)| now.duration_since(entry.inserted_at) >= ttl);
        for (_, entry) in &expired {
            self.total_bytes = self.total_bytes.saturating_sub(entry.byte_size);
        }
        self.entries = kept.into_iter().collect();
    }

    /// 写入一份快照；传入内容不合格或超预算时什么都不做（返回是否写入）。
    fn insert(&mut self, key: MetadataKey, value: Value, now: Instant) -> bool {
        if !is_cacheable_metadata(key.kind, &value) {
            tracing::debug!(
                kind = ?key.kind,
                "Antigravity metadata is empty or malformed; not cached"
            );
            return false;
        }
        let byte_size = serde_json::to_vec(&value).map_or(usize::MAX, |bytes| bytes.len());
        if byte_size > METADATA_CACHE_MAX_ENTRY_BYTES {
            tracing::warn!(
                kind = ?key.kind,
                byte_size,
                limit = METADATA_CACHE_MAX_ENTRY_BYTES,
                "Antigravity metadata snapshot exceeds the cache entry budget; not cached"
            );
            return false;
        }
        self.evict_expired(now);
        if let Some(previous) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.byte_size);
        }
        // 按最旧的条目腾地方，直到条数与字节都在预算内。
        while self.entries.len() + 1 > METADATA_CACHE_MAX_ENTRIES
            || self.total_bytes + byte_size > METADATA_CACHE_MAX_TOTAL_BYTES
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.inserted_at)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.byte_size);
            }
        }
        self.entries.insert(
            key,
            MetadataCacheEntry {
                value,
                inserted_at: now,
                byte_size,
            },
        );
        self.total_bytes += byte_size;
        true
    }

    /// 命中且未过期时返回快照与它的年龄（秒）。
    fn get(&mut self, key: &MetadataKey, now: Instant) -> Option<(Value, u64)> {
        let entry = self.entries.get(key)?;
        let age = now.duration_since(entry.inserted_at);
        if age >= self.ttl {
            if let Some(expired) = self.entries.remove(key) {
                self.total_bytes = self.total_bytes.saturating_sub(expired.byte_size);
            }
            return None;
        }
        Some((entry.value.clone(), age.as_secs()))
    }
}

/// 凭据指纹：只记形状，不记值。
///
/// 请求头里的 token 会进日志与内存键，因此只保留 SHA-256 的前 8 个字节。
fn auth_fingerprint(headers: &axum::http::HeaderMap) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    let mut present = false;
    for name in ["authorization", "x-goog-api-key", "cookie"] {
        hasher.update(name.as_bytes());
        hasher.update([0]);
        if let Some(value) = headers.get(name) {
            present = true;
            hasher.update(value.as_bytes());
        }
        hasher.update([1]);
    }
    if !present {
        return "anonymous".into();
    }
    hex::encode(&hasher.finalize()[..8])
}

/// 只有"看起来像一份真实快照"的内容才进缓存。
///
/// 空对象是上游故障的一种表现形式（`{}`、`{"models":{}}`）：把它存下来等于让下一次
/// 抖动返回一份"没有模型"的权威目录。
fn is_cacheable_metadata(kind: MetadataKind, doc: &Value) -> bool {
    match kind {
        MetadataKind::Catalog => doc
            .get("models")
            .and_then(Value::as_object)
            .is_some_and(|models| !models.is_empty()),
        MetadataKind::Experiments | MetadataKind::Config => {
            doc.as_object().is_some_and(|object| !object.is_empty())
        }
    }
}

struct GatewayState {
    catalog: RwLock<AntigravityCatalog>,
    catalog_revision: AtomicU64,
    slots: Mutex<SlotAllocator>,
    slot_persist_lock: tokio::sync::Mutex<()>,
    store: Option<Store>,
    metadata_cache: RwLock<MetadataCache>,
    provider: RwLock<Option<Arc<dyn Provider>>>,
    started_at: Instant,
    last_hub_seen_ms: AtomicI64,
    /// 监听器级取消：服务关闭时连带取消所有在途生成请求。
    shutdown: CancellationToken,
    cloud_code: Upstream,
    ai_code: Upstream,
    gemini: Upstream,
}

/// 请求结束后取消本次生成；客户端断开时流被 drop，守卫随之生效。
struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl AntigravityGateway {
    pub fn new(catalog: AntigravityCatalog) -> Self {
        Self::build(catalog, CLOUD_CODE_BASE, AI_CODE_BASE, GEMINI_BASE)
    }

    /// 生产构造：上游请求跟随用户代理设置。
    pub fn new_with_clients(
        catalog: AntigravityCatalog,
        clients: crate::network::NetworkClients,
    ) -> Self {
        Self::new_with_store_and_slots(
            catalog,
            clients,
            None,
            SlotAllocator::default_range(),
            CLOUD_CODE_BASE,
            AI_CODE_BASE,
            GEMINI_BASE,
        )
    }

    pub(crate) fn new_with_store(
        catalog: AntigravityCatalog,
        clients: crate::network::NetworkClients,
        store: Store,
        slots: SlotAllocator,
    ) -> Self {
        Self::new_with_store_and_slots(
            catalog,
            clients,
            Some(store),
            slots,
            CLOUD_CODE_BASE,
            AI_CODE_BASE,
            GEMINI_BASE,
        )
    }

    fn new_with_store_and_slots(
        catalog: AntigravityCatalog,
        clients: crate::network::NetworkClients,
        store: Option<Store>,
        slots: SlotAllocator,
        cloud_code: &str,
        ai_code: &str,
        gemini: &str,
    ) -> Self {
        Self {
            state: Arc::new(GatewayState {
                catalog: RwLock::new(catalog),
                catalog_revision: AtomicU64::new(0),
                slots: Mutex::new(slots),
                slot_persist_lock: tokio::sync::Mutex::new(()),
                store,
                metadata_cache: RwLock::new(MetadataCache::new()),
                provider: RwLock::new(None),
                started_at: Instant::now(),
                last_hub_seen_ms: AtomicI64::new(0),
                shutdown: CancellationToken::new(),
                cloud_code: Upstream::with_clients(cloud_code, clients.clone()),
                ai_code: Upstream::with_clients(ai_code, clients.clone()),
                gemini: Upstream::with_clients(gemini, clients),
            }),
        }
    }

    fn build(catalog: AntigravityCatalog, cloud_code: &str, ai_code: &str, gemini: &str) -> Self {
        Self {
            state: Arc::new(GatewayState {
                catalog: RwLock::new(catalog),
                catalog_revision: AtomicU64::new(0),
                slots: Mutex::new(SlotAllocator::default_range()),
                slot_persist_lock: tokio::sync::Mutex::new(()),
                store: None,
                metadata_cache: RwLock::new(MetadataCache::new()),
                provider: RwLock::new(None),
                started_at: Instant::now(),
                last_hub_seen_ms: AtomicI64::new(0),
                shutdown: CancellationToken::new(),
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

    #[cfg(test)]
    pub(crate) fn for_test_with_store(
        catalog: AntigravityCatalog,
        clients: crate::network::NetworkClients,
        store: Store,
        slots: SlotAllocator,
        base: &str,
    ) -> Self {
        Self::new_with_store_and_slots(catalog, clients, Some(store), slots, base, base, base)
    }

    /// 返回网关最近一次观测到 Hub 真实流量的毫秒时间戳（`/healthz` 不计入）。
    pub(crate) fn last_hub_seen_ms(&self) -> Option<i64> {
        let seen = self.state.last_hub_seen_ms.load(Ordering::Acquire);
        (seen > 0).then_some(seen)
    }

    /// Hub 进程已停止或脱离网关时归零最近观测时间，避免界面继续停留在“已连通”。
    pub(crate) fn clear_hub_seen(&self) {
        self.state.last_hub_seen_ms.store(0, Ordering::Release);
    }

    /// 接上生成能力；未接时元数据仍可用，生成请求返回 503。
    pub fn with_provider(self, provider: Arc<dyn Provider>) -> Self {
        *self.state.provider.write() = Some(provider);
        self
    }

    /// 替换目录快照；槽位注册表保留，模型重启后仍拿到原来的槽位。
    pub fn set_catalog(&self, catalog: AntigravityCatalog) {
        let mut guard = self.state.catalog.write();
        *guard = catalog;
        self.state.catalog_revision.fetch_add(1, Ordering::AcqRel);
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
        let state_shutdown = self.state.shutdown.clone();
        axum::serve(listener, self.router())
            .with_graceful_shutdown(async move {
                graceful.cancelled().await;
                // 只停接受新连接不够：在途生成的 provider 流也必须收到取消。
                state_shutdown.cancel();
            })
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
        return passthrough(&state.gemini, strip_placeholder_gemini_key(request)).await;
    }

    tracing::warn!(
        method = %method,
        path = %path,
        "Antigravity gateway received unsupported request path"
    );
    gemini_error(
        StatusCode::NOT_FOUND,
        format!("unsupported Antigravity request: {method} {path}"),
    )
}

fn is_cloud_code_path(path: &str) -> bool {
    path.starts_with("/v1internal:")
        || path.starts_with("/v1internal/")
        || path.starts_with("/google.internal.cloud.code.")
}

fn is_ai_code_path(path: &str) -> bool {
    [
        "/v1alpha:",
        "/v1alpha/",
        "/v1main:",
        "/v1main/",
        "/v1beta:",
        "/google.gca.aicode.",
        "/google.cloud.businessaicode.",
    ]
    .iter()
    .any(|prefix| path.starts_with(prefix))
}

fn is_gemini_path(path: &str) -> bool {
    path.starts_with("/v1beta/")
        || path.starts_with("/v1/")
        || path == "/models"
        || path == "/models/"
        || path.starts_with("/models/")
        || path.starts_with("/google.ai.generativelanguage.")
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
        // 原生模型或未知模型：保持官方语义，转给 Google 前剥离占位 key。
        return passthrough(&state.gemini, strip_placeholder_gemini_key(request)).await;
    };
    mark_hub_seen(&state);
    let session_hint = extract_session_hint(request.headers());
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
    let mut invocation = match request::build_invocation_with_session(
        &config,
        &model,
        session_hint.as_deref(),
        parsed,
    ) {
        Ok(invocation) => invocation,
        Err(error) => return request_error_response(error),
    };
    let Some(provider) = state.provider.read().clone() else {
        return gemini_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Antigravity generation is not wired to a provider".into(),
        );
    };
    let cancellation = state.shutdown.child_token();
    let guard = CancelOnDrop(cancellation.clone());
    if let Some(store) = &state.store {
        if let Err(error) = crate::run::vision::prepare_for_request(
            store,
            provider.as_ref(),
            &invocation.call_id,
            &invocation.request.model,
            &mut invocation.request.history,
            &cancellation,
        )
        .await
        {
            return provider_error_response(&error);
        }
    }
    let provider_stream = provider.stream(invocation, cancellation);
    match action {
        // 先等第一个上游事件再决定响应头：鉴权/限流/上下文错误必须能用非 2xx
        // 状态码表达，而不是先发 200 再塞一个 502 的 SSE 帧。
        Action::Stream if sse => stream_response(provider_stream, guard).await,
        // Gemini REST 语义：没有 alt=sse 的流式接口返回 JSON 数组。
        Action::Stream => collected_stream_response(provider_stream, guard).await,
        _ => collected_response(provider_stream, guard).await,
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

async fn stream_response(
    mut provider_stream: crate::provider::ProviderStream,
    guard: CancelOnDrop,
) -> Response {
    // 只要没产出任何内容帧，就还有机会用非 2xx 表达失败；`Start`/`Usage` 这类
    // 无正文事件不能提前锁死 200，否则紧随其后的错误就只能塞进 SSE 里的 502 帧。
    let mut state = GeminiResponseState::new();
    let (initial_chunks, already_done) = loop {
        match provider_stream.next().await {
            Some(Ok(event)) => {
                let done = matches!(event, crate::provider::ModelEvent::Done(_));
                let mut chunks = state.apply(event);
                if done {
                    if let Some(chunk) = state.finish() {
                        chunks.push(chunk);
                    }
                    break (chunks, true);
                }
                if !chunks.is_empty() {
                    break (chunks, false);
                }
            }
            Some(Err(error)) => return provider_error_response(&error),
            None => {
                return provider_error_response(&crate::Error::Provider(
                    "provider stream ended without Done".into(),
                ))
            }
        }
    };
    let stream = async_stream::stream! {
        // 守卫随流一起存活：客户端断开时流被 drop，provider 立即收到取消。
        let _guard = guard;
        let mut state = state;
        for chunk in initial_chunks {
            yield Ok::<Bytes, std::io::Error>(sse_chunk(&chunk));
        }
        if already_done {
            return;
        }
        loop {
            match provider_stream.next().await {
                Some(Ok(event)) => {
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
                Some(Err(error)) => {
                    yield Ok::<Bytes, std::io::Error>(sse_error(&error));
                    return;
                }
                None => break,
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

async fn collected_response(
    mut provider_stream: crate::provider::ProviderStream,
    guard: CancelOnDrop,
) -> Response {
    let _guard = guard;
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
    guard: CancelOnDrop,
) -> Response {
    let _guard = guard;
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
    mark_hub_seen(state);
    let key = metadata_key(
        MetadataKind::Catalog,
        "cloud_code",
        &state.cloud_code,
        &request,
    );
    match forwarded_json(&state.cloud_code, request).await {
        Ok(mut doc) => {
            if !doc.is_object() {
                doc = json!({ "models": {} });
            } else if is_cacheable_metadata(key.kind, &doc) {
                state
                    .metadata_cache
                    .write()
                    .insert(key, doc.clone(), Instant::now());
            }
            apply_and_persist_catalog_models(state, &mut doc).await;
            Json(doc).into_response()
        }
        Err(ForwardedJsonError::InvalidRequest(message)) => bad_request(message),
        Err(ForwardedJsonError::UpstreamStatus(failure)) => {
            passthrough_upstream_error(*failure, "catalog")
        }
        Err(ForwardedJsonError::Degradable(error)) => {
            let cached = state.metadata_cache.write().get(&key, Instant::now());
            if let Some((mut doc, age_secs)) = cached {
                tracing::warn!(
                    %error,
                    age_secs,
                    "Antigravity catalog upstream unavailable; serving cached upstream snapshot with host models"
                );
                apply_and_persist_catalog_models(state, &mut doc).await;
                return degraded_cached(Json(doc).into_response(), age_secs);
            }
            tracing::warn!(
                %error,
                "Antigravity catalog upstream unavailable without cached snapshot; returning 502 so client retains built-in fallback"
            );
            degraded(gemini_error(
                StatusCode::BAD_GATEWAY,
                crate::error::redact(&format!(
                    "Antigravity catalog upstream unavailable: {error}"
                )),
            ))
        }
    }
}

fn mark_hub_seen(state: &GatewayState) {
    state
        .last_hub_seen_ms
        .store(crate::store::now_ms(), Ordering::Release);
}

fn extract_session_hint(headers: &axum::http::HeaderMap) -> Option<String> {
    for name in [
        "x-aicode-trajectory-id",
        "x-antigravity-session-id",
        "x-session-id",
    ] {
        if let Some(value) = headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_owned());
        }
    }
    None
}

/// 在请求透传给真实 Google 前剥离我们注入给 Hub 的占位 API Key (`haxsd-local`)，
/// 同时保留用户自己配置的真实密钥与其余 query 参数。
fn strip_placeholder_gemini_key(mut request: Request<Body>) -> Request<Body> {
    let is_placeholder_header = request
        .headers()
        .get("x-goog-api-key")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim() == host::GEMINI_API_KEY_PLACEHOLDER);
    if is_placeholder_header {
        request.headers_mut().remove("x-goog-api-key");
    }

    if let Some(query) = request.uri().query() {
        let mut kept = Vec::new();
        let mut changed = false;
        for pair in query.split('&') {
            if let Some((key, value)) = pair.split_once('=') {
                if key == "key" && value == host::GEMINI_API_KEY_PLACEHOLDER {
                    changed = true;
                    continue;
                }
            }
            if !pair.is_empty() {
                kept.push(pair);
            }
        }
        if changed {
            let path = request.uri().path().to_owned();
            let next = if kept.is_empty() {
                path
            } else {
                format!("{path}?{}", kept.join("&"))
            };
            if let Ok(uri) = next.parse::<Uri>() {
                *request.uri_mut() = uri;
            }
        }
    }
    request
}

async fn apply_and_persist_catalog_models(state: &GatewayState, doc: &mut Value) {
    let _persist = state.slot_persist_lock.lock().await;
    loop {
        let (revision, models) = {
            let catalog = state.catalog.read();
            (
                state.catalog_revision.load(Ordering::Acquire),
                catalog.models.clone(),
            )
        };
        let snapshot = {
            let mut slots = state.slots.lock();
            if state.catalog_revision.load(Ordering::Acquire) != revision {
                continue;
            }
            let before = slots.snapshot().clone();
            inject_models(doc, &models, &mut slots);
            (*slots.snapshot() != before).then(|| slots.snapshot().clone())
        };
        persist_slots_if_changed(state, snapshot).await;
        return;
    }
}

async fn persist_slots_if_changed(
    state: &GatewayState,
    updated_slots: Option<std::collections::BTreeMap<String, u32>>,
) {
    let (Some(store), Some(snapshot)) = (&state.store, updated_slots) else {
        return;
    };
    if let Err(error) = store.set_antigravity_slot_assignments(&snapshot).await {
        tracing::warn!(%error, "failed to persist Antigravity model slot assignments");
    }
}

async fn experiments_response(state: &Arc<GatewayState>, request: Request<Body>) -> Response {
    mark_hub_seen(state);
    let models = state.catalog.read().models.clone();
    let key = metadata_key(
        MetadataKind::Experiments,
        "cloud_code",
        &state.cloud_code,
        &request,
    );
    match forwarded_json(&state.cloud_code, request).await {
        Ok(mut doc) => {
            if !doc.is_object() {
                doc = json!({});
            } else if is_cacheable_metadata(key.kind, &doc) {
                state
                    .metadata_cache
                    .write()
                    .insert(key, doc.clone(), Instant::now());
            }
            inject_experiments(&mut doc, &models, true);
            Json(doc).into_response()
        }
        Err(ForwardedJsonError::InvalidRequest(message)) => bad_request(message),
        Err(ForwardedJsonError::UpstreamStatus(failure)) => {
            passthrough_upstream_error(*failure, "experiments")
        }
        Err(ForwardedJsonError::Degradable(error)) => {
            let cached = state.metadata_cache.write().get(&key, Instant::now());
            if let Some((mut doc, age_secs)) = cached {
                tracing::warn!(
                    %error,
                    age_secs,
                    "Antigravity experiments upstream unavailable; serving cached upstream snapshot with host roles"
                );
                inject_experiments(&mut doc, &models, true);
                return degraded_cached(Json(doc).into_response(), age_secs);
            }
            tracing::warn!(
                %error,
                "Antigravity experiments upstream unavailable without cached snapshot; returning 502"
            );
            degraded(gemini_error(
                StatusCode::BAD_GATEWAY,
                crate::error::redact(&format!(
                    "Antigravity experiments upstream unavailable: {error}"
                )),
            ))
        }
    }
}

async fn config_response(state: &Arc<GatewayState>, request: Request<Body>) -> Response {
    mark_hub_seen(state);
    let models = state.catalog.read().models.clone();
    let (upstream, upstream_slot) = if is_cloud_code_path(request.uri().path()) {
        (&state.cloud_code, "cloud_code")
    } else {
        (&state.ai_code, "ai_code")
    };
    let key = metadata_key(MetadataKind::Config, upstream_slot, upstream, &request);
    match forwarded_json(upstream, request).await {
        Ok(mut doc) => {
            if !doc.is_object() {
                doc = json!({});
            } else if is_cacheable_metadata(key.kind, &doc) {
                state
                    .metadata_cache
                    .write()
                    .insert(key, doc.clone(), Instant::now());
            }
            inject_ai_code_config(&mut doc, &models, true);
            Json(doc).into_response()
        }
        Err(ForwardedJsonError::InvalidRequest(message)) => bad_request(message),
        Err(ForwardedJsonError::UpstreamStatus(failure)) => {
            passthrough_upstream_error(*failure, "config")
        }
        Err(ForwardedJsonError::Degradable(error)) => {
            let cached = state.metadata_cache.write().get(&key, Instant::now());
            if let Some((mut doc, age_secs)) = cached {
                tracing::warn!(
                    %error,
                    age_secs,
                    "Antigravity config upstream unavailable; serving cached upstream snapshot with host roles"
                );
                inject_ai_code_config(&mut doc, &models, true);
                return degraded_cached(Json(doc).into_response(), age_secs);
            }
            tracing::warn!(
                %error,
                "Antigravity config upstream unavailable without cached snapshot; returning 502"
            );
            degraded(gemini_error(
                StatusCode::BAD_GATEWAY,
                crate::error::redact(&format!("Antigravity config upstream unavailable: {error}")),
            ))
        }
    }
}

/// 一份元数据请求的缓存键：文档、上游角色/基址与凭据都参与。
fn metadata_key(
    kind: MetadataKind,
    upstream_slot: &'static str,
    upstream: &Upstream,
    request: &Request<Body>,
) -> MetadataKey {
    MetadataKey {
        kind,
        upstream_slot,
        upstream_base: upstream.base().to_owned(),
        auth_fingerprint: auth_fingerprint(request.headers()),
    }
}

/// 降级响应的标记：它与普通降级只差一个"这份快照有多旧"。
///
/// `stale_at` 让界面与日志能判断"我看到的目录是几小时前的"，而不是把旧快照当成
/// 当前事实。
fn degraded_cached(mut response: Response, age_secs: u64) -> Response {
    response.headers_mut().insert(
        "x-haxsd-cache-age-sec",
        HeaderValue::from_str(&age_secs.to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("0")),
    );
    degraded(response)
}

fn bad_request(message: String) -> Response {
    gemini_error(
        StatusCode::BAD_REQUEST,
        format!("cannot read Antigravity request body: {message}"),
    )
}

/// 上游的 4xx 必须原样透传：401/403 是客户端登录态问题，伪装成 200 降级目录
/// 会让客户端把“未登录”表现成“没有可用模型”。
fn passthrough_upstream_error(failure: UpstreamFailure, label: &str) -> Response {
    let UpstreamFailure {
        status,
        headers,
        body,
    } = failure;
    tracing::warn!(
        status = status.as_u16(),
        kind = label,
        "Antigravity metadata upstream rejected the request; passing it through"
    );
    let mut response = Response::builder()
        .status(status)
        .body(Body::from(body))
        .unwrap_or_else(|error| {
            gemini_error(
                StatusCode::BAD_GATEWAY,
                format!("cannot build Antigravity response: {error}"),
            )
        });
    for (name, value) in headers.iter() {
        response.headers_mut().append(name.clone(), value.clone());
    }
    response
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
            if !response.status().is_success() {
                tracing::warn!(
                    method = %method,
                    path = %path_and_query,
                    status = response.status().as_u16(),
                    "Antigravity passthrough upstream returned non-success status"
                );
            }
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
        Err(error) => {
            let redacted =
                crate::error::redact(&format!("Antigravity upstream request failed: {error}"));
            tracing::warn!(
                method = %method,
                path = %path_and_query,
                error = %redacted,
                "Antigravity passthrough upstream failed"
            );
            gemini_error(StatusCode::BAD_GATEWAY, redacted)
        }
    }
}

/// 元数据转发的失败分类：请求本身坏了、上游明确拒绝、以及可以降级。
enum ForwardedJsonError {
    InvalidRequest(String),
    // 同 [ForwardJsonError]：错误变体装箱，不让每次 `Result<Value, _>` 都背着 130 字节。
    UpstreamStatus(Box<UpstreamFailure>),
    Degradable(String),
}

/// 转发并读取 JSON；失败由调用方按类别决定降级还是透传。
async fn forwarded_json(
    upstream: &Upstream,
    request: Request<Body>,
) -> std::result::Result<Value, ForwardedJsonError> {
    let method = request.method().clone();
    let headers = request.headers().clone();
    let path_and_query = request
        .uri()
        .path_and_query()
        .map(|value| value.as_str().to_owned())
        .unwrap_or_else(|| request.uri().path().to_owned());
    let body = axum::body::to_bytes(request.into_body(), MAX_BODY_BYTES)
        .await
        .map_err(|error| ForwardedJsonError::InvalidRequest(error.to_string()))?;
    upstream
        .forward_json(&method, &path_and_query, &headers, body)
        .await
        .map_err(|error| match error {
            ForwardJsonError::UpstreamStatus(failure) => {
                ForwardedJsonError::UpstreamStatus(failure)
            }
            ForwardJsonError::Transport(message) => ForwardedJsonError::Degradable(message),
        })
}

fn degraded(mut response: Response) -> Response {
    response.headers_mut().insert(
        "x-haxsd-degraded",
        HeaderValue::from_static("upstream-unavailable"),
    );
    response
}

/// HTTP 状态 → Gemini 协议状态名。
///
/// 客户端按 `status` 分支处理错误；`canonical_reason()` 给出的 "Bad Request"、
/// "Service Unavailable" 这类英文句子不是协议状态名，它认不出来。同一份代码里
/// `response::GeminiErrorResponse` 已经用协议名，这里保持一致。
fn gemini_status(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "INVALID_ARGUMENT",
        StatusCode::UNAUTHORIZED => "UNAUTHENTICATED",
        StatusCode::FORBIDDEN => "PERMISSION_DENIED",
        StatusCode::NOT_FOUND => "NOT_FOUND",
        StatusCode::TOO_MANY_REQUESTS => "RESOURCE_EXHAUSTED",
        StatusCode::NOT_IMPLEMENTED => "UNIMPLEMENTED",
        StatusCode::BAD_GATEWAY => "BAD_GATEWAY",
        StatusCode::SERVICE_UNAVAILABLE => "UNAVAILABLE",
        StatusCode::INTERNAL_SERVER_ERROR => "INTERNAL",
        _ => "UNKNOWN",
    }
}

fn gemini_error(status: StatusCode, message: String) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "code": status.as_u16(),
                "message": message,
                "status": gemini_status(status),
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
        let base = fake_upstream().await;
        let gateway = AntigravityGateway::for_test(
            AntigravityCatalog {
                models: vec![model("aaa", "Model A"), model("bbb", "Model B")],
                configs: Vec::new(),
            },
            &base,
        );
        let (status, first) = post(&gateway, "/v1internal:fetchAvailableModels").await;
        assert_eq!(status, StatusCode::OK);
        let models = first["models"].as_object().unwrap();
        for key in [
            "gemini-native",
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
        let base = fake_upstream().await;
        let gateway = AntigravityGateway::for_test(
            AntigravityCatalog {
                models: vec![model("aaa", "Model A"), model("bbb", "Model B")],
                configs: Vec::new(),
            },
            &base,
        );
        let (status, experiments) = post(&gateway, "/v1internal:listExperiments").await;
        assert_eq!(status, StatusCode::OK);
        let roles_flag = experiments["flags"]
            .as_array()
            .unwrap()
            .iter()
            .find(|flag| flag["name"] == "orchestrator-model-roles")
            .unwrap();
        let raw = roles_flag["stringValue"].as_str().unwrap();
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
        let roles_flag = config["experimentConfig"]["experimentFlags"]
            .as_array()
            .unwrap()
            .iter()
            .find(|flag| flag["name"] == "orchestrator-model-roles")
            .unwrap();
        let raw = roles_flag["stringValue"].as_str().unwrap();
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
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            response.headers()["x-haxsd-degraded"],
            "upstream-unavailable"
        );
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], 502);
        assert_eq!(body["error"]["status"], "BAD_GATEWAY");
    }

    #[tokio::test]
    async fn replacing_the_catalog_keeps_the_slot_registry() {
        let base = fake_upstream().await;
        let gateway = AntigravityGateway::for_test(catalog_only(), &base);
        let (_, first) = post(&gateway, "/v1internal:fetchAvailableModels").await;
        gateway.set_catalog(AntigravityCatalog::default());
        let (_, empty) = post(&gateway, "/v1internal:fetchAvailableModels").await;
        assert!(empty["models"]["gemini-native"].is_object());
        assert!(empty["models"].get("haxsd/aaa-high").is_none());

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

    /// 启动一个按状态码回应的假上游，用于验证元数据请求的透传/降级分支。
    async fn status_upstream(status: StatusCode, body: &'static str) -> String {
        // 捕获式闭包不实现 axum 的 Handler；包一层 async fn 才是合法 handler。
        async fn handler(
            request: Request<Body>,
            status: StatusCode,
            body: &'static str,
        ) -> Response {
            let _ = request;
            let mut response = Response::new(Body::from(body));
            *response.status_mut() = status;
            response.headers_mut().insert(
                "x-upstream-marker",
                HeaderValue::from_static("upstream-value"),
            );
            response
        }
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let router = Router::new().fallback(move |request: Request<Body>| async move {
                handler(request, status, body).await
            });
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn metadata_upstream_client_errors_are_passed_through_verbatim() {
        let upstream = status_upstream(
            StatusCode::UNAUTHORIZED,
            r#"{"error":{"message":"login required"}}"#,
        )
        .await;
        let gateway = AntigravityGateway::for_test(catalog_only(), &upstream);
        let response = send(
            &gateway,
            Method::POST,
            "/v1internal:fetchAvailableModels",
            None,
            "{}",
        )
        .await;
        // 401 必须原样透传：伪装成 200 降级目录会让客户端把“未登录”看成“没有模型”。
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers()["x-upstream-marker"],
            "upstream-value",
            "上游响应头要一起透传"
        );
        assert!(
            response.headers().get("x-haxsd-degraded").is_none(),
            "透传分支不能标记降级"
        );
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("login required"));
    }

    #[tokio::test]
    async fn metadata_upstream_server_errors_degrade_to_the_host_catalog() {
        let upstream = status_upstream(StatusCode::SERVICE_UNAVAILABLE, "upstream down").await;
        let gateway = AntigravityGateway::for_test(catalog_only(), &upstream);
        let response = send(
            &gateway,
            Method::POST,
            "/v1internal:fetchAvailableModels",
            None,
            "{}",
        )
        .await;
        // 冷启动无官方缓存时禁止回 200 空壳，以免客户端把仅宿主条目当成权威目录。
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            response.headers()["x-haxsd-degraded"],
            "upstream-unavailable"
        );
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], 502);
        assert_eq!(body["error"]["status"], "BAD_GATEWAY");
    }

    #[tokio::test]
    async fn metadata_reuses_cached_upstream_snapshot_when_upstream_later_fails() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let healthy = Arc::new(AtomicBool::new(true));
        let flag = healthy.clone();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let router = Router::new().fallback(move |request: Request<Body>| {
                let flag = flag.clone();
                async move {
                    if !flag.load(Ordering::SeqCst) {
                        return (StatusCode::SERVICE_UNAVAILABLE, "upstream down").into_response();
                    }
                    match request.uri().path() {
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
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            });
            let _ = axum::serve(listener, router).await;
        });

        let gateway = AntigravityGateway::for_test(catalog_only(), &format!("http://{address}"));
        let (catalog_status, _) = post(&gateway, "/v1internal:fetchAvailableModels").await;
        assert_eq!(catalog_status, StatusCode::OK);
        let (exp_status, _) = post(&gateway, "/v1internal:listExperiments").await;
        assert_eq!(exp_status, StatusCode::OK);

        healthy.store(false, Ordering::SeqCst);

        let catalog_res = send(
            &gateway,
            Method::POST,
            "/v1internal:fetchAvailableModels",
            None,
            "{}",
        )
        .await;
        assert_eq!(catalog_res.status(), StatusCode::OK);
        assert_eq!(
            catalog_res.headers()["x-haxsd-degraded"],
            "upstream-unavailable"
        );
        let catalog_bytes = to_bytes(catalog_res.into_body(), usize::MAX).await.unwrap();
        let catalog_body: Value = serde_json::from_slice(&catalog_bytes).unwrap();
        assert!(catalog_body["models"]["gemini-native"].is_object());
        assert!(catalog_body["models"]["haxsd/aaa-high"].is_object());

        let exp_res = send(
            &gateway,
            Method::POST,
            "/v1internal:listExperiments",
            None,
            "{}",
        )
        .await;
        assert_eq!(exp_res.status(), StatusCode::OK);
        assert_eq!(
            exp_res.headers()["x-haxsd-degraded"],
            "upstream-unavailable"
        );
        let exp_bytes = to_bytes(exp_res.into_body(), usize::MAX).await.unwrap();
        let exp_body: Value = serde_json::from_slice(&exp_bytes).unwrap();
        let flags = exp_body["flags"].as_array().unwrap();
        assert!(flags.iter().any(|entry| entry["name"] == "native-flag"));
        assert!(flags
            .iter()
            .any(|entry| entry["name"] == "orchestrator-model-roles"));
    }

    #[tokio::test]
    async fn google_rpc_service_paths_are_proxied_instead_of_404() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let router = Router::new().fallback(|request: Request<Body>| async move {
                Json(json!({ "seenPath": request.uri().path() }))
            });
            let _ = axum::serve(listener, router).await;
        });

        let gateway = AntigravityGateway::for_test(catalog_only(), &format!("http://{address}"));
        for path in [
            "/google.internal.cloud.code.v1internal.CloudCode/LoadCodeAssist",
            "/google.gca.aicode.v1main.PredictionService/Generate",
        ] {
            let response = send(&gateway, Method::POST, path, None, "{}").await;
            assert_eq!(response.status(), StatusCode::OK, "path={path}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["seenPath"], path);
        }
    }

    /// 切换账号（不同的 `Authorization`）后，前一个账号的快照不能拿来兜底新账号。
    #[tokio::test]
    async fn metadata_snapshots_do_not_leak_across_accounts() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let healthy = Arc::new(AtomicBool::new(true));
        let flag = healthy.clone();
        async fn handler(request: Request<Body>, flag: Arc<AtomicBool>) -> Response {
            if !flag.load(Ordering::SeqCst) {
                return (StatusCode::SERVICE_UNAVAILABLE, "upstream down").into_response();
            }
            let auth = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            Json(json!({
                "models": { "gemini-native": { "model": "MODEL", "seenAuthorization": auth } }
            }))
            .into_response()
        }
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let router = Router::new()
                .fallback(move |request: Request<Body>| handler(request, flag.clone()));
            let _ = axum::serve(listener, router).await;
        });

        let gateway = AntigravityGateway::for_test(catalog_only(), &format!("http://{address}"));
        let first = send(
            &gateway,
            Method::POST,
            "/v1internal:fetchAvailableModels",
            Some("Bearer account-a"),
            "{}",
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);

        healthy.store(false, Ordering::SeqCst);

        // 同一个账号：允许降级到自己的快照。
        let same = send(
            &gateway,
            Method::POST,
            "/v1internal:fetchAvailableModels",
            Some("Bearer account-a"),
            "{}",
        )
        .await;
        assert_eq!(same.status(), StatusCode::OK);
        assert_eq!(same.headers()["x-haxsd-degraded"], "upstream-unavailable");
        assert!(
            same.headers().get("x-haxsd-cache-age-sec").is_some(),
            "降级快照必须带年龄头"
        );

        // 换了账号：不能让新账号拿到前一个账号的目录。
        let switched = send(
            &gateway,
            Method::POST,
            "/v1internal:fetchAvailableModels",
            Some("Bearer account-b"),
            "{}",
        )
        .await;
        assert_eq!(switched.status(), StatusCode::BAD_GATEWAY);
    }

    /// CloudCode 与 AICode 的 `fetchConfig` 是两个端点，不能互相顶替。
    #[tokio::test]
    async fn config_snapshots_are_isolated_per_upstream() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let healthy = Arc::new(AtomicBool::new(true));
        let flag = healthy.clone();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let router = Router::new().fallback(move |request: Request<Body>| {
                let flag = flag.clone();
                async move {
                    if !flag.load(Ordering::SeqCst) {
                        return (StatusCode::SERVICE_UNAVAILABLE, "upstream down").into_response();
                    }
                    Json(json!({ "seenPath": request.uri().path() })).into_response()
                }
            });
            let _ = axum::serve(listener, router).await;
        });

        let gateway = AntigravityGateway::for_test(catalog_only(), &format!("http://{address}"));
        for path in ["/v1internal:fetchConfig", "/v1alpha:fetchConfig"] {
            let response = send(&gateway, Method::POST, path, None, "{}").await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }

        healthy.store(false, Ordering::SeqCst);

        for path in ["/v1internal:fetchConfig", "/v1alpha:fetchConfig"] {
            let response = send(&gateway, Method::POST, path, None, "{}").await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["seenPath"], path, "每个上游必须用自己的快照: {path}");
        }
    }

    /// 空对象不是快照：上游回 `{}` 时不能把\"没有模型\"存成权威目录。
    #[tokio::test]
    async fn empty_metadata_documents_are_never_cached() {
        let mut cache = MetadataCache::new();
        let key = |kind| MetadataKey {
            kind,
            upstream_slot: "cloud_code",
            upstream_base: "https://example.test".into(),
            auth_fingerprint: "anonymous".into(),
        };
        let now = Instant::now();
        assert!(!cache.insert(key(MetadataKind::Config), json!({}), now));
        assert!(!cache.insert(key(MetadataKind::Experiments), json!({}), now));
        assert!(!cache.insert(key(MetadataKind::Catalog), json!({ "models": {} }), now));
        assert!(!cache.insert(key(MetadataKind::Catalog), json!({ "other": true }), now));
        assert!(cache.insert(key(MetadataKind::Experiments), json!({ "flags": [] }), now));
        // 过期之后不再命中。
        let later = now + METADATA_CACHE_TTL;
        assert!(cache.get(&key(MetadataKind::Experiments), later).is_none());
    }

    /// 缓存有上限：大条目不会进缓存，条目数也会被压到预算内。
    #[tokio::test]
    async fn oversized_metadata_entries_are_rejected() {
        let mut cache = MetadataCache::new();
        let now = Instant::now();
        let huge = json!({ "blob": "x".repeat(METADATA_CACHE_MAX_ENTRY_BYTES + 1) });
        assert!(!cache.insert(
            MetadataKey {
                kind: MetadataKind::Experiments,
                upstream_slot: "cloud_code",
                upstream_base: "https://example.test".into(),
                auth_fingerprint: "anonymous".into(),
            },
            huge,
            now
        ));
        for index in 0..(METADATA_CACHE_MAX_ENTRIES + 4) {
            cache.insert(
                MetadataKey {
                    kind: MetadataKind::Config,
                    upstream_slot: "cloud_code",
                    upstream_base: format!("https://example.test/{index}"),
                    auth_fingerprint: "anonymous".into(),
                },
                json!({ "index": index }),
                now,
            );
        }
        assert!(cache.entries.len() <= METADATA_CACHE_MAX_ENTRIES);
        assert!(cache.total_bytes <= METADATA_CACHE_MAX_TOTAL_BYTES);
    }

    #[tokio::test]
    async fn unreadable_inbound_bodies_are_rejected_instead_of_degraded() {
        let gateway = gateway();
        let request = Request::builder()
            .method(Method::POST)
            .uri("/v1internal:fetchAvailableModels")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from_stream(futures_util::stream::once(async {
                Err::<Bytes, std::io::Error>(std::io::Error::other("broken upload"))
            })))
            .unwrap();
        let response = gateway.router().oneshot(request).await.unwrap();
        // 读体失败是客户端自己的问题，降级成 200 会让客户端以为请求成功。
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["status"], "INVALID_ARGUMENT");
    }

    #[tokio::test]
    async fn a_preamble_event_does_not_lock_the_stream_to_200() {
        // Start 没有任何正文：先发 200 再在 SSE 里塞错误帧，客户端只能看到“空回复”。
        let gateway = scripted_gateway(vec![
            Ok(ModelEvent::Start {
                model_call_id: "call-1".into(),
            }),
            Err(upstream_error(429)),
        ]);
        let (status, body) = send_json(
            &gateway,
            "/v1beta/models/abc:streamGenerateContent?alt=sse",
            text_request(),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"]["code"], 429);
    }

    /// 记录 provider 收到的取消令牌，用来断言客户端断开时取消真的传播下去。
    struct CancelProbe {
        seen: Arc<tokio::sync::Mutex<Option<CancellationToken>>>,
    }

    impl Provider for CancelProbe {
        fn stream(
            &self,
            _invocation: ModelInvocation,
            cancellation: CancellationToken,
        ) -> ProviderStream {
            let seen = self.seen.clone();
            tokio::spawn(async move {
                *seen.lock().await = Some(cancellation);
            });
            // 先吐一个内容块把响应锁进 200 的流式分支，再永不结束：
            // 只有取消才能让它退出，模拟真实的长生成。
            Box::pin(
                futures_util::stream::iter([Ok(ModelEvent::TextDelta("hi".into()))])
                    .chain(futures_util::stream::pending()),
            )
        }
    }

    #[tokio::test]
    async fn dropping_the_response_stream_cancels_the_provider() {
        let seen = Arc::new(tokio::sync::Mutex::new(None));
        let catalog = AntigravityCatalog::from_configs(&[test_config("abc", "Model A")], &[]);
        let gateway = AntigravityGateway::for_test(catalog, OFFLINE)
            .with_provider(Arc::new(CancelProbe { seen: seen.clone() }));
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
        // 客户端中途断开：响应被丢掉，守卫 drop → 取消 token 生效。
        drop(response);
        for _ in 0..100 {
            if let Some(token) = seen.lock().await.as_ref() {
                assert!(token.is_cancelled(), "客户端断开后必须取消 provider");
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("provider 没有收到取消令牌");
    }

    #[tokio::test]
    async fn passthrough_strips_placeholder_gemini_key_only() {
        let req_with_placeholder = Request::builder()
            .method(Method::POST)
            .uri("/v1beta/models/gemini-2.5-pro:generateContent?key=haxsd-local&alt=sse")
            .header("x-goog-api-key", host::GEMINI_API_KEY_PLACEHOLDER)
            .body(Body::empty())
            .unwrap();
        let stripped = strip_placeholder_gemini_key(req_with_placeholder);
        assert!(stripped.headers().get("x-goog-api-key").is_none());
        assert_eq!(stripped.uri().query(), Some("alt=sse"));

        let req_with_real_key = Request::builder()
            .method(Method::POST)
            .uri("/v1beta/models/gemini-2.5-pro:generateContent?key=AIzaRealKey")
            .header("x-goog-api-key", "AIzaRealKey")
            .body(Body::empty())
            .unwrap();
        let preserved = strip_placeholder_gemini_key(req_with_real_key);
        assert_eq!(preserved.headers()["x-goog-api-key"], "AIzaRealKey");
        assert_eq!(preserved.uri().query(), Some("key=AIzaRealKey"));
    }

    #[tokio::test]
    async fn tracks_hub_activity_without_counting_healthz() {
        let base = fake_upstream().await;
        let gateway = AntigravityGateway::for_test(catalog_only(), &base);
        assert_eq!(gateway.last_hub_seen_ms(), None);

        let _ = gateway
            .router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(gateway.last_hub_seen_ms(), None);

        let _ = post(&gateway, "/v1internal:fetchAvailableModels").await;
        assert!(gateway.last_hub_seen_ms().is_some());
    }
}
