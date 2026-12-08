//! Wires the Cursor-facing API routes.

use axum::{
    body::{Body, Bytes},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;

pub mod bidi;
/// 本机 Cursor 入口的调用方校验。
mod entry;
mod handlers;
pub mod proxy;
mod run_sse;

pub use handlers::router;

/// Cursor 侧入口的请求体上限。手写的 `to_bytes` 不受 `DefaultBodyLimit` 保护,所以真正
/// 卡住它的是这个常量,两处读 body 必须用同一个值。请求体先整段读进内存是既有取舍
/// (出网失败后要重发),更要有上界:解压层会丢掉 `content-length`,一段小 gzip 足以放大成
/// 几 GB,把整个进程拖垮。
pub(crate) const MAX_REQUEST_BODY: usize = 64 * 1024 * 1024;

/// 读请求体:一到 `limit` 就返回 413,并且**立刻停止读**——剩下的正文不再进内存。
///
/// 这里不用 `axum::body::to_bytes`:它把"超过上限"与"这次传输坏了"混成同一个错误,而两者
/// 对客户端的意义不同(413 是请求本身太大,400 是传输失败)。`DefaultBodyLimit` 又只对
/// `Bytes`/`Json` 这类 extractor 生效,本模块是手写 `Request<Body>`,所以上限只能自己判。
pub(crate) async fn read_request_body(body: Body, limit: usize) -> Result<Bytes, StatusCode> {
    let mut stream = body.into_data_stream();
    let mut collected = bytes::BytesMut::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
        if collected.len() + chunk.len() > limit {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        collected.extend_from_slice(&chunk);
    }
    Ok(collected.freeze())
}

/// 超限响应的正文:把上限写进去,日志与客户端都能直接看到是多少。
pub(crate) fn body_too_large_body(limit: usize) -> String {
    format!("request body is larger than the {limit} byte limit")
}

/// 超限响应。[`crate::api::cursor::proxy::forward_buffered`] 那条路径要自己拼结构体,
/// 所以正文文案与状态码分成两个函数,避免两处各写一份再慢慢分叉。
pub(crate) fn body_too_large_response(limit: usize) -> Response<Body> {
    (StatusCode::PAYLOAD_TOO_LARGE, body_too_large_body(limit)).into_response()
}

/// 本地 Cursor 路由的 CORS 处理。
///
/// Cursor 渲染进程（origin 形如 `vscode-file://vscode-app`）会对账号/控制面路由发 CORS
/// 请求；**预检 OPTIONS 天然没有 Authorization**，不能套用「调用方身份」判据（那会把
/// 预检打成 401，浏览器随后把所有实际请求标成网络错误）。这里在身份中间件之前直接回答
/// 预检，并给实际响应补上回显 Origin 的 CORS 头。
///
/// 只服务本地回环入口，并且只对 Cursor 的真实 Electron origin 回显；其它来源由
/// `reject_cross_site_cursor` 在进入 handler 前拒绝。
/// Cursor 渲染进程的真实 origin。只允许 Electron 的自定义 scheme；网页的
/// `http(s)://`、沙箱 iframe 的 `null` 以及其它本机端口都不在名单里。
const CURSOR_ORIGIN_SCHEMES: [&str; 4] = [
    "vscode-file://",
    "vscode-webview://",
    "cursor://",
    "cursor-file://",
];

fn cursor_origin_allowed(origin: &axum::http::HeaderValue) -> bool {
    origin.to_str().is_ok_and(|origin| {
        let origin = origin.trim().to_ascii_lowercase();
        CURSOR_ORIGIN_SCHEMES
            .iter()
            .any(|scheme| origin.starts_with(scheme))
    })
}

/// 只接受本机回环或 Cursor 官方域名的 Host。
///
/// 同源页面发起的 GET 没有 Origin、`Sec-Fetch-Site` 也是 `same-origin`；如果不校验 Host，
/// DNS rebinding 页面（`http://rebind.example` 解析到 127.0.0.1）就能绕过 Origin 判据。
/// 本地代理转发时 Host 可能被改写成 Cursor 域名，因此官方域名也放行。
fn cursor_host_allowed(host: &axum::http::HeaderValue) -> bool {
    host.to_str().is_ok_and(cursor_host_str_allowed)
}

fn cursor_host_str_allowed(host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    let hostname = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        host.split(':').next().unwrap_or(&host)
    };
    matches!(hostname, "127.0.0.1" | "localhost" | "::1")
        || hostname == "cursor.sh"
        || hostname.ends_with(".cursor.sh")
}

