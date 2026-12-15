//! Loopback-only Devin Connect gateway.
//!
//! This listener is intentionally separate from the Cursor listener. It is
//! disabled by default and only reads the persisted Devin binding table when
//! it is explicitly enabled.

use std::{
    collections::HashSet,
    future::IntoFuture,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{header, Method, Response, StatusCode},
    middleware::{self, Next},
    response::IntoResponse,
    routing::{any, get},
    Router,
};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde::Serialize;
use tokio::net::TcpListener;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::{
    network::{NetworkClients, OutboundClient},
    provider::{ModelEvent, Provider},
    store::Store,
    Error, Result,
};

use super::{
    assignment::{assignment_token_response, find_model_reference, AssignmentSessions},
    catalog,
    directory::{is_native_model_uid, native_entries},
    host_config::DevinHostPorts,
    request::{parse_chat_request, to_invocation},
    response::{finish, stream_event, ResponseState},
    team_settings, user_status,
    wire::{self, ConnectError, MAX_BODY_SIZE},
    DevinModelBinding, DevinSettings,
};

const TOKEN_HEADER: &str = "x-devin-router-token";
/// The three loopback ports a running gateway holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct DevinBoundPorts {
    pub api: u16,
    pub inference: u16,
    pub local_api: u16,
}

impl DevinBoundPorts {
    pub fn contains(&self, port: u16) -> bool {
        port == self.api || port == self.inference || port == self.local_api
    }
}

/// 写入 Devin 设置前的准入检查：设置会把客户端指向 API 与推理两个端口，而网关只在
/// 启动时绑一次端口。写下去之前必须确认它真的在这两个端口上监听，否则客户端
/// 从下一个请求起全部打到没人应答的端口，界面却只显示"已保存、等重启"。
///
/// `bound` 来自 `DevinListening::bound_ports()`（control 侧持有同一个句柄）。
pub fn ensure_host_ports_listening(
    ports: DevinHostPorts,
    bound: Option<DevinBoundPorts>,
) -> Result<()> {
    let Some(bound) = bound else {
        return Err(Error::Config(
            "the Devin gateway is not listening yet; enable it and restart haxsd byok so it binds \
             the configured ports before writing Devin settings"
                .into(),
        ));
    };
    if bound.api != ports.api_port
        || bound.inference != ports.inference_port
        || ports
            .local_api_port
            .is_some_and(|port| port != bound.local_api)
    {
        let local = ports
            .local_api_port
            .map(|port| port.to_string())
            .unwrap_or_else(|| "unchanged".into());
        return Err(Error::Config(format!(
            "the Devin gateway is listening on {} / {} / {}, not on the configured {} / {} / {}; \
             restart haxsd byok so it binds the saved ports before writing Devin settings",
            bound.api,
            bound.inference,
            bound.local_api,
            ports.api_port,
            ports.inference_port,
            local,
        )));
    }
    Ok(())
}

fn is_model_catalog_method(method: &str) -> bool {
    matches!(
        method,
        "GetCascadeModelConfigs"
            | "GetCascadeModelConfigsForSite"
            | "GetCommandModelConfigs"
            | "GetCommandModelConfigsForSite"
            | "GetCliModelConfigs"
            | "GetCliModelConfigsForSite"
    )
}

fn catalog_has_default_override(method: &str) -> bool {
    matches!(method, "GetCascadeModelConfigs" | "GetCliModelConfigs")
}

fn is_locally_answered_capacity_method(method: &str) -> bool {
    matches!(
        method,
        "CheckChatCapacity" | "CheckUserMessageRateLimit" | "GetModelStatuses"
    )
}

/// Tracks whether the gateway is currently accepting requests, and on which ports.
/// The management UI must ask the server instead of probing the ports from the
/// browser: those ports serve a different origin and answer no CORS request, so a
/// browser probe would report a healthy gateway as unreachable. Saving Devin
/// settings also reads the bound ports: a port this process already holds is ours,
/// not a conflict, and must not be reported as one.
#[derive(Clone, Default)]
pub struct DevinListening {
    ports: Arc<parking_lot::RwLock<Option<DevinBoundPorts>>>,
    assignments: Arc<parking_lot::RwLock<Option<Arc<AssignmentSessions>>>>,
}

impl DevinListening {
    pub fn is_listening(&self) -> bool {
        self.bound_ports().is_some()
    }

    /// The ports the gateway holds right now; `None` while it is not serving.
    pub fn bound_ports(&self) -> Option<DevinBoundPorts> {
        *self.ports.read()
    }

    /// 配置或模型家族变更后清空内存中的 harness 映射缓存，避免下一次目录刷新前继续沿用旧映射。
    pub fn invalidate_harnesses(&self) {
        if let Some(assignments) = self.assignments.read().as_ref() {
            assignments.clear_harnesses();
        }
    }

    fn set(&self, ports: Option<DevinBoundPorts>) {
        *self.ports.write() = ports;
    }

    fn attach_assignments(&self, assignments: Option<Arc<AssignmentSessions>>) {
        *self.assignments.write() = assignments;
    }
}

#[derive(Clone)]
pub struct DevinGateway {
    store: Store,
    provider: Arc<dyn Provider>,
    clients: NetworkClients,
    listening: DevinListening,
}

#[derive(Clone)]
struct GatewayState {
    store: Store,
    provider: Arc<dyn Provider>,
    assignments: Arc<AssignmentSessions>,
    /// Provides the client for upstream forwarding. Resolved per request rather
    /// than captured once, so a proxy change reaches this hop too; the client
    /// itself is pooled and cached, so this is a cheap read.
    clients: NetworkClients,
}

impl DevinGateway {
    pub fn new(store: Store, provider: Arc<dyn Provider>, clients: NetworkClients) -> Self {
        Self {
            store,
            provider,
            clients,
            listening: DevinListening::default(),
        }
    }

    /// A handle the management API reads to answer whether the ports are open.
    pub fn listening(&self) -> DevinListening {
        self.listening.clone()
    }

    pub async fn serve(self, shutdown: CancellationToken) -> Result<()> {
        let settings = self.store.devin_settings().await?;
        if !settings.enabled {
            tracing::debug!("Devin gateway is disabled; no Devin ports will be opened");
            shutdown.cancelled().await;
            return Ok(());
        }

        // The response body is forwarded exactly as it arrives, so the client of
        // this hop has to decode nothing on our behalf and no automatic
        // decompression may rewrite it — `devin_client` builds it that way. It is
        // resolved once here only so that a broken proxy configuration fails at
        // startup rather than on the first sign-in; requests resolve it again, so
        // a later proxy change is picked up.
        self.clients.devin_client().await.map_err(|error| {
            Error::Config(format!("Devin upstream client could not be built: {error}"))
        })?;

        let assignments = Arc::new(AssignmentSessions::new());
        let state = GatewayState {
            store: self.store,
            provider: self.provider,
            assignments: Arc::clone(&assignments),
            clients: self.clients,
        };
        let router = Self::router(&state);

        let api_listener = bind(settings.api_port).await?;
        let inference_listener = bind(settings.inference_port).await?;
        let local_listener = bind(settings.local_api_port).await?;
        tracing::info!(
            api_port = settings.api_port,
            inference_port = settings.inference_port,
            local_api_port = settings.local_api_port,
            "Devin gateway listening on loopback"
        );

        let api = axum::serve(api_listener, router.clone()).into_future();
        let inference = axum::serve(inference_listener, router.clone()).into_future();
        let local = axum::serve(local_listener, router).into_future();
        tokio::pin!(api, inference, local);
        // The ports are bound, so from here on the management API must report them
        // as open — and a settings save must recognize them as this process's own —
        // until this task returns for any reason.
        self.listening.attach_assignments(Some(assignments));
        self.listening.set(Some(DevinBoundPorts {
            api: settings.api_port,
            inference: settings.inference_port,
            local_api: settings.local_api_port,
        }));
        let result = tokio::select! {
            result = &mut api => result.map_err(Error::Io),
            result = &mut inference => result.map_err(Error::Io),
            result = &mut local => result.map_err(Error::Io),
            _ = shutdown.cancelled() => Ok(()),
        };
        self.listening.attach_assignments(None);
        self.listening.set(None);
        result
    }

    /// The HTTP surface shared by all three listeners. Kept separate from
    /// `serve` so the request wiring can be exercised without binding ports.
    fn router(state: &GatewayState) -> Router {
        Router::new()
            .route("/health", get(health))
            .fallback(any(handle_request))
            .with_state(state.clone())
            // 只服务本机客户端：浏览器跨站页面能用"简单请求"（表单 POST、无预检）触发
            // AssignModel / GetChatMessage，必须在进 handler 前按 Origin 拒绝。
            .layer(middleware::from_fn(reject_cross_site_request))
    }
}

/// Devin 网关的来源准入（见 `router` 上的说明）。
async fn reject_cross_site_request(request: Request<Body>, next: Next) -> Response<Body> {
    if cross_site_request(request.headers()) {
        tracing::warn!(
            path = request.uri().path(),
            "rejected a cross-site request to the Devin gateway"
        );
        return plain_error(
            StatusCode::FORBIDDEN,
            "cross-site requests are not served by the Devin gateway",
        );
    }
    next.run(request).await
}

fn cross_site_request(headers: &axum::http::HeaderMap) -> bool {
    if headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("cross-site"))
    {
        return true;
    }
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        // 本机 Electron/CLI 的请求不带 Origin；放行。
        return false;
    };
    !is_local_origin(origin)
}

/// 允许的页面来源：Tauri/VS Code 的 webview 自有来源与任何回环地址。
fn is_local_origin(origin: &str) -> bool {
    let origin = origin.trim();
    if origin.eq_ignore_ascii_case("tauri://localhost")
        || origin.eq_ignore_ascii_case("http://tauri.localhost")
    {
        return true;
    }
    let Ok(parsed) = reqwest::Url::parse(origin) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(host)) => {
            host.eq_ignore_ascii_case("localhost") || host.eq_ignore_ascii_case("tauri.localhost")
        }
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

async fn bind(port: u16) -> Result<TcpListener> {
    TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .map_err(Error::Io)
}

async fn health() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        r#"{"ok":true,"service":"devin"}"#,
    )
}

fn request_enveloped(parts: &axum::http::request::Parts) -> bool {
    // Before decoding (disabled gateway, body/read or forwarding failure), the
    // advertised transport and the known streaming method are all we have.
    parts.uri.path().rsplit('/').next() == Some("GetChatMessage")
        || parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| {
                value
                    .trim()
                    .eq_ignore_ascii_case("application/connect+proto")
            })
}

