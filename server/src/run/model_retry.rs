//! Defines retry policy for one logical model call.

use std::time::Duration;

use super::{ModelCycleFailure, RunFailure};

pub(super) const MAX_MODEL_RETRIES: u32 = 8;
pub(super) const MODEL_RETRY_DELAY: Duration = Duration::from_secs(5);

/// 协议违规（上游发的事件序列不自洽：Done 之后还有事件、引用了未知的工具下标……）
/// 最多重试一次。
///
/// 这类失败不是"上游偶尔抽风"：重试拿的是同一份请求与同一个适配器，同一个违规会照样
/// 复现，而每次重试都要等 `MODEL_RETRY_DELAY`，用户看到的是几十秒静默。留一次机会只
/// 为"畸形帧确实偶发"这一种情况——与网络/上游失败（允许跑满 8 次）区别对待。
const MAX_PROTOCOL_RETRIES: u32 = 1;

pub(super) fn should_retry(failure: &ModelCycleFailure, retries: u32) -> bool {
    if !failure.retryable {
        return false;
    }
    // 已经发出 ToolCallEnd 的调用不能整轮重试：客户端会执行它，重试后同一张工具卡
    // 会再出现一次，服务端历史却没有第一次的执行记录。
    if !failure.partial_calls.is_empty() {
        return false;
    }
    // 流里已经产出过内容就不能整轮重试：这些 delta 已经发给客户端，客户端会把失败尝试
    // 的输出保留成 assistant step（`cursor/checkpoint/steps.rs`）。重试会让同一段回答出现
    // 两次、上游按 token 重复计费，而服务端历史又没有第一次的半段——两侧视图分叉。
    // 交给"保留半段 + 失败收尾"（engine 会把这半段落库）。
    if !failure.partial_text.is_empty() || !failure.partial_reasoning.is_empty() {
        return false;
    }
    if matches!(failure.failure, RunFailure::Protocol(_)) {
        return retries < MAX_PROTOCOL_RETRIES;
    }
    retries < MAX_MODEL_RETRIES
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::{ModelCycleFailure, RunFailure};

    fn failure(retryable: bool) -> ModelCycleFailure {
        ModelCycleFailure {
            failure: RunFailure::Provider("failed".into()),
            partial_text: String::new(),
            partial_reasoning: String::new(),
            replay_state: None,
            partial_calls: Vec::new(),
            usage: None,
            retryable,
        }
    }

    fn protocol_failure() -> ModelCycleFailure {
        ModelCycleFailure {
            failure: RunFailure::Protocol("provider emitted an event after Done".into()),
            partial_text: String::new(),
            partial_reasoning: String::new(),
            replay_state: None,
            partial_calls: Vec::new(),
            usage: None,
            retryable: true,
        }
    }

    #[test]
    fn permits_eight_retries_after_the_initial_attempt() {
        let retryable = failure(true);
        for retries in 0..MAX_MODEL_RETRIES {
            assert!(should_retry(&retryable, retries));
        }
        assert!(!should_retry(&retryable, MAX_MODEL_RETRIES));
    }

    #[test]
    fn terminal_failures_never_retry() {
        assert!(!should_retry(&failure(false), 0));
    }

    /// 已经流给客户端的半段回答不能整轮重试：客户端会保留失败尝试的输出，重试会让同一段
    /// 回答出现两次并重复计费。
    #[test]
    fn streamed_partial_output_is_never_retried() {
        let mut streamed = failure(true);
        streamed.partial_text = "half an answer".into();
        assert!(!should_retry(&streamed, 0));

        let mut reasoning = failure(true);
        reasoning.partial_reasoning = "thinking about it".into();
        assert!(!should_retry(&reasoning, 0));
    }

    /// 已经发出 ToolCallEnd 的调用同样不能重试：客户端会执行它，重试后同一张工具卡会
    /// 再出现一次，而服务端历史里没有第一次的执行记录。
    #[test]
    fn streamed_tool_calls_are_never_retried() {
        let mut streamed = failure(true);
        streamed.partial_calls.push(crate::model::ToolCall {
            index: 0,
            call_id: "call-1".into(),
            model_call_id: "model-1".into(),
            name: "Read".into(),
            arguments_text: r#"{"path":"a.txt"}"#.into(),
            arguments: serde_json::json!({"path": "a.txt"}),
            argument_error: None,
        });
        assert!(!should_retry(&streamed, 0));
    }

    /// 协议违规只给一次机会：同一个违规重试八次只是把错误推迟四十秒。
    #[test]
    fn protocol_violations_retry_at_most_once() {
        let violation = protocol_failure();
        assert!(should_retry(&violation, 0), "第一次违规给一次重试机会");
        assert!(!should_retry(&violation, MAX_PROTOCOL_RETRIES));
        assert!(!should_retry(&violation, MAX_MODEL_RETRIES));
    }
}
