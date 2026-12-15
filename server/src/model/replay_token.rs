//! 无状态外部协议的 `ProviderReplayState` 透明信封编解码。
//!
//! 外部 HTTP 客户端（`/byok/v1/*`）与 Antigravity Gemini 客户端不经过本地 SQLite
//! checkpoint；每轮需要通过各自协议的不透明字段（OpenAI Responses `encrypted_content`、
//! Anthropic `thinking.signature` / `redacted_thinking.data`、Gemini `thoughtSignature`）
//! 把后端模型产出的推理状态原样带回下一轮。

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ProviderReplayState;

const REPLAY_TOKEN_PREFIX: &str = "haxsd1:";

/// 无推理密文但协议要求非空签名时使用的占位值。
pub const NO_REPLAY_SIGNATURE: &str = "haxsd1:none";

/// 是否携带本系统回放令牌前缀（含 `haxsd1:none` 占位符及已损坏的令牌）。
pub fn has_replay_token_prefix(token: &str) -> bool {
    token.trim().starts_with(REPLAY_TOKEN_PREFIX)
}

#[derive(Serialize)]
struct WireReplayEnvelope<'a> {
    k: &'a str,
    v: &'a Value,
}

#[derive(Deserialize)]
struct OwnedWireReplayEnvelope {
    k: String,
    v: Value,
}

/// 将 `ProviderReplayState` 编码为带版本前缀的 URL-safe Base64 令牌。
pub fn encode_replay_token(state: &ProviderReplayState) -> String {
    let payload = serde_json::to_vec(&WireReplayEnvelope {
        k: &state.provider_kind,
        v: &state.value,
    })
    .expect("ProviderReplayState serializes to JSON");
    format!("{REPLAY_TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode(payload))
}

/// 从不透明字符串解码 `ProviderReplayState`；占位符或非本系统前缀返回 `None`。
pub fn decode_replay_token(token: &str) -> Option<ProviderReplayState> {
    let trimmed = token.trim();
    if trimmed == NO_REPLAY_SIGNATURE {
        return None;
    }
    let encoded = trimmed.strip_prefix(REPLAY_TOKEN_PREFIX)?;
    let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    let envelope: OwnedWireReplayEnvelope = serde_json::from_slice(&bytes).ok()?;
    (!envelope.k.is_empty()).then_some(ProviderReplayState {
        provider_kind: envelope.k,
        value: envelope.v,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn round_trips_provider_replay_state() {
        let state = ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: json!({
                "owner": { "upstream": "https://api.openai.com", "model": "gpt-5" },
                "items": [{ "id": "rs_1", "encrypted_content": "cipher" }]
            }),
        };
        let encoded = encode_replay_token(&state);
        assert!(encoded.starts_with(REPLAY_TOKEN_PREFIX));
        assert_eq!(decode_replay_token(&format!("  {encoded}\n")), Some(state));
    }

    #[test]
    fn rejects_placeholder_foreign_or_malformed_tokens() {
        assert_eq!(decode_replay_token(NO_REPLAY_SIGNATURE), None);
        assert_eq!(decode_replay_token("other1:abc"), None);
        assert_eq!(decode_replay_token("haxsd1:!!!"), None);
        let empty_kind = format!(
            "{REPLAY_TOKEN_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(br#"{"k":"","v":{}}"#)
        );
        assert_eq!(decode_replay_token(&empty_kind), None);
    }
}