async fn handle_request(
    State(state): State<GatewayState>,
    request: Request<Body>,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let enveloped = request_enveloped(&parts);
    if parts.method != Method::POST {
        return plain_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "Devin gateway accepts POST only",
        );
    }
    let method = parts.uri.path().rsplit('/').next().unwrap_or_default();

    let settings = match state.store.devin_settings().await {
        Ok(settings) => settings,
        Err(error) => {
            return protocol_error(
                enveloped,
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
            )
        }
    };
    if !settings.enabled {
        return connect_error_response(
            enveloped,
            StatusCode::SERVICE_UNAVAILABLE,
            "failed_precondition",
            "Devin gateway is disabled",
        );
    }

    if matches!(method, "GetUserStatus" | "GetCliTeamSettings") || is_model_catalog_method(method) {
        tracing::debug!(method, "Devin native model configuration requested");
        let entries = match state.store.models().await {
            Ok(models) => native_entries(&settings, &models),
            Err(error) => Err(error),
        };
        match entries {
            Ok(entries) if !entries.is_empty() => {
                let method = method.to_owned();
                return forward_native_model_config(
                    &state, &settings, parts, body, &entries, &method,
                )
                .await;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    "cannot build Devin native model entries; forwarding user status unchanged"
                );
            }
        }
        if is_model_catalog_method(method) {
            return forward_upstream(&state, &settings, parts, body, enveloped).await;
        }
    }

    // Sign-in, account state, registration and everything else the client needs
    // from its own service travels upstream untouched. Only model traffic is
    // answered here, which is what makes a real account usable behind this
    // gateway at all. `AssignModel` belongs to that model traffic: it hands the
    // client the session token this gateway issues for a mapped model UID.
    if !matches!(method, "GetChatMessage" | "AssignModel")
        && !is_model_catalog_method(method)
        && !is_locally_answered_capacity_method(method)
    {
        return forward_upstream(&state, &settings, parts, body, enveloped).await;
    }
    let mut candidates = settings
        .bindings
        .iter()
        .filter(|binding| binding.enabled)
        .map(|binding| binding.model_uid.clone())
        .collect::<HashSet<_>>();
    if settings
        .bindings
        .iter()
        .any(|binding| binding.enabled && is_native_model_uid(&binding.model_uid))
    {
        let models = match state.store.models().await {
            Ok(models) => models,
            Err(error) => {
                return protocol_error(
                    enveloped,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    error.to_string(),
                )
            }
        };
        match native_entries(&settings, &models) {
            Ok(entries) => candidates.extend(entries.into_iter().map(|entry| entry.uid)),
            Err(error) => {
                return protocol_error(enveloped, StatusCode::BAD_REQUEST, error.to_string())
            }
        }
    }
    // 一条启用绑定都没有时目录不是我们的东西：本地目录会是空的，而客户端只认这
    // 一份 RPC 的结果，空目录会把它原本的官方模型列表整个顶掉。这时把请求交给
    // 上游，与其它非模型流量同一条路径——"只答我们拥有的那部分"才是这里的取舍。
    if (is_model_catalog_method(method) || is_locally_answered_capacity_method(method))
        && candidates.is_empty()
    {
        return forward_upstream(&state, &settings, parts, body, enveloped).await;
    }

    let content_encoding = parts
        .headers
        .get(header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok());
    let connect_content_encoding = parts
        .headers
        .get("connect-content-encoding")
        .and_then(|value| value.to_str().ok());
    let body = match to_bytes(body, MAX_BODY_SIZE + 5).await {
        Ok(body) => body,
        Err(error) => {
            return protocol_error(enveloped, StatusCode::PAYLOAD_TOO_LARGE, error.to_string())
        }
    };
    // 响应封装照请求本身体判定，而"请求是不是 Connect 信封"只有解码后才知道：请求体
    // 可能是 gzip 的，拿压缩字节去嗅探必然误判，客户端会拿到裸 proto 响应。
    let unwrapped = match wire::unwrap_request(&body, content_encoding, connect_content_encoding) {
        Ok(unwrapped) => unwrapped,
        Err(error) => {
            // 真实的 Devin 客户端和本地探针在压缩层上不完全一致。失败时记录足以区分
            // "HTTP 整个 body 压缩" 与 "Connect 帧内 payload 压缩" 的摘要，但不记录
            // Authorization，也不把可能含提示词的完整 body 写进日志。
            let prefix_len = body.len().min(16);
            tracing::warn!(
                method,
                body_len = body.len(),
                body_prefix = %hex::encode(&body[..prefix_len]),
                content_encoding = ?parts.headers.get(header::CONTENT_ENCODING),
                connect_content_encoding = ?parts.headers.get("connect-content-encoding"),
                content_type = ?parts.headers.get(header::CONTENT_TYPE),
                "cannot unwrap Devin request"
            );
            return protocol_error(enveloped, StatusCode::BAD_REQUEST, error.to_string());
        }
    };
    let enveloped = enveloped || unwrapped.enveloped;
    let payload = unwrapped.payload;

    let fields = match wire::parse_fields(&payload) {
        Ok(fields) => fields,
        Err(error) => return protocol_error(enveloped, StatusCode::BAD_REQUEST, error.to_string()),
    };
    let session_id = if method == "GetChatMessage" {
        match super::request::string_field(&fields, 28) {
            Ok(session_id) => session_id,
            Err(error) => {
                return protocol_error(enveloped, StatusCode::BAD_REQUEST, error.to_string())
            }
        }
    } else {
        String::new()
    };
    let is_compaction = method == "GetChatMessage"
        && super::request::string_field(&fields, 21).is_ok_and(|uid| uid == "compactor");
    let inherited = if is_compaction {
        match state.store.devin_session_model(&session_id).await {
            Ok(Some(selection)) => Some(selection),
            Ok(None) => {
                return forward_upstream(&state, &settings, parts, Body::from(body), enveloped)
                    .await;
            }
            Err(error) => {
                return protocol_error(
                    enveloped,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    error.to_string(),
                )
            }
        }
    } else {
        None
    };
    let model_field = match method {
        "AssignModel" => Some(2),
        "GetChatMessage" => Some(21),
        "CheckChatCapacity" | "CheckUserMessageRateLimit" => Some(3),
        _ => None,
    };
    let body_assignment_uid = if method == "GetChatMessage" {
        wire::first_field(&fields, 26).and_then(|field| match &field.value {
            wire::FieldValue::Bytes(value) => std::str::from_utf8(value)
                .ok()
                .and_then(|token| state.assignments.uid_for_token(token)),
            _ => None,
        })
    } else {
        None
    };
    let identity_fields = fields
        .into_iter()
        .filter(|field| {
            Some(field.number) == model_field || (method == "GetChatMessage" && field.number == 26)
        })
        .map(|field| match &inherited {
            Some(selection) if field.number == 21 => wire::Field::bytes(21, &selection.model_uid),
            _ => field,
        })
        .collect::<Vec<_>>();
    let identity = match wire::serialize_fields(&identity_fields) {
        Ok(identity) => identity,
        Err(error) => return protocol_error(enveloped, StatusCode::BAD_REQUEST, error.to_string()),
    };
    let reference =
        match find_model_reference(&identity, &parts.headers, &candidates, &state.assignments) {
            Ok(reference) => reference,
            Err(error) => {
                return protocol_error(enveloped, StatusCode::BAD_REQUEST, error.to_string())
            }
        };
    if reference.ambiguous {
        return protocol_error(
            enveloped,
            StatusCode::BAD_REQUEST,
            format!(
                "Devin request contains multiple mapped model UIDs: {}",
                reference.candidates.join(", ")
            ),
        );
    }
    if body_assignment_uid
        .as_ref()
        .is_some_and(|uid| uid != &reference.uid)
    {
        return protocol_error(
            enveloped,
            StatusCode::BAD_REQUEST,
            "Devin model does not match its assignment",
        );
    }
    if reference.uid.is_empty() {
        if identity_fields.iter().any(|field| match &field.value {
            wire::FieldValue::Bytes(value) => {
                std::str::from_utf8(value).is_ok_and(is_native_model_uid)
            }
            _ => false,
        }) {
            return protocol_error(
                enveloped,
                StatusCode::BAD_REQUEST,
                "Devin local model is not configured",
            );
        }
        if method == "GetChatMessage" {
            if let Err(error) = state.store.set_devin_session_model(&session_id, None).await {
                return protocol_error(
                    enveloped,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    error.to_string(),
                );
            }
        }
        return forward_upstream(&state, &settings, parts, Body::from(body), enveloped).await;
    }

    if method == "CheckChatCapacity" {
        let response =
            match wire::serialize_fields(&[wire::Field::varint(1, 1), wire::Field::varint(3, 0)]) {
                Ok(response) => response,
                Err(error) => {
                    return protocol_error(
                        enveloped,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        error.to_string(),
                    )
                }
            };
        return protocol_success_response(enveloped, &response);
    }
    if method == "CheckUserMessageRateLimit" {
        let response = match wire::serialize_fields(&[
            wire::Field::varint(1, 1),
            wire::Field::varint(3, 1_000_000),
            wire::Field::varint(4, 1_000_000),
            wire::Field::varint(5, 0),
        ]) {
            Ok(response) => response,
            Err(error) => {
                return protocol_error(
                    enveloped,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    error.to_string(),
                )
            }
        };
        return protocol_success_response(enveloped, &response);
    }
    if method == "GetModelStatuses" {
        let response = match wire::serialize_fields(&[]) {
            Ok(response) => response,
            Err(error) => {
                return protocol_error(
                    enveloped,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    error.to_string(),
                )
            }
        };
        return protocol_success_response(enveloped, &response);
    }

    if method == "AssignModel" {
        let Some(uid) = (!reference.uid.is_empty()).then_some(reference.uid) else {
            return protocol_error(
                enveloped,
                StatusCode::BAD_REQUEST,
                "Devin AssignModel has no mapped model UID",
            );
        };
        if !candidates.contains(&uid) {
            return protocol_error(
                enveloped,
                StatusCode::BAD_REQUEST,
                format!("Devin model is not assigned: {uid}"),
            );
        }
        let assignment = state.assignments.issue(&uid);
        let harnesses = state.assignments.harnesses_for_uid(&uid);
        let response = match assignment_token_response(&assignment, &harnesses) {
            Ok(response) => response,
            Err(error) => {
                return protocol_error(
                    enveloped,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    error.to_string(),
                )
            }
        };
        return protocol_success_response(enveloped, &response);
    }

    let request = match parse_chat_request(&payload) {
        Ok(request) => request,
        Err(error) => return protocol_error(enveloped, StatusCode::BAD_REQUEST, error.to_string()),
    };
    let mut request = request;
    if let Some(selection) = &inherited {
        request.requested_model = selection.model_uid.clone();
    }
    if !request.requested_model.is_empty() && request.requested_model != reference.uid {
        return protocol_error(
            enveloped,
            StatusCode::BAD_REQUEST,
            "Devin model does not match its assignment",
        );
    }
    if request.requested_model.is_empty() {
        request.requested_model = reference.uid;
    }
    let binding = match settings.binding(&request.requested_model).cloned() {
        Some(binding) => binding,
        None => {
            return protocol_error(
                enveloped,
                StatusCode::BAD_REQUEST,
                format!("Devin model is not assigned: {}", request.requested_model),
            );
        }
    };
    let model_hash = inherited
        .as_ref()
        .map(|selection| selection.model.model_id.as_str())
        .unwrap_or_else(|| model_lookup_hash(&binding));
    let model = match state.store.model(model_hash).await {
        Ok(Some(model)) => model,
        Ok(None) => {
            return protocol_error(
                enveloped,
                StatusCode::BAD_REQUEST,
                format!(
                    "the model bound to Devin model {} is no longer in the model library; \
                     re-select it on the Devin page",
                    binding.model_uid
                ),
            )
        }
        Err(error) => {
            return protocol_error(
                enveloped,
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
            )
        }
    };
    let provider_type = model.provider_type();
    let fallback_input_tokens = request.context_tokens;
    let selected_uid = request.requested_model.clone();
    let mut invocation = match to_invocation(request, &binding, &model, inherited.is_some()) {
        Ok(invocation) => invocation,
        Err(error) => return protocol_error(enveloped, StatusCode::BAD_REQUEST, error.to_string()),
    };
    if let Some(selection) = inherited {
        // 只继承会话的模型身份；压缩请求自己的输出上限、停止序列和客户端选项
        // 不能被首轮聊天的快照覆盖，否则摘要会按错误的预算或协议参数发送。
        let current = invocation.request.model.clone();
        invocation.request.model = selection.model;
        invocation.request.model.max_output_tokens = current.max_output_tokens;
        invocation.request.model.stop_sequences = current.stop_sequences;
        invocation.request.model.client = current.client;
        // 摘要/压缩调用必须显式关闭思考：既不能继承会话首轮的强度/预算，
        // 也不能被模型库默认值重新打开。
        invocation.request.model.reasoning = Default::default();
        invocation.request.model.reasoning.enabled = Some(false);
        invocation.purpose = crate::model::CallPurpose::CompactionSummary;
    } else {
        let selection = crate::store::DevinSessionModel {
            model_uid: selected_uid.clone(),
            model: invocation.request.model.clone(),
        };
        if let Err(error) = state
            .store
            .set_devin_session_model(&session_id, Some(&selection))
            .await
        {
            return protocol_error(
                enveloped,
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
            );
        }
    }
    let model_uid = selected_uid;
    let cancellation = CancellationToken::new();
    let stream_cancellation = cancellation.clone();
    let reference = session_id.clone();
    if let Err(error) = crate::run::vision::prepare_for_request(
        &state.store,
        state.provider.as_ref(),
        &invocation.call_id,
        &invocation.request.model,
        &mut invocation.request.history,
        &cancellation,
    )
    .await
    {
        let status = match error {
            Error::Config(_) | Error::Protocol(_) => StatusCode::BAD_REQUEST,
            _ => StatusCode::BAD_GATEWAY,
        };
        return protocol_error(enveloped, status, error.to_string());
    }
    let mut provider_stream = state.provider.stream(invocation, cancellation.clone());
    let mut response_state = ResponseState::new("devin-response", provider_type);
    response_state.set_fallback_input_tokens(fallback_input_tokens);
    let stream = async_stream::stream! {
        while let Some(event) = provider_stream.next().await {
            match event {
                Ok(event) => {
                    let done = matches!(&event, ModelEvent::Done(_));
                    match stream_event(&mut response_state, event) {
                        Ok(frames) => {
                            for frame in frames {
                                yield Ok::<Bytes, std::io::Error>(Bytes::from(frame));
                            }
                        }
                        Err(error) => {
                            yield Ok::<Bytes, std::io::Error>(stream_failure(&error, &reference));
                            return;
                        }
                    }
                    if done {
                        match finish(response_state, &model_uid) {
                            Ok(frames) => {
                                for frame in frames {
                                    yield Ok::<Bytes, std::io::Error>(Bytes::from(frame));
                                }
                            }
                            Err(error) => {
                                yield Ok::<Bytes, std::io::Error>(stream_failure(&error, &reference))
                            }
                        }
                        return;
                    }
                }
                Err(error) => {
                    yield Ok::<Bytes, std::io::Error>(stream_failure(&error, &reference));
                    return;
                }
            }
        }
        let error = if stream_cancellation.is_cancelled() {
            Error::Cancelled
        } else {
            Error::Provider("provider stream ended without Done".into())
        };
        yield Ok::<Bytes, std::io::Error>(stream_failure(&error, &reference));
    };
    streaming_response(stream, cancellation)
}

