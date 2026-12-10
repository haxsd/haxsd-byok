//! Defines canonical append-only Conversation Messages.
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ToolImageReference, ToolRoundId};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Prompt,
    User,
    Runtime,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolCallContent {
    pub index: usize,
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolResultContent {
    pub call_id: String,
    pub name: String,
    pub content: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ToolImageReference>,
    #[serde(skip)]
    pub provider_parts: Vec<ContentPart>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProviderReplayState {
    pub provider_kind: String,
    pub value: Value,
}

/// 一次带上游推理签名回放时，单轮里由多个相邻推理段拼出来的容器键。
///
/// 只用于 `cursor_opaque`：客户端只给字符串签名，而一段回答可以由多个推理段组成，
/// 于是把每一段原样装进这个数组，hydrate 时按序拆回，保证签名逐字节不变。
const SEGMENTS_KEY: &str = "segments";

impl ProviderReplayState {
    /// 把同一轮里的下一段回放状态按序并进来。
    ///
    /// 思考模型按推理段各给一个签名，一段助手消息可以带好几个：它们是同一轮的相邻片段，
    /// 上游需要按原顺序全部拿回去。以前这里对第二个签名直接报错，让整轮对话失败；现在
    /// 按段合并，单个签名的旧状态合出来和原来完全一样。
    pub fn merged_with(self, next: Self) -> Self {
        if self.provider_kind != next.provider_kind {
            // 不同来源的签名不能混在一起回放：保留最后一段，与本轮其它状态分开处理。
            return next;
        }
        match self.provider_kind.as_str() {
            "anthropic" => Self {
                provider_kind: self.provider_kind,
                value: merge_array_field(self.value, next.value, "blocks"),
            },
            "openai_responses" => Self {
                provider_kind: self.provider_kind,
                value: merge_array_field(self.value, next.value, "items"),
            },
            "cursor_opaque" => Self {
                provider_kind: self.provider_kind,
                value: merge_opaque_segments(self.value, next.value),
            },
            _ => Self {
                provider_kind: self.provider_kind,
                value: merge_array_field(self.value, next.value, "segments"),
            },
        }
    }

    /// `cursor_opaque` 的多个签名段，按原顺序；其他来源返回空列表。
    pub fn opaque_segments(&self) -> Vec<String> {
        if self.provider_kind != "cursor_opaque" {
            return Vec::new();
        }
        match &self.value {
            Value::String(segment) => vec![segment.clone()],
            Value::Array(segments) => segments
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            Value::Object(object) => object
                .get(SEGMENTS_KEY)
                .and_then(Value::as_array)
                .map(|segments| {
                    segments
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }
}

/// 两个同名字段都是数组时按序拼接；否则保留后者（它才是这一段新到的内容）。
fn merge_array_field(current: Value, next: Value, key: &str) -> Value {
    match (current, next) {
        (Value::Object(mut current), Value::Object(next)) => {
            let added = next.get(key).cloned();
            match (current.remove(key), added) {
                (Some(Value::Array(mut kept)), Some(Value::Array(mut added))) => {
                    kept.append(&mut added);
                    current.insert(key.to_owned(), Value::Array(kept));
                }
                (Some(kept), Some(Value::String(added))) if kept.is_string() => {
                    let segments = vec![kept, Value::String(added)];
                    current.insert(key.to_owned(), Value::Array(segments));
                }
                (Some(_kept), Some(added)) => {
                    current.insert(key.to_owned(), added);
                }
                (Some(kept), None) => {
                    current.insert(key.to_owned(), kept);
                }
                (None, Some(added)) => {
                    current.insert(key.to_owned(), added);
                }
                (None, None) => {}
            }
            for (name, value) in next {
                current.entry(name).or_insert(value);
            }
            Value::Object(current)
        }
        (_, next) => next,
    }
}

/// `cursor_opaque` 的两段签名：两段都是字符串时原地升级成数组，其余情况按数组拼接。
fn merge_opaque_segments(current: Value, next: Value) -> Value {
    fn segments(value: Value) -> Vec<Value> {
        match value {
            Value::String(segment) => vec![Value::String(segment)],
            Value::Array(segments) => segments,
            other => vec![other],
        }
    }
    let mut merged = segments(current);
    merged.extend(segments(next));
    Value::Array(merged)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
    },
    Image {
        mime_type: String,
        #[serde(with = "base64_bytes")]
        data: Vec<u8>,
    },
    Document {
        mime_type: String,
        #[serde(with = "base64_bytes")]
        data: Vec<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<Value>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageContent {
    Parts {
        parts: Vec<ContentPart>,
    },
    Assistant {
        text: String,
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_round_id: Option<ToolRoundId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay_state: Option<ProviderReplayState>,
        tool_calls: Vec<ToolCallContent>,
    },
    ToolResult(ToolResultContent),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CanonicalMessage {
    pub message_id: String,
    pub role: Role,
    pub origin: Origin,
    pub content: MessageContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_event_id: Option<String>,
}

impl CanonicalMessage {
    pub fn text(
        message_id: impl Into<String>,
        role: Role,
        origin: Origin,
        text: impl Into<String>,
    ) -> Self {
        Self {
            message_id: message_id.into(),
            role,
            origin,
            content: MessageContent::Parts {
                parts: vec![ContentPart::Text { text: text.into() }],
            },
            runtime_event_id: None,
        }
    }

    pub fn parts(
        message_id: impl Into<String>,
        role: Role,
        origin: Origin,
        parts: Vec<ContentPart>,
    ) -> Self {
        Self {
            message_id: message_id.into(),
            role,
            origin,
            content: MessageContent::Parts { parts },
            runtime_event_id: None,
        }
    }
}

mod base64_bytes {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(data: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&STANDARD.encode(data))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let encoded = String::deserialize(deserializer)?;
        STANDARD.decode(encoded).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeEvent {
    pub event_id: String,
    pub text: String,
}

impl RuntimeEvent {
    pub fn into_message(self) -> CanonicalMessage {
        CanonicalMessage {
            message_id: format!("runtime:{}", self.event_id),
            role: Role::User,
            origin: Origin::Runtime,
            content: MessageContent::Parts {
                parts: vec![ContentPart::Text { text: self.text }],
            },
            runtime_event_id: Some(self.event_id),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::ProviderReplayState;

    fn state(provider_kind: &str, value: serde_json::Value) -> ProviderReplayState {
        ProviderReplayState {
            provider_kind: provider_kind.into(),
            value,
        }
    }

    #[test]
    fn anthropic_thinking_blocks_concatenate_in_order() {
        let first = state(
            "anthropic",
            json!({"blocks": [{"type": "thinking", "signature": "a"}]}),
        );
        let second = state(
            "anthropic",
            json!({"blocks": [{"type": "thinking", "signature": "b"}]}),
        );
        let third = state(
            "anthropic",
            json!({"blocks": [{"type": "thinking", "signature": "c"}]}),
        );
        let merged = first.merged_with(second).merged_with(third);
        assert_eq!(
            merged.value,
            json!({"blocks": [
                {"type": "thinking", "signature": "a"},
                {"type": "thinking", "signature": "b"},
                {"type": "thinking", "signature": "c"},
            ]})
        );
    }

    #[test]
    fn openai_responses_items_concatenate_and_keep_the_owner() {
        let first = state(
            "openai_responses",
            json!({"items": [{"id": "rs_1"}], "owner": "https://api.example/v1"}),
        );
        let second = state(
            "openai_responses",
            json!({"items": [{"id": "rs_2"}], "owner": "https://api.example/v1"}),
        );
        let merged = first.merged_with(second);
        assert_eq!(
            merged.value,
            json!({"items": [{"id": "rs_1"}, {"id": "rs_2"}], "owner": "https://api.example/v1"})
        );
    }

    #[test]
    fn opaque_segments_upgrade_from_a_string_and_then_extend() {
        let single = state("cursor_opaque", json!("first"));
        assert_eq!(single.opaque_segments(), vec!["first".to_string()]);
        let merged = single
            .merged_with(state("cursor_opaque", json!("second")))
            .merged_with(state("cursor_opaque", json!("third")));
        assert_eq!(merged.value, json!(["first", "second", "third"]));
        assert_eq!(
            merged.opaque_segments(),
            vec![
                "first".to_string(),
                "second".to_string(),
                "third".to_string()
            ]
        );
    }

    #[test]
    fn a_foreign_provider_kind_replaces_instead_of_mixing() {
        let merged = state("anthropic", json!({"blocks": []}))
            .merged_with(state("openai_responses", json!({"items": [{"id": "x"}]})));
        assert_eq!(merged.provider_kind, "openai_responses");
        assert_eq!(merged.value, json!({"items": [{"id": "x"}]}));
    }

    #[test]
    fn merging_keeps_unknown_fields_from_both_sides() {
        let first = state("anthropic", json!({"blocks": [], "request_id": "req-1"}));
        let second = state(
            "anthropic",
            json!({"blocks": [{"type": "thinking"}], "trace": "t-1"}),
        );
        let merged = first.merged_with(second);
        assert_eq!(merged.value["request_id"], json!("req-1"));
        assert_eq!(merged.value["trace"], json!("t-1"));
        assert_eq!(merged.value["blocks"], json!([{"type": "thinking"}]));
    }
}
