//! Defines provider call and usage observability records.
use super::ProviderType;

mod usage {
    use std::ops::AddAssign;

    use serde::{Deserialize, Serialize};

    #[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
    pub struct Usage {
        pub input_tokens: Option<u64>,
        pub context_input_tokens: Option<u64>,
        pub output_tokens: Option<u64>,
        pub total_tokens: Option<u64>,
        pub cache_read_tokens: Option<u64>,
        pub cache_write_tokens: Option<u64>,
        pub reasoning_tokens: Option<u64>,
    }

    impl AddAssign for Usage {
        fn add_assign(&mut self, rhs: Self) {
            self.input_tokens = sum(self.input_tokens, rhs.input_tokens);
            self.context_input_tokens = sum(self.context_input_tokens, rhs.context_input_tokens);
            self.output_tokens = sum(self.output_tokens, rhs.output_tokens);
            self.total_tokens = sum(self.total_tokens, rhs.total_tokens);
            self.cache_read_tokens = sum(self.cache_read_tokens, rhs.cache_read_tokens);
            self.cache_write_tokens = sum(self.cache_write_tokens, rhs.cache_write_tokens);
            self.reasoning_tokens = sum(self.reasoning_tokens, rhs.reasoning_tokens);
        }
    }

    /// Adds two optional counts, treating an unreported count as zero.
    /// The result is only unknown when neither side reported the field.
    fn sum(left: Option<u64>, right: Option<u64>) -> Option<u64> {
        if left.is_none() && right.is_none() {
            return None;
        }
        Some(
            left.unwrap_or_default()
                .saturating_add(right.unwrap_or_default()),
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_record_without_cache_details_keeps_the_counts_already_accumulated() {
            let mut total = Usage {
                input_tokens: Some(1_000),
                output_tokens: Some(20),
                total_tokens: Some(1_020),
                cache_read_tokens: Some(900),
                ..Default::default()
            };
            // A second provider call that omits `prompt_tokens_details`.
            total += Usage {
                input_tokens: Some(1_200),
                output_tokens: Some(30),
                total_tokens: Some(1_230),
                ..Default::default()
            };
            assert_eq!(total.input_tokens, Some(2_200));
            assert_eq!(total.output_tokens, Some(50));
            assert_eq!(total.total_tokens, Some(2_250));
            assert_eq!(total.cache_read_tokens, Some(900));
        }

        #[test]
        fn a_late_reported_count_is_not_discarded() {
            let mut total = Usage {
                input_tokens: Some(1_000),
                ..Default::default()
            };
            total += Usage {
                input_tokens: Some(1_200),
                cache_read_tokens: Some(900),
                reasoning_tokens: Some(64),
                ..Default::default()
            };
            assert_eq!(total.cache_read_tokens, Some(900));
            assert_eq!(total.reasoning_tokens, Some(64));
        }

        #[test]
        fn a_field_no_call_reported_stays_unknown() {
            let mut total = Usage {
                input_tokens: Some(1_000),
                ..Default::default()
            };
            total += Usage {
                input_tokens: Some(1_200),
                ..Default::default()
            };
            assert_eq!(total.cache_write_tokens, None);
        }
    }
}
pub use usage::*;

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CallClient {
    Cursor,
    Devin,
    Codex,
    /// Antigravity 客户端经本机 Gemini 网关发起的调用。
    Antigravity,
    /// Claude 客户端经入站 Anthropic Messages 网关发起的调用。
    Claude,
    /// 外部兼容 API（`/byok/v1/*`）发起的调用。
    #[serde(rename = "external_api")]
    ExternalApi,
    Internal,
}
impl CallClient {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cursor => "cursor",
            Self::Devin => "devin",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
            Self::ExternalApi => "external_api",
            Self::Internal => "internal",
        }
    }
}

mod llm_call {
    use serde::Serialize;

    use super::ProviderType;

    #[derive(Clone, Debug)]
    pub struct NewLlmCall {
        pub client_source: super::CallClient,
        pub call_id: String,
        pub run_id: String,
        pub conversation_id: String,
        pub provider_call_index: i64,
        pub model_hash: String,
        pub provider_type: ProviderType,
        pub provider_url: String,
        pub request_type: ProviderType,
        pub request_url: String,
        pub model_id: String,
        pub display_name: String,
        pub reasoning_effort: Option<String>,
        pub fast: bool,
        pub message_count: usize,
        pub tool_count: usize,
        pub detailed: bool,
        /// 普通对话还是压缩摘要：用量锚点只读 `Chat`。
        pub purpose: crate::model::CallPurpose,
    }

