//! Executes and consumes one streaming provider call.
use std::{collections::btree_map::Entry, collections::BTreeMap, time::Instant};

use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    model::{normalize_tool_name, ProviderReplayState, ToolCall, Usage},
    provider::{FinishReason, ModelEvent, ProviderStream},
};

use super::{RunEvent, RunFailure};

#[derive(Clone, Debug, PartialEq)]
pub struct ModelCycleResult {
    pub model_call_id: String,
    pub text: String,
    pub reasoning: String,
    pub replay_state: Option<ProviderReplayState>,
    pub calls: Vec<ToolCall>,
    pub usage: Option<Usage>,
    pub finish_reason: FinishReason,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelCycleFailure {
    pub failure: RunFailure,
    pub partial_text: String,
    pub partial_reasoning: String,
    /// 上游给的回放状态（思考签名等）。只有"已经生成了一段、但这一轮没能正常结束"
    /// 的失败才有意义：engine 把半段回答落成 assistant 消息时要连它一起带上，
    /// 否则下一轮请求会把没有签名的思考块发给上游。
    pub replay_state: Option<ProviderReplayState>,
    pub partial_calls: Vec<ToolCall>,
    pub usage: Option<Usage>,
    pub retryable: bool,
}

struct OpenTool {
    call: ToolCall,
    ended: bool,
}

/// 已经发给客户端 `ToolCallEnd` 的调用。失败时 engine 需要知道它们，避免压缩/重试
/// 让客户端手里那张工具卡永远等不到结果。
fn ended_calls(tools: &BTreeMap<usize, OpenTool>) -> Vec<ToolCall> {
    tools
        .values()
        .filter(|tool| tool.ended)
        .map(|tool| tool.call.clone())
        .collect()
}

pub async fn consume_model_cycle(
    mut stream: ProviderStream,
    client: Option<&mpsc::Sender<RunEvent>>,
    cancellation: &CancellationToken,
) -> std::result::Result<ModelCycleResult, Box<ModelCycleFailure>> {
    let mut model_call_id = None;
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut text_open = false;
    let mut thinking_started = None::<Instant>;
    let mut tools = BTreeMap::<usize, OpenTool>::new();
    let mut call_ids = std::collections::HashSet::new();
    let mut replay_state = None;
    let mut usage = None;
    let mut finish = None;

    loop {
        let next = tokio::select! {
            // Give the provider stream first chance to observe the shared token. Its
            // cancellation branch owns the HTTP response body and recorder cleanup.
            // The second branch remains a fallback for providers that ignore tokens.
            biased;
            next = stream.next() => next,
            _ = cancellation.cancelled() => {
                interrupt_cycle(client, text_open, thinking_started.take()).await;
                return Err(failure_with_replay(
                    RunFailure::Client("run was cancelled".into()),
                    text,
                    reasoning,
                    None,
                    usage,
                    ended_calls(&tools),
                ));
            }
        };
        let Some(next) = next else {
            if cancellation.is_cancelled() {
                interrupt_cycle(client, text_open, thinking_started.take()).await;
                return Err(failure_with_replay(
                    RunFailure::Client("run was cancelled".into()),
                    text,
                    reasoning,
                    None,
                    usage,
                    ended_calls(&tools),
                ));
            }
            break;
        };
        let event = match next {
            Ok(event) => event,
            Err(error) => {
                interrupt_cycle(client, text_open, thinking_started.take()).await;
                return Err(failure_with_replay(
                    error.into(),
                    text,
                    reasoning,
                    replay_state,
                    usage,
                    ended_calls(&tools),
                ));
            }
        };
        if finish.is_some() {
            interrupt_cycle(client, text_open, thinking_started.take()).await;
            return Err(failure_with_replay(
                RunFailure::Protocol("provider emitted an event after Done".into()),
                text,
                reasoning,
                replay_state,
                usage,
                ended_calls(&tools),
            ));
        }
        let result = match event {
            ModelEvent::Start { model_call_id: id } => {
                if model_call_id.replace(id).is_some() {
                    Err("provider emitted duplicate Start")
                } else {
                    Ok(())
                }
            }
            ModelEvent::TextStart => {
                if model_call_id.is_none() {
                    Err("provider emitted content before Start")
                } else if text_open {
                    Err("provider emitted duplicate TextStart")
                } else {
                    text_open = true;
                    send(client, RunEvent::TextStart).await
                }
            }
            ModelEvent::TextDelta(delta) => {
                if !text_open {
                    Err("provider emitted TextDelta before TextStart")
                } else {
                    text.push_str(&delta);
                    send(client, RunEvent::TextDelta(delta)).await
                }
            }
            ModelEvent::TextEnd => {
                if !text_open {
                    Err("provider emitted TextEnd before TextStart")
                } else {
                    text_open = false;
                    send(client, RunEvent::TextEnd).await
                }
            }
            ModelEvent::ThinkingStart => {
                if model_call_id.is_none() {
                    Err("provider emitted content before Start")
                } else if thinking_started.replace(Instant::now()).is_some() {
                    Err("provider emitted duplicate ThinkingStart")
                } else {
                    send(client, RunEvent::ThinkingStart).await
                }
            }
            ModelEvent::ThinkingDelta(delta) => {
                if thinking_started.is_none() {
                    Err("provider emitted ThinkingDelta before ThinkingStart")
                } else {
                    reasoning.push_str(&delta);
                    send(client, RunEvent::ThinkingDelta(delta)).await
                }
            }
            ModelEvent::ThinkingSignature(_) => {
                // 签名只对入站 Anthropic 网关有意义（它要写成 `signature_delta`）；
                // Cursor 会话的续轮身份由 `ProviderReplayState` 统一保存。
                Ok(())
            }
            ModelEvent::StopSequence(_) => {
                // 停止序列的命中是 Anthropic 入站协议的形状；Cursor 只关心
                // `Done(Stop)`，而且停止序列在这里本来就由 provider 执行完。
                Ok(())
            }
            ModelEvent::ContextManagement(_) => {
                // 上下文管理响应只属于 Anthropic 入站协议；Cursor/Devin/Codex
                // 没有这个字段，不能把它当成内容或用量。
                Ok(())
            }
            ModelEvent::ThinkingEnd => {
                if let Some(started) = thinking_started.take() {
                    send(
                        client,
                        RunEvent::ThinkingEnd {
                            duration: started.elapsed(),
                        },
                    )
                    .await
                } else {
                    Err("provider emitted ThinkingEnd before ThinkingStart")
                }
            }
            ModelEvent::ToolCallStart {
                index,
                call_id,
                name,
            } => {
                let name = normalize_tool_name(&name);
                let Some(model_call_id) = model_call_id.as_ref() else {
                    return Err(failure_with_replay(
                        RunFailure::Protocol("provider emitted content before Start".into()),
                        text,
                        reasoning,
                        replay_state,
                        usage,
                        ended_calls(&tools),
                    ));
                };
                match tools.entry(index) {
                    Entry::Occupied(_) => Err("provider reused a tool index"),
                    Entry::Vacant(_) if !call_ids.insert(call_id.clone()) => {
                        Err("provider reused a tool call_id")
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(OpenTool {
                            call: ToolCall {
                                index,
                                call_id: call_id.clone(),
                                model_call_id: model_call_id.clone(),
                                name: name.clone(),
                                arguments_text: String::new(),
                                arguments: serde_json::Value::Null,
                                argument_error: None,
                            },
                            ended: false,
                        });
                        send(
                            client,
                            RunEvent::ToolCallStart {
                                index,
                                call_id,
                                name,
                                model_call_id: model_call_id.clone(),
                            },
                        )
                        .await
                    }
                }
            }
            ModelEvent::ToolCallArgumentsDelta { index, delta } => match tools.get_mut(&index) {
                Some(tool) if !tool.ended => {
                    tool.call.arguments_text.push_str(&delta);
                    send(client, RunEvent::ToolCallArgumentsDelta { index, delta }).await
                }
                Some(_) => Err("provider emitted tool arguments after ToolCallEnd"),
                None => Err("provider emitted tool arguments for an unknown index"),
            },
            ModelEvent::ToolCallEnd { index } => match tools.get_mut(&index) {
                Some(tool) if !tool.ended => {
                    let arguments = if tool.call.arguments_text.trim().is_empty() {
                        Ok(serde_json::json!({}))
                    } else {
                        serde_json::from_str(&tool.call.arguments_text)
                    };
                    match arguments {
                        Ok(arguments) if arguments.is_object() => {
                            tool.call.arguments = arguments;
                        }
                        Ok(_) => {
                            tool.call.arguments = serde_json::json!({});
                            tool.call.argument_error = Some(format!(
                                "{} arguments must be a JSON object",
                                tool.call.name
                            ));
                        }
                        Err(error) => {
                            tool.call.arguments = serde_json::json!({});
                            tool.call.argument_error = Some(format!(
                                "{} arguments are not valid JSON: {error}",
                                tool.call.name
                            ));
                        }
                    }
                    tool.ended = true;
                    send(client, RunEvent::ToolCallEnd { index }).await
                }
                Some(_) => Err("provider emitted duplicate ToolCallEnd"),
                None => Err("provider ended an unknown tool index"),
            },
            ModelEvent::ProviderReplayState(state) => {
                // 思考模型按推理段各给一个回放状态，一轮里可以来好几个：它们是同一轮的
                // 相邻片段，必须按原顺序全部留着，而不是把第二个当成协议错误结束整轮。
                replay_state = Some(match replay_state.take() {
                    None => state,
                    Some(current) => current.merged_with(state),
                });
                Ok(())
            }
            ModelEvent::Usage(value) => {
                if usage.replace(value).is_some() {
                    Err("provider emitted duplicate Usage")
                } else if send(client, RunEvent::Usage(value)).await.is_err() {
                    return Err(failure_with_replay(
                        RunFailure::Client("client event channel closed".into()),
                        text,
                        reasoning,
                        replay_state,
                        usage,
                        ended_calls(&tools),
                    ));
                } else {
                    Ok(())
                }
            }
            ModelEvent::Done(reason) => {
                if model_call_id.is_none() {
                    Err("provider emitted content before Start")
                } else if text_open
                    || thinking_started.is_some()
                    || tools.values().any(|tool| !tool.ended)
                {
                    Err("provider emitted Done with an open content block")
                } else {
                    finish = Some(reason);
                    Ok(())
                }
            }
        };
        if let Err(message) = result {
            interrupt_cycle(client, text_open, thinking_started.take()).await;
            return Err(failure_with_replay(
                RunFailure::Protocol(message.into()),
                text,
                reasoning,
                replay_state,
                usage,
                ended_calls(&tools),
            ));
        }
    }

    let Some(finish_reason) = finish else {
        interrupt_cycle(client, text_open, thinking_started.take()).await;
        return Err(failure_with_replay(
            RunFailure::Provider("provider stream reached EOF before Done".into()),
            text,
            reasoning,
            replay_state,
            usage,
            ended_calls(&tools),
        ));
    };
    let calls = tools
        .into_values()
        .map(|tool| tool.call)
        .collect::<Vec<_>>();
    if finish_reason == FinishReason::Length {
        // 只报到"撞了长度上限"这一层，不在这里决定压缩还是失败：`max_tokens` 与
        // `model_context_window_exceeded` 在 provider 层已经归一成同一个原因，
        // 分流要用 provider 报的用量（见 engine 的 exhausted_context_window）。
        //
        // 半段回答与它的回放状态一起交出去：engine 按默认口径把它落成 assistant
        // 消息（用户看到的就是这半段），缺了回放状态下一轮就会丢掉思考签名。
        if !calls.is_empty() {
            interrupt_cycle(client, text_open, thinking_started.take()).await;
        }
        let mut truncated = terminal_failure(
            RunFailure::Truncated("model stopped before completing the response".into()),
            text,
            reasoning,
            usage,
        );
        truncated.replay_state = replay_state;
        truncated.partial_calls = calls;
        return Err(truncated);
    }
    let has_tool_calls = !calls.is_empty();
    if matches!(finish_reason, FinishReason::ToolUse) != has_tool_calls {
        return Err(failure_with_replay(
            RunFailure::Protocol("finish reason and tool calls disagree".into()),
            text,
            reasoning,
            replay_state,
            usage,
            calls.clone(),
        ));
    }
    let model_call_id = model_call_id.ok_or_else(|| {
        failure_with_replay(
            RunFailure::Protocol("provider completed without Start".into()),
            text.clone(),
            reasoning.clone(),
            replay_state.clone(),
            usage,
            calls.clone(),
        )
    })?;
    Ok(ModelCycleResult {
        model_call_id,
        text,
        reasoning,
        replay_state,
        calls,
        usage,
        finish_reason,
    })
}

async fn send(
    client: Option<&mpsc::Sender<RunEvent>>,
    event: RunEvent,
) -> std::result::Result<(), &'static str> {
    match client {
        Some(client) => client
            .send(event)
            .await
            .map_err(|_| "client event channel closed"),
        None => Ok(()),
    }
}

