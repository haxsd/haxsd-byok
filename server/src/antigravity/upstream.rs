//! Antigravity 上游透传。
//!
//! `CLOUD_CODE_URL` 覆盖后，客户端登录后的全部 CloudCode 请求都会打到本机。
//! 目录、角色和生成由网关改写；其余请求（`loadCodeAssist`、`onboardUser`、配额、
//! 用户信息等）必须原样转给官方端点，客户端才能完成登录和初始化。
//! 转发沿用客户端自己的凭据头，宿主不保存 token。

use std::{fmt, time::Duration};

use axum::{
    body::Bytes,
    http::{HeaderMap, Method, StatusCode},
};
use serde_json::Value;

use crate::network::NetworkClients;

/// CloudCode（CCPA）生产端点；客户端的 `/v1internal:*` 都发到这里。
pub(crate) const CLOUD_CODE_BASE: &str = "https://daily-cloudcode-pa.googleapis.com";
/// AICode 端点；企业账号被路由到 AICode 时使用。
pub(crate) const AI_CODE_BASE: &str = "https://aicode.googleapis.com";
/// Gemini Developer API 端点；原生 Gemini 模型和 genai SDK 请求的兜底。
pub(crate) const GEMINI_BASE: &str = "https://generativelanguage.googleapis.com";

/// 透传请求体上限，与生成请求一致。
const FORWARD_BODY_LIMIT: usize = 32 * 1024 * 1024;

/// 元数据转发的总超时：客户端登录/初始化会卡在这个调用上，没有上限就是无限等。
const METADATA_FORWARD_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone)]
enum UpstreamClient {
    /// 跟随用户代理设置并在设置变更后重建，生产路径用这个。
    Managed(NetworkClients),
    /// 测试注入的固定客户端。
    Fixed(reqwest::Client),
}

#[derive(Clone)]
pub(crate) struct Upstream {
    base: String,
    client: UpstreamClient,
}

/// 元数据转发失败的两类原因：调用方需要区分“上游明确拒绝”与“可以降级”。
///
/// 4xx（尤其是 401/403）是客户端登录态问题，必须原样透传，否则客户端会在
/// 200 的降级目录上继续跑，把“未登录”表现成“没有可用模型”。
pub(crate) enum ForwardJsonError {
    // 装箱：[&Headers; Bytes] 合起来 130 字节，直接放在 Err 里会让每次 Result
    // 返回都搬运一大块；正常路径（成功）根本用不到它。
    UpstreamStatus(Box<UpstreamFailure>),
    Transport(String),
}

/// 上游明确拒绝时原样回传的内容。
pub(crate) struct UpstreamFailure {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
}

impl fmt::Display for ForwardJsonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UpstreamStatus(failure) => {
                write!(formatter, "upstream HTTP {}", failure.status.as_u16())
            }
            Self::Transport(message) => formatter.write_str(message),
        }
    }
}

impl Upstream {
    pub(crate) fn new(base: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            client: UpstreamClient::Fixed(
                reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(15))
                    .build()
                    .expect("build Antigravity upstream HTTP client"),
            ),
        }
    }

    /// 生产构造：每个请求现取用户代理设置下的客户端，改代理后不需要重启网关。
    pub(crate) fn with_clients(base: &str, clients: NetworkClients) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            client: UpstreamClient::Managed(clients),
        }
    }

    async fn client(&self) -> Result<reqwest::Client, String> {
        match &self.client {
            UpstreamClient::Managed(clients) => clients
                .default_client()
                .await
                .map_err(|error| error.to_string()),
            UpstreamClient::Fixed(client) => Ok(client.clone()),
        }
    }

    /// 流式透传必须用没有总超时的客户端；元数据仍走 `client()` 的短上界。
    async fn streaming_client(&self) -> Result<reqwest::Client, String> {
        match &self.client {
            UpstreamClient::Managed(clients) => clients
                .antigravity_client()
                .await
                .map_err(|error| error.to_string()),
            UpstreamClient::Fixed(client) => Ok(client.clone()),
        }
    }

    fn request(
        client: &reqwest::Client,
        base: &str,
        method: &Method,
        path_and_query: &str,
    ) -> reqwest::RequestBuilder {
        let method =
            reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
        client.request(method, format!("{base}{path_and_query}"))
    }

    /// 原样转发，返回上游响应（可能流式）。调用方负责读体或直接回传。
    pub(crate) async fn forward(
        &self,
        method: &Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body: Bytes,
    ) -> Result<reqwest::Response, String> {
        let client = self.streaming_client().await?;
        let mut builder = Self::request(&client, &self.base, method, path_and_query)
            .headers(outbound_headers(headers));
        if !body.is_empty() {
            builder = builder.body(body);
        }
        builder.send().await.map_err(|error| error.to_string())
    }

    /// 转发并读取 JSON。
    ///
    /// 上游 4xx 原样交给调用方透传；transport/超时/5xx/非法 JSON 归为可降级失败。
    pub(crate) async fn forward_json(
        &self,
        method: &Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body: Bytes,
    ) -> Result<Value, ForwardJsonError> {
        let client = self.client().await.map_err(ForwardJsonError::Transport)?;
        let mut builder = Self::request(&client, &self.base, method, path_and_query)
            .headers(outbound_headers(headers));
        if !body.is_empty() {
            builder = builder.body(body);
        }
        let response = tokio::time::timeout(METADATA_FORWARD_TIMEOUT, builder.send())
            .await
            .map_err(|_| {
                ForwardJsonError::Transport("upstream metadata request timed out".to_owned())
            })?
            .map_err(|error| ForwardJsonError::Transport(error.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            if status.is_client_error() {
                let response_headers = response_headers(response.headers());
                let body = tokio::time::timeout(
                    METADATA_FORWARD_TIMEOUT,
                    read_bytes_limited(response, FORWARD_BODY_LIMIT),
                )
                .await
                .map_err(|_| {
                    ForwardJsonError::Transport("upstream error body timed out".to_owned())
                })?
                .map_err(ForwardJsonError::Transport)?;
                return Err(ForwardJsonError::UpstreamStatus(Box::new(
                    UpstreamFailure {
                        status: status_from_u16(status.as_u16()),
                        headers: response_headers,
                        body: Bytes::from(body),
                    },
                )));
            }
            return Err(ForwardJsonError::Transport(format!(
                "upstream HTTP {status}"
            )));
        }
        tokio::time::timeout(
            METADATA_FORWARD_TIMEOUT,
            read_json_limited(response, FORWARD_BODY_LIMIT),
        )
        .await
        .map_err(|_| ForwardJsonError::Transport("upstream metadata body timed out".to_owned()))?
        .map_err(ForwardJsonError::Transport)
    }
}