/// 跨站页面在进入 Cursor 路由之前就被拒绝。
///
/// 只靠 CORS 不够：一个表单 POST 或 `no-cors` 请求仍会执行，只是读不到响应。
/// Cursor 的正常请求要么不带 Origin（本机原生调用），要么带 Electron 的
/// `vscode-file://` / `vscode-webview://` / `cursor://`。
pub(crate) async fn reject_cross_site_cursor(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // DNS rebinding 的同源请求不带 Origin；Host 是唯一能区分“本机页面”和“外部域名”的
    // 头（浏览器按 URL 设置，网页无法伪造），必须在 Origin/Sec-Fetch-Site 之前检查。
    if let Some(host) = request.headers().get(axum::http::header::HOST) {
        if !cursor_host_allowed(host) {
            return (StatusCode::FORBIDDEN, "cross-site request rejected").into_response();
        }
    } else if let Some(authority) = request.uri().authority() {
        // HTTP/2 用 `:authority` 而不是 `Host`；少了这条，h2 请求的 Host 校验就整体跳过，
        // DNS rebinding 页面能直接进来。
        if !cursor_host_str_allowed(authority.as_str()) {
            return (StatusCode::FORBIDDEN, "cross-site request rejected").into_response();
        }
    }
    // Cursor 渲染进程从 `vscode-file://` 访问 `https://api2.cursor.sh` 时，浏览器会把
    // 请求标成 `Sec-Fetch-Site: cross-site`（scheme 不同），但 Origin 仍然是允许的
    // Electron scheme。Origin 由浏览器控制、网页无法伪造，因此允许 Origin 命中白名单
    // 的请求；`Sec-Fetch-Site` 只用于没有 Origin 的跨站表单/no-cors 兜底。
    if let Some(origin) = request.headers().get(axum::http::header::ORIGIN) {
        if !cursor_origin_allowed(origin) {
            return (StatusCode::FORBIDDEN, "cross-site request rejected").into_response();
        }
    } else if request
        .headers()
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("cross-site"))
    {
        return (StatusCode::FORBIDDEN, "cross-site request rejected").into_response();
    }
    next.run(request).await
}

