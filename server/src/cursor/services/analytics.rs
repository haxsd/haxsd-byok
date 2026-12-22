//! Implements Cursor analytics endpoints and event handling.
use axum::{
    body::{Body, Bytes},
    extract::Extension,
    http::{header, HeaderValue, Request, Response, StatusCode},
};
use std::collections::BTreeMap;

use bytes::{BufMut, BytesMut};
use prost::Message;
use serde_json::{json, Map, Value};

use crate::{api::cursor::proxy, Error, Result};

pub const BOOTSTRAP_STATSIG_PATH: &str = "/aiserver.v1.AnalyticsService/BootstrapStatsig";
const AGENT_RETRIES_GATE: &str = "nal_agent_retries";
/// Cursor 3.29+ 打开这个门禁后，Agent Run 改走 `wss://api2.cursor.sh/agent/v1/run`，
/// 不再走本地代理接管的 `RunSSE` + `BidiAppend`。本地 token 拿不到上游门禁，客户端按
/// 默认值（关）走 HTTP；登录官方账号后上游门禁可能为开，聊天就绕过本机网关（issue #8）。
const AGENT_WEBSOCKET_GATE: &str = "nal_websocket_client";
/// Agent Host 总开关。打开后 Cursor 不再用 `RunSSE` 的“服务端跑 Agent 循环”链路，而是
/// 换成客户端本地循环（`agent_host_local_loop`，模型调用走 `InferenceService/RunInference`）
/// 或新的 host 传输。这两条链路本机网关都没有实现：前者要另写一套推理协议，后者要接管
/// WebSocket。网关只实现了 legacy `RunSSE` + `BidiAppend`，所以必须让客户端回到 legacy——
/// 官方的 `AgentRunRequest` 与 `RunInferenceClientMessage` 是两种消息，混在一起只会整轮 400。
const CURSOR_AGENT_HOST_GATE: &str = "cursor_agent_host";
/// 即使 Agent Host 因其他途径（例如 private inference token）被打开，也强制它用
/// “host 传输 + 服务端循环”而不是本地循环；本地循环的 `RunInference` 同样没有实现。
const AGENT_HOST_LOCAL_LOOP_GATE: &str = "agent_host_local_loop";
/// `InferenceService/RunInference` 的 WebSocket 传输开关。它与 Agent Run 共用
/// `/agent/v1/run`，但用的是**另一个** Statsig 门禁；只关 `nal_websocket_client`
/// 时客户端仍会为推理流尝试 WS，失败后再回退 HTTP——多一次失败与网络告警，也是
/// 2026-11-07 夜里 WS 错误日志刷屏的来源。网关只实现 HTTP 回退，所以一并关掉。
const RUN_INFERENCE_WEBSOCKET_GATE: &str = "run_inference_websocket_client";
const LOCAL_RULE: &str = "local_enabled";
const LOCAL_USER_ID: &str = "local_ultra";
const MANAGED_GATES: [(&str, bool); 5] = [
    (AGENT_RETRIES_GATE, true),
    (AGENT_WEBSOCKET_GATE, false),
    (RUN_INFERENCE_WEBSOCKET_GATE, false),
    (CURSOR_AGENT_HOST_GATE, false),
    (AGENT_HOST_LOCAL_LOOP_GATE, false),
];

#[derive(Clone, PartialEq, Message)]
struct BootstrapStatsigResponse {
    #[prost(string, tag = "1")]
    config: String,
    #[prost(uint64, tag = "2")]
    generated_at_ms: u64,
}

pub async fn bootstrap_statsig(
    Extension(upstream): Extension<proxy::CursorProxy>,
    request: Request<Body>,
) -> Result<Response<Body>> {
    let official_account = matches!(
        crate::local_app::local_entry_caller(request.headers()),
        Some(crate::local_app::LocalCaller::OfficialAccount)
    );
    let upstream = proxy::forward_buffered(&upstream, request).await;
    resolve_bootstrap_response(official_account, upstream)
}

fn resolve_bootstrap_response(
    official_account: bool,
    upstream: Result<proxy::BufferedResponse>,
) -> Result<Response<Body>> {
    match upstream {
        Ok(response) if response.status.is_success() => match patch_upstream(response) {
            Ok(response) => Ok(response),
            Err(error) if official_account => {
                tracing::warn!(
                    %error,
                    "Cursor Statsig bootstrap for official account was invalid; failing refresh to preserve cached gates"
                );
                Err(Error::Provider(format!(
                    "invalid Cursor Statsig bootstrap response: {error}"
                )))
            }
            Err(error) => {
                tracing::warn!(%error, "Cursor Statsig bootstrap was invalid; using local bootstrap");
                local_response()
            }
        },
        Ok(response) if official_account => {
            tracing::warn!(
                status = %response.status,
                "Cursor Statsig bootstrap for official account was rejected; forwarding upstream status to preserve cached gates"
            );
            Ok(response.into_response())
        }
        Ok(response) => {
            tracing::warn!(status = %response.status, "Cursor Statsig bootstrap was rejected; using local bootstrap");
            local_response()
        }
        Err(error) if official_account => {
            tracing::warn!(
                %error,
                "Cursor Statsig bootstrap for official account was unavailable; returning error to preserve cached gates"
            );
            Err(error)
        }
        Err(error) => {
            tracing::warn!(%error, "Cursor Statsig bootstrap was unavailable; using local bootstrap");
            local_response()
        }
    }
}

