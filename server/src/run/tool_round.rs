//! Executes one logical round of Tool calls and results.
use std::collections::HashSet;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::{
    model::{
        normalize_tool_name, CheckpointId, PreparedRun, ToolCall, ToolResult, ToolRoundAssistant,
        ToolRoundId,
    },
    store::Store,
};

use super::{
    port::ToolStartTimes, CommitBarrier, CommitCause, MessageBatch, MessagesCommitted, RunCommand,
    RunEvent, RunFailure, RunOutcome, RunPort,
};

/// 快速本地只读工具的超时上限（2 分钟）。
const FAST_LOCAL_TOOL_TIMEOUT: Duration = Duration::from_secs(2 * 60);
/// 联网搜索/抓取、生图与 MCP 工具的超时上限（5 分钟）。
const NETWORK_AND_MCP_TOOL_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Shell / Subagent / 需要用户确认的写入类工具与未知工具的兜底上限（30 分钟）。
const LONG_TOOL_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// 按工具类型分档返回执行超时上限：
/// - 快速本地只读工具（2m）：Read / Glob / Grep / Semble / TodoWrite / UpdateCurrentStep
/// - 网络与 MCP 工具（5m）：WebSearch / WebFetch / GenerateImage / CallMcpTool / mcp_* 等
/// - 长时间/交互/兜底工具（30m）：Shell / Bash / Task / AskQuestion / CreatePlan，
///   以及 Write / StrReplace / Edit / Delete / SwitchMode 等需要用户在客户端确认的工具
pub(crate) fn tool_timeout(name: &str) -> Duration {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    let canonical = normalize_tool_name(trimmed);
    let compact: String = canonical
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    match compact.as_str() {
        "read" | "glob" | "grep" | "readlints" | "todowrite" | "updatecurrentstep"
        | "semblesearch" | "semblefindrelated" => FAST_LOCAL_TOOL_TIMEOUT,
        "websearch" | "webfetch" | "generateimage" | "callmcptool" | "fetchmcpresource"
        | "readmcpresource" | "listmcpresources" | "getmcptools" => NETWORK_AND_MCP_TOOL_TIMEOUT,
        _ if lower.starts_with("mcp_") || lower.contains("__") => NETWORK_AND_MCP_TOOL_TIMEOUT,
        _ => LONG_TOOL_TIMEOUT,
    }
}

pub(super) struct ToolRound {
    pub id: ToolRoundId,
    pub assistant: ToolRoundAssistant,
    pub calls: Vec<ToolCall>,
    pub recovered_started_at_ms: Option<u64>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute(
    store: &Store,
    prepared: &PreparedRun,
    client: &mut RunPort,
    cancellation: &CancellationToken,
    checkpoint: CheckpointId,
    round: ToolRound,
    insertions: Vec<MessageBatch>,
    accounted: &mut HashSet<String>,
) -> std::result::Result<CheckpointId, RunOutcome> {
    execute_with_timeouts(
        store,
        prepared,
        client,
        cancellation,
        checkpoint,
        round,
        insertions,
        accounted,
        tool_timeout,
    )
    .await
}

/// 标记本轮所有已到期调用，并返回需要逐条提交的 (调用, 超时)。
///
/// 必须在提交任何一条之前调用：提交会 await，输出任务可能在这期间把同文件队列
/// 里的下一个编辑派发出去；如果那条编辑也已到期却尚未标记，就会被客户端执行一次
/// 本应直接结算的编辑。
fn mark_expired_calls<'a>(
    calls: &'a [ToolCall],
    completed: &HashSet<String>,
    tool_starts: &ToolStartTimes,
    undispatched_start: tokio::time::Instant,
    now: tokio::time::Instant,
    timeout_for: fn(&str) -> Duration,
) -> Vec<(&'a ToolCall, Duration)> {
    let mut expired = Vec::new();
    for call in calls {
        if completed.contains(&call.call_id) {
            continue;
        }
        // 重新按“实际派发时刻”算一遍：等待期间排队的编辑可能刚被放行，
        // 它的窗口应从出队时刻起算，而不是整轮开始时刻。
        let timeout = timeout_for(&call.name);
        let started = tool_starts.get(&call.call_id).unwrap_or(undispatched_start);
        if started + timeout <= now {
            tool_starts.mark_timed_out(&call.call_id);
            expired.push((call, timeout));
        }
    }
    expired
}