async fn interrupt_cycle(
    client: Option<&mpsc::Sender<RunEvent>>,
    text_open: bool,
    thinking_started: Option<Instant>,
) {
    if text_open {
        let _ = send(client, RunEvent::TextEnd).await;
    }
    if let Some(started) = thinking_started {
        let _ = send(
            client,
            RunEvent::ThinkingEnd {
                duration: started.elapsed(),
            },
        )
        .await;
    }
}

#[cfg(test)]
fn failure(
    failure: RunFailure,
    partial_text: String,
    partial_reasoning: String,
    usage: Option<Usage>,
) -> Box<ModelCycleFailure> {
    failure_with_replay(
        failure,
        partial_text,
        partial_reasoning,
        None,
        usage,
        Vec::new(),
    )
}

fn failure_with_replay(
    failure: RunFailure,
    partial_text: String,
    partial_reasoning: String,
    replay_state: Option<ProviderReplayState>,
    usage: Option<Usage>,
    partial_calls: Vec<ToolCall>,
) -> Box<ModelCycleFailure> {
    let retryable = match &failure {
        RunFailure::Protocol(_) => true,
        RunFailure::Provider(message)
            if message.code() == crate::error::code::TIMEOUT
                || is_rejected_request(message.message())
                || is_gateway_timeout(message.message()) =>
        {
            false
        }
        RunFailure::Provider(_) => true,
        // 长度上限只由 `terminal_failure` 构造；真走到这里也不该重试：重试拿到的是
        // 同一份 prompt，只会把同一个截断再演一遍。
        RunFailure::Truncated(_) => false,
        RunFailure::Store(_) | RunFailure::Client(_) => false,
    };
    Box::new(ModelCycleFailure {
        failure,
        partial_text,
        partial_reasoning,
        replay_state,
        partial_calls,
        usage,
        retryable,
    })
}

