//! Antigravity 官方端点透传客户端（CloudCode / AICode / Gemini Developer API）。

use std::io::Read;
use std::time::Duration;

use axum::{
    body::Bytes,
    http::{HeaderMap, Method, StatusCode},
};
use flate2::read::GzDecoder;
use serde_json::Value;

use crate::network::NetworkClients;

pub const CLOUD_CODE_BASE: &str = "https://daily-cloudcode-pa.googleapis.com";
pub const CLOUD_CODE_FALLBACK_BASE: &str = "https://cloudcode-pa.googleapis.com";
pub const AI_CODE_BASE: &str = "https://aicode.googleapis.com";
pub const GEMINI_BASE: &str = "https://generativelanguage.googleapis.com";

pub const MAX_FORWARD_BODY_BYTES: usize = 32 * 1024 * 1024;
const METADATA_TIMEOUT: Duration = Duration::from_secs(15);
const STREAM_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const METADATA_RETRY_DELAY: Duration = Duration::from_millis(250);

#[derive(Clone)]
enum UpstreamClient {
    #[cfg(test)]
    Fixed(reqwest::Client),
    Network(NetworkClients),
}

#[derive(Clone)]
pub struct Upstream {
    base: String,
    fallback_base: Option<String>,
    client_source: UpstreamClient,
}

#[derive(Debug)]
pub enum ForwardJsonError {
    UpstreamStatus(Box<UpstreamFailure>),
    Transport(String),
}

#[derive(Debug)]
pub struct UpstreamFailure {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl std::fmt::Display for ForwardJsonError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UpstreamStatus(fail) => {
                write!(formatter, "upstream HTTP {}", fail.status.as_u16())
            }
            Self::Transport(message) => formatter.write_str(message),
        }
    }
}

fn is_failover_u16(code: u16) -> bool {
    matches!(code, 401 | 403 | 404 | 429) || code >= 500
}

pub fn is_grpc_headers(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|ct| {
            ct.trim()
                .to_ascii_lowercase()
                .starts_with("application/grpc")
        })
}

impl Upstream {
    pub fn for_network(clients: NetworkClients, base: &str) -> Self {
        Self::build(base, None, UpstreamClient::Network(clients))
    }

    pub fn with_fallback_network(clients: NetworkClients, base: &str, fallback: &str) -> Self {
        let clean_base = base.trim().trim_end_matches('/').to_string();
        let fb = fallback.trim().trim_end_matches('/').to_string();
        let fallback_opt = (!fb.is_empty() && fb != clean_base).then_some(fb);
        Self::build(
            clean_base.as_str(),
            fallback_opt,
            UpstreamClient::Network(clients),
        )
    }

    #[cfg(test)]
    pub fn for_test(base: &str) -> Self {
        Self::build(base, None, UpstreamClient::Fixed(fixed_test_client()))
    }

    #[cfg(test)]
    pub fn with_fallback_for_test(base: &str, fallback: &str) -> Self {
        let clean_base = base.trim().trim_end_matches('/').to_string();
        let fb = fallback.trim().trim_end_matches('/').to_string();
        let fallback_opt = (!fb.is_empty() && fb != clean_base).then_some(fb);
        Self::build(
            clean_base.as_str(),
            fallback_opt,
            UpstreamClient::Fixed(fixed_test_client()),
        )
    }

    fn build(base: &str, fallback_base: Option<String>, client_source: UpstreamClient) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            fallback_base,
            client_source,
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn bases(&self) -> Vec<&str> {
        let mut out = vec![self.base.as_str()];
        if let Some(fallback) = self.fallback_base.as_deref() {
            out.push(fallback);
        }
        out
    }

    async fn client(&self, streaming: bool) -> Result<reqwest::Client, String> {
        match &self.client_source {
            #[cfg(test)]
            UpstreamClient::Fixed(client) => Ok(client.clone()),
            UpstreamClient::Network(clients) => {
                let timeout = if streaming {
                    STREAM_TIMEOUT
                } else {
                    METADATA_TIMEOUT
                };
                clients
                    .provider_client(timeout)
                    .await
                    .map_err(|error| error.to_string())
            }
        }
    }