fn patch_upstream(response: proxy::BufferedResponse) -> Result<Response<Body>> {
    let (framed, payload) = unary_payload(&response.body)?;
    let mut message = BootstrapStatsigResponse::decode(payload)?;
    // 上游 `previous_response_hash` 命中未变更时会返回 `has_updates: false` 或不携带
    // `feature_gates`/`dynamic_configs`/`layer_configs` 的空 bootstrap。必须原样透传，
    // 不能强行注入 5 个受管门禁或改写 `has_updates: true`，否则会让客户端用只有 5 个
    // 门禁的配置整体替换已应用的 5000+ 门禁（丢掉 `molten_agents_window` 等）。
    if message.config.trim().is_empty() {
        return Ok(response.into_response());
    }
    let mut config = serde_json::from_str::<Value>(&message.config)?;
    if !config.is_object() {
        return Err(Error::Protocol(
            "Statsig bootstrap config must be an object".into(),
        ));
    }
    if is_no_update_or_empty_bootstrap(&config) {
        return Ok(response.into_response());
    }
    apply_gate_overrides(&mut config)?;
    // Cursor 用 `has_updates` 决定是否覆盖本地缓存；完整响应里保留上游的 false 会让旧的
    // Agent Host 门禁在启动后继续生效。时间也一起前移，避免客户端把它当过期配置。
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let object = config
        .as_object_mut()
        .ok_or_else(|| Error::Protocol("Statsig bootstrap config must be an object".into()))?;
    object.insert("has_updates".into(), Value::Bool(true));
    object.insert("time".into(), json!(now));
    message.config = serde_json::to_string(&config)?;
    message.generated_at_ms = now;
    Ok(response.with_body(encode_unary(&message, framed)))
}

/// 对齐官方 Cursor `workbench` (`QPa`) 与 Molten `engine.cjs` (`fTs`) 的有值判定：
/// `feature_gates` / `dynamic_configs` / `layer_configs` 至少有一个是 JSON 对象。
fn carries_values(config: &Value) -> bool {
    ["feature_gates", "dynamic_configs", "layer_configs"]
        .iter()
        .any(|key| config.get(*key).is_some_and(Value::is_object))
}

/// 上游明确返回 `has_updates: false`（例如 `previous_response_hash` 命中未变更）或
/// 未携带任何门禁/配置对象时，属于无更新/空 bootstrap 响应。
fn is_no_update_or_empty_bootstrap(config: &Value) -> bool {
    config.get("has_updates").and_then(Value::as_bool) == Some(false) || !carries_values(config)
}

fn local_response() -> Result<Response<Body>> {
    let generated_at_ms = chrono::Utc::now().timestamp_millis() as u64;
    let config = local_bootstrap_config(generated_at_ms)?;
    let message = BootstrapStatsigResponse {
        config: serde_json::to_string(&config)?,
        generated_at_ms,
    };
    let body = message.encode_to_vec();
    let mut response = Response::new(Body::from(body.clone()));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/proto"),
    );
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        body.len()
            .to_string()
            .parse()
            .expect("body length is a valid header value"),
    );
    Ok(response)
}

pub(crate) fn local_bootstrap_config(generated_at_ms: u64) -> Result<Value> {
    let mut config = json!({
        "feature_gates": {},
        "dynamic_configs": {},
        "layer_configs": {},
        "user": {
            "userID": LOCAL_USER_ID,
            "customIDs": { "localUserID": LOCAL_USER_ID }
        },
        "has_updates": true,
        "hash_used": "none",
        "sdkParams": {
            "stableID": LOCAL_USER_ID,
            "disableDiagnosticsLogging": true
        },
        "time": generated_at_ms
    });
    apply_gate_overrides(&mut config)?;
    Ok(config)
}

#[derive(Clone, Copy)]
enum GateKeyMode {
    Plain,
    Djb2,
    PlainAndDjb2,
}

fn gate_key_mode_inner(config: &Value, log_unknown: bool) -> GateKeyMode {
    match config.get("hash_used").and_then(Value::as_str) {
        Some("none") => GateKeyMode::Plain,
        Some("djb2") => GateKeyMode::Djb2,
        // 官方 workbench `_getDetailedStoreResult` 只查明文与 djb2，Molten `engine.cjs`
        // `tZ` 在 `hash_used !== "none"` 时也只查 djb2，两者从不查 SHA-256 键；因此
        // `"sha256"` 必须按明文 + djb2 双写覆盖。
        None | Some("") | Some("sha256") => GateKeyMode::PlainAndDjb2,
        Some(other) => {
            if log_unknown {
                tracing::warn!(
                    hash_used = other,
                    "unknown Cursor Statsig hash_used; writing both plain and djb2 gate overrides"
                );
            }
            GateKeyMode::PlainAndDjb2
        }
    }
}

fn gate_key_mode(config: &Value) -> GateKeyMode {
    gate_key_mode_inner(config, true)
}

/// 本地网关需要的门禁取值：打开 agent 重试，关掉 Agent Run 的 WebSocket 传输，
/// 关掉 Agent Host（总开关与本地循环）让客户端留在网关实现了的 legacy `RunSSE` 链路。
///
/// 保留上游原始 `hash_used` 不改动；当 `hash_used` 缺失、为空串、为 `"sha256"` 或未知值时，
/// 同时写入明文与 `djb2` 键——官方 workbench 先查明文再查 `djb2`，而 Molten `engine.cjs`
/// 在 `hash_used !== "none"` 时只查 `djb2`，双写才能保证两端均被覆盖。
pub(crate) fn apply_gate_overrides(config: &mut Value) -> Result<()> {
    let mode = gate_key_mode(config);
    for (name, value) in MANAGED_GATES {
        set_gate(config, mode, name, value)?;
    }
    Ok(())
}