/// A rejected request (wrong key, unknown model, malformed or oversized body)
/// fails identically every time, so retrying it only delays the error the user
/// needs to see. Provider failures are formatted as `<label> <status>: <body>`,
/// so only the head before the body is inspected. 408 and 425 are timing
/// failures and stay retryable.
fn is_rejected_request(message: &str) -> bool {
    let head = message.split_once(": ").map_or(message, |(head, _)| head);
    head.split_whitespace().any(|token| {
        token.len() == 3
            && token.starts_with('4')
            && token.bytes().all(|byte| byte.is_ascii_digit())
            && !matches!(token, "408" | "425" | "429")
    })
}

/// 网关自己的超时（请求总超时 / 流空闲超时）不能按普通上游失败重试。
///
/// 重试拿的是同一份请求，每次都要重新等满超时（请求 1h、流空闲 30min），`MAX_MODEL_RETRIES`
/// 次会把一次上游卡顿放大成 4–9 小时的静默（用户只能手动停止）。这类失败应当直接报给
/// 用户；上游 HTTP 408/425 仍是可重试的瞬时失败，不在此列。
fn is_gateway_timeout(message: &str) -> bool {
    message.contains("provider stream idle timeout")
        || message.contains("provider request timed out")
        || message.contains("provider request deadline elapsed")
}

