//! 无状态 `/byok/v1/*` 接口的推理与 `ProviderReplayState` 编码辅助。

use serde_json::{json, Value};

use crate::model::{
    decode_replay_token, encode_replay_token, has_replay_token_prefix, ProviderReplayState,
};

pub(super) fn encode_token(state: &ProviderReplayState) -> String {
    encode_replay_token(state)
}

pub(super) fn decode_token(token: &str) -> Option<ProviderReplayState> {
    decode_replay_token(token)
}

pub(super) fn is_replay_token(token: &str) -> bool {
    has_replay_token_prefix(token)
}

/// 构建 OpenAI Responses 输出里的 `reasoning` 项。
///
/// 若 `replay_state` 本身来自 `openai_responses`，保留原始 item 结构并在第一项写入完整的
/// `haxsd1:` 令牌（含 `owner` 与原始密文数组），保证客户端无状态回传下一轮时仍可通过
/// `openai_responses` 归属校验并原样复原原始密文。
pub(super) fn build_responses_reasoning_items(
    id: &str,
    thinking: &str,
    replay_state: Option<&ProviderReplayState>,
) -> Vec<Value> {
    if let Some(state) = replay_state.filter(|state| state.provider_kind == "openai_responses") {
        if let Some(items) = state.value.get("items").and_then(Value::as_array) {
            if !items.is_empty() {
                let encoded = encode_token(state);
                return items
                    .iter()
                    .enumerate()
                    .map(|(idx, raw)| {
                        let mut item = raw.clone();
                        if let Some(obj) = item.as_object_mut() {
                            obj.insert("type".into(), Value::String("reasoning".into()));
                            obj.entry("status".to_owned())
                                .or_insert_with(|| Value::String("completed".into()));
                            if !obj
                                .get("id")
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.is_empty())
                            {
                                obj.insert(
                                    "id".into(),
                                    Value::String(if idx == 0 {
                                        format!("rs_{id}")
                                    } else {
                                        format!("rs_{id}_{idx}")
                                    }),
                                );
                            }
                            let has_summary = obj
                                .get("summary")
                                .and_then(Value::as_array)
                                .is_some_and(|arr| !arr.is_empty());
                            if idx == 0 && !has_summary {
                                obj.insert(
                                    "summary".into(),
                                    if thinking.is_empty() {
                                        json!([])
                                    } else {
                                        json!([{"type": "summary_text", "text": thinking}])
                                    },
                                );
                            }
                            if idx == 0 {
                                obj.insert(
                                    "encrypted_content".into(),
                                    Value::String(encoded.clone()),
                                );
                            }
                        }
                        item
                    })
                    .collect();
            }
        }
    }

    if thinking.is_empty() && replay_state.is_none() {
        return Vec::new();
    }
    let mut item = json!({
        "id": format!("rs_{id}"),
        "type": "reasoning",
        "status": "completed",
        "summary": if thinking.is_empty() {
            json!([])
        } else {
            json!([{"type": "summary_text", "text": thinking}])
        },
    });
    if let Some(state) = replay_state {
        item["encrypted_content"] = Value::String(encode_token(state));
    }
    vec![item]
}

pub(super) fn extract_responses_summary_text(item: &Value) -> String {
    let Some(summary) = item.get("summary").and_then(Value::as_array) else {
        return String::new();
    };
    summary
        .iter()
        .filter_map(|part| {
            part.as_str()
                .or_else(|| part.get("text").and_then(Value::as_str))
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn sanitize_openai_reasoning_item(item: &Value) -> Option<Value> {
    let obj = item.as_object()?;
    if !obj.contains_key("encrypted_content") && !obj.contains_key("id") {
        return None;
    }
    let mut projected = serde_json::Map::new();
    projected.insert("type".into(), Value::String("reasoning".into()));
    for key in ["id", "summary", "content", "encrypted_content"] {
        if let Some(val) = obj.get(key) {
            projected.insert(key.into(), val.clone());
        }
    }
    Some(Value::Object(projected))
}