/// The Cursor BYOK model record that serves a Devin binding: its primary hash.
/// The Devin model UID stays the request identity.
fn model_lookup_hash(binding: &DevinModelBinding) -> &str {
    binding.effective_model_hash()
}

/// Forwards `GetUserStatus` and appends reserved local models to the official
/// picker. Any unexpected upstream shape is returned unchanged, so login,
/// plan, quota and unknown account fields keep working.
async fn forward_native_model_config(
    state: &GatewayState,
    settings: &DevinSettings,
    mut parts: axum::http::request::Parts,
    body: Body,
    entries: &[super::directory::LocalModelEntry],
    method: &str,
) -> Response<Body> {
    let enveloped = request_enveloped(&parts);
    let response_started = std::time::Instant::now();
    parts.headers.insert(
        header::ACCEPT_ENCODING,
        axum::http::HeaderValue::from_static("gzip"),
    );
    let response = forward_upstream(state, settings, parts, body, enveloped).await;
    let response = if response
        .headers()
        .get(header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|encoding| encoding.eq_ignore_ascii_case("gzip"))
    {
        let (mut response_parts, response_body) = response.into_parts();
        let decoded = match to_bytes(response_body, MAX_BODY_SIZE).await {
            Ok(bytes) => match wire::gunzip(&bytes) {
                Ok(decoded) => decoded,
                Err(error) => {
                    return protocol_error(enveloped, StatusCode::BAD_GATEWAY, error.to_string())
                }
            },
            Err(error) => {
                return protocol_error(enveloped, StatusCode::BAD_GATEWAY, error.to_string())
            }
        };
        response_parts.headers.remove(header::CONTENT_ENCODING);
        response_parts.headers.remove(header::CONTENT_LENGTH);
        response_parts.headers.remove(header::ETAG);
        response_parts.headers.remove("content-md5");
        Response::from_parts(response_parts, Body::from(decoded))
    } else {
        response
    };
    if !response.status().is_success() {
        return response;
    }
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    tracing::debug!(
        method,
        status = %response.status(),
        content_type,
        local_model_count = entries.len(),
        "Devin native model configuration received"
    );
    if !content_type.starts_with("application/proto")
        && !content_type.starts_with("application/connect+proto")
    {
        return response;
    }

    let gateway_url = format!("http://127.0.0.1:{}", settings.local_api_port);
    let local_models = match catalog::client_model_fields(entries, &gateway_url) {
        Ok(models) => models,
        Err(error) => {
            tracing::warn!(
                %error,
                "cannot encode Devin native model entries; forwarding user status unchanged"
            );
            return response;
        }
    };
    let default_uid = entries
        .iter()
        .find(|entry| entry.default)
        .map(|entry| entry.uid.as_str());
    let local_families = entries
        .iter()
        .map(|entry| (entry.uid.clone(), entry.model_family))
        .collect::<std::collections::HashMap<_, _>>();

    let (mut response_parts, response_body) = response.into_parts();
    let bytes = match to_bytes(response_body, MAX_BODY_SIZE).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return protocol_error(
                enveloped,
                StatusCode::BAD_GATEWAY,
                format!("Devin user status could not be read: {error}"),
            )
        }
    };
    tracing::debug!(
        method,
        bytes = bytes.len(),
        elapsed_ms = response_started.elapsed().as_millis(),
        "Devin native model response body read"
    );
    let content_encoding = response_parts
        .headers
        .get(header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok());
    let rewritten =
        wire::rewrite_response_body(&bytes, &content_type, content_encoding, |payload| {
            if method == "GetCliTeamSettings" {
                return team_settings::with_local_models(payload, entries);
            }
            let rewritten = if is_model_catalog_method(method) {
                catalog::with_local_models(
                    payload,
                    &local_models,
                    &local_families,
                    default_uid.filter(|_| catalog_has_default_override(method)),
                    matches!(method, "GetCascadeModelConfigs"),
                )?
            } else {
                user_status::with_local_models(
                    payload,
                    &local_models,
                    &local_families,
                    default_uid,
                )?
            };
            let harnesses = if matches!(
                method,
                "GetCliTeamSettings" | "GetCommandModelConfigs" | "GetCommandModelConfigsForSite"
            ) {
                // Team settings / command model configs 不含完整的 Cascade harness 映射：
                // 整表替换会把刚建立的 harness 分配清掉，随后 AssignModel 就不再返回 harness_uids。
                None
            } else {
                let parsed =
                    super::harness::local_assignments(&rewritten, method == "GetUserStatus")?;
                (!parsed.is_empty()).then_some(parsed)
            };
            if let Some(harnesses) = harnesses {
                state.assignments.replace_harnesses(harnesses);
            }
            Ok(rewritten)
        });
    let rewritten = match rewritten {
        Ok(rewritten) => rewritten,
        Err(error) => {
            tracing::warn!(
                %error,
                "cannot rewrite Devin user status; forwarding the official response unchanged"
            );
            return Response::from_parts(response_parts, Body::from(bytes));
        }
    };
    if rewritten == bytes {
        return Response::from_parts(response_parts, Body::from(bytes));
    }
    response_parts.headers.remove(header::CONTENT_LENGTH);
    response_parts.headers.remove(header::ETAG);
    response_parts.headers.remove("content-md5");
    response_parts.headers.insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    tracing::debug!(
        method,
        bytes = rewritten.len(),
        elapsed_ms = response_started.elapsed().as_millis(),
        "Devin native model response ready"
    );
    Response::from_parts(response_parts, Body::from(rewritten))
}

/// Forwards one request to the configured upstream and streams its answer back
/// unchanged, so the client keeps talking to its own service for everything the
/// gateway does not own. Hop-by-hop headers are dropped; the rest travels as-is
/// because the service authenticates on them.
///
/// The client comes from `OutboundClient::devin` rather than the plain cache: this
/// hop is long-lived, so a system proxy that stops listening (Clash restarting its
/// core) would otherwise keep failing until the app restarts. A connection failure
/// rebuilds the client from the current settings and retries once, exactly like the
/// provider and Cursor-passthrough paths.
async fn forward_upstream(
    state: &GatewayState,
    settings: &DevinSettings,
    parts: axum::http::request::Parts,
    body: Body,
    enveloped: bool,
) -> Response<Body> {
    let rpc_method = parts
        .uri
        .path()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_owned();
    let request_started = std::time::Instant::now();
    tracing::debug!(method = rpc_method, "Devin upstream RPC started");
    let base = settings.upstream_api_url.trim().trim_end_matches('/');
    let path = parts
        .uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");
    let target = format!("{base}{path}");
    let method = reqwest::Method::from_bytes(parts.method.as_str().as_bytes())
        .unwrap_or(reqwest::Method::POST);

    let outbound = match OutboundClient::devin(state.clients.clone()).await {
        Ok(client) => client,
        Err(error) => {
            return protocol_error(
                enveloped,
                StatusCode::BAD_GATEWAY,
                format!("Devin upstream client could not be built: {error}"),
            )
        }
    };
    let bytes = match to_bytes(body, MAX_BODY_SIZE + 5).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return protocol_error(enveloped, StatusCode::PAYLOAD_TOO_LARGE, error.to_string())
        }
    };
    // 本地网关的 `x-devin-router-token` 头不能跟着透传请求离开本机；其余头部保持原样
    // 转发——登录/账号/遥测请求会带上游需要、而我们不知道的头。
    // 重建一次就够：重试仍失败说明不是出网路由的问题，照旧上报。
    let send = |client: &reqwest::Client| {
        let mut outgoing = client.request(method.clone(), &target);
        for (name, value) in parts.headers.iter() {
            if matches!(
                name.as_str(),
                "host" | "connection" | "content-length" | "transfer-encoding"
            ) || name.as_str() == TOKEN_HEADER
            {
                continue;
            }
            outgoing = outgoing.header(name.as_str(), value.as_bytes());
        }
        outgoing.body(bytes.clone())
    };
    let response = match send(outbound.client()).send().await {
        Ok(response) => response,
        Err(error) => {
            let Some(client) = outbound.rebuild_after(&error).await else {
                return protocol_error(
                    enveloped,
                    StatusCode::BAD_GATEWAY,
                    format!("Devin upstream request failed: {error}"),
                );
            };
            match send(&client).send().await {
                Ok(response) => response,
                Err(error) => {
                    return protocol_error(
                        enveloped,
                        StatusCode::BAD_GATEWAY,
                        format!("Devin upstream request failed: {error}"),
                    )
                }
            }
        }
    };

    let status = response.status();
    tracing::debug!(
        method = rpc_method,
        %status,
        elapsed_ms = request_started.elapsed().as_millis(),
        "Devin upstream RPC response received"
    );
    let mut builder = Response::builder().status(status);
    for (name, value) in response.headers().iter() {
        if matches!(
            name.as_str(),
            "connection" | "transfer-encoding" | "content-length" | "content-encoding"
        ) {
            continue;
        }
        builder = builder.header(name.as_str(), value.as_bytes());
    }
    // The body is forwarded undecoded, so its encoding header must survive too.
    if let Some(encoding) = response.headers().get(header::CONTENT_ENCODING) {
        builder = builder.header(header::CONTENT_ENCODING, encoding.as_bytes());
    }
    builder
        .body(Body::from_stream(response.bytes_stream()))
        .unwrap_or_else(|error| {
            protocol_error(
                enveloped,
                StatusCode::BAD_GATEWAY,
                format!("Devin upstream response could not be rebuilt: {error}"),
            )
        })
}

fn plain_error(status: StatusCode, message: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(message.to_owned()))
        .expect("static Devin error response")
}

fn protocol_error(
    enveloped: bool,
    status: StatusCode,
    message: impl Into<String>,
) -> Response<Body> {
    let code = match status {
        StatusCode::UNAUTHORIZED => "unauthenticated",
        StatusCode::PAYLOAD_TOO_LARGE => "resource_exhausted",
        StatusCode::SERVICE_UNAVAILABLE => "failed_precondition",
        StatusCode::BAD_GATEWAY => "unavailable",
        StatusCode::INTERNAL_SERVER_ERROR => "internal",
        _ => "invalid_argument",
    };
    connect_error_response(enveloped, status, code, message)
}

/// 成功响应：请求是 Connect 信封就按信封回，否则回裸 proto。
///
/// `enveloped` 保留请求声明的流式传输，并结合 `wire::unwrap_request` 解码后的
/// 信封判定；不能直接嗅探可能经过 gzip 的原始字节。
fn protocol_success_response(enveloped: bool, payload: &[u8]) -> Response<Body> {
    let (body, content_type) = if enveloped {
        let mut body =
            wire::frame(payload, false).unwrap_or_else(|error| stream_error(error).to_vec());
        body.extend_from_slice(&wire::end_frame(None));
        (body, "application/connect+proto")
    } else {
        (payload.to_vec(), "application/proto")
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(body))
        .expect("Devin protocol success response")
}

fn connect_error_response(
    enveloped: bool,
    status: StatusCode,
    code: &str,
    message: impl Into<String>,
) -> Response<Body> {
    let message = message.into();
    let (status, content_type, body) = if enveloped {
        (
            StatusCode::OK,
            "application/connect+proto",
            wire::end_frame(Some(ConnectError {
                code: code.into(),
                message,
            })),
        )
    } else {
        (
            status,
            "application/json",
            serde_json::to_vec(&serde_json::json!({"code": code, "message": message}))
                .expect("Connect unary error JSON is serializable"),
        )
    };
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(body))
        .expect("Devin protocol error response")
}

