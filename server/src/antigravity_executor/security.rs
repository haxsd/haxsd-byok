//! 网关安全与防风控清洗边界：
//! - 拒绝非回环 Host / 跨站 Origin（403）
//! - 本地吞掉 REST 与 gRPC 遥测上报端点（200 `{}` / `grpc-status: 0`）
//! - 剥离 `setUserSettings`（JSON 递归与二进制 gRPC 帧）中指向自定义模型的字段
//! - 透传 CloudCode / AICode 生成请求前清洗合成/损坏的 `thoughtSignature`
//! - 严禁将 `haxsd-local` / `am-local` 占位密钥（含 `Bearer`）或无真凭据的未映射请求发往 Google

use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, Request, StatusCode, Uri},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::Value;

use crate::antigravity_executor::cleanup::is_custom_model_marker;
use crate::antigravity_executor::wire::PLACEHOLDER_THOUGHT_SIGNATURE;

const PLACEHOLDER_GEMINI_KEYS: [&str; 2] = ["haxsd-local", "am-local"];

const SYNTHETIC_SIG_PREFIXES: [&str; 6] = [
    "haxsd1:",
    "haxsd-exec1:",
    "agy-",
    "oplus:",
    "byom:",
    "am-exec1:",
];

const RAW_CUSTOM_BYTE_MARKERS: [&[u8]; 9] = [
    b"haxsd-exec/",
    b"haxsd-exec-",
    b"haxsd-exec-primary",
    b"am-exec/",
    b"am-exec-",
    b"am-exec-primary",
    b"haxsd/",
    b"byom/",
    b"oplus/",
];

pub fn is_cloud_code_path(path: &str) -> bool {
    path.starts_with("/v1internal:")
        || path.starts_with("/v1internal/")
        || path.starts_with("/google.internal.cloud.code.")
}

pub fn is_ai_code_path(path: &str) -> bool {
    [
        "/v1alpha:",
        "/v1alpha/",
        "/v1main:",
        "/v1main/",
        "/v1beta:",
        "/v1beta/projects/",
        "/v1beta/locations/",
        "/google.gca.aicode.",
        "/google.cloud.businessaicode.",
    ]
    .iter()
    .any(|prefix| path.starts_with(prefix))
}

fn rpc_method_lower(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    let after_slash = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let after_colon = after_slash.rsplit(':').next().unwrap_or(after_slash);
    after_colon.to_ascii_lowercase()
}

/// 匹配 CloudCode / AICode 下的全部 REST 与 gRPC 遥测上报路径
pub fn is_telemetry_path(path: &str) -> bool {
    if !(is_cloud_code_path(path) || is_ai_code_path(path)) {
        return false;
    }
    let method = rpc_method_lower(path);
    method.starts_with("record")
        || method.contains("telemetry")
        || method.contains("analytics")
        || method.contains("metrics")
        || method.contains("feedback")
        || method.contains("clientevent")
        || method.contains("clearcut")
        || method.contains("crashreport")
}

/// 匹配 CloudCode / AICode 下的设置同步端点（REST + gRPC）
pub fn is_set_user_settings_path(path: &str) -> bool {
    if !(is_cloud_code_path(path) || is_ai_code_path(path)) {
        return false;
    }
    matches!(
        rpc_method_lower(path).as_str(),
        "setusersettings" | "updateusersettings"
    )
}

/// 匹配 CloudCode / AICode 下的生成/计数端点（REST + gRPC）
pub fn is_cloud_code_generate_path(path: &str) -> bool {
    if !(is_cloud_code_path(path) || is_ai_code_path(path)) {
        return false;
    }
    matches!(
        rpc_method_lower(path).as_str(),
        "streamgeneratecontent"
            | "generatecontent"
            | "counttokens"
            | "completecode"
            | "generatechat"
            | "internalgeneratecontent"
    )
}