/// 复制入站请求头，丢掉逐跳字段；`accept-encoding` 交给 reqwest 自行协商并解压。
pub(crate) fn outbound_headers(src: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in src {
        if matches!(
            name.as_str(),
            "host"
                | "connection"
                | "content-length"
                | "transfer-encoding"
                | "accept-encoding"
                | "keep-alive"
                | "proxy-connection"
                | "upgrade"
                | "te"
                | "trailer"
        ) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

/// 复制上游响应头，丢掉逐跳字段与长度/编码（body 可能被解压或改写）。
pub(crate) fn response_headers(src: &reqwest::header::HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in src {
        if matches!(
            name.as_str(),
            "connection"
                | "content-length"
                | "transfer-encoding"
                | "content-encoding"
                | "keep-alive"
        ) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

pub(crate) fn status_from_u16(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY)
}

async fn read_bytes_limited(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if bytes.len() + chunk.len() > limit {
            return Err(format!("upstream body exceeds {limit} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn read_json_limited(response: reqwest::Response, limit: usize) -> Result<Value, String> {
    let bytes = read_bytes_limited(response, limit).await?;
    serde_json::from_slice(&bytes).map_err(|error| format!("invalid upstream JSON: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn outbound_headers_drop_hop_by_hop_fields() {
        let mut src = HeaderMap::new();
        src.insert("host", HeaderValue::from_static("127.0.0.1:43122"));
        src.insert("content-length", HeaderValue::from_static("12"));
        src.insert("accept-encoding", HeaderValue::from_static("gzip"));
        src.insert("authorization", HeaderValue::from_static("Bearer token"));
        let out = outbound_headers(&src);
        assert!(!out.contains_key("host"));
        assert!(!out.contains_key("content-length"));
        assert!(!out.contains_key("accept-encoding"));
        assert_eq!(out["authorization"], "Bearer token");
    }

    /// 生产透传路径必须真的用无总超时客户端；只测 `antigravity_client` 无法发现
    /// `forward` 又改回 `default_client`。响应头已到、正文持续 31 秒仍不能被 30 秒总超时掐断。
    #[tokio::test]
    async fn forward_does_not_cap_a_slow_stream() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n")
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });
        let store = crate::store::Store::connect("sqlite::memory:")
            .await
            .unwrap();
        let upstream =
            Upstream::with_clients(&format!("http://{address}"), NetworkClients::new(store));
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            upstream.forward(
                &Method::GET,
                "/v1internal:stream",
                &HeaderMap::new(),
                Bytes::new(),
            ),
        )
        .await
        .expect("响应头必须及时到达")
        .unwrap();

        tokio::time::pause();
        let body = response.text();
        tokio::pin!(body);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(31)) => {}
            result = &mut body => panic!("31 秒内正文不应结束：{result:?}"),
        }
    }

    #[test]
    fn response_headers_drop_length_and_encoding() {
        let mut src = HeaderMap::new();
        src.insert("content-type", HeaderValue::from_static("application/json"));
        src.insert("content-length", HeaderValue::from_static("99"));
        src.insert("content-encoding", HeaderValue::from_static("gzip"));
        let out = response_headers(&src);
        assert_eq!(out["content-type"], "application/json");
        assert!(!out.contains_key("content-length"));
        assert!(!out.contains_key("content-encoding"));
    }
}