#[allow(clippy::too_many_arguments)]
async fn execute_with_timeouts(
    store: &Store,
    prepared: &PreparedRun,
    client: &mut RunPort,
    cancellation: &CancellationToken,
    mut checkpoint: CheckpointId,
    round: ToolRound,
    insertions: Vec<MessageBatch>,
    accounted: &mut HashSet<String>,
    timeout_for: fn(&str) -> Duration,
) -> std::result::Result<CheckpointId, RunOutcome> {
    let ToolRound {
        id: round_id,
        assistant,
        calls,
        recovered_started_at_ms,
    } = round;
    store
        .create_tool_round(
            &round_id,
            &prepared.run_id,
            checkpoint,
            &assistant,
            &calls,
            recovered_started_at_ms,
        )
        .await
        .map_err(failed)?;
    tracing::info!(
        round_id = %round_id,
        checkpoint_id = checkpoint.0,
        calls = calls.len(),
        "tool round started"
    );
    send(
        client,
        RunEvent::MessagesCommitted(MessagesCommitted {
            checkpoint_id: checkpoint,
            tool_round_version: 0,
            cause: CommitCause::ToolRoundStarted(round_id.clone()),
            barrier: CommitBarrier::None,
        }),
    )
    .await?;
    let tool_starts = client.tool_starts.clone();
    // call_id 只在轮内有效；上一轮的派发/超时标记不能带到新一轮。
    tool_starts.clear();
    send(
        client,
        RunEvent::ExecuteToolRound {
            round_id: round_id.clone(),
            calls: calls.clone(),
        },
    )
    .await?;

    let mut remaining = calls.len();
    let mut completed_call_ids = HashSet::new();
    let mut pending_insertions = insertions;
    let mut break_messages = None;
    let round_started = tokio::time::Instant::now();
    // 尚未真正派发的调用（同文件编辑排队）不能按整轮开始时刻起算超时；它们的窗口
    // 从最近一次进度（结果结算或超时结算）起算，避免排在后面的短任务被前面的长任务
    // 连坐。每次有调用完成都把这个基准往后推。
    let mut last_progress = round_started;
    // 工具结果由客户端回传，链路卡住时这里会按各自档位静默等待。每 30 秒留一条
    // "还在等谁"的日志：出问题时能立刻从应用日志看出是哪个工具没有回报，而不是只能
    // 等超时后再猜。
    let mut wait_notice = tokio::time::interval(Duration::from_secs(30));
    wait_notice.tick().await;
    while remaining > 0 {
        let undispatched_start =
            undispatched_window_start(&calls, &completed_call_ids, &tool_starts, last_progress);
        let next_deadline = calls
            .iter()
            .filter(|call| !completed_call_ids.contains(&call.call_id))
            .map(|call| {
                let started = tool_starts.get(&call.call_id).unwrap_or(undispatched_start);
                started + timeout_for(&call.name)
            })
            .min()
            .expect("remaining > 0 implies at least one incomplete call");
        let command = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(RunOutcome::Cancelled),
            _ = tokio::time::sleep_until(next_deadline) => {
                let now = tokio::time::Instant::now().max(next_deadline);
                let mut settled_any = false;
                // 排队未派发的调用窗口从这里起算：不能早于任何一个在跑调用的开始时刻，
                // 否则短档位的排队编辑会跑到在跑的长任务前面到期（超时倒挂）。
                let undispatched_start = undispatched_window_start(
                    &calls,
                    &completed_call_ids,
                    &tool_starts,
                    last_progress,
                );
                // 先在同步段标记完，再进入下面的提交循环。
                let expired = mark_expired_calls(
                    &calls,
                    &completed_call_ids,
                    &tool_starts,
                    undispatched_start,
                    now,
                    timeout_for,
                );
                for (call, timeout) in expired {
                    tracing::warn!(
                        round_id = %round_id,
                        call_id = %call.call_id,
                        tool = %call.name,
                        timeout_secs = timeout.as_secs(),
                        "tool call timed out waiting for result; committing timeout error result"
                    );
                    let result = ToolResult {
                        call_id: call.call_id.clone(),
                        content: format!(
                            "Tool {} timed out after {}s without reporting a result.",
                            call.name,
                            timeout.as_secs()
                        ),
                        is_error: true,
                        image: None,
                    };
                    let committed = store
                        .commit_tool_result(
                            &prepared.conversation_id,
                            &prepared.run_id,
                            &round_id,
                            &result,
                        )
                        .await
                        .map_err(failed)?;
                    checkpoint = committed.checkpoint_id;
                    completed_call_ids.insert(call.call_id.clone());
                    accounted.insert(call.call_id.clone());
                    remaining -= 1;
                    settled_any = true;
                    let (barrier, ready) = if committed.settled {
                        let (barrier, ready) = CommitBarrier::before_continue();
                        (barrier, Some(ready))
                    } else {
                        (CommitBarrier::None, None)
                    };
                    send(
                        client,
                        RunEvent::MessagesCommitted(MessagesCommitted {
                            checkpoint_id: checkpoint,
                            tool_round_version: committed.tool_round_version,
                            cause: CommitCause::ToolResult {
                                call_id: call.call_id.clone(),
                                interrupted: true,
                                settled: committed.settled,
                            },
                            barrier,
                        }),
                    )
                    .await?;
                    if let Some(ready) = ready {
                        super::engine::wait_for_state_ready(ready, cancellation).await?;
                    }
                }
                // 本轮有调用被结算，排队未派发的调用窗口从此刻重新起算。只有真的结算了
                // 才推基准：否则一次空转的唤醒会把排队调用的截止时刻永远往后推，队列再也
                // 不会到期，同文件编辑就死锁了。
                if settled_any {
                    last_progress = now;
                }
                continue;
            }
            _ = wait_notice.tick() => {
                let outstanding = calls
                    .iter()
                    .filter(|call| !completed_call_ids.contains(&call.call_id))
                    .map(|call| call.name.as_str())
                    .collect::<Vec<_>>();
                tracing::warn!(
                    round_id = %round_id,
                    outstanding = ?outstanding,
                    "tool round is still waiting for tool results"
                );
                continue;
            }
            command = client.commands.recv() => command,
        };
        let Some(command) = command else {
            return Err(client_failure());
        };
        match command {
            RunCommand::ToolResult(result) => {
                let call_id = result.call_id.clone();
                if completed_call_ids.contains(&call_id) {
                    continue;
                }
                // 更早轮次已经收过尾的调用（超时补的 interrupted，或前一轮已提交）：
                // 客户端补发/重复上报时不能再提交。store 只认本轮调用，遇到这种 call_id
                // 会报 `unknown tool result call_id`，工具轮失败不经过重试，整轮 run 会被判死；
                // 模型轮里的同类迟到结果本来就是忽略的，这里保持一致。
                //
                // 但 call_id 只在轮内有效：客户端会跨轮复用同一个 id（见 interrupt 用例
                // `a_later_round_may_reuse_an_interrupted_call_id`）。属于本轮 `calls` 的
                // 结果必须接收，否则这一轮永远等不到结果。
                let belongs_to_round = calls.iter().any(|call| call.call_id == call_id);
                if !belongs_to_round && already_accounted(&call_id, accounted) {
                    tracing::debug!(
                        round_id = %round_id,
                        call_id,
                        "ignoring a tool result the run already accounted for"
                    );
                    continue;
                }
                let committed = store
                    .commit_tool_result(
                        &prepared.conversation_id,
                        &prepared.run_id,
                        &round_id,
                        &result,
                    )
                    .await
                    .map_err(failed)?;
                checkpoint = committed.checkpoint_id;
                completed_call_ids.insert(call_id.clone());
                accounted.insert(call_id.clone());
                last_progress = tokio::time::Instant::now();
                tracing::info!(
                    round_id = %round_id,
                    call_id,
                    checkpoint_id = checkpoint.0,
                    tool_round_version = committed.tool_round_version,
                    completion_seq = committed.completion_seq,
                    settled = committed.settled,
                    "tool result committed"
                );
                remaining -= 1;
                let (barrier, ready) = if committed.settled {
                    let (barrier, ready) = CommitBarrier::before_continue();
                    (barrier, Some(ready))
                } else {
                    (CommitBarrier::None, None)
                };
                send(
                    client,
                    RunEvent::MessagesCommitted(MessagesCommitted {
                        checkpoint_id: checkpoint,
                        tool_round_version: committed.tool_round_version,
                        cause: CommitCause::ToolResult {
                            call_id,
                            interrupted: false,
                            settled: committed.settled,
                        },
                        barrier,
                    }),
                )
                .await?;
                if let Some(ready) = ready {
                    super::engine::wait_for_state_ready(ready, cancellation).await?;
                }
            }
            RunCommand::BreakMessages(messages) => {
                break_messages = Some(messages);
                break;
            }
            RunCommand::InsertMessages(insertion) => pending_insertions.push(insertion),
            RunCommand::Cancel => return Err(RunOutcome::Cancelled),
        }
    }

    // 收到新的用户消息打断时，还没回报的调用按用户意图补齐 interrupted 结果，
    // 确保轮次收在"每个调用都有结果"上。
    checkpoint = interrupt_remaining(
        store,
        prepared,
        client,
        cancellation,
        checkpoint,
        &round_id,
        &calls,
        &completed_call_ids,
        accounted,
        "Tool execution was interrupted by a newer user message.",
    )
    .await?;
    checkpoint = super::messages::append_batches(
        store,
        prepared,
        client,
        cancellation,
        checkpoint,
        pending_insertions,
    )
    .await?
    .0;
    if let Some(messages) = break_messages {
        checkpoint = super::messages::append_batches(
            store,
            prepared,
            client,
            cancellation,
            checkpoint,
            vec![messages],
        )
        .await?
        .0;
    }
    Ok(checkpoint)
}