    #[derive(Clone, Debug, Serialize)]
    pub struct LlmCallSummary {
        pub client_source: String,
        pub call_id: String,
        pub run_id: String,
        pub conversation_id: String,
        pub provider_call_index: i64,
        pub model_hash: Option<String>,
        pub provider_type: String,
        pub provider_url: String,
        pub request_type: String,
        pub request_url: String,
        pub model_id: String,
        pub display_name: String,
        pub reasoning_effort: Option<String>,
        pub fast: Option<bool>,
        pub status: String,
        pub finish_reason: Option<String>,
        pub created_at_ms: i64,
        pub request_started_at_ms: Option<i64>,
        pub response_headers_at_ms: Option<i64>,
        pub first_event_at_ms: Option<i64>,
        pub first_text_at_ms: Option<i64>,
        pub first_valid_response_at_ms: Option<i64>,
        pub finished_at_ms: Option<i64>,
        pub queue_ms: Option<i64>,
        pub ttfb_ms: Option<i64>,
        pub ttft_ms: Option<i64>,
        pub ttfr_ms: Option<i64>,
        pub duration_ms: Option<i64>,
        pub input_tokens: Option<i64>,
        pub context_input_tokens: Option<i64>,
        pub output_tokens: Option<i64>,
        pub total_tokens: Option<i64>,
        pub cache_read_tokens: Option<i64>,
        pub cache_write_tokens: Option<i64>,
        pub reasoning_tokens: Option<i64>,
        pub usage: Option<serde_json::Value>,
        pub message_count: i64,
        pub tool_count: i64,
        pub request_bytes: Option<i64>,
        pub response_bytes: i64,
        pub stream_event_count: i64,
        pub http_status: Option<i64>,
        pub error_kind: Option<String>,
        pub error_message: Option<String>,
        pub detailed: bool,
        /// `chat` 或 `compaction-summary`：摘要调用在列表里要能区分出来。
        pub purpose: String,
        /// 本次调用累计观测到的思考字符数。
        pub thinking_chars: i64,
        /// 因上游拒绝而发生的强度/自适应思考降级重试次数。
        pub effort_fallback_retries: i64,
        /// 隐性降级原因列表（逗号分隔），为空表示未降级。
        pub thinking_degraded: Option<String>,
        /// 是否因未配置输出上限而启用了兜底 max_tokens。
        pub max_tokens_fallback: bool,
    }

    #[derive(Clone, Debug, Serialize)]
    pub struct LlmCallRequest {
        pub headers: serde_json::Value,
        pub body: serde_json::Value,
        pub byte_count: i64,
    }

    #[derive(Clone, Debug, Serialize)]
    pub struct LlmCallResponseChunk {
        pub seq: i64,
        pub received_offset_ms: i64,
        pub data: String,
        pub byte_count: i64,
    }
}
pub use llm_call::*;

mod cursor_trace {
    use serde::Serialize;

    #[derive(Clone, Debug, Serialize)]
    pub struct CursorRunTraceSummary {
        pub request_id: String,
        pub conversation_id: Option<String>,
        pub route: String,
        pub model_id: Option<String>,
        pub status: String,
        pub request_bytes: i64,
        pub response_bytes: i64,
        pub response_event_count: i64,
        pub http_status: Option<i64>,
        pub received_at_ms: i64,
        pub first_response_at_ms: Option<i64>,
        pub finished_at_ms: Option<i64>,
        pub error_message: Option<String>,
    }

    #[derive(Clone, Debug)]
    pub struct CursorRunTraceArtifact {
        pub seq: i64,
        pub artifact_type: String,
        pub source: String,
        pub metadata: serde_json::Value,
        pub created_at_ms: i64,
        pub data: Vec<u8>,
    }
}
pub use cursor_trace::*;

mod overview {
    //! Read-only usage aggregates rendered by the desktop overview page.

    use serde::Serialize;

    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
    pub struct OverviewMetrics {
        pub llm_calls: i64,
        pub successful_calls: i64,
        pub failed_calls: i64,
        pub token_usage: i64,
        pub prompt_tokens: i64,
        pub input_tokens: i64,
        pub cache_read_tokens: i64,
        pub cache_write_tokens: i64,
        pub output_tokens: i64,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum TokenUsageGranularity {
        Minute,
        Hour,
        #[default]
        Day,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
    pub struct TokenUsageBucket {
        pub bucket_start_ms: i64,
        pub input_tokens: i64,
        pub cache_read_tokens: i64,
        pub cache_write_tokens: i64,
        pub output_tokens: i64,
        /// 桶内按模型分组的用量。父字段恒等于这些分组之和；没有数据的桶为空。
        pub models: Vec<ModelTokenUsage>,
    }

    /// 一个模型在一个时间桶里的用量。
    ///
    /// `model_hash` 是定价用的稳定身份；历史调用可能没有它（模型配置被删除后
    /// 清成 NULL），此时保持 `None`——绝不按 `model_id` 或显示名猜身份。
    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
    pub struct ModelTokenUsage {
        pub model_hash: Option<String>,
        pub model_id: String,
        pub display_name: String,
        pub llm_calls: i64,
        pub input_tokens: i64,
        pub cache_read_tokens: i64,
        pub cache_write_tokens: i64,
        pub output_tokens: i64,
    }

    impl TokenUsageBucket {
        pub fn total_tokens(&self) -> i64 {
            self.input_tokens
                .saturating_add(self.cache_read_tokens)
                .saturating_add(self.cache_write_tokens)
                .saturating_add(self.output_tokens)
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
    pub struct Overview {
        pub metrics: OverviewMetrics,
        pub token_usage_granularity: TokenUsageGranularity,
        pub token_usage_series: Vec<TokenUsageBucket>,
    }
}
pub use overview::*;