fn streaming_response<S>(stream: S, cancellation: CancellationToken) -> Response<Body>
where
    S: Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send + 'static,
{
    let stream = CancellationOnDrop {
        stream: Box::pin(stream),
        guard: Some(cancellation.drop_guard()),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/connect+proto")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .expect("Devin streaming response")
}

/// 响应体被客户端提前丢弃时取消已经启动的上游流；读到流结尾则解除守卫。
struct CancellationOnDrop<S> {
    stream: Pin<Box<S>>,
    guard: Option<DropGuard>,
}

impl<S: Stream> Stream for CancellationOnDrop<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        let polled = this.stream.as_mut().poll_next(context);
        if matches!(polled, Poll::Ready(None)) {
            if let Some(guard) = this.guard.take() {
                guard.disarm();
            }
        }
        polled
    }
}

fn stream_error(error: impl std::fmt::Display) -> Bytes {
    Bytes::from(wire::end_frame(Some(ConnectError {
        code: "internal".into(),
        message: error.to_string(),
    })))
}

/// 模型流失败：沿用 Devin 的 Connect 框架，但共享稳定码/安全文案与定位编号。
///
/// Connect 的 code 仍是客户端认识的协议枚举（canceled / invalid_argument /
/// unavailable / internal），BYOK 稳定码写在 message 里，不替换协议枚举。
fn stream_failure(error: &Error, reference: &str) -> Bytes {
    let code = match error.code() {
        crate::error::code::CANCELLED => "canceled",
        crate::error::code::TIMEOUT => "deadline_exceeded",
        crate::error::code::REQUEST => "invalid_argument",
        crate::error::code::INTERNAL => "internal",
        _ => "unavailable",
    };
    Bytes::from(wire::end_frame(Some(ConnectError {
        code: code.into(),
        message: error.public_message_with_reference(reference),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devin::DevinModelBinding;

    #[test]
    fn error_frame_is_bounded_by_the_same_wire_limit() {
        let frame = stream_error("provider failed");
        assert!(frame.len() < MAX_BODY_SIZE);
        assert_eq!(frame[0], 2);
    }

    /// 模型流失败沿用 Connect 框架：协议 code 仍是客户端认识的枚举，BYOK 稳定码与
    /// 定位编号放在 message 里，上游正文不出现。
    #[test]
    fn provider_failures_use_connect_unavailable_and_safe_text() {
        let error = Error::UpstreamRejected {
            label: "OpenAI Chat".into(),
            status: 400,
            body: "invalid api key sk-devin-secret".into(),
            retry_after_secs: None,
        };
        let frame = stream_failure(&error, "devin-session-1");
        let payload: serde_json::Value = serde_json::from_slice(&frame[5..]).unwrap();
        assert_eq!(payload["error"]["code"], "unavailable");
        let message = payload["error"]["message"].as_str().unwrap();
        assert!(message.contains("BYOK-UPSTREAM_HTTP"), "{message}");
        assert!(message.contains("devin-session-1"), "{message}");
        assert!(!message.contains("sk-devin-secret"), "{message}");
        assert!(!message.contains("invalid api key"), "{message}");
    }

    /// 取消仍然是取消，不冒充内部失败。
    #[test]
    fn cancellation_keeps_the_connect_canceled_code() {
        let frame = stream_failure(&Error::Cancelled, "devin-session-2");
        let payload: serde_json::Value = serde_json::from_slice(&frame[5..]).unwrap();
        assert_eq!(payload["error"]["code"], "canceled");
        assert!(payload["error"]["message"]
            .as_str()
            .unwrap()
            .contains("BYOK-CANCELLED"));
    }

    #[test]
    fn binding_hash_drives_the_cursor_byok_model_lookup() {
        let binding = DevinModelBinding::new("devin-sonnet", "active-hash");
        assert_eq!(model_lookup_hash(&binding), "active-hash");
        assert_eq!(binding.model_uid, "devin-sonnet");
    }

    /// Neither the forwarded-method test nor the router wiring needs a provider
    /// that answers, so the double stays empty on purpose.
    struct IdleProvider;

    async fn rpc_error_test_state(
        enabled: bool,
        upstream: &str,
    ) -> (tempfile::TempDir, GatewayState) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("rpc-errors.db").display()
        ))
        .await
        .unwrap();
        store
            .set_devin_settings(DevinSettings {
                enabled,
                upstream_api_url: upstream.into(),
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Direct,
                address: String::new(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        let clients = NetworkClients::new(store.clone());
        (
            directory,
            GatewayState {
                store,
                provider: Arc::new(IdleProvider),
                assignments: Arc::new(AssignmentSessions::new()),
                clients,
            },
        )
    }

    #[tokio::test]
    async fn unary_rpc_errors_are_json_even_when_the_http_request_is_gzipped() {
        use tower::ServiceExt;

        let (_directory, state) = rpc_error_test_state(true, "http://127.0.0.1:0").await;
        let payload =
            wire::serialize_fields(&[wire::Field::bytes(2, "haxsd-byok:deleted")]).unwrap();
        for compressed in [false, true] {
            let mut request = Request::builder()
                .method(Method::POST)
                .uri("/exa.api_server_pb.ApiServerService/AssignModel")
                .header(header::CONTENT_TYPE, "application/proto");
            let body = if compressed {
                request = request.header(header::CONTENT_ENCODING, "gzip");
                wire::gzip(&payload).unwrap()
            } else {
                payload.clone()
            };
            let response = DevinGateway::router(&state)
                .oneshot(request.body(Body::from(body)).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            let body = to_bytes(response.into_body(), MAX_BODY_SIZE).await.unwrap();
            let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(error["code"], "invalid_argument");
            assert_eq!(error["message"], "Devin local model is not configured");
            assert!(
                error.get("error").is_none(),
                "unary errors have no end-frame wrapper"
            );
        }
    }

    #[tokio::test]
    async fn streaming_rpc_errors_keep_end_frames_after_request_decompression() {
        use tower::ServiceExt;

        let (_directory, state) = rpc_error_test_state(true, "http://127.0.0.1:0").await;
        let payload =
            wire::serialize_fields(&[wire::Field::bytes(2, "haxsd-byok:deleted")]).unwrap();
        // The frame, not the raw gzip bytes or the method name, determines the
        // response shape once decoding has succeeded.
        for (compressed, frame_compressed) in [(false, false), (true, false), (false, true)] {
            let framed = wire::frame(&payload, frame_compressed).unwrap();
            let mut request = Request::builder()
                .method(Method::POST)
                .uri("/exa.api_server_pb.ApiServerService/AssignModel")
                .header(header::CONTENT_TYPE, "application/proto");
            if frame_compressed {
                request = request.header("connect-content-encoding", "gzip");
            }
            let body = if compressed {
                request = request.header(header::CONTENT_ENCODING, "gzip");
                wire::gzip(&framed).unwrap()
            } else {
                framed
            };
            let response = DevinGateway::router(&state)
                .oneshot(request.body(Body::from(body)).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/connect+proto"
            );
            let body = to_bytes(response.into_body(), MAX_BODY_SIZE).await.unwrap();
            assert_eq!(body[0], 2);
            assert_eq!(
                u32::from_be_bytes(body[1..5].try_into().unwrap()) as usize,
                body.len() - 5
            );
            let end: serde_json::Value = serde_json::from_slice(&body[5..]).unwrap();
            assert_eq!(end["error"]["code"], "invalid_argument");
            assert_eq!(
                end["error"]["message"],
                "Devin local model is not configured"
            );
        }
    }

    #[tokio::test]
    async fn disabled_rpc_errors_use_the_advertised_transport_before_reading_the_body() {
        use tower::ServiceExt;

        let (_directory, state) = rpc_error_test_state(false, "http://127.0.0.1:0").await;
        for (method, content_type, streaming) in [
            ("GetUserStatus", "application/proto", false),
            ("GetChatMessage", "application/connect+proto", true),
        ] {
            let response = DevinGateway::router(&state)
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("/exa.api_server_pb.ApiServerService/{method}"))
                        .header(header::CONTENT_TYPE, content_type)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if streaming {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            );
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                if streaming {
                    "application/connect+proto"
                } else {
                    "application/json"
                }
            );
            let body = to_bytes(response.into_body(), MAX_BODY_SIZE).await.unwrap();
            let error: serde_json::Value = if streaming {
                assert_eq!(body[0], 2);
                serde_json::from_slice::<serde_json::Value>(&body[5..]).unwrap()["error"].clone()
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            assert_eq!(error["code"], "failed_precondition");
            assert_eq!(error["message"], "Devin gateway is disabled");
        }
    }

    #[tokio::test]
    async fn unary_rpc_upstream_failures_preserve_a_readable_unavailable_error() {
        use tower::ServiceExt;

        // This test owns the failing endpoint. No real vendor or system proxy
        // is contacted, and a different process cannot claim its port.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                drop(socket);
            }
        });
        let (_directory, state) = rpc_error_test_state(true, &upstream).await;
        for method in ["GetUserStatus", "GetCliTeamSettings"] {
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                DevinGateway::router(&state).oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("/exa.api_server_pb.ApiServerService/{method}"))
                        .header(header::CONTENT_TYPE, "application/proto")
                        .body(Body::empty())
                        .unwrap(),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            let body = to_bytes(response.into_body(), MAX_BODY_SIZE).await.unwrap();
            let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(error["code"], "unavailable");
            assert!(error["message"]
                .as_str()
                .unwrap()
                .starts_with("Devin upstream request failed:"));
        }
        // Once this local path has decoded a request, a later upstream failure
        // must keep its frame transport even when the media type declares unary.
        let payload = wire::serialize_fields(&[wire::Field::bytes(2, "official-model")]).unwrap();
        let response = DevinGateway::router(&state)
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/exa.api_server_pb.ApiServerService/AssignModel")
                    .header(header::CONTENT_TYPE, "application/proto")
                    .body(Body::from(wire::frame(&payload, false).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/connect+proto"
        );
        let body = to_bytes(response.into_body(), MAX_BODY_SIZE).await.unwrap();
        assert_eq!(body[0], 2);
        let end: serde_json::Value = serde_json::from_slice(&body[5..]).unwrap();
        assert_eq!(end["error"]["code"], "unavailable");
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn malformed_gzip_rpc_errors_keep_the_advertised_transport() {
        use tower::ServiceExt;

        let (_directory, state) = rpc_error_test_state(true, "http://127.0.0.1:0").await;
        for (method, content_type, streaming) in [
            ("AssignModel", "application/proto", false),
            ("GetChatMessage", "application/connect+proto", true),
        ] {
            let response = DevinGateway::router(&state)
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("/exa.api_server_pb.ApiServerService/{method}"))
                        .header(header::CONTENT_TYPE, content_type)
                        .header(header::CONTENT_ENCODING, "gzip")
                        .body(Body::from(vec![0x1f, 0x8b, 0x00]))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if streaming {
                    StatusCode::OK
                } else {
                    StatusCode::BAD_REQUEST
                }
            );
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                if streaming {
                    "application/connect+proto"
                } else {
                    "application/json"
                }
            );
            let body = to_bytes(response.into_body(), MAX_BODY_SIZE).await.unwrap();
            let error: serde_json::Value = if streaming {
                assert_eq!(body[0], 2);
                serde_json::from_slice::<serde_json::Value>(&body[5..]).unwrap()["error"].clone()
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            assert_eq!(error["code"], "invalid_argument");
            assert!(error["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()));
        }
    }

    struct InvocationProvider(Arc<parking_lot::Mutex<Vec<crate::model::ModelInvocation>>>);

    impl Provider for InvocationProvider {
        fn stream(
            &self,
            invocation: crate::model::ModelInvocation,
            _cancellation: CancellationToken,
        ) -> crate::provider::ProviderStream {
            self.0.lock().push(invocation);
            Box::pin(futures_util::stream::empty())
        }
    }

    #[tokio::test]
    async fn native_catalog_and_assignment_share_the_official_harness_configuration() {
        use tower::ServiceExt;

        let catalog = wire::serialize_fields(&[wire::Field::bytes(
            1,
            wire::serialize_fields(&[
                wire::Field::bytes(1, "Official Sol"),
                wire::Field::bytes(22, "gpt-6-1-sol-medium"),
                wire::Field::bytes(
                    23,
                    wire::serialize_fields(&[
                        wire::Field::bytes(23, "gpt-6-1-sol"),
                        wire::Field::bytes(20, "gpt-5p6-codex"),
                        wire::Field::bytes(20, "gpt-5p6"),
                    ])
                    .unwrap(),
                ),
            ])
            .unwrap(),
        )])
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = listener.local_addr().unwrap().port();
        tokio::spawn(
            axum::serve(
                listener,
                Router::new().fallback(any(move || {
                    let catalog = catalog.clone();
                    async move {
                        Response::builder()
                            .header(header::CONTENT_TYPE, "application/proto")
                            .body(Body::from(catalog))
                            .unwrap()
                    }
                })),
            )
            .into_future(),
        );
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("harness.db").display()
        ))
        .await
        .unwrap();
        let input = serde_json::from_value(serde_json::json!({
            "display_name": "My Sol",
            "type": "openai",
            "base_url": "http://127.0.0.1:1",
            "api_key": "local-test",
            "tooltip_data": "Native harness regression",
            "model_id": "gpt-6.1-sol"
        }))
        .unwrap();
        let model = store.create_model(&input).await.unwrap();
        let uid = "haxsd-byok:sol";
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                upstream_api_url: format!("http://127.0.0.1:{upstream_port}"),
                bindings: vec![DevinModelBinding::new(uid, model.model_hash)],
                default_model_uid: Some(uid.into()),
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Direct,
                address: String::new(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        let state = GatewayState {
            store: store.clone(),
            provider: Arc::new(IdleProvider),
            assignments: Arc::new(AssignmentSessions::new()),
            clients: NetworkClients::new(store),
        };
        let router = DevinGateway::router(&state);
        let directory_response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/exa.api_server_pb.ApiServerService/GetCliModelConfigs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(directory_response.status(), StatusCode::OK);
        assert_eq!(
            state.assignments.harnesses_for_uid(uid),
            ["gpt-5p6-codex", "gpt-5p6"]
        );
        let assignment = router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/exa.api_server_pb.ApiServerService/AssignModel")
                    .body(Body::from(
                        wire::serialize_fields(&[wire::Field::bytes(2, uid)]).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(assignment.into_body(), MAX_BODY_SIZE)
            .await
            .unwrap();
        let outer = wire::parse_fields(&body).unwrap();
        let wire::FieldValue::Bytes(inner) = &outer[0].value else {
            panic!("model assignment")
        };
        let fields = wire::parse_fields(inner).unwrap();
        let harnesses = wire::all_fields(&fields, 3).cloned().collect::<Vec<_>>();
        assert_eq!(
            harnesses,
            [
                wire::Field::bytes(3, "gpt-5p6-codex"),
                wire::Field::bytes(3, "gpt-5p6"),
            ]
        );
    }

    #[tokio::test]
    async fn native_compaction_inherits_only_its_sessions_selection_after_restart() {
        use tower::ServiceExt;

        let upstream_bodies = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let forwarded = upstream_bodies.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = listener.local_addr().unwrap().port();
        tokio::spawn(
            axum::serve(
                listener,
                Router::new().fallback(any(move |body: Bytes| {
                    forwarded.lock().push(body);
                    async { "official-response" }
                })),
            )
            .into_future(),
        );
        let directory = tempfile::tempdir().unwrap();
        let database_url = format!(
            "sqlite://{}",
            directory.path().join("sessions.db").display()
        );
        let store = Store::connect(&database_url).await.unwrap();
        let mut bindings = Vec::new();
        for (uid, model_id) in [("haxsd-byok:sol", "sol"), ("haxsd-byok:terra", "terra")] {
            let model = store
                .create_model(
                    &serde_json::from_value(serde_json::json!({
                        "display_name": model_id,
                        "type": "openai",
                        "base_url": "http://127.0.0.1:1",
                        "api_key": "local-test",
                        "tooltip_data": "Session routing regression",
                        "model_id": model_id,
                        "reasoning_effort": "max",
                        "context_window_tokens": 500000,
                        "max_completion_tokens": 8192
                    }))
                    .unwrap(),
                )
                .await
                .unwrap();
            bindings.push(DevinModelBinding::new(uid, model.model_hash));
        }
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                upstream_api_url: format!("http://127.0.0.1:{upstream_port}"),
                bindings,
                default_model_uid: Some("haxsd-byok:terra".into()),
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Direct,
                address: String::new(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        let captured = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let make_state = |store: Store| GatewayState {
            clients: NetworkClients::new(store.clone()),
            store,
            provider: Arc::new(InvocationProvider(captured.clone())),
            assignments: Arc::new(AssignmentSessions::new()),
        };
        let native_request = |uid: &str, session: &str, cascade: &str| {
            let payload = wire::serialize_fields(&[
                wire::Field::varint(7, 5),
                wire::Field::bytes(16, cascade),
                wire::Field::bytes(21, uid),
                wire::Field::bytes(28, session),
            ])
            .unwrap();
            Request::builder()
                .method(Method::POST)
                .uri("/exa.api_server_pb.ApiServerService/GetChatMessage")
                .body(Body::from(payload))
                .unwrap()
        };
        let state = make_state(store);
        let router = DevinGateway::router(&state);
        for (uid, session) in [
            ("haxsd-byok:sol~low~128000", "session-sol"),
            ("haxsd-byok:terra~high~256000", "session-terra"),
        ] {
            let response = router
                .clone()
                .oneshot(native_request(uid, session, "chat-cascade"))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        drop(router);
        drop(state);
        let restored = make_state(Store::connect(&database_url).await.unwrap());
        let router = DevinGateway::router(&restored);
        for session in ["session-sol", "session-terra"] {
            let response = router
                .clone()
                .oneshot(native_request(
                    "compactor",
                    session,
                    "different-compression-cascade",
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        {
            let invocations = captured.lock();
            assert_eq!(
                invocations.len(),
                4,
                "both summaries must reach the own provider"
            );
            for (chat, summary) in [(0, 2), (1, 3)] {
                let mut chat_model = invocations[chat].request.model.clone();
                let mut summary_model = invocations[summary].request.model.clone();
                assert_eq!(summary_model.reasoning.enabled, Some(false));
                assert!(summary_model.reasoning.effort.is_none());
                chat_model.reasoning = Default::default();
                summary_model.reasoning = Default::default();
                assert_eq!(chat_model, summary_model);
                assert_eq!(
                    invocations[summary].purpose,
                    crate::model::CallPurpose::CompactionSummary
                );
            }
            assert_eq!(invocations[2].request.model.reasoning.enabled, Some(false));
            assert_eq!(invocations[2].request.model.reasoning.effort, None);
            assert_eq!(
                invocations[2].request.model.context_window_tokens,
                Some(128000)
            );
            assert_eq!(invocations[3].request.model.reasoning.enabled, Some(false));
            assert_eq!(invocations[3].request.model.reasoning.effort, None);
            assert_eq!(
                invocations[3].request.model.context_window_tokens,
                Some(256000)
            );
        }
        for uid in ["haxsd-byok:sol~high~256000", "compactor"] {
            let response = router
                .clone()
                .oneshot(native_request(uid, "session-sol", "after-model-switch"))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        {
            let invocations = captured.lock();
            assert_eq!(invocations.len(), 6);
            let mut chat_model = invocations[4].request.model.clone();
            let mut summary_model = invocations[5].request.model.clone();
            assert_eq!(summary_model.reasoning.enabled, Some(false));
            assert_eq!(summary_model.reasoning.effort, None);
            chat_model.reasoning = Default::default();
            summary_model.reasoning = Default::default();
            assert_eq!(chat_model, summary_model);
            assert_eq!(
                invocations[4].request.model.reasoning.effort.as_deref(),
                Some("high")
            );
            assert_eq!(
                invocations[0].request.model.reasoning.effort.as_deref(),
                Some("low")
            );
        }
        // B-03：绑定换过模型后，既有会话的压缩轮仍要成功——压缩继承的是会话
        // 开始时的模型选择，不是绑定当前的 hash；旧实现会按绑定 hash 校验并整轮 400。
        let mut settings = restored.store.devin_settings().await.unwrap();
        let terra_hash = settings
            .bindings
            .iter()
            .find(|binding| binding.model_uid == "haxsd-byok:terra")
            .expect("terra binding")
            .model_hash
            .clone();
        for binding in &mut settings.bindings {
            if binding.model_uid == "haxsd-byok:sol" {
                binding.model_hash = terra_hash.clone();
            }
        }
        restored.store.set_devin_settings(settings).await.unwrap();
        let response = router
            .clone()
            .oneshot(native_request("compactor", "session-sol", "changed-model"))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "changing the binding model must not fail an existing session's compaction"
        );
        assert_eq!(captured.lock().len(), 7);

        for (uid, session) in [
            ("official-sol", "session-sol"),
            ("compactor", "session-sol"),
            ("compactor", "unknown-session"),
            ("compactor", ""),
        ] {
            let response = router
                .clone()
                .oneshot(native_request(uid, session, "official-cascade"))
                .await
                .unwrap();
            assert_eq!(
                to_bytes(response.into_body(), MAX_BODY_SIZE).await.unwrap(),
                "official-response"
            );
        }
        assert_eq!(captured.lock().len(), 7);
        assert_eq!(upstream_bodies.lock().len(), 4);
    }

    fn headers_with_origin(origin: &str) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::ORIGIN, origin.parse().unwrap());
        headers
    }

    /// 浏览器跨站页面（Origin/second-fetch-site）必须被拒；本机回环与 Tauri 来源放行。
    #[test]
    fn cross_site_requests_are_rejected_and_loopback_origins_allowed() {
        assert!(cross_site_request(&headers_with_origin(
            "https://evil.example"
        )));
        assert!(cross_site_request(&headers_with_origin("null")));
        assert!(cross_site_request(&headers_with_origin(
            "http://192.168.1.10"
        )));
        for allowed in [
            "http://127.0.0.1:44110",
            "http://localhost:44110",
            "http://[::1]:44110",
            "tauri://localhost",
            "http://tauri.localhost",
        ] {
            assert!(
                !cross_site_request(&headers_with_origin(allowed)),
                "{allowed} 是本机来源"
            );
        }
        // 本机 Electron/CLI 请求不带 Origin。
        assert!(!cross_site_request(&axum::http::HeaderMap::new()));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("sec-fetch-site", "cross-site".parse().unwrap());
        assert!(cross_site_request(&headers));
    }

    /// 这道准入挂在 router 层：handler 之前的请求就被拦下。
    #[tokio::test]
    async fn the_gateway_refuses_cross_site_requests_at_the_router_level() {
        use tower::ServiceExt;

        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("cross-site.db").display()
        ))
        .await
        .unwrap();
        let clients = NetworkClients::new(store.clone());
        let state = GatewayState {
            store,
            provider: Arc::new(IdleProvider),
            assignments: Arc::new(AssignmentSessions::new()),
            clients,
        };
        let router = DevinGateway::router(&state);
        let request = |origin: Option<&str>| {
            let mut builder = Request::builder()
                .method(Method::POST)
                .uri("/exa.api_server_pb.ApiServerService/GetUserStatus");
            if let Some(origin) = origin {
                builder = builder.header(header::ORIGIN, origin);
            }
            builder.body(Body::from("")).unwrap()
        };
        let denied = router
            .clone()
            .oneshot(request(Some("https://evil.example")))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        let allowed = router
            .clone()
            .oneshot(request(Some("http://127.0.0.1:44110")))
            .await
            .unwrap();
        assert_ne!(allowed.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn native_parameter_assignments_keep_each_request_and_reject_conflicts() {
        use tower::ServiceExt;

        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("parameters.db").display()
        ))
        .await
        .unwrap();
        let input = serde_json::from_value(serde_json::json!({
            "display_name": "Parameter test",
            "type": "openai",
            "base_url": "http://127.0.0.1:1",
            "api_key": "local-test",
            "tooltip_data": "Local parameter regression",
            "model_id": "parameter-test",
            "openai_endpoint": "/v1/chat/completions",
            "reasoning_effort": "max",
            "context_window_tokens": 500000,
            "max_completion_tokens": 8192
        }))
        .unwrap();
        let model = store.create_model(&input).await.unwrap();
        let base = "haxsd-byok:parameters";
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                upstream_api_url: "http://127.0.0.1:1".into(),
                bindings: vec![DevinModelBinding::new(base, model.model_hash)],
                default_model_uid: Some(base.into()),
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        let captured = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let state = GatewayState {
            store: store.clone(),
            provider: Arc::new(InvocationProvider(captured.clone())),
            assignments: Arc::new(AssignmentSessions::new()),
            clients: NetworkClients::new(store),
        };
        let router = DevinGateway::router(&state);
        let first = state.assignments.issue("haxsd-byok:parameters~low~128000");
        let second = state.assignments.issue("haxsd-byok:parameters~high~256000");
        for (token, header) in [(&first.token, true), (&second.token, false)] {
            let mut builder = Request::builder()
                .method(Method::POST)
                .uri("/exa.api_server_pb.ApiServerService/GetChatMessage");
            let payload = if header {
                builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
                Vec::new()
            } else {
                wire::serialize_fields(&[wire::Field::bytes(26, token)]).unwrap()
            };
            let response = router
                .clone()
                .oneshot(builder.body(Body::from(payload)).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        let payload = wire::serialize_fields(&[wire::Field::bytes(21, &second.uid)]).unwrap();
        let conflict = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/exa.api_server_pb.ApiServerService/GetChatMessage")
                    .header(header::AUTHORIZATION, format!("Bearer {}", first.token))
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(conflict.into_body(), MAX_BODY_SIZE).await.unwrap();
        assert_eq!(body[0], 2);
        let error: serde_json::Value = serde_json::from_slice(&body[5..]).unwrap();
        assert_eq!(error["error"]["code"], "invalid_argument");
        assert_eq!(
            error["error"]["message"],
            "Devin model does not match its assignment"
        );
        let payload = wire::serialize_fields(&[
            wire::Field::bytes(21, &second.uid),
            wire::Field::bytes(26, &first.token),
        ])
        .unwrap();
        let conflict = router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/exa.api_server_pb.ApiServerService/GetChatMessage")
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(conflict.into_body(), MAX_BODY_SIZE).await.unwrap();
        assert_eq!(body[0], 2);
        let error: serde_json::Value = serde_json::from_slice(&body[5..]).unwrap();
        assert_eq!(error["error"]["code"], "invalid_argument");
        assert_eq!(
            error["error"]["message"],
            "Devin model does not match its assignment"
        );
        let invocations = captured.lock();
        assert_eq!(invocations.len(), 2);
        assert_eq!(
            invocations[0].request.model.reasoning.effort.as_deref(),
            Some("low")
        );
        assert_eq!(
            invocations[0].request.model.context_window_tokens,
            Some(128_000)
        );
        assert_eq!(
            invocations[1].request.model.reasoning.effort.as_deref(),
            Some("high")
        );
        assert_eq!(
            invocations[1].request.model.context_window_tokens,
            Some(256_000)
        );
    }

    impl Provider for IdleProvider {
        fn stream(
            &self,
            _invocation: crate::model::ModelInvocation,
            _cancellation: CancellationToken,
        ) -> crate::provider::ProviderStream {
            Box::pin(futures_util::stream::empty())
        }
    }

    struct StreamingProvider {
        cancellation: Arc<parking_lot::Mutex<Option<CancellationToken>>>,
        completes: bool,
    }

    impl Provider for StreamingProvider {
        fn stream(
            &self,
            _invocation: crate::model::ModelInvocation,
            cancellation: CancellationToken,
        ) -> crate::provider::ProviderStream {
            *self.cancellation.lock() = Some(cancellation);
            if self.completes {
                Box::pin(futures_util::stream::iter([Ok(ModelEvent::Done(
                    crate::provider::FinishReason::Stop,
                ))]))
            } else {
                Box::pin(futures_util::stream::pending())
            }
        }
    }

    async fn streaming_chat_gateway(
        completes: bool,
    ) -> (
        tempfile::TempDir,
        Router,
        Arc<parking_lot::Mutex<Option<CancellationToken>>>,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        let model = store
            .create_model(&crate::model::ModelConfigInput {
                sort_order: 0,
                display_name: "Devin stream test model".into(),
                group_name: None,
                model_type: crate::model::ModelType::OpenAi,
                model_family: Default::default(),
                base_url: "http://127.0.0.1:1".into(),
                use_full_url: true,
                api_key: "test-key".into(),
                tooltip_data: "Devin stream test".into(),
                model_id: "test-model".into(),
                reasoning_effort: None,
                openai_endpoint: crate::model::OPENAI_CHAT_ENDPOINT.into(),
                openai_extra_params_enabled: false,
                openai_extra_params: serde_json::json!({}),
                custom_headers_enabled: false,
                custom_headers: serde_json::json!({}),
                anthropic_extra_params_enabled: false,
                anthropic_extra_params: serde_json::json!({}),
                context_window_tokens: Some(32_768),
                max_completion_tokens: Some(4_096),
                anthropic_max_tokens: None,
                anthropic_thinking_effort: None,
                thinking_budget_tokens: None,
            })
            .await
            .unwrap();
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                upstream_api_url: "http://127.0.0.1:1".into(),
                bindings: vec![DevinModelBinding::new("devin-sonnet", model.model_hash)],
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        let cancellation = Arc::new(parking_lot::Mutex::new(None));
        let state = GatewayState {
            store: store.clone(),
            provider: Arc::new(StreamingProvider {
                cancellation: cancellation.clone(),
                completes,
            }),
            assignments: Arc::new(AssignmentSessions::new()),
            clients: NetworkClients::new(store),
        };
        (directory, DevinGateway::router(&state), cancellation)
    }

    fn streaming_chat_request() -> Request<Body> {
        let payload = wire::serialize_fields(&[wire::Field::bytes(21, b"devin-sonnet")]).unwrap();
        Request::builder()
            .method(Method::POST)
            .uri("/exa.api_server_pb.ApiServerService/GetChatMessage")
            .body(Body::from(payload))
            .unwrap()
    }

    /// 客户端关闭 Devin 页面或取消生成时，HTTP 响应体会被丢弃；此时已经启动的上游
    /// 请求必须同步收到取消信号，不能继续消耗供应商额度。
    #[tokio::test]
    async fn dropping_a_devin_response_cancels_the_upstream_request() {
        use tower::ServiceExt;

        let (_directory, router, cancellation) = streaming_chat_gateway(false).await;
        let response = router.oneshot(streaming_chat_request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cancellation = cancellation
            .lock()
            .clone()
            .expect("provider must receive a cancellation token");
        assert!(!cancellation.is_cancelled());

        drop(response);

        assert!(
            cancellation.is_cancelled(),
            "客户端丢弃响应体后必须取消上游请求"
        );
    }

    /// 正常读完响应体时要解除 DropGuard，不能把已经成功结束的上游调用标记成取消。
    #[tokio::test]
    async fn a_completed_devin_stream_disarms_the_cancellation_guard() {
        use axum::body::to_bytes as read_body;
        use tower::ServiceExt;

        let (_directory, router, cancellation) = streaming_chat_gateway(true).await;
        let response = router.oneshot(streaming_chat_request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cancellation = cancellation
            .lock()
            .clone()
            .expect("provider must receive a cancellation token");

        let body = read_body(response.into_body(), MAX_BODY_SIZE)
            .await
            .unwrap();
        assert!(!body.is_empty());
        assert!(!cancellation.is_cancelled(), "正常结束时不能误发取消信号");
    }

    #[tokio::test]
    async fn native_directory_fetches_compressed_upstream_for_identity_clients() {
        use tower::ServiceExt;

        for status in [StatusCode::OK, StatusCode::FORBIDDEN] {
            let official = if status.is_success() {
                wire::serialize_fields(&[wire::Field::bytes(
                    1,
                    wire::serialize_fields(&[wire::Field::bytes(13, "official-plan")]).unwrap(),
                )])
                .unwrap()
            } else {
                br#"{"code":"permission_denied","message":"official denial"}"#.to_vec()
            };
            let compressed = wire::gzip(&official).unwrap();
            let received_encoding: Arc<parking_lot::Mutex<Option<String>>> = Arc::default();
            let recorded_encoding = received_encoding.clone();
            let upstream = Router::new().fallback(any(move |request: Request<Body>| {
                *recorded_encoding.lock() = request
                    .headers()
                    .get(header::ACCEPT_ENCODING)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                let body = compressed.clone();
                async move {
                    Response::builder()
                        .status(status)
                        .header(
                            header::CONTENT_TYPE,
                            if status.is_success() {
                                "application/proto"
                            } else {
                                "application/json"
                            },
                        )
                        .header(header::CONTENT_ENCODING, "gzip")
                        .body(Body::from(body))
                        .unwrap()
                }
            }));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(axum::serve(listener, upstream).into_future());
            let directory = tempfile::tempdir().unwrap();
            let store = Store::connect(&format!(
                "sqlite://{}",
                directory.path().join("native-compression.db").display()
            ))
            .await
            .unwrap();
            store
                .set_proxy_settings(crate::store::ProxySettingsInput {
                    mode: crate::store::ProxyMode::Direct,
                    address: String::new(),
                    auth_enabled: false,
                    username: String::new(),
                    password: None,
                })
                .await
                .unwrap();
            store
                .set_devin_settings(DevinSettings {
                    enabled: true,
                    upstream_api_url: format!("http://{address}"),
                    bindings: vec![DevinModelBinding::new("haxsd-byok:model-a", "hash-a")],
                    ..DevinSettings::default()
                })
                .await
                .unwrap();
            let state = GatewayState {
                store: store.clone(),
                provider: Arc::new(IdleProvider),
                assignments: Arc::new(AssignmentSessions::new()),
                clients: NetworkClients::new(store),
            };
            let response = DevinGateway::router(&state)
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/exa.seat_management_pb.SeatManagementService/GetUserStatus")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(received_encoding.lock().as_deref(), Some("gzip"));
            assert_eq!(response.status(), status);
            assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
            let body = to_bytes(response.into_body(), MAX_BODY_SIZE).await.unwrap();
            if status.is_success() {
                let response_fields = wire::parse_fields(&body).unwrap();
                let wire::FieldValue::Bytes(user) =
                    &wire::first_field(&response_fields, 1).unwrap().value
                else {
                    panic!("missing real user status")
                };
                let user_fields = wire::parse_fields(user).unwrap();
                assert_eq!(
                    wire::first_field(&user_fields, 13),
                    Some(&wire::Field::bytes(13, "official-plan"))
                );
                let wire::FieldValue::Bytes(catalog) =
                    &wire::first_field(&user_fields, 33).unwrap().value
                else {
                    panic!("missing native model directory")
                };
                let catalog_fields = wire::parse_fields(catalog).unwrap();
                assert_eq!(
                    catalog::client_model_uid(wire::first_field(&catalog_fields, 1).unwrap()),
                    Some("haxsd-byok:model-a".into())
                );
            } else {
                assert_eq!(body, official);
            }
        }
    }

    #[tokio::test]
    async fn forwarding_preserves_compression_negotiation_and_encoded_response() {
        use std::io::Write;
        use tower::ServiceExt;

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"official-user-status").unwrap();
        let compressed = encoder.finish().unwrap();
        let upstream_body = compressed.clone();
        let received_encoding: Arc<parking_lot::Mutex<Option<String>>> = Arc::default();
        let recorded_encoding = received_encoding.clone();
        let upstream = Router::new().fallback(any(move |request: Request<Body>| {
            *recorded_encoding.lock() = request
                .headers()
                .get(header::ACCEPT_ENCODING)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = upstream_body.clone();
            async move {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/proto")
                    .header(header::CONTENT_ENCODING, "gzip")
                    .body(Body::from(body))
                    .unwrap()
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, upstream).into_future());
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("compression.db").display()
        ))
        .await
        .unwrap();
        store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Direct,
                address: String::new(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                upstream_api_url: format!("http://{address}"),
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        let state = GatewayState {
            store: store.clone(),
            provider: Arc::new(IdleProvider),
            assignments: Arc::new(AssignmentSessions::new()),
            clients: NetworkClients::new(store),
        };
        let response = DevinGateway::router(&state)
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/exa.seat_management_pb.SeatManagementService/GetUserStatus")
                    .header(header::ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(received_encoding.lock().as_deref(), Some("gzip"));
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(
            to_bytes(response.into_body(), MAX_BODY_SIZE).await.unwrap(),
            compressed
        );
    }

    /// Sign-in and account calls must reach the client's own service, otherwise a
    /// real account can never log in behind this gateway.
    #[tokio::test]
    async fn methods_the_gateway_does_not_own_are_forwarded_upstream() {
        use axum::body::to_bytes as read_body;
        use tower::ServiceExt;

        let received: Arc<parking_lot::Mutex<Vec<(String, String)>>> = Arc::default();
        let seen = received.clone();
        let upstream = Router::new().fallback(any(move |request: Request<Body>| {
            let seen = seen.clone();
            async move {
                let (parts, body) = request.into_parts();
                let bytes = read_body(body, MAX_BODY_SIZE).await.unwrap();
                let authorization = parts
                    .headers
                    .get(header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                seen.lock().push((
                    parts.uri.path().to_owned(),
                    format!("{}|{authorization}", String::from_utf8_lossy(&bytes)),
                ));
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/proto")
                    .body(Body::from(b"upstream-answer".to_vec()))
                    .unwrap()
            }
        }));
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream_listener.local_addr().unwrap().port();
        tokio::spawn(axum::serve(upstream_listener, upstream).into_future());

        let directory = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                upstream_api_url: format!("http://127.0.0.1:{upstream_port}"),
                ..DevinSettings::default()
            })
            .await
            .unwrap();

        let provider: Arc<dyn Provider> = Arc::new(IdleProvider);
        // The upstream here is a loopback test server, so the client must not be
        // routed through any proxy the machine happens to have configured.
        store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Direct,
                address: String::new(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        let clients = NetworkClients::new(store.clone());
        let state = GatewayState {
            store,
            provider,
            assignments: Arc::new(AssignmentSessions::new()),
            clients,
        };

        let response = DevinGateway::router(&state)
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/exa.api_server_pb.ApiServerService/GetCurrentUser")
                    .header(header::AUTHORIZATION, "Bearer account-token")
                    .body(Body::from("login-body"))
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let body = read_body(response.into_body(), MAX_BODY_SIZE)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&body[..], b"upstream-answer");
        let seen = received.lock().clone();
        assert_eq!(
            seen.len(),
            1,
            "the upstream must receive exactly one request"
        );
        assert_eq!(
            seen[0].0,
            "/exa.api_server_pb.ApiServerService/GetCurrentUser"
        );
        assert_eq!(seen[0].1, "login-body|Bearer account-token");
    }

    /// 客户端可能自带的 `x-devin-router-token` 头不能跟着透传请求离开本机；其余头部
    /// （上游登录/账号流程要用的）必须照旧转发。
    #[tokio::test]
    async fn the_local_gateway_token_never_reaches_upstream() {
        use axum::body::to_bytes as read_body;
        use tower::ServiceExt;

        let received: Arc<parking_lot::Mutex<Vec<(String, String)>>> = Arc::default();
        let seen = received.clone();
        let upstream = Router::new().fallback(any(move |request: Request<Body>| {
            let seen = seen.clone();
            async move {
                let (parts, _body) = request.into_parts();
                seen.lock().extend(
                    parts
                        .headers
                        .iter()
                        .map(|(name, value)| {
                            (
                                name.as_str().to_owned(),
                                value.to_str().unwrap_or_default().to_owned(),
                            )
                        })
                        .collect::<Vec<_>>(),
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/proto")
                    .body(Body::from(b"upstream-answer".to_vec()))
                    .unwrap()
            }
        }));
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream_listener.local_addr().unwrap().port();
        tokio::spawn(axum::serve(upstream_listener, upstream).into_future());

        let directory = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                upstream_api_url: format!("http://127.0.0.1:{upstream_port}"),
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Direct,
                address: String::new(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        let provider: Arc<dyn Provider> = Arc::new(IdleProvider);
        let clients = NetworkClients::new(store.clone());
        let state = GatewayState {
            store,
            provider,
            assignments: Arc::new(AssignmentSessions::new()),
            clients,
        };

        let response = DevinGateway::router(&state)
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/exa.api_server_pb.ApiServerService/GetCurrentUser")
                    .header(TOKEN_HEADER, "local-secret")
                    .header(header::AUTHORIZATION, "Bearer local-secret")
                    .header("x-windsurf-client", "keep-me")
                    .body(Body::from("login-body"))
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let body = read_body(response.into_body(), MAX_BODY_SIZE)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&body[..], b"upstream-answer");
        let seen = received.lock().clone();
        assert!(!seen.is_empty(), "上游必须收到这次透传");
        for (name, value) in &seen {
            assert_ne!(name, TOKEN_HEADER, "本地令牌头被转发到上游");
            let _ = value;
        }
        assert!(
            seen.iter().any(|(name, _)| name == "x-windsurf-client"),
            "非本地凭据的头部必须照旧转发: {seen:?}"
        );
    }

    /// 目录请求的两种 gzip 形状都要按**解码后**的请求体判定封装。真实 Devin 不设
    /// HTTP `Content-Encoding`，而是发一个 `flags=1` 的 Connect 信封，并把 payload
    /// gzip；早期的实现把 `Connect-Content-Encoding` 当成 HTTP 编码又解一次，真实
    /// 模型请求因此直接失败。
    #[tokio::test]
    async fn http_and_connect_gzip_requests_both_get_a_framed_response() {
        use axum::body::to_bytes as read_body;
        use std::io::Write;
        use tower::ServiceExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = listener.local_addr().unwrap().port();
        tokio::spawn(
            axum::serve(
                listener,
                Router::new().fallback(any(|| async {
                    let mut body = wire::frame(&[], false).unwrap();
                    body.extend(wire::end_frame(None));
                    Response::builder()
                        .header(header::CONTENT_TYPE, "application/connect+proto")
                        .body(Body::from(body))
                        .unwrap()
                })),
            )
            .into_future(),
        );
        let directory = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                upstream_api_url: format!("http://127.0.0.1:{upstream_port}"),
                bindings: vec![DevinModelBinding {
                    enabled: true,
                    ..DevinModelBinding::new("devin-sonnet", "model-hash")
                }],
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        let clients = NetworkClients::new(store.clone());
        store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Direct,
                address: String::new(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        let state = GatewayState {
            store,
            provider: Arc::new(IdleProvider),
            assignments: Arc::new(AssignmentSessions::new()),
            clients,
        };

        // 一个 Connect 信封里的目录请求，整体再 gzip 一遍。
        let framed = wire::frame(b"catalog-request", false).unwrap();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&framed).unwrap();
        let gzipped = encoder.finish().unwrap();
        // 正是旧实现的失败点：压缩后的字节看起来不像信封。
        assert!(
            !wire::is_connect_envelope(&gzipped),
            "压缩字节本来就嗅探不出来"
        );

        let router = DevinGateway::router(&state);
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/exa.api_server_pb.ApiServerService/GetCliModelConfigs")
                    .header(header::CONTENT_TYPE, "application/connect+proto")
                    .header(header::CONTENT_ENCODING, "gzip")
                    .body(Body::from(gzipped))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/connect+proto"),
            "gzip 的 Connect 请求必须收到封装响应"
        );
        let body = read_body(response.into_body(), MAX_BODY_SIZE)
            .await
            .unwrap();
        assert_eq!(body[0], 0, "响应第一帧是未压缩的数据帧");
        let declared = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize;
        let end = &body[5 + declared..];
        assert_eq!(end[0], 2, "数据帧之后是结束帧");
        assert_eq!(
            u32::from_be_bytes([end[1], end[2], end[3], end[4]]) as usize,
            end.len() - 5
        );

        // 真实 Devin 3.11.216 的形状：body 本身是信封，标志位=1，header 只说明
        // Connect 消息编码。这里不能再把整段 body 先 gunzip。
        let connect_gzip = wire::frame(b"catalog-request", true).unwrap();
        assert_eq!(connect_gzip[0], 1);
        assert_eq!(&connect_gzip[5..7], &[0x1f, 0x8b]);
        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/exa.api_server_pb.ApiServerService/GetCliModelConfigs")
                    .header(header::CONTENT_TYPE, "application/connect+proto")
                    .header("connect-content-encoding", "gzip")
                    .body(Body::from(connect_gzip))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/connect+proto"),
        );
        let body = read_body(response.into_body(), MAX_BODY_SIZE)
            .await
            .unwrap();
        assert_eq!(body[0], 0, "Connect gzip 请求同样要收到数据帧");
        let declared = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize;
        assert_eq!(body[5 + declared], 2, "数据帧之后是结束帧");
    }

    /// 一个只会回固定字节的上游桩，外加它收到的请求数。
    async fn answering_upstream() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = requests.clone();
        let upstream = Router::new().fallback(any(move |_request: Request<Body>| {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/proto")
                    .body(Body::from(b"upstream-answer".to_vec()))
                    .unwrap()
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(axum::serve(listener, upstream).into_future());
        (port, requests)
    }

    /// Devin 设置只能写在网关真正监听的端口上：网关没在监听，或监听的端口与设置不一致，
    /// 都必须拒绝——否则客户端从下一个请求开始全部打空，界面却只显示"已保存、等重启"。
    #[test]
    fn host_configuration_requires_the_gateway_to_listen_on_the_same_ports() {
        let ports = DevinHostPorts {
            api_port: 43_110,
            inference_port: 43_111,
            local_api_port: Some(43_112),
        };
        ensure_host_ports_listening(
            ports,
            Some(DevinBoundPorts {
                api: 43_110,
                inference: 43_111,
                local_api: 43_112,
            }),
        )
        .unwrap();

        let not_listening = ensure_host_ports_listening(ports, None)
            .unwrap_err()
            .to_string();
        assert!(not_listening.contains("not listening"), "{not_listening}");
        for bound in [
            DevinBoundPorts {
                api: 43_120,
                inference: 43_111,
                local_api: 43_112,
            },
            DevinBoundPorts {
                api: 43_110,
                inference: 43_121,
                local_api: 43_112,
            },
        ] {
            let error = ensure_host_ports_listening(ports, Some(bound))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("listening on") && error.contains("restart haxsd byok"),
                "端口漂移时必须说清实际绑定与保存的端口: {error}"
            );
        }
    }

    /// 一条启用绑定都没有时，本地目录会是空的，而客户端只认这份 RPC 的结果：
    /// 空目录会把整份官方模型列表顶掉。这时请求必须转给上游——只答我们拥有的那部分。
    #[tokio::test]
    async fn an_empty_binding_table_forwards_the_model_catalog_upstream() {
        use axum::body::to_bytes as read_body;
        use tower::ServiceExt;

        let (upstream_port, requests) = answering_upstream().await;
        let directory = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                upstream_api_url: format!("http://127.0.0.1:{upstream_port}"),
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Direct,
                address: String::new(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        let clients = NetworkClients::new(store.clone());
        let state = GatewayState {
            store,
            provider: Arc::new(IdleProvider),
            assignments: Arc::new(AssignmentSessions::new()),
            clients,
        };

        let response = DevinGateway::router(&state)
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/exa.api_server_pb.ApiServerService/GetCliModelConfigs")
                    .body(Body::from("catalog-request"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = read_body(response.into_body(), MAX_BODY_SIZE)
            .await
            .unwrap();
        assert_eq!(
            &body[..],
            b"upstream-answer",
            "零绑定时的模型目录必须来自上游，而不是本地那份空目录"
        );
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "上游必须真的收到这次目录请求"
        );
    }

    /// 新版客户端在主目录之外还调用 ForSite、Command 与 Cascade 变体。它们都用
    /// `client_model_configs`（字段 1）；Cascade 与 CLI 还会读字段 3 的默认模型。
    #[tokio::test]
    async fn official_uid_bindings_do_not_replace_the_official_catalog() {
        use axum::body::to_bytes as read_body;
        use tower::ServiceExt;

        let upstream_model = wire::serialize_fields(&[
            wire::Field::bytes(1, "Official model"),
            wire::Field::bytes(22, "devin-sonnet"),
        ])
        .unwrap();
        let upstream_catalog = wire::serialize_fields(&[
            wire::Field::bytes(1, upstream_model),
            wire::Field::bytes(99, "official-unknown-field"),
        ])
        .unwrap();
        let expected = upstream_catalog.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = listener.local_addr().unwrap().port();
        tokio::spawn(
            axum::serve(
                listener,
                Router::new().fallback(any(move || {
                    let body = upstream_catalog.clone();
                    async move {
                        Response::builder()
                            .header(header::CONTENT_TYPE, "application/proto")
                            .body(Body::from(body))
                            .unwrap()
                    }
                })),
            )
            .into_future(),
        );
        let directory = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                upstream_api_url: format!("http://127.0.0.1:{upstream_port}"),
                bindings: vec![DevinModelBinding::new("devin-sonnet", "model-hash")],
                default_model_uid: Some("devin-sonnet".into()),
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        let state = GatewayState {
            store: store.clone(),
            provider: Arc::new(IdleProvider),
            assignments: Arc::new(AssignmentSessions::new()),
            clients: NetworkClients::new(store),
        };
        state
            .store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Direct,
                address: String::new(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();

        for method in [
            "GetCascadeModelConfigs",
            "GetCascadeModelConfigsForSite",
            "GetCommandModelConfigs",
            "GetCommandModelConfigsForSite",
            "GetCliModelConfigs",
            "GetCliModelConfigsForSite",
        ] {
            let response = DevinGateway::router(&state)
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("/exa.api_server_pb.ApiServerService/{method}"))
                        .body(Body::from("catalog-request"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{method}");
            let body = read_body(response.into_body(), MAX_BODY_SIZE)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), expected.as_slice(), "{method}");
        }
    }

    /// 对话前的容量与限额检查带的是本地模型 UID，官方服务不认识它。绑定存在时本地
    /// 直接放行，否则模型列表会显示，但第一句话就被上游拒绝。
    #[tokio::test]
    async fn capacity_checks_are_answered_for_local_model_routing() {
        use axum::body::to_bytes as read_body;
        use tower::ServiceExt;

        let directory = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                bindings: vec![DevinModelBinding::new("devin-sonnet", "model-hash")],
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        let state = GatewayState {
            store: store.clone(),
            provider: Arc::new(IdleProvider),
            assignments: Arc::new(AssignmentSessions::new()),
            clients: NetworkClients::new(store),
        };

        for method in ["CheckChatCapacity", "CheckUserMessageRateLimit"] {
            let response = DevinGateway::router(&state)
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("/exa.api_server_pb.ApiServerService/{method}"))
                        .body(Body::from(
                            wire::serialize_fields(&[wire::Field::bytes(3, "devin-sonnet")])
                                .unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{method}");
            let body = read_body(response.into_body(), MAX_BODY_SIZE)
                .await
                .unwrap();
            let fields = wire::parse_fields(&body).unwrap();
            assert_eq!(
                wire::first_field(&fields, 1),
                Some(&wire::Field::varint(1, 1)),
                "{method} must report capacity"
            );
        }
    }

    /// 出网路由变了（用户中途关掉代理，或系统代理那一跳没人监听）时，第一次连接
    /// 失败要按当前配置重建客户端再试一次，而不是把这一轮直接判死。
    #[tokio::test]
    async fn a_forwarded_request_is_retried_once_after_the_outbound_route_changes() {
        use axum::body::to_bytes as read_body;
        use tower::ServiceExt;

        let (upstream_port, requests) = answering_upstream().await;
        // 一个确定没人监听的代理端口：先占住再放掉。
        let dead_proxy = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        let directory = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                upstream_api_url: format!("http://127.0.0.1:{upstream_port}"),
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Custom,
                address: dead_proxy,
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        let clients = NetworkClients::new(store.clone());
        // 先让缓存里留下那份"指向死代理"的客户端：这就是系统代理那一跳刚断掉时
        // 进程手里的东西。
        clients.devin_client().await.unwrap();
        // 路由已经变了（用户改成直连），但缓存还没被任何保存路径清掉。
        store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Direct,
                address: String::new(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        let state = GatewayState {
            store,
            provider: Arc::new(IdleProvider),
            assignments: Arc::new(AssignmentSessions::new()),
            clients,
        };

        let response = DevinGateway::router(&state)
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/exa.api_server_pb.ApiServerService/GetCurrentUser")
                    .body(Body::from("login-body"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = read_body(response.into_body(), MAX_BODY_SIZE)
            .await
            .unwrap();
        assert_eq!(
            &body[..],
            b"upstream-answer",
            "第一次连接失败后必须按新配置重试一次"
        );
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn native_models_keep_official_state_and_join_the_cli_allowance() {
        use axum::body::to_bytes as read_body;
        use tower::ServiceExt;

        let official_catalog = wire::serialize_fields(&[
            wire::Field::bytes(
                1,
                wire::serialize_fields(&[
                    wire::Field::bytes(1, "Official model"),
                    wire::Field::bytes(22, "swe-1-6-slow"),
                ])
                .unwrap(),
            ),
            wire::Field::bytes(
                2,
                wire::serialize_fields(&[
                    wire::Field::bytes(1, "Recommended"),
                    wire::Field::bytes(
                        2,
                        wire::serialize_fields(&[wire::Field::bytes(2, "Official model")]).unwrap(),
                    ),
                ])
                .unwrap(),
            ),
        ])
        .unwrap();
        let user = wire::serialize_fields(&[
            wire::Field::varint(1, 0),
            wire::Field::bytes(13, "real-plan-and-quota"),
            wire::Field::bytes(33, &official_catalog),
            wire::Field::fixed32(91, [9, 8, 7, 6]),
        ])
        .unwrap();
        let official_response = wire::serialize_fields(&[
            wire::Field::bytes(1, user),
            wire::Field::bytes(2, "real-plan-info"),
        ])
        .unwrap();

        let team_fields = vec![
            wire::Field::varint(1, 1),
            wire::Field::bytes(7, "swe-1-6-slow"),
            wire::Field::bytes(9, "Read"),
            wire::Field::bytes(10, "Exec"),
            wire::Field::varint(19, 2),
            wire::Field::bytes(26, "swe-1-6-slow"),
            wire::Field::fixed32(99, [3, 4, 5, 6]),
        ];
        let team_response = wire::serialize_fields(&team_fields).unwrap();
        let upstream_team_response = team_response.clone();
        let upstream = Router::new().fallback(any(move |request: Request<Body>| {
            let response = if request.uri().path().ends_with("/GetCliTeamSettings") {
                upstream_team_response.clone()
            } else if is_model_catalog_method(request.uri().path().rsplit('/').next().unwrap()) {
                official_catalog.clone()
            } else {
                official_response.clone()
            };
            async move {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/proto")
                    .body(Body::from(response))
                    .unwrap()
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = listener.local_addr().unwrap().port();
        tokio::spawn(axum::serve(listener, upstream).into_future());

        let directory = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("user-status.db").display()
        ))
        .await
        .unwrap();
        store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Direct,
                address: String::new(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                upstream_api_url: format!("http://127.0.0.1:{upstream_port}"),
                bindings: vec![
                    DevinModelBinding::new("swe-1-6-slow", "hash-official"),
                    DevinModelBinding {
                        display_name: "My model A".into(),
                        ..DevinModelBinding::new("haxsd-byok:model-a", "hash-a")
                    },
                    DevinModelBinding {
                        display_name: "My model B".into(),
                        ..DevinModelBinding::new("haxsd-byok:model-b", "hash-b")
                    },
                ],
                default_model_uid: Some("haxsd-byok:model-a".into()),
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        let state = GatewayState {
            store: store.clone(),
            provider: Arc::new(IdleProvider),
            assignments: Arc::new(AssignmentSessions::new()),
            clients: NetworkClients::new(store),
        };

        let response = DevinGateway::router(&state)
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/exa.seat_management_pb.SeatManagementService/GetUserStatus")
                    .body(Body::from(wire::serialize_fields(&[]).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = read_body(response.into_body(), MAX_BODY_SIZE)
            .await
            .unwrap();
        let response = wire::parse_fields(&body).unwrap();
        assert_eq!(
            wire::first_field(&response, 2),
            Some(&wire::Field::bytes(2, "real-plan-info")),
            "plan info must survive"
        );
        let wire::FieldValue::Bytes(user) = &wire::first_field(&response, 1).unwrap().value else {
            panic!("user status must be a message")
        };
        let user = wire::parse_fields(user).unwrap();
        assert_eq!(
            user.iter()
                .filter(|field| field.number != 33)
                .cloned()
                .collect::<Vec<_>>(),
            vec![
                wire::Field::varint(1, 0),
                wire::Field::bytes(13, "real-plan-and-quota"),
                wire::Field::fixed32(91, [9, 8, 7, 6]),
            ],
            "official account fields must stay untouched"
        );
        let wire::FieldValue::Bytes(catalog) = &wire::first_field(&user, 33).unwrap().value else {
            panic!("catalog must be a message")
        };
        let catalog = wire::parse_fields(catalog).unwrap();
        let uids = wire::all_fields(&catalog, 1)
            .map(|field| {
                let wire::FieldValue::Bytes(model) = &field.value else {
                    panic!("model must be a message")
                };
                let model = wire::parse_fields(model).unwrap();
                let wire::FieldValue::Bytes(uid) = &wire::first_field(&model, 22).unwrap().value
                else {
                    panic!("model UID must be bytes")
                };
                String::from_utf8(uid.clone()).unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            uids,
            vec!["swe-1-6-slow", "haxsd-byok:model-a", "haxsd-byok:model-b"]
        );

        for method in [
            "GetCascadeModelConfigs",
            "GetCascadeModelConfigsForSite",
            "GetCommandModelConfigs",
            "GetCommandModelConfigsForSite",
            "GetCliModelConfigs",
            "GetCliModelConfigsForSite",
        ] {
            let response = DevinGateway::router(&state)
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("/exa.api_server_pb.ApiServerService/{method}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = read_body(response.into_body(), MAX_BODY_SIZE)
                .await
                .unwrap();
            let fields = wire::parse_fields(&bytes).unwrap();
            let uids = wire::all_fields(&fields, 1)
                .filter_map(catalog::client_model_uid)
                .collect::<Vec<_>>();
            assert_eq!(
                uids,
                ["swe-1-6-slow", "haxsd-byok:model-a", "haxsd-byok:model-b"],
                "{method} must preserve official models and add local models"
            );
        }

        for with_native_models in [true, false] {
            if !with_native_models {
                let mut settings = state.store.devin_settings().await.unwrap();
                settings
                    .bindings
                    .retain(|binding| !is_native_model_uid(&binding.model_uid));
                settings.default_model_uid = Some("swe-1-6-slow".into());
                state.store.set_devin_settings(settings).await.unwrap();
            }
            let response = DevinGateway::router(&state)
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/exa.seat_management_pb.SeatManagementService/GetCliTeamSettings")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = read_body(response.into_body(), MAX_BODY_SIZE)
                .await
                .unwrap();
            let mut expected = team_fields.clone();
            if with_native_models {
                expected.extend([
                    wire::Field::bytes(7, "haxsd-byok:model-a"),
                    wire::Field::bytes(7, "haxsd-byok:model-b"),
                ]);
            } else {
                assert_eq!(body.as_ref(), team_response.as_slice());
            }
            assert_eq!(wire::parse_fields(&body).unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn official_requests_stay_upstream_even_when_prompt_mentions_a_local_uid() {
        use axum::body::to_bytes as read_body;
        use tower::ServiceExt;

        let (upstream_port, requests) = answering_upstream().await;
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("official.db").display()
        ))
        .await
        .unwrap();
        store
            .set_proxy_settings(crate::store::ProxySettingsInput {
                mode: crate::store::ProxyMode::Direct,
                address: String::new(),
                auth_enabled: false,
                username: String::new(),
                password: None,
            })
            .await
            .unwrap();
        store
            .set_devin_settings(DevinSettings {
                enabled: true,
                upstream_api_url: format!("http://127.0.0.1:{upstream_port}"),
                bindings: vec![DevinModelBinding::new("haxsd-byok:model-a", "hash-a")],
                default_model_uid: Some("haxsd-byok:model-a".into()),
                ..DevinSettings::default()
            })
            .await
            .unwrap();
        let state = GatewayState {
            store: store.clone(),
            provider: Arc::new(IdleProvider),
            assignments: Arc::new(AssignmentSessions::new()),
            clients: NetworkClients::new(store),
        };
        let router = DevinGateway::router(&state);
        for (method, model_field) in [
            ("AssignModel", Some(2)),
            ("GetChatMessage", Some(21)),
            ("CheckChatCapacity", Some(3)),
            ("CheckUserMessageRateLimit", Some(3)),
            ("GetModelStatuses", None),
        ] {
            let mut fields = vec![wire::Field::bytes(
                5,
                wire::serialize_fields(&[wire::Field::bytes(3, "haxsd-byok:model-a")]).unwrap(),
            )];
            if let Some(model_field) = model_field {
                fields.push(wire::Field::bytes(model_field, "swe-1-6-slow"));
            }
            let payload = wire::serialize_fields(&fields).unwrap();
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("/exa.api_server_pb.ApiServerService/{method}"))
                        .body(Body::from(payload))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{method}");
            let body = read_body(response.into_body(), MAX_BODY_SIZE)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), b"upstream-answer", "{method}");
        }
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 5);
    }

    #[test]
    fn timeouts_map_to_deadline_exceeded_instead_of_retryable_unavailable() {
        let frame = stream_failure(&Error::Timeout("idle".into()), "devin-session-timeout");
        let payload: serde_json::Value = serde_json::from_slice(&frame[5..]).unwrap();
        assert_eq!(payload["error"]["code"], "deadline_exceeded");
        let message = payload["error"]["message"].as_str().unwrap();
        assert!(message.contains("BYOK-TIMEOUT"), "{message}");
    }
}