/// 排队未派发的调用的超时窗口起点。
///
/// 尚未派发的调用（同文件编辑排队）不知道自己的窗口何时开始，只能从"最近一次进度"起算；
/// 但它不能早于此刻仍在跑的任何调用的开始时刻——否则档位短的排队编辑会比在跑的长任务
/// 先到期，窄口被前面那个任务连坐。已派发调用自己的起点不受此影响。
fn undispatched_window_start(
    calls: &[ToolCall],
    completed_call_ids: &HashSet<String>,
    tool_starts: &ToolStartTimes,
    last_progress: tokio::time::Instant,
) -> tokio::time::Instant {
    calls
        .iter()
        .filter(|call| !completed_call_ids.contains(&call.call_id))
        .filter_map(|call| tool_starts.get(&call.call_id))
        .max()
        .map_or(last_progress, |latest| latest.max(last_progress))
}

/// 给还没有回报的调用各补一条 interrupted 工具结果。
#[allow(clippy::too_many_arguments)]
async fn interrupt_remaining(
    store: &Store,
    prepared: &PreparedRun,
    client: &mut RunPort,
    cancellation: &CancellationToken,
    mut checkpoint: CheckpointId,
    round_id: &ToolRoundId,
    calls: &[ToolCall],
    completed: &HashSet<String>,
    accounted: &mut HashSet<String>,
    reason: &str,
) -> std::result::Result<CheckpointId, RunOutcome> {
    for call in calls
        .iter()
        .filter(|call| !completed.contains(&call.call_id))
    {
        let result = ToolResult {
            call_id: call.call_id.clone(),
            content: reason.into(),
            is_error: true,
            image: None,
        };
        let committed = store
            .commit_tool_result(
                &prepared.conversation_id,
                &prepared.run_id,
                round_id,
                &result,
            )
            .await
            .map_err(failed)?;
        checkpoint = committed.checkpoint_id;
        accounted.insert(call.call_id.clone());
        let (barrier, ready) = if committed.settled {
            let (barrier, ready) = CommitBarrier::before_continue();
            (barrier, Some(ready))
        } else {
            (CommitBarrier::None, None)
        };
        send(
            client,
            RunEvent::MessagesCommitted(MessagesCommitted {
                checkpoint_id: checkpoint,
                tool_round_version: committed.tool_round_version,
                cause: CommitCause::ToolResult {
                    call_id: call.call_id.clone(),
                    interrupted: true,
                    settled: committed.settled,
                },
                barrier,
            }),
        )
        .await?;
        if let Some(ready) = ready {
            super::engine::wait_for_state_ready(ready, cancellation).await?;
        }
    }
    Ok(checkpoint)
}