pub(crate) fn has_required_gate_overrides(config: &Value) -> bool {
    if config.get("has_updates").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let Some(gates) = config.get("feature_gates").and_then(Value::as_object) else {
        return false;
    };
    let mode = gate_key_mode_inner(config, false);
    MANAGED_GATES.iter().all(|&(name, expected)| match mode {
        GateKeyMode::Plain => gate_value_matches(gates, name, expected),
        GateKeyMode::Djb2 => gate_value_matches(gates, &djb2(name), expected),
        GateKeyMode::PlainAndDjb2 => {
            gate_value_matches(gates, name, expected)
                && gate_value_matches(gates, &djb2(name), expected)
        }
    })
}

fn gate_value_matches(gates: &Map<String, Value>, key: &str, expected: bool) -> bool {
    gates
        .get(key)
        .and_then(|entry| entry.get("value"))
        .and_then(Value::as_bool)
        == Some(expected)
}

pub(crate) struct CachedBootstrapPatch {
    pub config: String,
    pub custody: Option<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
enum CustodyEntry {
    Present(Value),
    Absent,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct StatsigCustody {
    feature_gates: BTreeMap<String, CustodyEntry>,
}

fn is_local_gate_entry(entry: &Value) -> bool {
    entry.get("rule_id").and_then(Value::as_str) == Some(LOCAL_RULE)
}

fn is_local_bootstrap_value(config: &Value) -> bool {
    config
        .get("user")
        .and_then(|user| user.get("userID"))
        .and_then(Value::as_str)
        == Some(LOCAL_USER_ID)
}

fn managed_gate_keys_for_mode(mode: GateKeyMode) -> Vec<String> {
    let mut keys = Vec::with_capacity(match mode {
        GateKeyMode::Plain | GateKeyMode::Djb2 => MANAGED_GATES.len(),
        GateKeyMode::PlainAndDjb2 => MANAGED_GATES.len() * 2,
    });
    for &(name, _) in &MANAGED_GATES {
        match mode {
            GateKeyMode::Plain => keys.push(name.to_owned()),
            GateKeyMode::Djb2 => keys.push(djb2(name)),
            GateKeyMode::PlainAndDjb2 => {
                keys.push(name.to_owned());
                keys.push(djb2(name));
            }
        }
    }
    keys
}

fn capture_statsig_custody(config: &Value) -> StatsigCustody {
    let mode = gate_key_mode_inner(config, false);
    let original_gates = config.get("feature_gates").and_then(Value::as_object);
    let mut feature_gates = BTreeMap::new();
    for key in managed_gate_keys_for_mode(mode) {
        match original_gates.and_then(|gates| gates.get(&key)) {
            Some(value) if !is_local_gate_entry(value) => {
                feature_gates.insert(key, CustodyEntry::Present(value.clone()));
            }
            Some(_) => {}
            None => {
                feature_gates.insert(key, CustodyEntry::Absent);
            }
        }
    }
    StatsigCustody { feature_gates }
}

/// 修补客户端缓存的 `workbench.experiments.statsigBootstrap` JSON 字符串，并在首次覆写
/// 官方缓存时捕获受管门禁原值作为保管记录，供离开接管模式时还原。
///
/// 已有配置且受管门禁已全部到位时返回 `Ok(None)`，避免只读状态刷新触发无意义写盘；
/// 已有有效 JSON 对象但缺少覆盖时原位覆盖受管门禁并置 `has_updates = true`，完整保留
/// `molten_agents_window` 等上游无关门禁与用户身份；缺失或损坏时写入最小本地骨架。
/// `time` 字段不改写：Cursor 3.35.11 的 `_initFromCachedBootstrap` / `setValues` 不按缓存
/// 时间判过期，且评估摘要 `MLa` 显式排除了 `time`。
pub(crate) fn patch_cached_bootstrap_with_custody(
    raw: Option<&str>,
    has_existing_custody: bool,
) -> Result<Option<CachedBootstrapPatch>> {
    if let Some(text) = raw {
        if let Ok(mut config) = serde_json::from_str::<Value>(text) {
            if config.is_object() {
                if has_required_gate_overrides(&config) {
                    return Ok(None);
                }
                let custody = if !has_existing_custody && !is_local_bootstrap_value(&config) {
                    Some(serde_json::to_string(&capture_statsig_custody(&config))?)
                } else {
                    None
                };
                apply_gate_overrides(&mut config)?;
                if let Some(object) = config.as_object_mut() {
                    object.insert("has_updates".into(), Value::Bool(true));
                }
                return Ok(Some(CachedBootstrapPatch {
                    config: serde_json::to_string(&config)?,
                    custody,
                }));
            }
        }
    }
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let config = local_bootstrap_config(now)?;
    Ok(Some(CachedBootstrapPatch {
        config: serde_json::to_string(&config)?,
        custody: None,
    }))
}

#[cfg(test)]
pub(crate) fn patch_cached_bootstrap(raw: Option<&str>) -> Result<Option<String>> {
    Ok(patch_cached_bootstrap_with_custody(raw, true)?.map(|patch| patch.config))
}

pub(crate) fn cached_bootstrap_needs_patch(raw: Option<&str>) -> bool {
    match raw {
        Some(text) => match serde_json::from_str::<Value>(text) {
            Ok(config) if config.is_object() => !has_required_gate_overrides(&config),
            _ => true,
        },
        None => true,
    }
}

pub(crate) fn is_local_bootstrap_config(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw)
        .ok()
        .is_some_and(|config| is_local_bootstrap_value(&config))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RestoreBootstrapOutcome {
    Unchanged,
    Delete,
    Update(String),
}

fn has_local_gate_overrides_value(config: &Value) -> bool {
    let Some(gates) = config.get("feature_gates").and_then(Value::as_object) else {
        return false;
    };
    MANAGED_GATES.iter().any(|&(name, _)| {
        gates.get(name).is_some_and(is_local_gate_entry)
            || gates.get(&djb2(name)).is_some_and(is_local_gate_entry)
    })
}

#[cfg(test)]
pub(crate) fn has_local_gate_overrides(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw)
        .ok()
        .is_some_and(|config| has_local_gate_overrides_value(&config))
}

pub(crate) fn cached_bootstrap_needs_restore(raw: &str) -> bool {
    if !raw.contains(LOCAL_USER_ID) && !raw.contains(LOCAL_RULE) {
        return false;
    }
    serde_json::from_str::<Value>(raw)
        .ok()
        .is_some_and(|config| {
            is_local_bootstrap_value(&config) || has_local_gate_overrides_value(&config)
        })
}

pub(crate) fn restore_cached_bootstrap(
    raw: &str,
    custody_raw: Option<&str>,
) -> Result<RestoreBootstrapOutcome> {
    if is_local_bootstrap_config(raw) {
        return Ok(RestoreBootstrapOutcome::Delete);
    }
    let Ok(mut config) = serde_json::from_str::<Value>(raw) else {
        return Ok(RestoreBootstrapOutcome::Unchanged);
    };
    if !config.is_object() {
        return Ok(RestoreBootstrapOutcome::Unchanged);
    }
    let custody = custody_raw.and_then(|text| serde_json::from_str::<StatsigCustody>(text).ok());
    let mut changed = false;
    if let Some(gates) = config
        .get_mut("feature_gates")
        .and_then(Value::as_object_mut)
    {
        if let Some(ref custody) = custody {
            for (key, original) in &custody.feature_gates {
                if !gates.get(key).is_some_and(is_local_gate_entry) {
                    continue;
                }
                match original {
                    CustodyEntry::Present(value) => {
                        gates.insert(key.clone(), value.clone());
                    }
                    CustodyEntry::Absent => {
                        gates.remove(key);
                    }
                }
                changed = true;
            }
        }
        for &(name, _) in &MANAGED_GATES {
            for key in [name.to_owned(), djb2(name)] {
                if gates.get(&key).is_some_and(is_local_gate_entry) {
                    gates.remove(&key);
                    changed = true;
                }
            }
        }
    }
    if changed {
        // 不把 `has_updates` 改回 false 或删除：接管期间 Cursor 若已从上游刷新出
        // `has_updates = true` 的新配置，改回 false 会导致下次冷启动整份忽略缓存门禁。
        Ok(RestoreBootstrapOutcome::Update(serde_json::to_string(
            &config,
        )?))
    } else {
        Ok(RestoreBootstrapOutcome::Unchanged)
    }
}

fn set_gate(config: &mut Value, mode: GateKeyMode, name: &str, value: bool) -> Result<()> {
    let root = config
        .as_object_mut()
        .ok_or_else(|| Error::Protocol("Statsig bootstrap config must be an object".into()))?;
    let gates_entry = root
        .entry("feature_gates")
        .or_insert_with(|| Value::Object(Map::new()));
    if gates_entry.is_null() {
        *gates_entry = Value::Object(Map::new());
    }
    let gates = gates_entry
        .as_object_mut()
        .ok_or_else(|| Error::Protocol("Statsig feature_gates must be an object".into()))?;
    let mut insert_key = |gate_key: String| {
        gates.insert(gate_key.clone(), local_gate(&gate_key, value));
    };
    match mode {
        GateKeyMode::Plain => insert_key(name.to_owned()),
        GateKeyMode::Djb2 => insert_key(djb2(name)),
        GateKeyMode::PlainAndDjb2 => {
            insert_key(name.to_owned());
            insert_key(djb2(name));
        }
    }
    Ok(())
}

pub(crate) fn djb2(value: &str) -> String {
    value
        .encode_utf16()
        .fold(0_u32, |hash, character| {
            hash.wrapping_mul(31).wrapping_add(u32::from(character))
        })
        .to_string()
}

fn local_gate(name: &str, value: bool) -> Value {
    json!({
        "name": name,
        "value": value,
        "rule_id": LOCAL_RULE,
        "ruleID": LOCAL_RULE,
        "group_name": LOCAL_RULE,
        "groupName": LOCAL_RULE,
        "secondary_exposures": [],
        "secondaryExposures": [],
        "undelegated_secondary_exposures": [],
        "undelegatedSecondaryExposures": [],
        "is_device_based": false,
        "isDeviceBased": false,
        "id_type": "userID",
        "idType": "userID"
    })
}

fn unary_payload(body: &Bytes) -> Result<(bool, &[u8])> {
    if body.len() < 5 {
        return Ok((false, body));
    }
    let flags = body[0];
    let length = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize;
    if length != body.len() - 5 {
        return Ok((false, body));
    }
    if flags != 0 {
        return Err(Error::Protocol(format!(
            "cannot patch compressed or terminal Statsig frame: flags={flags}"
        )));
    }
    Ok((true, &body[5..]))
}

fn encode_unary(message: &impl Message, framed: bool) -> Bytes {
    let payload = message.encode_to_vec();
    if !framed {
        return Bytes::from(payload);
    }
    let mut output = BytesMut::with_capacity(5 + payload.len());
    output.put_u8(0);
    output.put_u32(payload.len() as u32);
    output.extend_from_slice(&payload);
    output.freeze()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn statsig_key(config: &Value, name: &str) -> String {
        match config.get("hash_used").and_then(Value::as_str) {
            Some("djb2") => djb2(name),
            _ => name.to_owned(),
        }
    }

    fn gate<'a>(config: &'a Value, name: &str) -> &'a Value {
        &config["feature_gates"][statsig_key(config, name)]["value"]
    }

    fn assert_managed_gates_both_plain_and_djb2(config: &Value) {
        let expected = [
            (AGENT_RETRIES_GATE, true),
            (AGENT_WEBSOCKET_GATE, false),
            (RUN_INFERENCE_WEBSOCKET_GATE, false),
            (CURSOR_AGENT_HOST_GATE, false),
            (AGENT_HOST_LOCAL_LOOP_GATE, false),
        ];
        for (name, value) in expected {
            assert_eq!(
                config["feature_gates"][name]["value"],
                json!(value),
                "plain key {name}"
            );
            assert_eq!(
                config["feature_gates"][djb2(name)]["value"],
                json!(value),
                "djb2 key {name}"
            );
        }
    }

    /// 官方账号的上游 bootstrap 打开了 `nal_websocket_client`：补丁后必须是关，
    /// 否则 Agent Run 走 WebSocket 绕过本机网关（issue #8）。三种 key 哈希都要覆盖。
    #[test]
    fn upstream_websocket_gate_is_forced_off_for_every_hash() {
        // Cursor 3.29.9+ 客户端 Statsig 查门禁：`e[name] ?? e[djb2(name)]`，djb2 为
        // `(t<<5)-t+charCode` 取 32 位后 `String(t>>>0)`；这是它对该名字算出的值。
        assert_eq!(djb2(AGENT_WEBSOCKET_GATE), "579159465");
        for hash in ["none", "djb2", "sha256"] {
            let mut config = json!({
                "hash_used": hash,
                "has_updates": true,
                "feature_gates": {}
            });
            let key = statsig_key(&config, AGENT_WEBSOCKET_GATE);
            config["feature_gates"][&key] = json!({"name": key, "value": true});
            if hash == "sha256" {
                // 模拟仅写 SHA-256 键的旧缓存：客户端从不查 SHA-256，不得判为已覆写。
                for (name, expected) in MANAGED_GATES {
                    config["feature_gates"][format!("sha256:{name}")] = json!({
                        "name": format!("sha256:{name}"),
                        "value": expected,
                        "rule_id": LOCAL_RULE
                    });
                }
                assert!(
                    !has_required_gate_overrides(&config),
                    "sha256-only keys must not satisfy required overrides"
                );
            }

            apply_gate_overrides(&mut config).unwrap();

            assert_eq!(config["hash_used"], json!(hash), "{hash}");
            if hash == "sha256" {
                assert_managed_gates_both_plain_and_djb2(&config);
                assert!(has_required_gate_overrides(&config));
            }
            assert_eq!(gate(&config, AGENT_WEBSOCKET_GATE), &json!(false), "{hash}");
            assert_eq!(gate(&config, AGENT_RETRIES_GATE), &json!(true), "{hash}");
            assert_eq!(
                gate(&config, CURSOR_AGENT_HOST_GATE),
                &json!(false),
                "{hash}"
            );
            assert_eq!(
                gate(&config, AGENT_HOST_LOCAL_LOOP_GATE),
                &json!(false),
                "{hash}"
            );
            assert_eq!(
                gate(&config, RUN_INFERENCE_WEBSOCKET_GATE),
                &json!(false),
                "{hash}"
            );
        }
    }

    /// 实际调用 `patch_upstream`：Connect 帧进、帧出，WebSocket 门禁被关，无关门禁原样保留。
    #[tokio::test]
    async fn patch_upstream_disables_the_agent_websocket_and_keeps_other_gates() {
        let unrelated = djb2("some_unrelated_gate");
        let config = json!({
            "hash_used": "djb2",
            "feature_gates": {
                djb2(AGENT_WEBSOCKET_GATE): {"value": true},
                &unrelated: {"name": &unrelated, "value": true}
            }
        });
        let upstream = proxy::BufferedResponse {
            status: StatusCode::OK,
            headers: axum::http::HeaderMap::new(),
            body: encode_unary(
                &BootstrapStatsigResponse {
                    config: config.to_string(),
                    generated_at_ms: 7,
                },
                true,
            ),
        };

        let response = patch_upstream(upstream).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let (framed, payload) = unary_payload(&body).unwrap();
        assert!(framed, "上游是 Connect 帧，补丁后也必须是帧");
        let message = BootstrapStatsigResponse::decode(payload).unwrap();
        assert!(message.generated_at_ms > 7);
        let config: Value = serde_json::from_str(&message.config).unwrap();
        assert_eq!(config["has_updates"], json!(true));
        assert!(config["time"].as_u64().unwrap() > 7);
        assert_eq!(gate(&config, AGENT_WEBSOCKET_GATE), &json!(false));
        assert_eq!(gate(&config, AGENT_RETRIES_GATE), &json!(true));
        assert_eq!(gate(&config, CURSOR_AGENT_HOST_GATE), &json!(false));
        assert_eq!(gate(&config, AGENT_HOST_LOCAL_LOOP_GATE), &json!(false));
        assert_eq!(gate(&config, RUN_INFERENCE_WEBSOCKET_GATE), &json!(false));
        assert_eq!(
            config["feature_gates"][&unrelated],
            json!({"name": &unrelated, "value": true})
        );
    }

    #[tokio::test]
    async fn local_bootstrap_keeps_the_agent_websocket_off() {
        let response = local_response().unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let message = BootstrapStatsigResponse::decode(body.as_ref()).unwrap();
        let config: Value = serde_json::from_str(&message.config).unwrap();
        assert_eq!(gate(&config, AGENT_WEBSOCKET_GATE), &json!(false));
        assert_eq!(gate(&config, AGENT_RETRIES_GATE), &json!(true));
        assert_eq!(gate(&config, CURSOR_AGENT_HOST_GATE), &json!(false));
        assert_eq!(gate(&config, AGENT_HOST_LOCAL_LOOP_GATE), &json!(false));
        assert_eq!(gate(&config, RUN_INFERENCE_WEBSOCKET_GATE), &json!(false));
    }

    /// Issue #16：上游 `hash_used` 为空字符串时不再退回本地 bootstrap，保留
    /// `molten_agents_window` 等无关门禁，且同时写入明文与 `djb2` 受管门禁以兼容
    /// workbench 与 Molten `engine.cjs` 双端查表。
    #[tokio::test]
    async fn patch_upstream_accepts_empty_hash_used_and_preserves_molten_gate() {
        let molten_key = djb2("molten_agents_window");
        let config = json!({
            "hash_used": "",
            "feature_gates": {
                &molten_key: {"name": &molten_key, "value": true},
                djb2(AGENT_WEBSOCKET_GATE): {"value": true},
                djb2(AGENT_HOST_LOCAL_LOOP_GATE): {"value": true}
            }
        });
        let upstream = proxy::BufferedResponse {
            status: StatusCode::OK,
            headers: axum::http::HeaderMap::new(),
            body: encode_unary(
                &BootstrapStatsigResponse {
                    config: config.to_string(),
                    generated_at_ms: 7,
                },
                true,
            ),
        };

        let response = patch_upstream(upstream).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let (framed, payload) = unary_payload(&body).unwrap();
        assert!(framed);
        let message = BootstrapStatsigResponse::decode(payload).unwrap();
        let patched: Value = serde_json::from_str(&message.config).unwrap();

        assert_eq!(patched["hash_used"], json!(""));
        assert_eq!(patched["feature_gates"][&molten_key]["value"], json!(true));
        assert_managed_gates_both_plain_and_djb2(&patched);
    }

    #[test]
    fn apply_gate_overrides_handles_missing_unknown_hash_and_null_feature_gates() {
        // 1. 缺少 hash_used 字段，保留无关门禁并双写明文与 djb2
        let mut missing_hash = json!({
            "feature_gates": {
                "molten_agents_window": {"value": true}
            }
        });
        apply_gate_overrides(&mut missing_hash).unwrap();
        assert!(missing_hash.get("hash_used").is_none());
        assert_eq!(
            missing_hash["feature_gates"]["molten_agents_window"]["value"],
            json!(true)
        );
        assert_managed_gates_both_plain_and_djb2(&missing_hash);

        // 2. 未知非空 hash_used，原值不被改写，保留无关门禁并双写明文与 djb2
        let mut unknown_hash = json!({
            "hash_used": "future_hash",
            "feature_gates": {
                "custom_gate": {"value": true}
            }
        });
        apply_gate_overrides(&mut unknown_hash).unwrap();
        assert_eq!(unknown_hash["hash_used"], json!("future_hash"));
        assert_eq!(
            unknown_hash["feature_gates"]["custom_gate"]["value"],
            json!(true)
        );
        assert_managed_gates_both_plain_and_djb2(&unknown_hash);

        // 3. hash_used 为空且 feature_gates 为 null 时保留其余配置字段
        let mut null_gates = json!({
            "hash_used": "",
            "feature_gates": null,
            "dynamic_configs": {"keep_me": {"value": {"enabled": true}}}
        });
        apply_gate_overrides(&mut null_gates).unwrap();
        assert_eq!(
            null_gates["dynamic_configs"]["keep_me"]["value"]["enabled"],
            json!(true)
        );
        assert_managed_gates_both_plain_and_djb2(&null_gates);
    }

    #[test]
    fn patch_cached_bootstrap_creates_local_config_when_missing_or_invalid() {
        for raw in [None, Some(""), Some("{not-json"), Some("[]")] {
            let created = patch_cached_bootstrap(raw)
                .unwrap()
                .expect("missing or invalid cache should produce local bootstrap");
            assert!(is_local_bootstrap_config(&created));
            let parsed: Value = serde_json::from_str(&created).unwrap();
            assert!(has_required_gate_overrides(&parsed));
            assert_eq!(gate(&parsed, AGENT_WEBSOCKET_GATE), &json!(false));
            assert_eq!(gate(&parsed, AGENT_RETRIES_GATE), &json!(true));
            assert_eq!(gate(&parsed, CURSOR_AGENT_HOST_GATE), &json!(false));
            assert_eq!(gate(&parsed, AGENT_HOST_LOCAL_LOOP_GATE), &json!(false));
            assert_eq!(gate(&parsed, RUN_INFERENCE_WEBSOCKET_GATE), &json!(false));
            assert!(
                patch_cached_bootstrap(Some(&created)).unwrap().is_none(),
                "already-patched local cache should be idempotent"
            );
        }
    }

    #[test]
    fn patch_cached_bootstrap_is_idempotent_and_preserves_unrelated_gates() {
        for hash in ["djb2", "none", "", "sha256"] {
            let molten_key = if hash == "none" {
                "molten_agents_window".to_owned()
            } else {
                djb2("molten_agents_window")
            };
            let initial = json!({
                "hash_used": hash,
                "has_updates": false,
                "user": { "userID": "official_user_1" },
                "feature_gates": {
                    &molten_key: { "name": &molten_key, "value": true },
                    djb2(CURSOR_AGENT_HOST_GATE): { "value": true }
                }
            });
            let initial_text = initial.to_string();
            let patched_text = patch_cached_bootstrap(Some(&initial_text))
                .unwrap()
                .expect("unpatched upstream cache must be updated");
            assert!(
                !is_local_bootstrap_config(&patched_text),
                "upstream userID must stay intact for {hash}"
            );

            let parsed: Value = serde_json::from_str(&patched_text).unwrap();
            assert_eq!(parsed["hash_used"], json!(hash));
            assert_eq!(parsed["has_updates"], json!(true));
            assert_eq!(parsed["user"]["userID"], json!("official_user_1"));
            assert_eq!(parsed["feature_gates"][&molten_key]["value"], json!(true));
            assert!(has_required_gate_overrides(&parsed));
            if hash.is_empty() || hash == "sha256" {
                assert_managed_gates_both_plain_and_djb2(&parsed);
            } else {
                assert_eq!(gate(&parsed, CURSOR_AGENT_HOST_GATE), &json!(false));
                assert_eq!(gate(&parsed, AGENT_HOST_LOCAL_LOOP_GATE), &json!(false));
            }
            assert!(
                patch_cached_bootstrap(Some(&patched_text))
                    .unwrap()
                    .is_none(),
                "second pass on {hash} must stay read-only"
            );
        }
    }

    #[tokio::test]
    async fn patch_upstream_passes_through_no_updates_response_verbatim() {
        for config in [
            json!({"has_updates": false, "hash_used": ""}),
            json!({
                "has_updates": false,
                "hash_used": "djb2",
                "feature_gates": {},
                "dynamic_configs": {},
                "layer_configs": {}
            }),
        ] {
            let upstream_body = encode_unary(
                &BootstrapStatsigResponse {
                    config: config.to_string(),
                    generated_at_ms: 123,
                },
                true,
            );
            let upstream = proxy::BufferedResponse {
                status: StatusCode::OK,
                headers: axum::http::HeaderMap::new(),
                body: upstream_body.clone(),
            };

            let response = patch_upstream(upstream).unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                body, upstream_body,
                "has_updates=false response must be passed through verbatim"
            );
        }
    }

    #[tokio::test]
    async fn patch_upstream_passes_through_empty_bootstrap_without_values() {
        let configs = [
            json!({
                "hash_used": "",
                "feature_gates": null,
                "dynamic_configs": null,
                "layer_configs": null
            })
            .to_string(),
            json!({"hash_used": ""}).to_string(),
            String::new(),
        ];
        for config in configs {
            let upstream_body = encode_unary(
                &BootstrapStatsigResponse {
                    config,
                    generated_at_ms: 456,
                },
                true,
            );
            let upstream = proxy::BufferedResponse {
                status: StatusCode::OK,
                headers: axum::http::HeaderMap::new(),
                body: upstream_body.clone(),
            };

            let response = patch_upstream(upstream).unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                body, upstream_body,
                "empty bootstrap without values must be passed through verbatim"
            );
        }
    }

    #[test]
    fn patch_and_restore_cached_bootstrap_roundtrips_official_cache() {
        let molten_key = djb2("molten_agents_window");
        let host_key = djb2(CURSOR_AGENT_HOST_GATE);
        let upstream = json!({
            "hash_used": "djb2",
            "has_updates": false,
            "user": { "userID": "official_user_1" },
            "feature_gates": {
                &molten_key: { "name": &molten_key, "value": true },
                &host_key: { "name": &host_key, "value": true, "rule_id": "official_rule" }
            }
        });
        let upstream_text = upstream.to_string();
        assert!(cached_bootstrap_needs_patch(Some(&upstream_text)));
        let patch = patch_cached_bootstrap_with_custody(Some(&upstream_text), false)
            .unwrap()
            .expect("unpatched official cache must be updated");
        assert!(patch.custody.is_some());
        let patched: Value = serde_json::from_str(&patch.config).unwrap();
        assert!(!cached_bootstrap_needs_patch(Some(&patch.config)));
        assert!(cached_bootstrap_needs_restore(&patch.config));
        assert_eq!(patched["has_updates"], json!(true));
        assert_eq!(patched["feature_gates"][&host_key]["value"], json!(false));

        let restored = restore_cached_bootstrap(&patch.config, patch.custody.as_deref()).unwrap();
        let RestoreBootstrapOutcome::Update(restored_text) = restored else {
            panic!("expected restored update, got {restored:?}");
        };
        let restored_value: Value = serde_json::from_str(&restored_text).unwrap();
        assert_eq!(restored_value["has_updates"], json!(true));
        assert_eq!(restored_value["hash_used"], upstream["hash_used"]);
        assert_eq!(restored_value["user"], upstream["user"]);
        assert_eq!(restored_value["feature_gates"], upstream["feature_gates"]);
        assert!(!cached_bootstrap_needs_restore(&restored_text));
    }

    #[test]
    fn restore_cached_bootstrap_strips_local_overrides_without_custody() {
        let molten_key = djb2("molten_agents_window");
        let host_key = djb2(CURSOR_AGENT_HOST_GATE);
        let config = json!({
            "hash_used": "djb2",
            "has_updates": true,
            "user": { "userID": "official_user" },
            "feature_gates": {
                &molten_key: { "name": &molten_key, "value": true },
                CURSOR_AGENT_HOST_GATE: local_gate(CURSOR_AGENT_HOST_GATE, false),
                &host_key: local_gate(&host_key, false)
            }
        });
        let raw = config.to_string();
        assert!(has_local_gate_overrides(&raw));
        assert!(cached_bootstrap_needs_restore(&raw));

        let outcome = restore_cached_bootstrap(&raw, None).unwrap();
        let RestoreBootstrapOutcome::Update(restored_text) = outcome else {
            panic!("expected restored update, got {outcome:?}");
        };
        let restored: Value = serde_json::from_str(&restored_text).unwrap();
        assert!(!has_local_gate_overrides(&restored_text));
        assert!(!cached_bootstrap_needs_restore(&restored_text));
        assert_eq!(restored["feature_gates"][&molten_key]["value"], json!(true));
        assert!(restored["feature_gates"]
            .get(CURSOR_AGENT_HOST_GATE)
            .is_none());
        assert!(restored["feature_gates"].get(&host_key).is_none());
        assert_eq!(restored["has_updates"], json!(true));
        assert_eq!(
            restore_cached_bootstrap(&restored_text, None).unwrap(),
            RestoreBootstrapOutcome::Unchanged
        );
    }

    #[test]
    fn restore_cached_bootstrap_preserves_fresh_official_gates_over_stale_custody() {
        let molten_key = djb2("molten_agents_window");
        let host_key = djb2(CURSOR_AGENT_HOST_GATE);
        let upstream = json!({
            "hash_used": "djb2",
            "has_updates": false,
            "user": { "userID": "official_user_1" },
            "feature_gates": {
                &molten_key: { "name": &molten_key, "value": true },
                &host_key: { "name": &host_key, "value": true }
            }
        });
        let patch = patch_cached_bootstrap_with_custody(Some(&upstream.to_string()), false)
            .unwrap()
            .unwrap();
        let fresh_official = json!({
            "hash_used": "djb2",
            "has_updates": true,
            "user": { "userID": "official_user_1" },
            "feature_gates": {
                &molten_key: { "name": &molten_key, "value": true },
                &host_key: { "name": &host_key, "value": true, "rule_id": "fresh_official_rule" }
            }
        });
        let fresh_text = fresh_official.to_string();
        let outcome = restore_cached_bootstrap(&fresh_text, patch.custody.as_deref()).unwrap();
        assert_eq!(outcome, RestoreBootstrapOutcome::Unchanged);
        assert_eq!(
            patch_cached_bootstrap_with_custody(Some(&fresh_text), true)
                .unwrap()
                .unwrap()
                .custody,
            None
        );
    }

    #[test]
    fn restore_cached_bootstrap_deletes_local_bootstrap_skeleton() {
        let skeleton = serde_json::to_string(&local_bootstrap_config(123).unwrap()).unwrap();
        assert!(cached_bootstrap_needs_restore(&skeleton));
        assert_eq!(
            restore_cached_bootstrap(&skeleton, None).unwrap(),
            RestoreBootstrapOutcome::Delete
        );
        assert_eq!(
            restore_cached_bootstrap(&skeleton, Some("{\"feature_gates\":{}}")).unwrap(),
            RestoreBootstrapOutcome::Delete
        );
    }

    #[tokio::test]
    async fn official_account_bootstrap_failures_never_return_local_skeleton() {
        // 1. 上游断网 / 超时：直接透传错误（HTTP 502），让客户端保留既有门禁。
        let unavailable = resolve_bootstrap_response(true, Err(Error::Provider("dns down".into())));
        assert!(matches!(unavailable, Err(Error::Provider(_))));

        // 2. 上游非 2xx（502 / 503 / 401）：原样透传状态码与正文。
        for status in [
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::UNAUTHORIZED,
        ] {
            let response = resolve_bootstrap_response(
                true,
                Ok(proxy::BufferedResponse {
                    status,
                    headers: axum::http::HeaderMap::new(),
                    body: Bytes::from_static(b"upstream failure"),
                }),
            )
            .unwrap();
            assert_eq!(response.status(), status);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), b"upstream failure");
        }

        // 3. 上游 200 但载荷非法：返回 Error::Provider，绝不写入 local_ultra 骨架。
        let invalid = resolve_bootstrap_response(
            true,
            Ok(proxy::BufferedResponse {
                status: StatusCode::OK,
                headers: axum::http::HeaderMap::new(),
                body: encode_unary(
                    &BootstrapStatsigResponse {
                        config: "{not-json".into(),
                        generated_at_ms: 1,
                    },
                    true,
                ),
            }),
        );
        assert!(matches!(invalid, Err(Error::Provider(_))));
    }

    #[tokio::test]
    async fn local_account_bootstrap_failures_still_fall_back_to_local_skeleton() {
        let cases = [
            Err(Error::Provider("offline".into())),
            Ok(proxy::BufferedResponse {
                status: StatusCode::UNAUTHORIZED,
                headers: axum::http::HeaderMap::new(),
                body: Bytes::from_static(b"unauthorized"),
            }),
            Ok(proxy::BufferedResponse {
                status: StatusCode::OK,
                headers: axum::http::HeaderMap::new(),
                body: encode_unary(
                    &BootstrapStatsigResponse {
                        config: "{not-json".into(),
                        generated_at_ms: 1,
                    },
                    true,
                ),
            }),
        ];
        for case in cases {
            let response = resolve_bootstrap_response(false, case).unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let message = BootstrapStatsigResponse::decode(body.as_ref()).unwrap();
            let config: Value = serde_json::from_str(&message.config).unwrap();
            assert_eq!(config["user"]["userID"], json!(LOCAL_USER_ID));
            assert!(has_required_gate_overrides(&config));
        }
    }

    #[test]
    fn local_entry_caller_distinguishes_local_and_official_authorization() {
        let mut local_headers = axum::http::HeaderMap::new();
        local_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&crate::local_app::local_cursor_authorization()).unwrap(),
        );
        assert_eq!(
            crate::local_app::local_entry_caller(&local_headers),
            Some(crate::local_app::LocalCaller::LocalAccount)
        );

        let mut official_headers = axum::http::HeaderMap::new();
        official_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer official-account-jwt"),
        );
        assert_eq!(
            crate::local_app::local_entry_caller(&official_headers),
            Some(crate::local_app::LocalCaller::OfficialAccount)
        );
    }
}