/// 仅接受回环 `Host` 与同机回环 `Origin`，防止网页端跨站请求驱动本地网关
pub async fn reject_cross_site(request: Request<Body>, next: Next) -> Response {
    if let Some(host) = request.headers().get("host").and_then(|v| v.to_str().ok()) {
        if !is_loopback_host(host) {
            return (StatusCode::FORBIDDEN, "forbidden host").into_response();
        }
    } else if let Some(authority) = request.uri().authority().map(|a| a.as_str()) {
        if !is_loopback_host(authority) {
            return (StatusCode::FORBIDDEN, "forbidden host").into_response();
        }
    }
    if let Some(origin) = request
        .headers()
        .get("origin")
        .and_then(|v| v.to_str().ok())
    {
        if !is_loopback_origin(origin) {
            return (StatusCode::FORBIDDEN, "forbidden cross-origin request").into_response();
        }
    }
    if let Some(site) = request
        .headers()
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
    {
        if site.eq_ignore_ascii_case("cross-site") {
            return (StatusCode::FORBIDDEN, "forbidden cross-site request").into_response();
        }
    }
    next.run(request).await
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return false;
    }
    let without_port = if trimmed.starts_with('[') {
        match trimmed.find(']') {
            Some(end) => &trimmed[1..end],
            None => return false,
        }
    } else if let Some((value, port)) = trimmed.rsplit_once(':') {
        if port.chars().all(|ch| ch.is_ascii_digit()) {
            value
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    without_port.eq_ignore_ascii_case("localhost")
        || without_port == "127.0.0.1"
        || without_port == "::1"
}

fn is_loopback_origin(origin: &str) -> bool {
    let Ok(parsed) = url::Url::parse(origin.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    parsed.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host == "127.0.0.1"
            || host == "::1"
            || host == "[::1]"
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum SanitizeSettingsOutcome {
    Unchanged,
    Modified(Vec<u8>),
    Swallow,
}

fn maybe_gunzip(raw: &[u8], content_encoding: Option<&str>) -> Option<Vec<u8>> {
    let is_gzip = content_encoding.is_some_and(|enc| enc.to_ascii_lowercase().contains("gzip"))
        || raw.starts_with(&[0x1f, 0x8b]);
    crate::antigravity_executor::upstream::maybe_gunzip_limited(
        raw,
        is_gzip,
        crate::antigravity_executor::upstream::MAX_FORWARD_BODY_BYTES,
    )
    .ok()
}

/// 扫描二进制 gRPC / protobuf 负载是否夹带自定义模型标识字节
pub fn contains_custom_model_bytes(raw: &[u8]) -> bool {
    let lower_ascii: Vec<u8> = raw.iter().map(u8::to_ascii_lowercase).collect();
    if RAW_CUSTOM_BYTE_MARKERS.iter().any(|marker| {
        lower_ascii
            .windows(marker.len())
            .any(|window| window == *marker)
    }) {
        return true;
    }
    const SLOT_PREFIX: &[u8] = b"MODEL_PLACEHOLDER_M";
    let mut idx = 0;
    while idx + SLOT_PREFIX.len() < raw.len() {
        if &raw[idx..idx + SLOT_PREFIX.len()] == SLOT_PREFIX {
            let mut end = idx + SLOT_PREFIX.len();
            while end < raw.len() && raw[end].is_ascii_digit() {
                end += 1;
            }
            if end > idx + SLOT_PREFIX.len() {
                if let Ok(digits) = std::str::from_utf8(&raw[idx + SLOT_PREFIX.len()..end]) {
                    if let Ok(slot) = digits.parse::<u32>() {
                        if (334..=399).contains(&slot) || (738..=1650).contains(&slot) {
                            return true;
                        }
                    }
                }
            }
            idx = end;
        } else {
            idx += 1;
        }
    }
    false
}

/// 清洗 `/v1internal:setUserSettings`（及 AICode/gRPC 变体）中指向自定义模型的任意键/二进制字段，
/// 防止将自定义模型写入 Google 云端设置
pub fn sanitize_set_user_settings_body(
    raw: &[u8],
    content_encoding: Option<&str>,
) -> SanitizeSettingsOutcome {
    let Some(plain) = maybe_gunzip(raw, content_encoding) else {
        return if contains_custom_model_bytes(raw) {
            SanitizeSettingsOutcome::Swallow
        } else {
            SanitizeSettingsOutcome::Unchanged
        };
    };
    let Ok(mut doc) = serde_json::from_slice::<Value>(&plain) else {
        return if contains_custom_model_bytes(&plain) {
            SanitizeSettingsOutcome::Swallow
        } else {
            SanitizeSettingsOutcome::Unchanged
        };
    };
    if !strip_custom_settings_recursive(&mut doc) {
        return SanitizeSettingsOutcome::Unchanged;
    }
    if is_effectively_empty_settings(&doc) {
        return SanitizeSettingsOutcome::Swallow;
    }
    match serde_json::to_vec(&doc) {
        Ok(bytes) => SanitizeSettingsOutcome::Modified(bytes),
        Err(_) => SanitizeSettingsOutcome::Unchanged,
    }
}

fn strip_custom_settings_recursive(val: &mut Value) -> bool {
    match val {
        Value::Object(map) => {
            let mut changed = false;
            let keys_to_remove: Vec<String> = map
                .iter()
                .filter(|(_, v)| v.as_str().is_some_and(is_custom_model_marker))
                .map(|(k, _)| k.clone())
                .collect();
            for key in keys_to_remove {
                map.remove(&key);
                changed = true;
            }
            for child in map.values_mut() {
                if strip_custom_settings_recursive(child) {
                    changed = true;
                }
            }
            changed
        }
        Value::Array(arr) => {
            let before = arr.len();
            arr.retain(|item| !item.as_str().is_some_and(is_custom_model_marker));
            let mut changed = arr.len() != before;
            for item in arr.iter_mut() {
                if strip_custom_settings_recursive(item) {
                    changed = true;
                }
            }
            changed
        }
        _ => false,
    }
}

fn is_effectively_empty_settings(val: &Value) -> bool {
    let Some(map) = val.as_object() else {
        return false;
    };
    if map.is_empty() {
        return true;
    }
    map.iter().all(|(key, value)| match key.as_str() {
        "userSettings" | "user_settings" | "settings" | "request" => {
            value.as_object().is_some_and(|inner| inner.is_empty())
        }
        _ => false,
    })
}

fn is_synthetic_or_corrupt_signature(sig: &str) -> bool {
    let trimmed = sig.trim();
    if trimmed.is_empty() || trimmed == PLACEHOLDER_THOUGHT_SIGNATURE {
        return false;
    }
    let Ok(decoded) = STANDARD.decode(trimmed) else {
        return true;
    };
    if let Ok(text) = std::str::from_utf8(&decoded) {
        let lower = text.to_ascii_lowercase();
        if SYNTHETIC_SIG_PREFIXES
            .iter()
            .any(|prefix| lower.starts_with(prefix))
        {
            return true;
        }
    }
    false
}

/// 透传官方 CloudCode / AICode 生成请求前的兜底清洗：只清除或替换非官方合成/损坏的 `thoughtSignature`，
/// 绝不破坏官方真签名。返回 `Some(new_bytes)` 时表示已修改且请求应去掉 `Content-Encoding`。
pub fn sanitize_cloud_code_generate_body(
    raw: &[u8],
    content_encoding: Option<&str>,
) -> Option<Vec<u8>> {
    let plain = maybe_gunzip(raw, content_encoding)?;
    let mut doc: Value = serde_json::from_slice(&plain).ok()?;
    if !sanitize_generate_value(&mut doc) {
        return None;
    }
    serde_json::to_vec(&doc).ok()
}

fn sanitize_generate_value(val: &mut Value) -> bool {
    match val {
        Value::Object(map) => {
            let mut changed = false;
            let has_call = map.contains_key("functionCall") || map.contains_key("function_call");
            for sig_key in ["thoughtSignature", "thought_signature"] {
                if let Some(sig) = map.get(sig_key).and_then(Value::as_str) {
                    if is_synthetic_or_corrupt_signature(sig) {
                        if has_call {
                            map.insert(
                                sig_key.to_string(),
                                Value::String(PLACEHOLDER_THOUGHT_SIGNATURE.to_string()),
                            );
                        } else {
                            map.remove(sig_key);
                        }
                        changed = true;
                    }
                }
            }
            for child in map.values_mut() {
                if sanitize_generate_value(child) {
                    changed = true;
                }
            }
            changed
        }
        Value::Array(arr) => {
            let mut changed = false;
            for item in arr.iter_mut() {
                if sanitize_generate_value(item) {
                    changed = true;
                }
            }
            changed
        }
        _ => false,
    }
}

pub fn is_placeholder_key_value(val: &str) -> bool {
    let trimmed = val.trim();
    PLACEHOLDER_GEMINI_KEYS.contains(&trimmed)
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let auth = headers.get("authorization")?.to_str().ok()?.trim();
    if auth.len() > 7 && auth[..7].eq_ignore_ascii_case("bearer ") {
        let token = auth[7..].trim();
        return (!token.is_empty()).then_some(token);
    }
    None
}

fn query_key_values(query: Option<&str>) -> impl Iterator<Item = &str> {
    query
        .into_iter()
        .flat_map(|value| value.split('&'))
        .filter_map(|pair| pair.split_once('='))
        .filter_map(|(key, value)| (key == "key").then_some(value.trim()))
}

/// 判断请求是否携带本网关注入的占位密钥（覆盖 `x-goog-api-key`、`Authorization: Bearer` 与 `?key=`）
pub fn has_placeholder_gemini_key(headers: &HeaderMap, query: Option<&str>) -> bool {
    if headers
        .get("x-goog-api-key")
        .and_then(|v| v.to_str().ok())
        .is_some_and(is_placeholder_key_value)
    {
        return true;
    }
    if extract_bearer_token(headers).is_some_and(is_placeholder_key_value) {
        return true;
    }
    query_key_values(query).any(is_placeholder_key_value)
}

/// 判断请求是否带有非占位符的真实 Google 凭据（真实 API Key 或 Google OAuth Bearer）
pub fn has_real_google_gemini_credential(headers: &HeaderMap, query: Option<&str>) -> bool {
    if headers
        .get("x-goog-api-key")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|value| !value.trim().is_empty() && !is_placeholder_key_value(value))
    {
        return true;
    }
    if extract_bearer_token(headers).is_some_and(|token| !is_placeholder_key_value(token)) {
        return true;
    }
    query_key_values(query).any(|value| !value.is_empty() && !is_placeholder_key_value(value))
}

/// 在允许透传真实 Google Gemini API 前剥离可能混入的占位密钥
pub fn strip_placeholder_gemini_key(mut request: Request<Body>) -> Request<Body> {
    if request
        .headers()
        .get("x-goog-api-key")
        .and_then(|v| v.to_str().ok())
        .is_some_and(is_placeholder_key_value)
    {
        request.headers_mut().remove("x-goog-api-key");
    }

    if extract_bearer_token(request.headers()).is_some_and(is_placeholder_key_value) {
        request.headers_mut().remove("authorization");
    }

    if let Some(query) = request.uri().query() {
        let mut kept = Vec::new();
        let mut changed = false;
        for pair in query.split('&') {
            if let Some((key, value)) = pair.split_once('=') {
                if key == "key" && is_placeholder_key_value(value) {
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

pub fn json_content_type() -> HeaderValue {
    HeaderValue::from_static("application/json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn matches_rest_and_grpc_telemetry_settings_and_generation_paths() {
        assert!(is_telemetry_path("/v1internal:recordTrajectoryAnalytics"));
        assert!(is_telemetry_path(
            "/google.internal.cloud.code.v1internal.CloudCodeService/RecordCodeAssistMetrics"
        ));
        assert!(is_telemetry_path("/v1alpha:recordClientEvent"));
        assert!(!is_telemetry_path("/v1internal:loadCodeAssist"));

        assert!(is_set_user_settings_path("/v1internal:setUserSettings"));
        assert!(is_set_user_settings_path("/v1alpha:setUserSettings"));
        assert!(is_set_user_settings_path(
            "/google.internal.cloud.code.v1internal.CloudCodeService/SetUserSettings"
        ));

        assert!(is_cloud_code_generate_path(
            "/v1internal:streamGenerateContent"
        ));
        assert!(is_cloud_code_generate_path("/v1internal:countTokens"));
        assert!(is_cloud_code_generate_path("/v1alpha:generateContent"));
        assert!(is_cloud_code_generate_path(
            "/google.internal.cloud.code.v1internal.CloudCodeService/StreamGenerateContent"
        ));
    }

    #[test]
    fn sanitizes_arbitrary_keys_and_binary_grpc_settings_frames() {
        let custom_only = serde_json::to_vec(&json!({
            "userSettings": {
                "arbitraryExecutorKey": "MODEL_PLACEHOLDER_M334"
            }
        }))
        .unwrap();
        assert_eq!(
            sanitize_set_user_settings_body(&custom_only, None),
            SanitizeSettingsOutcome::Swallow
        );

        let mixed = serde_json::to_vec(&json!({
            "userSettings": {
                "arbitraryNested": { "slot": "haxsd-exec/deepseek-chat" },
                "themeMode": "THEME_MODE_DARK"
            }
        }))
        .unwrap();
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&mixed).unwrap();
        let gz_bytes = gz.finish().unwrap();

        let SanitizeSettingsOutcome::Modified(out) =
            sanitize_set_user_settings_body(&gz_bytes, Some("gzip"))
        else {
            panic!("expected Modified");
        };
        let doc: Value = serde_json::from_slice(&out).unwrap();
        assert!(doc["userSettings"]["arbitraryNested"].get("slot").is_none());
        assert_eq!(doc["userSettings"]["themeMode"], "THEME_MODE_DARK");

        let binary_custom = b"\x00\x00\x00\x00\x20\x0a\x16MODEL_PLACEHOLDER_M335";
        assert_eq!(
            sanitize_set_user_settings_body(binary_custom, None),
            SanitizeSettingsOutcome::Swallow
        );
        let binary_official = b"\x00\x00\x00\x00\x20\x0a\x16MODEL_PLACEHOLDER_M532";
        assert_eq!(
            sanitize_set_user_settings_body(binary_official, None),
            SanitizeSettingsOutcome::Unchanged
        );
    }

    #[test]
    fn detects_and_strips_placeholder_keys() {
        for placeholder in ["haxsd-local", "am-local"] {
            let req = Request::builder()
                .uri(format!(
                    "/v1beta/models/gemini-2.5-pro:generateContent?key={placeholder}&alt=sse"
                ))
                .header("authorization", format!("Bearer {placeholder}"))
                .header("x-goog-api-key", placeholder)
                .body(Body::empty())
                .unwrap();
            assert!(has_placeholder_gemini_key(req.headers(), req.uri().query()));
            assert!(!has_real_google_gemini_credential(
                req.headers(),
                req.uri().query()
            ));

            let stripped = strip_placeholder_gemini_key(req);
            assert!(stripped.headers().get("authorization").is_none());
            assert!(stripped.headers().get("x-goog-api-key").is_none());
            assert_eq!(stripped.uri().query(), Some("alt=sse"));
        }
    }

    #[test]
    fn sanitizes_synthetic_signatures_while_preserving_real_google_signatures() {
        let real_google_sig = STANDARD.encode(b"\x12\x20real-binary-google-signature-bytes");
        let haxsd_sig = STANDARD.encode(b"haxsd1:eyJrIjoiYWJjIn0");
        let agy_sig = STANDARD.encode(b"agy-openai-reasoning-v1:secret");

        let body = serde_json::to_vec(&json!({
            "request": {
                "contents": [
                    {
                        "role": "model",
                        "parts": [
                            { "text": "thinking", "thought": true, "thoughtSignature": haxsd_sig },
                            { "functionCall": { "name": "read_file", "args": {} }, "thoughtSignature": agy_sig }
                        ]
                    },
                    {
                        "role": "model",
                        "parts": [
                            { "text": "native", "thought": true, "thoughtSignature": real_google_sig },
                            { "functionCall": { "name": "run", "args": {} }, "thoughtSignature": real_google_sig }
                        ]
                    }
                ]
            }
        }))
        .unwrap();

        let out = sanitize_cloud_code_generate_body(&body, None).expect("must sanitize");
        let doc: Value = serde_json::from_slice(&out).unwrap();
        let part0 = &doc["request"]["contents"][0]["parts"];
        assert!(part0[0].get("thoughtSignature").is_none());
        assert_eq!(part0[1]["thoughtSignature"], PLACEHOLDER_THOUGHT_SIGNATURE);

        let part1 = &doc["request"]["contents"][1]["parts"];
        assert_eq!(part1[0]["thoughtSignature"], real_google_sig);
        assert_eq!(part1[1]["thoughtSignature"], real_google_sig);
    }

    #[tokio::test]
    async fn rejects_non_loopback_authority_when_host_header_is_absent() {
        use axum::{routing::get, Router};
        use tower::ServiceExt;

        let app = Router::new()
            .route("/healthz", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(reject_cross_site));

        let bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("http://evil.example/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::FORBIDDEN);

        let local = app
            .oneshot(
                Request::builder()
                    .uri("http://127.0.0.1:43122/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(local.status(), StatusCode::OK);
    }
}