fn terminal_failure(
    failure: RunFailure,
    partial_text: String,
    partial_reasoning: String,
    usage: Option<Usage>,
) -> Box<ModelCycleFailure> {
    Box::new(ModelCycleFailure {
        failure,
        partial_text,
        partial_reasoning,
        replay_state: None,
        partial_calls: Vec::new(),
        usage,
        retryable: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::Usage,
        provider::{FinishReason, ModelEvent},
    };
    use tokio_stream::wrappers::ReceiverStream;

    #[tokio::test]
    async fn provider_tool_names_are_normalized_when_received() {
        let events = vec![
            Ok(ModelEvent::Start {
                model_call_id: "call".into(),
            }),
            Ok(ModelEvent::ToolCallStart {
                index: 0,
                call_id: "tool-call".into(),
                name: "multi_tool_use.parallel".into(),
            }),
            Ok(ModelEvent::ToolCallEnd { index: 0 }),
            Ok(ModelEvent::Done(FinishReason::ToolUse)),
        ];
        let stream = Box::pin(tokio_stream::iter(events));
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(4);

        let result = consume_model_cycle(stream, Some(&event_tx), &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(result.calls[0].name, "multi_tool_use_parallel");
        assert!(matches!(
            event_rx.recv().await,
            Some(RunEvent::ToolCallStart { name, .. }) if name == "multi_tool_use_parallel"
        ));
    }

    #[tokio::test]
    async fn usage_is_forwarded_before_the_provider_call_finishes() {
        let (provider_tx, provider_rx) = tokio::sync::mpsc::channel(4);
        let stream = Box::pin(ReceiverStream::new(provider_rx));
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(4);
        let cancellation = CancellationToken::new();
        let cycle_cancellation = cancellation.clone();
        let cycle = tokio::spawn(async move {
            consume_model_cycle(stream, Some(&event_tx), &cycle_cancellation).await
        });
        let usage = Usage {
            input_tokens: Some(100),
            context_input_tokens: Some(100),
            output_tokens: Some(20),
            total_tokens: Some(120),
            ..Default::default()
        };

        provider_tx
            .send(Ok(ModelEvent::Start {
                model_call_id: "call".into(),
            }))
            .await
            .unwrap();
        provider_tx
            .send(Ok(ModelEvent::Usage(usage)))
            .await
            .unwrap();

        let event = tokio::time::timeout(std::time::Duration::from_secs(1), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(event, RunEvent::Usage(value) if value == usage));
        assert!(!cycle.is_finished(), "usage must arrive before Done");

        provider_tx
            .send(Ok(ModelEvent::Done(FinishReason::Stop)))
            .await
            .unwrap();
        drop(provider_tx);
        let result = cycle.await.unwrap().unwrap();
        assert_eq!(result.usage, Some(usage));
        assert!(event_rx.try_recv().is_err(), "usage must be forwarded once");
    }

    #[test]
    fn other_provider_errors_are_retryable() {
        let result = failure(
            RunFailure::Provider("Anthropic 502 Bad Gateway".into()),
            String::new(),
            String::new(),
            None,
        );
        assert!(result.retryable);
        let timeout = failure(
            RunFailure::Provider("Anthropic 408 Request Timeout".into()),
            String::new(),
            String::new(),
            None,
        );
        assert!(timeout.retryable);
    }

    #[test]
    fn gateway_timeouts_are_not_retried() {
        // 30 分钟流空闲超时 / 1 小时请求超时若按普通失败重试 8 次，会把一次卡顿放大成
        // 数小时静默；它们必须直接结束本轮并报错。上游 HTTP 408 仍是可重试的。
        for message in [
            "provider stream idle timeout: no events received for 1800 seconds (30 minutes)",
            "provider request timed out after 3600 seconds (60 minutes)",
        ] {
            let failure = failure(
                RunFailure::Provider(message.into()),
                String::new(),
                String::new(),
                None,
            );
            assert!(!failure.retryable, "{message}");
        }
        let upstream_408 = failure(
            RunFailure::Provider("Anthropic 408 Request Timeout".into()),
            String::new(),
            String::new(),
            None,
        );
        assert!(upstream_408.retryable, "上游 408 仍按瞬时失败重试");
    }

    #[test]
    fn rejected_requests_are_not_retryable() {
        // Verbatim from a wedged conversation: eight retries of the same
        // over-limit prompt only delayed the error by forty seconds.
        let too_long = failure(
            RunFailure::Provider(
                "Anthropic 400 Bad Request: {\"type\":\"error\",\"error\":{\"type\":\
                 \"invalid_request_error\",\"message\":\"prompt is too long: 1002148 \
                 tokens > 1000000 maximum\"}}"
                    .into(),
            ),
            String::new(),
            String::new(),
            None,
        );
        assert!(!too_long.retryable);
        let unauthorized = failure(
            RunFailure::Provider("OpenAI Chat 401 Unauthorized: invalid api key".into()),
            String::new(),
            String::new(),
            None,
        );
        assert!(!unauthorized.retryable);
        // A status-looking number inside the body is not a status code.
        let body_number = failure(
            RunFailure::Provider("Anthropic 502 Bad Gateway: upstream returned 400".into()),
            String::new(),
            String::new(),
            None,
        );
        assert!(body_number.retryable);
    }

    #[tokio::test]
    async fn consecutive_replay_states_merge_in_order_instead_of_failing() {
        let first = ProviderReplayState {
            provider_kind: "anthropic".into(),
            value: serde_json::json!({"blocks": [{"type": "thinking", "signature": "a"}]}),
        };
        let second = ProviderReplayState {
            provider_kind: "anthropic".into(),
            value: serde_json::json!({"blocks": [{"type": "thinking", "signature": "b"}]}),
        };
        let events = vec![
            Ok(ModelEvent::Start {
                model_call_id: "replay-call".into(),
            }),
            Ok(ModelEvent::ProviderReplayState(first)),
            Ok(ModelEvent::ProviderReplayState(second)),
            Ok(ModelEvent::Done(FinishReason::Stop)),
        ];
        let stream = Box::pin(tokio_stream::iter(events));

        let result = consume_model_cycle(stream, None, &CancellationToken::new())
            .await
            .expect("two reasoning segments of one turn must not fail the run");

        let replay = result.replay_state.expect("merged replay state");
        assert_eq!(
            replay.value,
            serde_json::json!({"blocks": [
                {"type": "thinking", "signature": "a"},
                {"type": "thinking", "signature": "b"},
            ]})
        );
    }

    #[tokio::test]
    async fn eof_after_reasoning_closes_thinking_block_and_preserves_replay_state() {
        let replay = ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: serde_json::json!({"items": [{"id": "rs_1"}]}),
        };
        let events = vec![
            Ok(ModelEvent::Start {
                model_call_id: "eof-call".into(),
            }),
            Ok(ModelEvent::ThinkingStart),
            Ok(ModelEvent::ThinkingDelta("partial thought".into())),
            Ok(ModelEvent::ProviderReplayState(replay.clone())),
        ];
        let stream = Box::pin(tokio_stream::iter(events));
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);

        let err = consume_model_cycle(stream, Some(&event_tx), &CancellationToken::new())
            .await
            .expect_err("stream reaching EOF without Done must fail");

        assert_eq!(err.partial_reasoning, "partial thought");
        assert_eq!(err.replay_state, Some(replay));
        let mut drained = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            drained.push(event);
        }
        assert!(
            drained
                .iter()
                .any(|event| matches!(event, RunEvent::ThinkingEnd { .. })),
            "unclosed thinking block must emit ThinkingEnd before failing: {drained:?}"
        );
    }

    #[tokio::test]
    async fn length_truncation_after_tool_calls_records_partial_calls() {
        let events = vec![
            Ok(ModelEvent::Start {
                model_call_id: "len-call".into(),
            }),
            Ok(ModelEvent::ToolCallStart {
                index: 0,
                call_id: "call-1".into(),
                name: "Read".into(),
            }),
            Ok(ModelEvent::ToolCallArgumentsDelta {
                index: 0,
                delta: r#"{"path":"a.txt"}"#.into(),
            }),
            Ok(ModelEvent::ToolCallEnd { index: 0 }),
            Ok(ModelEvent::Done(FinishReason::Length)),
        ];
        let stream = Box::pin(tokio_stream::iter(events));
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel(8);

        let err = consume_model_cycle(stream, Some(&event_tx), &CancellationToken::new())
            .await
            .expect_err("FinishReason::Length must fail");

        assert_eq!(err.partial_calls.len(), 1);
        assert_eq!(err.partial_calls[0].call_id, "call-1");
        assert_eq!(err.partial_calls[0].name, "Read");
    }

    #[tokio::test]
    async fn provider_error_after_a_complete_tool_call_records_partial_calls() {
        let events = vec![
            Ok(ModelEvent::Start {
                model_call_id: "err-call".into(),
            }),
            Ok(ModelEvent::ToolCallStart {
                index: 0,
                call_id: "call-1".into(),
                name: "Read".into(),
            }),
            Ok(ModelEvent::ToolCallArgumentsDelta {
                index: 0,
                delta: r#"{"path":"a.txt"}"#.into(),
            }),
            Ok(ModelEvent::ToolCallEnd { index: 0 }),
            Err(crate::Error::Provider("upstream stream failed".into())),
        ];
        let stream = Box::pin(tokio_stream::iter(events));
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel(8);

        let err = consume_model_cycle(stream, Some(&event_tx), &CancellationToken::new())
            .await
            .expect_err("stream error must fail");

        assert_eq!(err.partial_calls.len(), 1);
        assert_eq!(err.partial_calls[0].call_id, "call-1");
        assert!(
            !crate::run::model_retry::should_retry(&err, 0),
            "a tool card already sent to the client must not be retried"
        );
    }
}