    pub async fn forward_stream(
        &self,
        method: &Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body: Bytes,
    ) -> Result<reqwest::Response, String> {
        let client = self.client(true).await?;
        let req_method =
            reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
        let is_grpc = is_grpc_headers(headers);
        let bases = self.bases();
        let mut last_err = String::from("no upstream configured");

        for (idx, base) in bases.iter().enumerate() {
            let mut builder = client
                .request(req_method.clone(), format!("{base}{path_and_query}"))
                .headers(outbound_headers_for(headers, is_grpc));
            if !body.is_empty() {
                builder = builder.body(body.clone());
            }
            match builder.send().await {
                Ok(resp) => {
                    if is_failover_u16(resp.status().as_u16()) && idx + 1 < bases.len() {
                        tracing::warn!(
                            status = resp.status().as_u16(),
                            base,
                            path = %path_and_query,
                            "Primary stream upstream returned failover status; failing over to fallback"
                        );
                        continue;
                    }
                    return Ok(resp);
                }
                Err(error) => {
                    last_err = error.to_string();
                    if idx + 1 < bases.len() {
                        tracing::warn!(
                            base,
                            path = %path_and_query,
                            error = %last_err,
                            "Primary stream upstream transport failed; failing over to fallback"
                        );
                    }
                }
            }
        }
        Err(last_err)
    }

    pub async fn forward_json(
        &self,
        method: &Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body: Bytes,
    ) -> Result<Value, ForwardJsonError> {
        let client = self
            .client(false)
            .await
            .map_err(ForwardJsonError::Transport)?;
        let bases = self.bases();
        let mut last_err = ForwardJsonError::Transport("exhausted metadata retries".into());

        for (idx, base) in bases.iter().enumerate() {
            let has_fallback = idx + 1 < bases.len();
            for attempt in 1..=2 {
                match self
                    .forward_json_once(&client, base, method, path_and_query, headers, body.clone())
                    .await
                {
                    Ok(val) => return Ok(val),
                    Err(ForwardJsonError::UpstreamStatus(fail)) => {
                        let code = fail.status.as_u16();
                        if is_failover_u16(code) {
                            if code >= 500 && attempt < 2 {
                                tracing::warn!(
                                    attempt,
                                    code,
                                    base,
                                    path = %path_and_query,
                                    "Metadata upstream returned 5xx; retrying once"
                                );
                                last_err = ForwardJsonError::UpstreamStatus(fail);
                                tokio::time::sleep(METADATA_RETRY_DELAY).await;
                                continue;
                            }
                            if has_fallback {
                                tracing::warn!(
                                    code,
                                    base,
                                    path = %path_and_query,
                                    "Primary metadata endpoint returned failover status; trying fallback"
                                );
                                last_err = ForwardJsonError::UpstreamStatus(fail);
                                break;
                            }
                        }
                        return Err(ForwardJsonError::UpstreamStatus(fail));
                    }
                    Err(ForwardJsonError::Transport(message)) => {
                        last_err = ForwardJsonError::Transport(message.clone());
                        if attempt < 2 {
                            tracing::warn!(
                                attempt,
                                base,
                                path = %path_and_query,
                                error = %message,
                                "Antigravity metadata attempt failed; retrying once"
                            );
                            tokio::time::sleep(METADATA_RETRY_DELAY).await;
                        } else if has_fallback {
                            tracing::warn!(
                                base,
                                path = %path_and_query,
                                error = %message,
                                "Primary metadata endpoint transport failed; trying fallback"
                            );
                        }
                    }
                }
            }
        }
        Err(last_err)
    }

    async fn forward_json_once(
        &self,
        client: &reqwest::Client,
        base: &str,
        method: &Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body: Bytes,
    ) -> Result<Value, ForwardJsonError> {
        let req_method =
            reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
        let mut builder = client
            .request(req_method, format!("{base}{path_and_query}"))
            .headers(outbound_headers_for(headers, false));
        if !body.is_empty() {
            builder = builder.body(body);
        }
        let resp = builder
            .send()
            .await
            .map_err(|error| ForwardJsonError::Transport(error.to_string()))?;
        let status = resp.status();
        let is_gzip = resp
            .headers()
            .get("content-encoding")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|enc| enc.to_ascii_lowercase().contains("gzip"));
        if !status.is_success() {
            let resp_headers = response_headers(resp.headers());
            let raw_body = read_bytes_limited(resp, MAX_FORWARD_BODY_BYTES)
                .await
                .map_err(ForwardJsonError::Transport)?;
            let decoded = maybe_gunzip_limited(&raw_body, is_gzip, MAX_FORWARD_BODY_BYTES)
                .unwrap_or(raw_body);
            return Err(ForwardJsonError::UpstreamStatus(Box::new(
                UpstreamFailure {
                    status: status_from_u16(status.as_u16()),
                    headers: resp_headers,
                    body: Bytes::from(decoded),
                },
            )));
        }
        let bytes = read_bytes_limited(resp, MAX_FORWARD_BODY_BYTES)
            .await
            .map_err(ForwardJsonError::Transport)?;
        let decoded = maybe_gunzip_limited(&bytes, is_gzip, MAX_FORWARD_BODY_BYTES)
            .map_err(ForwardJsonError::Transport)?;
        serde_json::from_slice(&decoded)
            .map_err(|error| ForwardJsonError::Transport(format!("invalid upstream JSON: {error}")))
    }
}

