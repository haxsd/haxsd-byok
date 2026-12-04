//! Antigravity 上游透传。
//!
//! `CLOUD_CODE_URL` 覆盖后，客户端登录后的全部 CloudCode 请求都会打到本机。
//! 目录、角色和生成由网关改写；其余请求（`loadCodeAssist`、`onboardUser`、配额、
//! 用户信息等）必须原样转给官方端点，客户端才能完成登录和初始化。
//! 转发沿用客户端自己的凭据头，宿主不保存 token。

use std::time::Duration;

use axum::{
    body::Bytes,
    http::{HeaderMap, Method, StatusCode},
};
use serde_json::Value;

/// CloudCode（CCPA）生产端点；客户端的 `/v1internal:*` 都发到这里。
pub(crate) const CLOUD_CODE_BASE: &str = "https://daily-cloudcode-pa.googleapis.com";
/// AICode 端点；企业账号被路由到 AICode 时使用。
pub(crate) const AI_CODE_BASE: &str = "https://aicode.googleapis.com";
/// Gemini Developer API 端点；原生 Gemini 模型和 genai SDK 请求的兜底。
pub(crate) const GEMINI_BASE: &str = "https://generativelanguage.googleapis.com";

/// 透传请求体上限，与生成请求一致。
const FORWARD_BODY_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct Upstream {
    base: String,
    client: reqwest::Client,
}

impl Upstream {
    pub(crate) fn new(base: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .build()
                .expect("build Antigravity upstream HTTP client"),
        }
    }

    fn builder(&self, method: &Method, path_and_query: &str) -> reqwest::RequestBuilder {
        let method =
            reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
        self.client
            .request(method, format!("{}{}", self.base, path_and_query))
    }

    /// 原样转发，返回上游响应（可能流式）。调用方负责读体或直接回传。
    pub(crate) async fn forward(
        &self,
        method: &Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body: Bytes,
    ) -> Result<reqwest::Response, String> {
        let mut builder = self
            .builder(method, path_and_query)
            .headers(outbound_headers(headers));
        if !body.is_empty() {
            builder = builder.body(body);
        }
        builder.send().await.map_err(|error| error.to_string())
    }

    /// 转发并读取 JSON；非 2xx 或非 JSON 都算失败，由调用方降级。
    pub(crate) async fn forward_json(
        &self,
        method: &Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body: Bytes,
    ) -> Result<Value, String> {
        let response = self.forward(method, path_and_query, headers, body).await?;
        if !response.status().is_success() {
            return Err(format!("upstream HTTP {}", response.status()));
        }
        read_json_limited(response, FORWARD_BODY_LIMIT).await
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

async fn read_json_limited(mut response: reqwest::Response, limit: usize) -> Result<Value, String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if bytes.len() + chunk.len() > limit {
            return Err(format!("upstream body exceeds {limit} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|error| format!("invalid upstream JSON: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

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