pub(crate) async fn local_cors(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    fn header(request: &axum::extract::Request, name: &str) -> Option<String> {
        request
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    }

    let origin = header(&request, "origin");
    let requested_headers = header(&request, "access-control-request-headers");
    let preflight = request.method() == axum::http::Method::OPTIONS;
    let mut response = if preflight {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NO_CONTENT;
        response
    } else {
        next.run(request).await
    };
    let Some(origin) = origin else {
        return response;
    };
    let Ok(origin) = axum::http::HeaderValue::from_str(&origin) else {
        return response;
    };
    if !cursor_origin_allowed(&origin) {
        // 外层 `reject_cross_site_cursor` 已经拦过；这里兜底，避免预检被误放行。
        return (StatusCode::FORBIDDEN, "cross-site request rejected").into_response();
    }
    let headers = response.headers_mut();
    headers.insert(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    headers.insert(
        axum::http::header::VARY,
        axum::http::HeaderValue::from_static("origin"),
    );
    headers.insert(
        axum::http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        axum::http::HeaderValue::from_static("true"),
    );
    if preflight {
        headers.insert(
            axum::http::header::ACCESS_CONTROL_ALLOW_METHODS,
            axum::http::HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        if let Some(requested_headers) = requested_headers {
            if let Ok(value) = axum::http::HeaderValue::from_str(&requested_headers) {
                headers.insert(axum::http::header::ACCESS_CONTROL_ALLOW_HEADERS, value);
            }
        }
        headers.insert(
            axum::http::header::ACCESS_CONTROL_MAX_AGE,
            axum::http::HeaderValue::from_static("600"),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use super::*;

    /// 一个永远不会结束的请求体:每拉一次就多 16 字节,并记账"被拉走了几块"。
    fn endless_body(pulled: Arc<AtomicUsize>) -> Body {
        Body::from_stream(futures_util::stream::repeat_with(move || {
            pulled.fetch_add(1, Ordering::SeqCst);
            Ok::<_, std::io::Error>(Bytes::from_static(&[b'x'; 16]))
        }))
    }

    /// 上限本身是 64 MiB，不是 `usize::MAX`：这条审计修的就是"三处读 body 都没有上界"，
    /// 所以把常量改回无上限必须有用例拦下。
    #[test]
    fn the_request_body_limit_stays_at_64_mib() {
        assert_eq!(MAX_REQUEST_BODY, 64 * 1024 * 1024);
    }

    /// HTTP/2 用 `:authority` 而不是 `Host`；没有回退时 h2 请求的 Host 校验被整体跳过。
    #[tokio::test]
    async fn http2_authority_is_checked_when_there_is_no_host_header() {
        use axum::{body::Body, http::StatusCode, routing::post, Router};
        use tower::ServiceExt as _;

        let app = Router::new()
            .route("/probe", post(|| async { "ok" }))
            .layer(axum::middleware::from_fn(reject_cross_site_cursor));

        let request = |uri: &str| {
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri(uri)
                .body(Body::empty())
                .unwrap()
        };

        let denied = app
            .clone()
            .oneshot(request("https://evil.example/probe"))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        for allowed in [
            "https://api2.cursor.sh/probe",
            "http://127.0.0.1:43120/probe",
        ] {
            let response = app.clone().oneshot(request(allowed)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{allowed}");
        }
    }

    /// CORS 预检（OPTIONS）没有 Authorization，必须在身份判据之前被回答；否则 Cursor 的
    /// 账号/计费面板会先被 401 打断。实际请求仍要过身份判据。
    #[tokio::test]
    async fn cors_preflight_is_answered_before_the_caller_identity_check() {
        use axum::{body::Body, http::StatusCode, routing::post, Router};
        use tower::ServiceExt as _;

        let app = Router::new()
            .route(
                "/aiserver.v1.AiService/AvailableModels",
                post(|| async { "ok" }),
            )
            .layer(axum::middleware::from_fn(
                super::entry::require_local_cursor_caller,
            ))
            .layer(axum::middleware::from_fn(local_cors))
            .layer(axum::middleware::from_fn(reject_cross_site_cursor));

        let build = |method: axum::http::Method, authorization: Option<&str>| {
            let mut builder = axum::http::Request::builder()
                .method(method)
                .uri("/aiserver.v1.AiService/AvailableModels")
                .header("origin", "vscode-file://vscode-app")
                .header("host", "127.0.0.1:43110")
                // Cursor 的 renderer 从自定义 scheme 访问 https 时，Chromium 会标 cross-site；
                // 允许的 Origin 必须仍然放行，否则账号/计费面板会被 403。
                .header("sec-fetch-site", "cross-site")
                .header(
                    super::proxy::UPSTREAM_URL_HEADER,
                    "https://api2.cursor.sh/aiserver.v1.AiService/AvailableModels",
                );
            if let Some(value) = authorization {
                builder = builder.header("authorization", value);
            }
            builder.body(Body::empty()).unwrap()
        };

        let preflight = app
            .clone()
            .oneshot(build(axum::http::Method::OPTIONS, None))
            .await
            .unwrap();
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            preflight
                .headers()
                .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some("vscode-file://vscode-app")
        );

        let denied = app
            .clone()
            .oneshot(build(axum::http::Method::POST, None))
            .await
            .unwrap();
        assert_eq!(
            denied.status(),
            StatusCode::UNAUTHORIZED,
            "非 OPTIONS 的匿名请求仍必须被拒"
        );

        let accepted = app
            .clone()
            .oneshot(build(axum::http::Method::POST, Some("Bearer token")))
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::OK);
        assert!(
            accepted
                .headers()
                .contains_key(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
            "实际响应也要带 CORS 头，浏览器才读得到"
        );
    }

    /// 网页的跨站请求不能只靠 CORS 拦：简单请求/表单 POST 仍会执行。
    /// 非 Electron scheme 的 Origin、沙箱 iframe 与 Sec-Fetch-Site: cross-site 都必须在
    /// 进入 handler 之前被拒。
    #[tokio::test]
    async fn cross_site_origins_are_refused_before_the_cursor_handler() {
        use axum::{body::Body, http::StatusCode, routing::post, Router};
        use tower::ServiceExt as _;

        let app = Router::new()
            .route(
                "/aiserver.v1.AiService/AvailableModels",
                post(|| async { "ok" }),
            )
            .layer(axum::middleware::from_fn(local_cors))
            .layer(axum::middleware::from_fn(reject_cross_site_cursor));

        for (name, value) in [
            ("origin", "https://evil.example"),
            ("origin", "null"),
            ("sec-fetch-site", "cross-site"),
            // DNS rebinding：同源 GET 没有 Origin，Host 是外部域名。
            ("host", "rebind.example:43110"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(axum::http::Method::POST)
                        .uri("/aiserver.v1.AiService/AvailableModels")
                        .header(name, value)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{name}: {value} must not reach the handler"
            );
        }

        for allowed_origin in ["vscode-file://vscode-app", "cursor-file://renderer"] {
            let allowed = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(axum::http::Method::POST)
                        .uri("/aiserver.v1.AiService/AvailableModels")
                        .header("origin", allowed_origin)
                        .header("sec-fetch-site", "cross-site")
                        .header("host", "127.0.0.1:43110")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(allowed.status(), StatusCode::OK, "{allowed_origin}");
            assert_eq!(
                allowed
                    .headers()
                    .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|value| value.to_str().ok()),
                Some(allowed_origin)
            );
        }

        let preflight = app
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::OPTIONS)
                    .uri("/aiserver.v1.AiService/AvailableModels")
                    .header("origin", "cursor-file://renderer")
                    .header("sec-fetch-site", "cross-site")
                    .header("host", "127.0.0.1:43110")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            preflight
                .headers()
                .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some("cursor-file://renderer")
        );
    }

    /// 上限之内的正文原样收下(边界包含:正好等于上限也要通过)。
    #[tokio::test]
    async fn a_request_body_within_the_limit_is_read_whole() {
        let body = Body::from("0123456789");

        let collected = read_request_body(body, 10).await.unwrap();

        assert_eq!(collected, Bytes::from_static(b"0123456789"));
    }

    /// 超限:413,而且停在第一个越界的块上——不把剩下的正文读进内存。
    #[tokio::test]
    async fn a_request_body_over_the_limit_is_rejected_without_reading_the_rest() {
        let pulled = Arc::new(AtomicUsize::new(0));

        let status = read_request_body(endless_body(pulled.clone()), 32)
            .await
            .unwrap_err();

        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            pulled.load(Ordering::SeqCst),
            3,
            "32 字节上限:两块刚好到界,第三块一到就该停手(多拉的每一块都是白读的内存)"
        );
    }

    /// 传输本身坏了(不是超限)仍然是 400:两件事不能混成一个状态码。
    #[tokio::test]
    async fn a_broken_body_is_a_bad_request_not_a_size_problem() {
        let broken = futures_util::stream::iter([Err::<Bytes, _>(std::io::Error::other("cut"))]);

        let status = read_request_body(Body::from_stream(broken), 64)
            .await
            .unwrap_err();

        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