async fn send(client: &RunPort, event: RunEvent) -> std::result::Result<(), RunOutcome> {
    client
        .events
        .send(event)
        .await
        .map_err(|_| client_failure())
}

fn failed(error: crate::Error) -> RunOutcome {
    RunOutcome::Failed(error.into())
}

fn client_failure() -> RunOutcome {
    RunOutcome::Failed(RunFailure::Client("client event channel closed".into()))
}

/// 这个结果是否属于**更早轮次**：`accounted` 在轮次之间共享，本轮正常提交的结果也会
/// 进集合（`completed_call_ids` 已先挡住同轮重复），所以这里命中的只可能是迟到结果。
fn already_accounted(call_id: &str, accounted: &HashSet<String>) -> bool {
    accounted.contains(call_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(call_id: &str, name: &str) -> ToolCall {
        ToolCall {
            index: 0,
            call_id: call_id.into(),
            model_call_id: String::new(),
            name: name.into(),
            arguments_text: "{}".into(),
            arguments: serde_json::json!({}),
            argument_error: None,
        }
    }

    /// 回归(C-03)：上一轮（含 30 分钟超时补成的 interrupted）已收尾的 call_id 不能
    /// 再提交给本轮——store 会报未知 call_id 并把整轮判死。
    #[test]
    fn results_already_accounted_by_an_earlier_round_are_ignored() {
        let mut accounted = HashSet::new();
        accounted.insert("call-1".to_owned());
        assert!(already_accounted("call-1", &accounted));
        assert!(!already_accounted("call-2", &accounted));
        assert!(!already_accounted("call-1", &HashSet::new()));
    }

    /// 排队未派发的调用窗口不能早于在跑的调用：否则档位短的排队编辑会跑到在跑的
    /// 长任务前面到期（超时倒挂），而它自己其实一秒都还没跑。
    #[test]
    fn queued_calls_wait_for_the_running_call_instead_of_timing_out_first() {
        let tool_starts = ToolStartTimes::default();
        let round_start = tokio::time::Instant::now();
        tool_starts.mark("edit-1");
        let running_start = tool_starts.get("edit-1").expect("marked above");
        assert!(running_start >= round_start);

        let calls = vec![call("edit-1", "edit_file"), call("edit-2", "edit_file")];
        let completed = HashSet::new();
        // 基准还停在整轮开始时（没有进展），排队编辑的窗口必须跟到在跑的调用后面。
        let start = undispatched_window_start(&calls, &completed, &tool_starts, round_start);
        assert_eq!(start, running_start);

        // 基准推到比在跑调用还晚时，以基准为准。
        let later = running_start + Duration::from_secs(5);
        assert_eq!(
            undispatched_window_start(&calls, &completed, &tool_starts, later),
            later
        );

        // 唯一在跑的调用完成后，没有其他锚点，只剩基准。
        let mut completed = HashSet::new();
        completed.insert("edit-1".to_owned());
        assert_eq!(
            undispatched_window_start(&calls, &completed, &tool_starts, round_start),
            round_start
        );
    }

    #[test]
    fn tool_timeout_classifies_local_network_mcp_and_long_tools() {
        for fast in [
            "Read",
            "Glob",
            "Grep",
            "ReadLints",
            "TodoWrite",
            "UpdateCurrentStep",
            "SembleSearch",
            "SembleFindRelated",
        ] {
            assert_eq!(tool_timeout(fast), FAST_LOCAL_TOOL_TIMEOUT, "{fast}");
        }

        for medium in [
            "WebSearch",
            "web_search",
            "WebFetch",
            "GenerateImage",
            "CallMcpTool",
            "FetchMcpResource",
            "ListMcpResources",
            "GetMcpTools",
            "mcp_playwright_click",
            "server__tool",
        ] {
            assert_eq!(
                tool_timeout(medium),
                NETWORK_AND_MCP_TOOL_TIMEOUT,
                "{medium}"
            );
        }

        for long in [
            "Shell",
            "Bash",
            "Task",
            "AskQuestion",
            "CreatePlan",
            "Write",
            "StrReplace",
            "str_replace",
            "Edit",
            "PatchEdit",
            "PatchEditLines",
            "PatchEditSpan",
            "EditNotebook",
            "Delete",
            "SwitchMode",
            "Other",
        ] {
            assert_eq!(tool_timeout(long), LONG_TOOL_TIMEOUT, "{long}");
        }
    }

    #[tokio::test]
    async fn mixed_timeout_round_times_out_short_call_while_long_call_succeeds() {
        fn mixed_timeouts(name: &str) -> Duration {
            match name {
                "Read" => Duration::from_millis(40),
                _ => Duration::from_secs(5),
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        let conversation_id = crate::model::ConversationId::new("mixed-timeout-conv");
        let root_checkpoint_id = store.ensure_conversation(&conversation_id).await.unwrap();
        let run_id = crate::model::RunId::new("mixed-timeout-run");
        let prepared = PreparedRun {
            run_id: run_id.clone(),
            cursor_request_id: None,
            conversation_id: conversation_id.clone(),
            kind: crate::model::RunKind::Root,
            model: crate::model::ModelSpec::new("test-model"),
            prompt: crate::model::PromptSpec {
                instructions: String::new(),
                tools: Vec::new(),
            },
            initial_messages: Vec::new(),
            action: crate::model::RunAction::Start,
            base_checkpoint_id: root_checkpoint_id,
        };
        let base_checkpoint_id = store.claim_run(&prepared).await.unwrap().head_checkpoint_id;
        let (mut port, mut session, handle) = super::super::channel(run_id, 32);

        let calls = vec![
            ToolCall {
                index: 0,
                call_id: "call-read".into(),
                model_call_id: "m0".into(),
                name: "Read".into(),
                arguments_text: "{}".into(),
                arguments: serde_json::json!({}),
                argument_error: None,
            },
            ToolCall {
                index: 1,
                call_id: "call-shell".into(),
                model_call_id: "m0".into(),
                name: "Shell".into(),
                arguments_text: "{}".into(),
                arguments: serde_json::json!({}),
                argument_error: None,
            },
        ];
        let round = ToolRound {
            id: ToolRoundId::new("round-1"),
            assistant: ToolRoundAssistant {
                model_call_id: "m0".into(),
                text: String::new(),
                thinking: String::new(),
                replay_state: None,
            },
            calls,
            recovered_started_at_ms: None,
        };

        let store_task = store.clone();
        let cancel = CancellationToken::new();
        let driver = tokio::spawn(async move {
            let mut saw_read_timeout = false;
            while let Some(event) = session.events.recv().await {
                if let RunEvent::MessagesCommitted(committed) = event {
                    let is_last = committed.barrier.is_required();
                    match committed.cause {
                        CommitCause::ToolResult {
                            call_id,
                            interrupted,
                            settled,
                        } if call_id == "call-read" => {
                            assert!(interrupted, "超时补结果必须置 interrupted=true");
                            assert!(!settled, "Read 超时时 Shell 还在运行");
                            saw_read_timeout = true;
                            handle
                                .tool_result(ToolResult {
                                    call_id: "call-shell".into(),
                                    content: "shell finished".into(),
                                    is_error: false,
                                    image: None,
                                })
                                .await;
                        }
                        CommitCause::ToolResult {
                            call_id,
                            interrupted,
                            settled,
                        } if call_id == "call-shell" => {
                            assert!(!interrupted);
                            assert!(settled);
                        }
                        _ => {}
                    }
                    committed.barrier.complete(Ok(()));
                    if is_last {
                        break;
                    }
                }
            }
            assert!(saw_read_timeout);
        });

        let mut accounted = HashSet::new();
        let final_checkpoint = execute_with_timeouts(
            &store_task,
            &prepared,
            &mut port,
            &cancel,
            base_checkpoint_id,
            round,
            Vec::new(),
            &mut accounted,
            mixed_timeouts,
        )
        .await
        .unwrap();
        driver.await.unwrap();

        let history = store
            .load_checkpoint_messages(final_checkpoint)
            .await
            .unwrap();
        let results: Vec<_> = history
            .iter()
            .filter_map(|message| match &message.content {
                crate::model::MessageContent::ToolResult(result) => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 2);
        let read_result = results.iter().find(|r| r.call_id == "call-read").unwrap();
        assert!(read_result.is_error);
        assert!(read_result.content.contains("timed out after 0s"));
        let shell_result = results.iter().find(|r| r.call_id == "call-shell").unwrap();
        assert!(!shell_result.is_error);
        assert_eq!(shell_result.content, "shell finished");
    }

    /// 批量标记必须覆盖同一截止时刻的所有到期调用；提交任何一条之前就要完成，
    /// 否则提交 await 期间输出任务可能派发同文件队列里的下一条编辑。
    #[test]
    fn all_expired_calls_are_marked_before_any_commit() {
        fn short_timeouts(name: &str) -> Duration {
            match name {
                "Edit" => Duration::from_millis(10),
                _ => Duration::from_secs(60),
            }
        }

        let calls = vec![
            call("edit-1", "Edit"),
            call("edit-2", "Edit"),
            call("read-1", "Read"),
        ];
        let tool_starts = ToolStartTimes::default();
        let started = tokio::time::Instant::now();
        let expired = mark_expired_calls(
            &calls,
            &HashSet::new(),
            &tool_starts,
            started,
            started + Duration::from_millis(50),
            short_timeouts,
        );

        let expired_ids: Vec<_> = expired
            .iter()
            .map(|(call, _)| call.call_id.as_str())
            .collect();
        assert_eq!(expired_ids, vec!["edit-1", "edit-2"]);
        assert!(tool_starts.is_timed_out("edit-1"));
        assert!(tool_starts.is_timed_out("edit-2"));
        assert!(
            !tool_starts.is_timed_out("read-1"),
            "未到期的调用不能被顺手标记"
        );
    }

    /// 回归(M2)：同一文件的编辑在服务端串行，第二个调用在前一个结算后才真正派发。
    /// 它的超时窗口必须从派发时刻起算，而不是整轮开始时刻；否则自己只跑了 600ms
    /// 也会被整轮截止时间误判超时。
    #[tokio::test]
    async fn a_serialized_second_edit_gets_its_own_timeout_window() {
        fn edit_timeouts(name: &str) -> Duration {
            match name {
                "Edit" => Duration::from_secs(1),
                _ => Duration::from_secs(5),
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        let conversation_id = crate::model::ConversationId::new("serialized-timeout-conv");
        let root_checkpoint_id = store.ensure_conversation(&conversation_id).await.unwrap();
        let run_id = crate::model::RunId::new("serialized-timeout-run");
        let prepared = PreparedRun {
            run_id: run_id.clone(),
            cursor_request_id: None,
            conversation_id,
            kind: crate::model::RunKind::Root,
            model: crate::model::ModelSpec::new("test-model"),
            prompt: crate::model::PromptSpec {
                instructions: String::new(),
                tools: Vec::new(),
            },
            initial_messages: Vec::new(),
            action: crate::model::RunAction::Start,
            base_checkpoint_id: root_checkpoint_id,
        };
        let base_checkpoint_id = store.claim_run(&prepared).await.unwrap().head_checkpoint_id;
        let (mut port, mut session, handle) = super::super::channel(run_id, 32);

        let calls = ["edit-1", "edit-2"]
            .into_iter()
            .enumerate()
            .map(|(index, call_id)| ToolCall {
                index,
                call_id: call_id.into(),
                model_call_id: "m0".into(),
                name: "Edit".into(),
                arguments_text: "{}".into(),
                arguments: serde_json::json!({}),
                argument_error: None,
            })
            .collect();
        let round = ToolRound {
            id: ToolRoundId::new("round-1"),
            assistant: ToolRoundAssistant {
                model_call_id: "m0".into(),
                text: String::new(),
                thinking: String::new(),
                replay_state: None,
            },
            calls,
            recovered_started_at_ms: None,
        };

        let store_task = store.clone();
        let cancel = CancellationToken::new();
        let driver = tokio::spawn(async move {
            let mut dispatched_first = false;
            let mut completed_first = false;
            while let Some(event) = session.events.recv().await {
                match event {
                    RunEvent::ExecuteToolRound { .. } => {
                        assert!(!dispatched_first);
                        dispatched_first = true;
                        // 第一个编辑先执行 600ms。
                        let handle = handle.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(600)).await;
                            handle
                                .tool_result(ToolResult {
                                    call_id: "edit-1".into(),
                                    content: "first edit finished".into(),
                                    is_error: false,
                                    image: None,
                                })
                                .await;
                        });
                    }
                    RunEvent::MessagesCommitted(committed) => {
                        let is_last = committed.barrier.is_required();
                        if let CommitCause::ToolResult {
                            call_id,
                            interrupted,
                            settled,
                        } = &committed.cause
                        {
                            if call_id == "edit-1" {
                                assert!(!interrupted);
                                assert!(!settled, "第二个编辑还在排队");
                                completed_first = true;
                                // 故意不手工调用 tool_started("edit-2")：这里验证的是
                                // “排队期间未派发”的兜底——第二个编辑的窗口从最近一次进度
                                // （第一个编辑结算）起算，而不是整轮开始时刻。
                                let handle = handle.clone();
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_millis(600)).await;
                                    handle
                                        .tool_result(ToolResult {
                                            call_id: "edit-2".into(),
                                            content: "second edit finished".into(),
                                            is_error: false,
                                            image: None,
                                        })
                                        .await;
                                });
                            } else if call_id == "edit-2" {
                                assert!(
                                    !interrupted,
                                    "第二个编辑自己只用了 600ms，不能被整轮截止时间误杀"
                                );
                                assert!(settled);
                            }
                        }
                        committed.barrier.complete(Ok(()));
                        if is_last {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            assert!(dispatched_first);
            assert!(completed_first);
        });

        let mut accounted = HashSet::new();
        let final_checkpoint = execute_with_timeouts(
            &store_task,
            &prepared,
            &mut port,
            &cancel,
            base_checkpoint_id,
            round,
            Vec::new(),
            &mut accounted,
            edit_timeouts,
        )
        .await
        .unwrap();
        driver.await.unwrap();

        let history = store
            .load_checkpoint_messages(final_checkpoint)
            .await
            .unwrap();
        let results: Vec<_> = history
            .iter()
            .filter_map(|message| match &message.content {
                crate::model::MessageContent::ToolResult(result) => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|result| !result.is_error));
    }
}