#[cfg(test)]
fn fixed_test_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .build()
        .expect("build executor test HTTP client")
}

pub fn maybe_gunzip_limited(
    bytes: &[u8],
    header_gzip: bool,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let looks_gzip = header_gzip || bytes.starts_with(&[0x1f, 0x8b]);
    if !looks_gzip {
        return Ok(bytes.to_vec());
    }
    let decoder = GzDecoder::new(bytes);
    let mut limited = decoder.take((limit as u64).saturating_add(1));
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|error| format!("failed to gunzip upstream response: {error}"))?;
    if out.len() > limit {
        return Err(format!(
            "gunzipped upstream response exceeded {limit} bytes"
        ));
    }
    Ok(out)
}

pub fn outbound_headers(src: &HeaderMap) -> HeaderMap {
    outbound_headers_for(src, false)
}

pub fn outbound_headers_for(src: &HeaderMap, preserve_grpc_te: bool) -> HeaderMap {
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
                | "trailer"
        ) {
            continue;
        }
        if name.as_str() == "te" && !preserve_grpc_te {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

pub fn response_headers(src: &reqwest::header::HeaderMap) -> HeaderMap {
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

pub fn status_from_u16(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY)
}

async fn read_bytes_limited(resp: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    let mut resp = resp;
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|error| error.to_string())? {
        if buf.len() + chunk.len() > limit {
            return Err(format!("upstream response exceeded {limit} bytes"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};
    use flate2::{write::GzEncoder, Compression};
    use serde_json::json;
    use std::io::Write;

    #[tokio::test]
    async fn decodes_gzip_json_and_falls_back_on_primary_failure_and_429() {
        let fallback_app = Router::new().route(
            "/v1internal:test",
            get(|| async {
                let raw = serde_json::to_vec(&json!({ "ok": true, "source": "fallback" })).unwrap();
                let mut enc = GzEncoder::new(Vec::new(), Compression::default());
                enc.write_all(&raw).unwrap();
                let gz = enc.finish().unwrap();
                ([(axum::http::header::CONTENT_ENCODING, "gzip")], gz)
            }),
        );
        let fb_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fb_addr = fb_listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(fb_listener, fallback_app).await.unwrap();
        });

        let rate_limited_app = Router::new().route(
            "/v1internal:test",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, "quota exhausted on daily") }),
        );
        let rl_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rl_addr = rl_listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(rl_listener, rate_limited_app).await.unwrap();
        });

        let upstream_rl = Upstream::with_fallback_for_test(
            &format!("http://{rl_addr}"),
            &format!("http://{fb_addr}"),
        );
        let res = upstream_rl
            .forward_json(
                &Method::GET,
                "/v1internal:test",
                &HeaderMap::new(),
                Bytes::new(),
            )
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["source"], "fallback");

        let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);

        let upstream_dead = Upstream::with_fallback_for_test(
            &format!("http://{dead_addr}"),
            &format!("http://{fb_addr}"),
        );
        let res2 = upstream_dead
            .forward_json(
                &Method::GET,
                "/v1internal:test",
                &HeaderMap::new(),
                Bytes::new(),
            )
            .await
            .unwrap();
        assert_eq!(res2["source"], "fallback");

        let mut grpc_headers = HeaderMap::new();
        grpc_headers.insert("content-type", "application/grpc".parse().unwrap());
        grpc_headers.insert("te", "trailers".parse().unwrap());
        assert_eq!(
            outbound_headers_for(&grpc_headers, true)
                .get("te")
                .and_then(|v| v.to_str().ok()),
            Some("trailers")
        );
        assert!(outbound_headers_for(&grpc_headers, false)
            .get("te")
            .is_none());
    }
}
