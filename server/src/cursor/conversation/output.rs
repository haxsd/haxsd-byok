//! Projects Run events to live Cursor output and checkpoint steps.
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine};
use prost::Message;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::{
    cursor::{
        checkpoint::StepBuffer,
        checkpoint::{
            worker::{CheckpointJob, CheckpointKind, CheckpointWorker, FinalCheckpoints},
            CheckpointBuilder,
        },
        compile::{
            compile_injection, compile_user_message_action, CursorRunContext, RuntimeAction,
        },
        prompting::PromptCompiler,
        protocol::events,
        protocol::proto::agent::v1 as pb,
        services::blob_sync::BlobSynchronizer,
        tools::{
            codec, compat,
            runtime::CursorToolRuntime,
            stream::ToolCallStream,
            tool_call_result::{ToolCompletion, ToolResultReceiver},
            turn_steps::{self, TurnSteps},
            ToolBatchState, ToolDispatcher,
        },
    },
    model::{ConversationId, ToolCall, ToolRoundId, Usage},
    run::{
        CommandResult, CommitCause, RunEvent, RunFailure, RunHandle, RunOutcome, RunPhase,
        RunSession,
    },
    store::Store,
    Error, Result,
};

use super::{CompiledMessages, ConversationRegistry, MessageDelivery, RunFinish, TransportFinish};
use crate::cursor::transport::TransportHandle;

pub struct ConversationOutput {
    handle: TransportHandle,
    store: Store,
    context: CursorRunContext,
    core: RunSession,
    run: RunHandle,
    tools: ToolDispatcher,
    results: ToolResultReceiver,
    checkpoint: CheckpointBuilder,
    tool_runtime: CursorToolRuntime,
    runtime_actions: mpsc::UnboundedReceiver<RuntimeAction>,
    compiler: PromptCompiler,
    blob_sync: BlobSynchronizer,
    injection_ids: HashSet<String>,
    pending_injections: HashMap<String, PendingInjection>,
    /// 带真实结果的 CancelAction 正在等这些调用提交：全部提交后再取消这一轮，避免
    /// 取消抢在结果落库之前。
    pending_cancel: Option<HashSet<String>>,
    deliveries: mpsc::UnboundedSender<InjectionDelivery>,
    superseded: CancellationToken,
    /// 当前 turn 已提交的 step 数,工具轮用它算 `UpdateCurrentStep` 的 `message_index`。
    ///
    /// 未知时装载一次历史数出来(`06/P3-5`:原来每个工具轮都整份装载,长会话里每轮一次)。
    turn_steps: TurnSteps,
    /// 客户端流空闲保活间隔（覆盖长思考、重试等待、长工具等静默阶段）。
    idle_heartbeat: Duration,
}

/// 一条待投递的注入/插话消息。
struct InjectionDelivery {
    conversation_id: ConversationId,
    compiled: CompiledMessages,
}

/// 注入投递的串行队列：**入队顺序 = 投递顺序**。
///
/// 投递不能就地 `await`：`RunHandle::submit_messages` 要等核心把这批消息提交完，而核心
/// 的提交又要等 output 主循环完成 checkpoint 屏障——在循环里等会死锁。所以投递留在主
/// 循环之外，但必须由**同一个消费任务**逐条发：过去每条注入各 `tokio::spawn` 一个任务，
/// 多线程 runtime 上谁先 `commands.send` 由调度决定，两条注入的落库顺序就可能与用户输入
/// 顺序相反（顺序还会被写进 checkpoint 长期保留）。
fn spawn_injection_deliveries(
    registry: ConversationRegistry,
) -> mpsc::UnboundedSender<InjectionDelivery> {
    let (sender, mut receiver) = mpsc::unbounded_channel::<InjectionDelivery>();
    tokio::spawn(async move {
        while let Some(delivery) = receiver.recv().await {
            let _ = registry
                .deliver(&delivery.conversation_id, delivery.compiled)
                .await;
        }
    });
    sender
}

struct PendingInjection {
    user_message: Option<pb::UserMessage>,
    delivery_batch_id: String,
}

struct InjectionState<'a> {
    active_round: Option<&'a ToolRoundId>,
    active_tool_calls: &'a HashSet<String>,
    completions: &'a HashMap<String, ToolCompletion>,
    interrupted_rounds: &'a mut HashSet<ToolRoundId>,
    interrupted_tool_calls: &'a mut HashSet<String>,
}

pub(crate) struct ConversationOutputDependencies {
    pub superseded: CancellationToken,
    pub tools: ToolDispatcher,
    pub results: ToolResultReceiver,
    pub checkpoint: CheckpointBuilder,
    pub tool_runtime: CursorToolRuntime,
    pub runtime_actions: mpsc::UnboundedReceiver<RuntimeAction>,
    pub compiler: PromptCompiler,
    pub blob_sync: BlobSynchronizer,
    pub idle_heartbeat: Duration,
}

impl ConversationOutput {
    pub(crate) fn new(
        handle: TransportHandle,
        store: Store,
        context: CursorRunContext,
        core: RunSession,
        run: RunHandle,
        registry: ConversationRegistry,
        runtime: ConversationOutputDependencies,
    ) -> Self {
        let deliveries = spawn_injection_deliveries(registry.clone());
        Self {
            handle,
            store,
            context,
            core,
            run,
            tools: runtime.tools,
            results: runtime.results,
            checkpoint: runtime.checkpoint,
            tool_runtime: runtime.tool_runtime,
            runtime_actions: runtime.runtime_actions,
            compiler: runtime.compiler,
            blob_sync: runtime.blob_sync,
            injection_ids: HashSet::new(),
            pending_injections: HashMap::new(),
            pending_cancel: None,
            deliveries,
            superseded: runtime.superseded,
            turn_steps: TurnSteps::Unknown,
            idle_heartbeat: runtime.idle_heartbeat,
        }
    }

    pub async fn run(mut self) -> Result<RunFinish> {
        let result = self.run_inner().await;
        if let Err(error) = &result {
            if !self.superseded.is_cancelled() {
                self.abort_execs().await;
                let (category, summary) = match error {
                    Error::Provider(_)
                    | Error::Http(_)
                    | Error::UpstreamRejected { .. }
                    | Error::Network(_)
                    | Error::Timeout(_)
                    | Error::Conversation { .. } => ("provider", error.diagnostic_message()),
                    Error::Store(_) | Error::Database(_) | Error::Migration(_) => {
                        ("store", error.diagnostic_message())
                    }
                    _ => (
                        "protocol",
                        match error {
                            Error::Protocol(message) => message.clone(),
                            _ => error.diagnostic_message(),
                        },
                    ),
                };
                let _ = self
                    .store
                    .finish_run(
                        self.run.run_id(),
                        crate::store::RunStatus::Failed,
                        None,
                        Some((category, summary.as_str())),
                    )
                    .await;
                self.run.cancel();
            }
        }
        result
    }

    /// 当前 turn 已提交的 step 数(工具轮算 `message_index` 的基础值)。
    ///
    /// 历史形状变过(新 turn / 压缩 / 插话,见 `TurnSteps::invalidate`)时装载一次历史数出来
    /// 并记住,其余时候工具轮只往前累加 —— 原来每个工具轮都整份装载(`06/P3-5`)。
    /// 拿不准就重新数,绝不猜:装载也只是每 turn 一次。
    async fn current_turn_steps(&mut self) -> Result<usize> {
        if let Some(steps) = self.turn_steps.known() {
            return Ok(steps);
        }
        let messages = self
            .store
            .load_current_messages(&ConversationId::new(&self.context.exec.conversation_id))
            .await?;
        let steps = turn_steps::turn_step_count(&messages);
        self.turn_steps.remember(steps);
        Ok(steps)
    }

    async fn run_inner(&mut self) -> Result<RunFinish> {
        if self.context.compacting {
            self.handle.emit(&events::summary_started())?;
        }
        let mut worker = CheckpointWorker::spawn(
            self.store.clone(),
            self.core.history.clone(),
            self.checkpoint.clone(),
            self.handle.clone(),
            self.context.mode,
        );
        let mut checkpoint_worker_open = true;
        let mut calls = BTreeMap::<usize, ToolCall>::new();
        let mut streams = BTreeMap::<usize, ToolCallStream>::new();
        let mut completions = HashMap::<String, ToolCompletion>::new();
        let mut completed = HashSet::<String>::new();
        let mut completed_round = None::<ToolRoundId>;
        let mut response_text = String::new();
        let mut response_thinking = String::new();
        let mut active_round = None::<ToolRoundId>;
        let mut active_tool_calls = HashSet::<String>::new();
        let mut interrupted_rounds = HashSet::<ToolRoundId>::new();
        let mut interrupted_tool_calls = HashSet::<String>::new();
        let mut final_checkpoint = None::<FinalCheckpoints>;
        let mut compaction_checkpoint = None::<pb::ConversationStateStructure>;
        let mut turn_usage = None::<Usage>;
        let mut context_tokens = None::<u64>;
        let mut ready = VecDeque::new();
        let mut presentation = StepBuffer::default();
        let mut idle_heartbeat =
            tokio::time::interval(self.idle_heartbeat.max(Duration::from_millis(1)));
        idle_heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        idle_heartbeat.tick().await;

        loop {
            if self.superseded.is_cancelled() {
                worker.abort();
                self.abort_execs().await;
                return Ok(RunFinish::Transport(TransportFinish::Cancelled));
            }
            let input = if let Ok(action) = self.runtime_actions.try_recv() {
                Input::RuntimeAction(Some(Box::new(action)))
            } else if let Some(completion) = ready.pop_front() {
                Input::Completion(completion)
            } else {
                tokio::select! {
                    biased;
                    _ = self.superseded.cancelled() => {
                        worker.abort();
                        self.abort_execs().await;
                        return Ok(RunFinish::Transport(TransportFinish::Cancelled));
                    }
                    action = self.runtime_actions.recv() => Input::RuntimeAction(action.map(Box::new)),
                    event = self.core.events.recv() => Input::Event(event),
                    completion = self.results.recv() => Input::CompletionResult(completion),
                    failure = worker.failures.recv(), if checkpoint_worker_open => Input::CheckpointFailure(failure),
                    _ = idle_heartbeat.tick() => Input::IdleHeartbeat,
                }
            };
            if !matches!(input, Input::IdleHeartbeat) {
                idle_heartbeat.reset();
            }
            match input {
                Input::IdleHeartbeat => {
                    self.handle.emit(&events::heartbeat())?;
                }
                Input::CheckpointFailure(Some(error)) => return Err(error),
                Input::CheckpointFailure(None) => {
                    checkpoint_worker_open = false;
                }
                Input::Completion(completion) => {
                    if let Some(completion) = self
                        .forward_completion(completion, &mut completions, &interrupted_tool_calls)
                        .await?
                    {
                        ready.push_back(completion);
                    }
                }
                Input::CompletionResult(Some(result)) => {
                    if let Some(completion) = self
                        .forward_completion(result?, &mut completions, &interrupted_tool_calls)
                        .await?
                    {
                        ready.push_back(completion);
                    }
                }
                Input::CompletionResult(None) => {
                    return Err(Error::Protocol("tool result channel closed".into()));
                }
                Input::RuntimeAction(Some(action)) => match *action {
                    RuntimeAction::Inject(action) => {
                        self.forward_injection(
                            action,
                            active_round.as_ref(),
                            &active_tool_calls,
                            &completions,
                            &mut interrupted_rounds,
                            &mut interrupted_tool_calls,
                        )
                        .await?;
                    }
                    RuntimeAction::UserMessage(action) => {
                        self.forward_user_message(
                            action,
                            active_round.as_ref(),
                            &active_tool_calls,
                            &mut completions,
                            &mut interrupted_rounds,
                            &mut interrupted_tool_calls,
                        )
                        .await?;
                    }
                    RuntimeAction::Cancel(action) => {
                        self.forward_cancel(
                            action,
                            active_round.as_ref(),
                            &active_tool_calls,
                            &mut completions,
                            &mut interrupted_tool_calls,
                        )
                        .await?;
                    }
                },
                Input::RuntimeAction(None) => {
                    return Err(Error::Protocol("runtime action channel closed".into()));
                }
                Input::Event(None) => {
                    worker.abort();
                    return Err(Error::Protocol("core event channel closed".into()));
                }
                Input::Event(Some(event)) => match event {
                    RunEvent::AutoCompactionStarted => {
                        self.handle.emit(&events::summary_started())?;
                    }
                    RunEvent::AutoCompactionCompleted => {
                        self.handle.emit(&events::summary_completed())?;
                    }
                    RunEvent::CycleInterrupted => {
                        response_text.clear();
                        response_thinking.clear();
                        calls.clear();
                        streams.clear();
                        presentation.discard_model_output();
                    }
                    RunEvent::Heartbeat => {
                        self.handle.emit(&events::heartbeat())?;
                    }
                    RunEvent::ModelAttemptFailed { attempt, message } => {
                        tracing::warn!(
                            run_id = %self.run.run_id(),
                            attempt,
                            %message,
                            "retrying model call from current checkpoint"
                        );
                        presentation.finish_model_attempt();
                        for call in calls.values_mut() {
                            if call.arguments.is_null() {
                                call.arguments = serde_json::from_str(&call.arguments_text)
                                    .unwrap_or_else(|_| serde_json::json!({}));
                            }
                            let completion = compat::failure_with_message(
                                call,
                                format!("Model attempt failed before tool completion: {message}"),
                            );
                            self.handle
                                .emit(&codec::tool_completed(call, &completion))?;
                            presentation.tool_completed(&completion);
                        }
                        response_text.clear();
                        response_thinking.clear();
                        calls.clear();
                        streams.clear();
                    }
                    RunEvent::TextStart => {}
                    RunEvent::TextEnd => {
                        if !self.context.compacting {
                            presentation.finish_text();
                        }
                    }
                    RunEvent::TextDelta(delta) => {
                        response_text.push_str(&delta);
                        if self.context.compacting {
                            self.handle.emit(&events::summary_delta(delta))?;
                        } else {
                            presentation.text_delta(&delta);
                            self.emit_model_event(
                                crate::provider::ModelEvent::TextDelta(delta),
                                "",
                            )?;
                        }
                    }
                    RunEvent::ThinkingStart => {}
                    RunEvent::ThinkingDelta(delta) => {
                        response_thinking.push_str(&delta);
                        if !self.context.compacting {
                            presentation.thinking_delta(&delta);
                            self.emit_model_event(
                                crate::provider::ModelEvent::ThinkingDelta(delta),
                                "",
                            )?;
                        }
                    }
                    RunEvent::ThinkingEnd { duration } => {
                        if !self.context.compacting {
                            presentation.finish_thinking(duration);
                            self.handle.emit(&events::thinking_completed(duration))?;
                        }
                    }
                    RunEvent::ToolCallStart {
                        index,
                        call_id,
                        name,
                        model_call_id,
                    } => {
                        let call = ToolCall {
                            index,
                            call_id: call_id.clone(),
                            model_call_id: model_call_id.clone(),
                            name: name.clone(),
                            arguments_text: String::new(),
                            arguments: serde_json::Value::Null,
                            argument_error: None,
                        };
                        self.emit_model_event(
                            crate::provider::ModelEvent::ToolCallStart {
                                index,
                                call_id,
                                name: name.clone(),
                            },
                            &model_call_id,
                        )?;
                        streams.insert(
                            index,
                            ToolCallStream::new(&name, self.context.dynamic_tools.get(&name)),
                        );
                        calls.insert(index, call);
                    }
                    RunEvent::ToolCallArgumentsDelta { index, delta } => {
                        let call = calls.get_mut(&index).ok_or_else(|| {
                            Error::Protocol(format!("unknown streaming tool index: {index}"))
                        })?;
                        call.arguments_text.push_str(&delta);
                        let stream = streams.get_mut(&index).ok_or_else(|| {
                            Error::Protocol(format!("missing Cursor tool stream: {index}"))
                        })?;
                        match stream.arguments_delta(call, &delta) {
                            Ok(messages) => {
                                for message in messages {
                                    self.handle.emit(&message)?;
                                }
                            }
                            Err(Error::Protocol(message)) => {
                                tracing::warn!(
                                    call_id = %call.call_id,
                                    %message,
                                    "ignoring invalid streaming tool arguments until completion"
                                );
                            }
                            Err(Error::Json(error)) => {
                                tracing::warn!(
                                    call_id = %call.call_id,
                                    %error,
                                    "ignoring invalid streaming tool arguments until completion"
                                );
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    RunEvent::ToolCallEnd { index } => {
                        let call = calls.get_mut(&index).ok_or_else(|| {
                            Error::Protocol(format!("unknown completed tool index: {index}"))
                        })?;
                        // A tool call with no arguments streams no argument text.
                        // Treat empty text as an empty object, matching the model
                        // cycle, instead of failing the run on `from_str("")`.
                        call.arguments = if call.arguments_text.trim().is_empty() {
                            serde_json::json!({})
                        } else {
                            serde_json::from_str(&call.arguments_text)
                                .unwrap_or_else(|_| serde_json::json!({}))
                        };
                    }
                    RunEvent::UsageSnapshot(usage) => {
                        if !self.context.compacting {
                            if let Some(output_tokens) = usage.output_tokens {
                                self.handle.emit(&events::token_delta(output_tokens))?;
                            }
                            context_tokens = usage.context_input_tokens;
                        }
                    }
                    RunEvent::Usage(usage) => {
                        if !self.context.compacting {
                            if let Some(output_tokens) = usage.output_tokens {
                                self.handle.emit(&events::token_delta(output_tokens))?;
                            }
                        }
                        if !self.context.compacting {
                            context_tokens = usage.context_input_tokens;
                        }
                        match &mut turn_usage {
                            Some(total) => *total += usage,
                            None => turn_usage = Some(usage),
                        }
                    }
                    RunEvent::ExecuteToolRound {
                        round_id,
                        calls: round_calls,
                    } => {
                        // 本轮的起点 = 当前 turn 已提交的 step 数。这一轮的 assistant 消息会在
                        // 工具结果提交时进入历史(一个调用一条),所以派出之后基础值就往前推进一步,
                        // 下一轮直接用它 —— 不必再装载整段历史(`06/P3-5`)。
                        //
                        // 贡献取自库里这一轮(一条 `tool_rounds` 记录,不是历史):恢复出来的轮没有
                        // 本地 delta,只有库里有它的 text/thinking,用本地变量会少算。
                        let turn_steps = self.current_turn_steps().await?;
                        match self.store.tool_round(&round_id).await? {
                            Some(round) => self.turn_steps.advance(
                                &round.assistant.thinking,
                                &round.assistant.text,
                                round.calls.len(),
                            ),
                            // 查不到这一轮(理论上不会发生):不猜,下一次工具轮重新按历史数。
                            None => self.turn_steps.invalidate(),
                        }
                        // `completed` exists so that replaying ExecuteToolRound for a round
                        // does not dispatch a call this round already committed. Tool call ids
                        // are only unique *within* a round -- the schema says as much with
                        // `UNIQUE (round_id, call_id)` -- so an id retained from an earlier
                        // round would make start_batch skip a fresh call, and tool_round wait
                        // forever for a result nothing will ever produce.
                        if completed_round.as_ref() != Some(&round_id) {
                            completed.clear();
                            completed_round = Some(round_id.clone());
                            // 同样的理由适用于"被打断的调用":call_id 只在轮内唯一,上一轮
                            // 被插话打断后留下的 id 会让这一轮同名调用的结果被丢弃,而
                            // tool_round 会一直等它(那条等待没有超时)。迟到的结果由
                            // runtime 按 exec id 丢弃(tools/mod.rs、codec/response.rs)。
                            interrupted_tool_calls.clear();
                        }
                        active_round = Some(round_id.clone());
                        active_tool_calls = round_calls
                            .iter()
                            .map(|call| call.call_id.clone())
                            .collect();
                        // Runtime actions are deliberately prioritized over core events. An
                        // injection can therefore be observed before the already-queued
                        // ToolRoundStarted event reaches this session. In that case the
                        // accepted injection is still pending delivery and this round must be
                        // detached without starting any root tools.
                        if interrupted_rounds.contains(&round_id)
                            || !self.pending_injections.is_empty()
                        {
                            interrupted_rounds.insert(round_id.clone());
                            interrupted_tool_calls.extend(active_tool_calls.iter().cloned());
                            continue;
                        }
                        for dispatched in self
                            .tools
                            .start_batch(
                                &round_calls,
                                ToolBatchState {
                                    completed: &completed,
                                    response_text: &response_text,
                                    response_thinking: &response_thinking,
                                },
                                turn_steps,
                                &self.context.dynamic_tools,
                                &self.context.exec,
                            )
                            .await?
                        {
                            self.run.tool_started(&dispatched.call_id);
                            for message in dispatched.messages {
                                self.handle.emit(&message)?;
                            }
                            if let Some(completion) = dispatched.completion {
                                ready.push_back(completion);
                            }
                        }
                        response_text.clear();
                        response_thinking.clear();
                        calls.clear();
                        streams.clear();
                    }
                    RunEvent::MessagesCommitted(state) => {
                        // 历史形状变了:新 turn 的初始消息、压缩(历史被摘要重写)、以及插话
                        // (插话消息是 user 消息,会把 `turn_step_count` 的起点推到它之后)。
                        // 这三种情况把 step 计数打回未知,下一次工具轮按新历史重新数。
                        if matches!(
                            &state.cause,
                            CommitCause::InitialMessages
                                | CommitCause::Compaction { .. }
                                | CommitCause::ToolPrune
                                | CommitCause::RuntimeEvent { .. }
                        ) {
                            self.turn_steps.invalidate();
                        }
                        if matches!(&state.cause, CommitCause::RuntimeEvent { .. }) {
                            response_text.clear();
                            response_thinking.clear();
                            calls.clear();
                            streams.clear();
                        }
                        if let CommitCause::RuntimeEvent { event_id } = &state.cause {
                            // Injections key `pending_injections` by their raw
                            // injection id and commit under `inject-context:{id}`,
                            // while runtime user messages key it by (and commit
                            // under) the full `user-message:{id}` event id. Strip
                            // the injection prefix when present and otherwise use
                            // the event id verbatim so both are cleared and emit
                            // their delivered/appended events.
                            let injection_id = event_id
                                .strip_prefix("inject-context:")
                                .unwrap_or(event_id.as_str());
                            if let Some(pending) = self.pending_injections.remove(injection_id) {
                                let delivered_at_ms = crate::cursor::tools::runtime::now_ms()
                                    .min(i64::MAX as u64)
                                    as i64;
                                self.handle.emit(&events::context_injection_delivered(
                                    injection_id.to_owned(),
                                    pending.delivery_batch_id.clone(),
                                    delivered_at_ms,
                                ))?;
                                if let Some(user_message) = pending.user_message {
                                    self.handle
                                        .emit(&events::user_message_appended(user_message))?;
                                }
                            }
                        }
                        if let CommitCause::ToolRoundStarted(round_id) = &state.cause {
                            active_round = Some(round_id.clone());
                        }
                        let mut tool_round_settled = false;
                        if let CommitCause::ToolResult {
                            call_id,
                            interrupted,
                            settled,
                        } = &state.cause
                        {
                            let snapshot = self
                                .store
                                .tool_round(active_round.as_ref().ok_or_else(|| {
                                    Error::Protocol("tool commit has no active round".into())
                                })?)
                                .await?
                                .ok_or_else(|| {
                                    Error::Store("active tool round disappeared".into())
                                })?;
                            let call = snapshot
                                .calls
                                .iter()
                                .find(|call| call.call_id == *call_id)
                                .ok_or_else(|| {
                                    Error::Protocol(format!(
                                        "committed call is absent from tool round: {call_id}"
                                    ))
                                })?;
                            if !interrupted {
                                let completion = completions.remove(call_id).ok_or_else(|| {
                                    Error::Protocol(format!(
                                        "core committed a tool result without typed Cursor state: {call_id}"
                                    ))
                                })?;
                                self.handle
                                    .emit(&codec::tool_completed(call, &completion))?;
                                presentation.tool_completed(&completion);
                            } else if !interrupted_tool_calls.contains(call_id)
                                && self.pending_cancel.is_none()
                            {
                                // 工具超时触发的 interrupted 结果（非用户插话或取消）：
                                // 向客户端补发终态工具完成帧，并标记 call_id 以便后续迟到结果被安全忽略。
                                interrupted_tool_calls.insert(call_id.clone());
                                let completion = completions.remove(call_id).unwrap_or_else(|| {
                                    compat::failure_with_message(
                                        call,
                                        format!("Tool {} timed out waiting for result", call.name),
                                    )
                                });
                                self.handle
                                    .emit(&codec::tool_completed(call, &completion))?;
                                presentation.tool_completed(&completion);
                                // 超时的编辑在 EditSchedule 里仍占着同文件队列的 active 位；
                                // 客户端不会为它再回一个结果，等到迟到的结果才释放会让同一
                                // run 里后续对同一文件的编辑永远发不出去。这里按“服务端
                                // 已收尾”处理：立即出队并派发下一个排队编辑。
                                if let Some(dispatched) = self
                                    .tools
                                    .continue_after(call_id, |next| self.run.tool_timed_out(next))
                                    .await?
                                {
                                    self.run.tool_started(&dispatched.call_id);
                                    for message in dispatched.messages {
                                        self.handle.emit(&message)?;
                                    }
                                    if let Some(completion) = dispatched.completion {
                                        ready.push_back(completion);
                                    }
                                }
                            }
                            completed.insert(call_id.clone());
                            if let Some(waiting) = self.pending_cancel.as_mut() {
                                waiting.remove(call_id.as_str());
                                if waiting.is_empty() {
                                    self.pending_cancel = None;
                                    // 结果已经落库，现在取消这一轮：客户端看到的仍是
                                    // canceled 收尾，但历史保留了真实结果。
                                    self.run.cancel();
                                }
                            }
                            // 收尾与否只认这一次提交自己报告的结果。轮状态是实时读的，
                            // 并行的工具结果可能已经全部落库，把这条非收尾提交误判成收尾。
                            tool_round_settled = *settled;
                        }
                        let final_turn = state.cause == CommitCause::FinalTurn;
                        if let CommitCause::Compaction {
                            summary,
                            summary_message_id,
                        } = &state.cause
                        {
                            if !state.barrier.is_required() {
                                return Err(Error::Protocol(
                                    "compaction state has no completion barrier".into(),
                                ));
                            }
                            let (sender, receiver) = oneshot::channel();
                            worker
                                .jobs
                                .send(CheckpointJob {
                                    kind: CheckpointKind::Compaction {
                                        checkpoint_id: state.checkpoint_id,
                                        summary: summary.clone(),
                                        summary_message_id: summary_message_id.clone(),
                                        result: sender,
                                    },
                                    presentation: presentation.take(),
                                    context_tokens: None,
                                    ready: None,
                                })
                                .await
                                .map_err(|_| Error::Protocol("checkpoint worker closed".into()))?;
                            match receiver
                                .await
                                .map_err(|_| Error::Protocol("checkpoint worker stopped".into()))?
                            {
                                Ok(checkpoint) => {
                                    context_tokens = checkpoint_context_tokens(&checkpoint);
                                    compaction_checkpoint = Some(checkpoint);
                                    state.barrier.complete(Ok(()));
                                }
                                Err(error) => {
                                    state.barrier.complete(Err(error.to_string()));
                                    return Err(error);
                                }
                            }
                            continue;
                        }
                        if matches!(&state.cause, CommitCause::ToolPrune) {
                            if !state.barrier.is_required() {
                                return Err(Error::Protocol(
                                    "tool-prune state has no completion barrier".into(),
                                ));
                            }
                            let (ready, published) = oneshot::channel();
                            worker
                                .jobs
                                .send(CheckpointJob {
                                    kind: CheckpointKind::ToolPrune(state.checkpoint_id),
                                    presentation: presentation.take(),
                                    context_tokens: None,
                                    ready: Some(ready),
                                })
                                .await
                                .map_err(|_| Error::Protocol("checkpoint worker closed".into()))?;
                            let result = published
                                .await
                                .map_err(|_| Error::Protocol("checkpoint worker stopped".into()))?
                                .map_err(Error::Protocol);
                            match result {
                                Ok(()) => state.barrier.complete(Ok(())),
                                Err(error) => {
                                    state.barrier.complete(Err(error.to_string()));
                                    return Err(error);
                                }
                            }
                            continue;
                        }
                        if final_turn {
                            if !state.barrier.is_required() {
                                return Err(Error::Protocol(
                                    "final state has no completion barrier".into(),
                                ));
                            }
                            let (sender, receiver) = oneshot::channel();
                            worker
                                .jobs
                                .send(CheckpointJob {
                                    kind: CheckpointKind::Final {
                                        checkpoint_id: state.checkpoint_id,
                                        result: sender,
                                    },
                                    presentation: presentation.take(),
                                    context_tokens,
                                    ready: None,
                                })
                                .await
                                .map_err(|_| Error::Protocol("checkpoint worker closed".into()))?;
                            match receiver
                                .await
                                .map_err(|_| Error::Protocol("checkpoint worker stopped".into()))?
                            {
                                Ok(checkpoints) => {
                                    final_checkpoint = Some(checkpoints);
                                    state.barrier.complete(Ok(()));
                                }
                                Err(error) => {
                                    state.barrier.complete(Err(error.to_string()));
                                    return Err(error);
                                }
                            }
                        } else if let CommitCause::ToolRoundStarted(round_id) = &state.cause {
                            worker
                                .jobs
                                .send(CheckpointJob {
                                    kind: CheckpointKind::ToolStarted {
                                        round_id: round_id.clone(),
                                        stable_checkpoint_id: state.checkpoint_id,
                                    },
                                    presentation: presentation.take(),
                                    context_tokens,
                                    ready: None,
                                })
                                .await
                                .map_err(|_| Error::Protocol("checkpoint worker closed".into()))?;
                        } else if tool_round_settled {
                            if !state.barrier.is_required() {
                                return Err(Error::Protocol(
                                    "settled tool round has no completion barrier".into(),
                                ));
                            }
                            let (ready, published) = oneshot::channel();
                            worker
                                .jobs
                                .send(CheckpointJob {
                                    kind: CheckpointKind::ToolSettled(state.checkpoint_id),
                                    presentation: presentation.take(),
                                    context_tokens,
                                    ready: Some(ready),
                                })
                                .await
                                .map_err(|_| Error::Protocol("checkpoint worker closed".into()))?;
                            let result = published
                                .await
                                .map_err(|_| Error::Protocol("checkpoint worker stopped".into()))?
                                .map_err(Error::Protocol);
                            match result {
                                Ok(()) => state.barrier.complete(Ok(())),
                                Err(error) => {
                                    state.barrier.complete(Err(error.to_string()));
                                    return Err(error);
                                }
                            }
                            if let Some(round_id) = active_round.take() {
                                interrupted_rounds.remove(&round_id);
                            }
                            active_tool_calls.clear();
                            self.tool_runtime.clear_completed().await;
                        } else if !matches!(&state.cause, CommitCause::ToolResult { .. })
                            && active_round.is_some()
                        {
                            let round_id = active_round.clone().ok_or_else(|| {
                                Error::Protocol("active tool round disappeared".into())
                            })?;
                            worker
                                .jobs
                                .send(CheckpointJob {
                                    kind: CheckpointKind::ToolStarted {
                                        round_id,
                                        stable_checkpoint_id: state.checkpoint_id,
                                    },
                                    presentation: presentation.take(),
                                    context_tokens,
                                    ready: None,
                                })
                                .await
                                .map_err(|_| Error::Protocol("checkpoint worker closed".into()))?;
                        } else if !matches!(&state.cause, CommitCause::ToolResult { .. }) {
                            let requires_ready = state.barrier.is_required();
                            let (ready, published) = oneshot::channel();
                            worker
                                .jobs
                                .send(CheckpointJob {
                                    kind: CheckpointKind::Settled(state.checkpoint_id),
                                    presentation: presentation.take(),
                                    context_tokens,
                                    ready: requires_ready.then_some(ready),
                                })
                                .await
                                .map_err(|_| Error::Protocol("checkpoint worker closed".into()))?;
                            if requires_ready {
                                let result = published
                                    .await
                                    .map_err(|_| {
                                        Error::Protocol("checkpoint worker stopped".into())
                                    })?
                                    .map_err(Error::Protocol);
                                match result {
                                    Ok(()) => state.barrier.complete(Ok(())),
                                    Err(error) => {
                                        state.barrier.complete(Err(error.to_string()));
                                        return Err(error);
                                    }
                                }
                            }
                        }
                    }
                    RunEvent::Ended(outcome) => {
                        if self.superseded.is_cancelled() {
                            worker.abort();
                            self.abort_execs().await;
                            return Ok(RunFinish::Transport(TransportFinish::Cancelled));
                        }
                        return match outcome {
                            RunOutcome::Completed => {
                                if self.context.compacting {
                                    let checkpoint =
                                        compaction_checkpoint.take().ok_or_else(|| {
                                            Error::Protocol(
                                                "Completed compaction without checkpoint".into(),
                                            )
                                        })?;
                                    self.handle.emit(&events::summary_completed())?;
                                    self.handle.emit(&events::turn_ended(turn_usage))?;
                                    for _ in 0..3 {
                                        self.checkpoint.publish(&self.handle, &checkpoint).await?;
                                    }
                                    return Ok(RunFinish::TurnCompleted);
                                }
                                // 没有终态提交的 Completed 只有一种来源：这一轮没有新消息
                                // （重复投递的后台完成通知，引擎只推了一次 settled 提交就
                                // 收尾）。那时收尾状态已经推过——它就是客户端此刻手上的
                                // 状态——缺的只是终态帧。过去这里报 "Completed without
                                // final state"，于是库里记 completed、客户端收到错误
                                // EndStream：同一轮在两个地方说法相反。
                                let Some(checkpoints) = final_checkpoint.take() else {
                                    self.handle.emit(&events::turn_ended(turn_usage))?;
                                    return Ok(RunFinish::TurnCompleted);
                                };
                                self.handle.emit(&events::turn_ended(turn_usage))?;
                                self.checkpoint
                                    .publish(&self.handle, &checkpoints.staged)
                                    .await?;
                                self.checkpoint
                                    .publish(&self.handle, &checkpoints.settled)
                                    .await?;
                                self.handle.emit(&pb::AgentServerMessage {
                                    ttft_breakdown: None,
                                    message: Some(pb::agent_server_message::Message::ConversationCheckpointUpdate(checkpoints.settled)),
                                })?;
                                Ok(RunFinish::TurnCompleted)
                            }
                            RunOutcome::Cancelled => {
                                worker.abort();
                                self.abort_execs().await;
                                Ok(RunFinish::Transport(TransportFinish::Cancelled))
                            }
                            RunOutcome::Failed(failure) => {
                                worker.abort();
                                self.abort_execs().await;
                                if let Some(checkpoints) = final_checkpoint.take() {
                                    let _ = self
                                        .checkpoint
                                        .publish(&self.handle, &checkpoints.settled)
                                        .await;
                                }
                                Ok(RunFinish::Transport(TransportFinish::Failed(cursor_error(
                                    failure,
                                    &self.context.request_id,
                                ))))
                            }
                        };
                    }
                },
            }
        }
    }

    async fn abort_execs(&self) {
        for id in self.tool_runtime.drain_running().await {
            let _ = self.handle.emit(&codec::abort(id));
        }
    }

    async fn forward_completion(
        &self,
        mut completion: ToolCompletion,
        completions: &mut HashMap<String, ToolCompletion>,
        interrupted_tool_calls: &HashSet<String>,
    ) -> Result<Option<ToolCompletion>> {
        if interrupted_tool_calls.contains(&completion.result().call_id) {
            return Ok(None);
        }
        if let Some(image) = completion.take_read_image() {
            let blob_id = self.store.put_blob(&image.data, &[]).await?;
            completion.persist_read_image(&blob_id, &image)?;
        }
        if let Some((agent_id, call_id)) =
            crate::cursor::tools::runtime::task_identity_from_tool_call(completion.tool_call())
        {
            let agent_id = agent_id.to_owned();
            let call_id = call_id.to_owned();
            self.tool_runtime
                .remember_subagent(&agent_id, &call_id)
                .await;
        }
        let result = completion.result();
        if result.call_id.is_empty() {
            return Err(Error::Protocol("tool result call_id is empty".into()));
        }
        if completions.contains_key(&result.call_id) {
            return Err(Error::Protocol(format!(
                "duplicate tool result call_id: {}",
                result.call_id
            )));
        }
        if !accept_tool_completion(
            self.run.tool_result(result.clone()).await,
            &self.context.request_id,
            self.run.run_id().as_str(),
            &result.call_id,
        )? {
            return Ok(None);
        }
        completions.insert(result.call_id.clone(), completion.clone());
        let Some(dispatched) = self
            .tools
            .continue_after(&result.call_id, |next| self.run.tool_timed_out(next))
            .await?
        else {
            return Ok(None);
        };
        self.run.tool_started(&dispatched.call_id);
        for message in dispatched.messages {
            self.handle.emit(&message)?;
        }
        Ok(dispatched.completion)
    }

    async fn forward_user_message(
        &mut self,
        action: pb::UserMessageAction,
        active_round: Option<&ToolRoundId>,
        active_tool_calls: &HashSet<String>,
        completions: &mut HashMap<String, ToolCompletion>,
        interrupted_rounds: &mut HashSet<ToolRoundId>,
        interrupted_tool_calls: &mut HashSet<String>,
    ) -> Result<()> {
        let user_message = action.user_message.clone().ok_or_else(|| {
            Error::Protocol("Cursor user message action has no UserMessage".into())
        })?;
        // 客户端在被中断的调用上给出的真实结果先提交；随后通用打断只处理剩下的调用，
        // 不会再用 "interrupted" 顶掉真实输出。
        self.forward_resolutions(
            action.interrupted_pending_tool_call_resolutions.as_ref(),
            active_round,
            active_tool_calls,
            completions,
            interrupted_tool_calls,
        )
        .await?;
        let injection_id = format!("user-message:{}", user_message.message_id);
        let message = compile_user_message_action(
            &action,
            self.context.mode,
            &self.context.request_context,
            &self.compiler,
            &self.blob_sync,
        )
        .await?;
        self.queue_injection(
            injection_id,
            Some(user_message),
            message,
            InjectionState {
                active_round,
                active_tool_calls,
                completions,
                interrupted_rounds,
                interrupted_tool_calls,
            },
        )
        .await
    }

    /// 把客户端随插话/取消动作带来的真实终态结果交给核心提交。
    ///
    /// 只在当前工具轮里、且调用尚未有结果时生效：这样通用打断只需处理剩下的调用，
    /// 不会重复生成一条 generic interrupted 把真实输出顶掉。返回已送进命令通道的
    /// call id（取消路径要等它们提交完再真正取消）。
    async fn forward_resolutions(
        &mut self,
        resolutions: Option<&pb::InterruptedPendingToolCallResolutions>,
        active_round: Option<&ToolRoundId>,
        active_tool_calls: &HashSet<String>,
        completions: &mut HashMap<String, ToolCompletion>,
        interrupted_tool_calls: &mut HashSet<String>,
    ) -> Result<HashSet<String>> {
        let mut committed = HashSet::new();
        let Some(resolutions) = resolutions else {
            return Ok(committed);
        };
        if active_round.is_none() {
            return Ok(committed);
        }
        for resolution in &resolutions.resolutions {
            let call_id = resolution.tool_call_id.as_str();
            if !active_tool_calls.contains(call_id) || completions.contains_key(call_id) {
                continue;
            }
            let Some(message) = crate::cursor::tools::runtime::resolution_exec_message(resolution)
            else {
                continue;
            };
            let Some(exec_id) = self.tool_runtime.exec_id_for_call(call_id).await else {
                continue;
            };
            let Some(pending_call) = self.tool_runtime.exec_call(exec_id).await else {
                continue;
            };
            let matches = match (&message, pending_call.name.as_str()) {
                (pb::exec_client_message::Message::ShellResult(_), name) => {
                    name.eq_ignore_ascii_case("Shell") || name.eq_ignore_ascii_case("Bash")
                }
                (pb::exec_client_message::Message::SubagentResult(_), name) => {
                    name.eq_ignore_ascii_case("Task")
                }
                _ => false,
            };
            if !matches {
                continue;
            }
            if self.run.phase() != RunPhase::Running {
                continue;
            }
            let Some(pending) = self.tool_runtime.take_exec(exec_id).await else {
                continue;
            };
            match crate::cursor::tools::tool_call_result::from_exec(
                pending,
                &message,
                self.tool_runtime.context_window_tokens(),
            ) {
                Ok(completion) => {
                    if self
                        .forward_completion(completion, completions, interrupted_tool_calls)
                        .await?
                        .is_some()
                    {
                        tracing::debug!(
                            call_id,
                            "interrupted tool resolution produced a follow-up completion"
                        );
                    }
                    committed.insert(call_id.to_owned());
                }
                Err(error) => {
                    tracing::warn!(
                        call_id,
                        %error,
                        "interrupted tool resolution was invalid; closing the call with a failure"
                    );
                    let completion = compat::failure_with_message(
                        &pending_call,
                        format!("Invalid interrupted tool result: {error}"),
                    );
                    if self
                        .forward_completion(completion, completions, interrupted_tool_calls)
                        .await?
                        .is_some()
                    {
                        tracing::debug!(
                            call_id,
                            "invalid interrupted tool resolution produced a follow-up completion"
                        );
                    }
                    committed.insert(call_id.to_owned());
                }
            }
        }
        Ok(committed)
    }

    /// `CancelAction`：先提交客户端给出的真实结果，等它们落库后再取消这一轮。
    async fn forward_cancel(
        &mut self,
        action: pb::CancelAction,
        active_round: Option<&ToolRoundId>,
        active_tool_calls: &HashSet<String>,
        completions: &mut HashMap<String, ToolCompletion>,
        interrupted_tool_calls: &mut HashSet<String>,
    ) -> Result<()> {
        let waiting = self
            .forward_resolutions(
                action.interrupted_pending_tool_call_resolutions.as_ref(),
                active_round,
                active_tool_calls,
                completions,
                interrupted_tool_calls,
            )
            .await?;
        if waiting.is_empty() {
            self.pending_cancel = None;
            self.run.cancel();
        } else {
            self.pending_cancel = Some(waiting);
        }
        Ok(())
    }

    async fn forward_injection(
        &mut self,
        action: pb::InjectContextAction,
        active_round: Option<&ToolRoundId>,
        active_tool_calls: &HashSet<String>,
        completions: &HashMap<String, ToolCompletion>,
        interrupted_rounds: &mut HashSet<ToolRoundId>,
        interrupted_tool_calls: &mut HashSet<String>,
    ) -> Result<()> {
        if action.injection_id.is_empty() {
            return Err(Error::Protocol(
                "InjectContextAction has no injection_id".into(),
            ));
        }
        if self.injection_ids.contains(&action.injection_id) {
            return Ok(());
        }
        if action.expected_run_id != self.context.request_id {
            let reason = format!(
                "InjectContextAction expected run {}, active run is {}",
                action.expected_run_id, self.context.request_id
            );
            self.handle.emit(&events::context_injection_rejected(
                action.injection_id.clone(),
                reason,
            ))?;
            self.injection_ids.insert(action.injection_id);
            return Ok(());
        }
        let user_message = match action.payload.as_ref() {
            Some(pb::inject_context_action::Payload::UserContext(context)) => {
                context.user_message.clone()
            }
            _ => None,
        };
        let message = compile_injection(
            &action,
            self.context.mode,
            &self.context.request_context,
            &self.compiler,
            &self.blob_sync,
        )
        .await?;
        self.queue_injection(
            action.injection_id,
            user_message,
            message,
            InjectionState {
                active_round,
                active_tool_calls,
                completions,
                interrupted_rounds,
                interrupted_tool_calls,
            },
        )
        .await
    }

    async fn queue_injection(
        &mut self,
        injection_id: String,
        user_message: Option<pb::UserMessage>,
        message: crate::model::CanonicalMessage,
        state: InjectionState<'_>,
    ) -> Result<()> {
        // 同一个注入/用户消息可能被重投（BidiAppend 换 seqno 重试）：首次投递还在
        // checkpoint 屏障后排队时，第二次不能再编译一份带新时间戳的正文进去。
        if self.injection_ids.contains(&injection_id) {
            tracing::debug!(injection_id, "ignoring a redelivered runtime message");
            return Ok(());
        }
        // 客户端重发同一条消息（BidiAppend 重试换了 seqno、或跨 run 再投递）时，
        // 它已经在历史里了。运行时消息的正文带当前时间戳，重新编译会得到不同内容，
        // `append_messages_once` 会把整轮判成 "message id reused with different content"。
        // 以已落库的消息身份为准，直接当作已投递。
        let conversation = ConversationId::new(&self.context.exec.conversation_id);
        if self
            .store
            .message(&conversation, &message.message_id)
            .await?
            .is_some()
        {
            tracing::debug!(
                injection_id,
                message_id = %message.message_id,
                "runtime message was already committed; ignoring the redelivery"
            );
            self.injection_ids.insert(injection_id);
            return Ok(());
        }
        let delivery_batch_id = injection_id.clone();
        self.injection_ids.insert(injection_id.clone());
        self.pending_injections.insert(
            injection_id.clone(),
            PendingInjection {
                user_message,
                delivery_batch_id,
            },
        );
        self.handle
            .emit(&events::context_injection_queued(injection_id.clone()))?;
        state.interrupted_tool_calls.extend(
            state
                .active_tool_calls
                .iter()
                .filter(|call_id| !state.completions.contains_key(*call_id))
                .cloned(),
        );
        if let Some(round_id) = state.active_round {
            state.interrupted_rounds.insert(round_id.clone());
        }
        self.interrupt_execs().await;
        let event_id = message
            .runtime_event_id
            .clone()
            .ok_or_else(|| Error::Protocol("runtime message has no event identity".into()))?;
        // 只入队：投递由 `spawn_injection_deliveries` 那一个消费任务按入队顺序发出，
        // 在这里等它会把 output 主循环和核心的提交互锁住（见该函数的注释）。
        let _ = self.deliveries.send(InjectionDelivery {
            conversation_id: ConversationId::new(&self.context.exec.conversation_id),
            compiled: CompiledMessages {
                event_id,
                target_run_id: None,
                messages: vec![message],
                delivery: MessageDelivery::BreakMessages,
            },
        });
        Ok(())
    }

    async fn interrupt_execs(&self) {
        for id in self.tools.interrupt_for_message().await {
            let _ = self.handle.emit(&codec::abort(id));
        }
    }

    fn emit_model_event(
        &self,
        event: crate::provider::ModelEvent,
        model_call_id: &str,
    ) -> Result<()> {
        if let Some(message) =
            events::response_event(&event, model_call_id, &self.context.dynamic_tools)?
        {
            self.handle.emit(&message)?;
        }
        Ok(())
    }
}

enum Input {
    IdleHeartbeat,
    Event(Option<RunEvent>),
    Completion(ToolCompletion),
    CompletionResult(Option<Result<ToolCompletion>>),
    RuntimeAction(Option<Box<RuntimeAction>>),
    CheckpointFailure(Option<Error>),
}

fn cursor_error(failure: RunFailure, reference: &str) -> Error {
    match failure {
        RunFailure::Protocol(message) => Error::Protocol(message),
        // Provider 失败在 run 层仍按要求保留了分类与真实状态；到这里才成文，
        // 客户端拿到的是稳定码 + 安全摘要 + 请求编号。
        RunFailure::Provider(failure) => failure.into_error(reference),
        RunFailure::Truncated(message) => Error::Provider(message).conversation(reference),
        RunFailure::Store(message) => Error::Store(message),
        RunFailure::Client(message) => Error::Protocol(message),
    }
}

/// 回给客户端的短摘要：稳定码 + 安全摘要 + 定位编号。
///
/// 上游正文永远留在本地：`tracing`、失败现场诊断，以及 run 落库的 failure summary
/// （桌面端"查看详情"读的就是它）。
fn client_error_summary(error: &Error, reference: &str) -> String {
    error.public_message_with_reference(reference)
}

fn accept_tool_completion(
    delivery: CommandResult,
    request_id: &str,
    run_id: &str,
    call_id: &str,
) -> Result<bool> {
    match delivery {
        CommandResult::Applied | CommandResult::Duplicate => Ok(true),
        CommandResult::RunClosing | CommandResult::RunEnded | CommandResult::Suppressed => {
            tracing::warn!(
                request_id,
                run_id,
                call_id,
                ?delivery,
                "ignoring ToolCompletion delivered after Run stopped accepting results"
            );
            Ok(false)
        }
        CommandResult::StaleTarget => Err(Error::RunNotFound(request_id.into())),
    }
}

pub(crate) fn finish_success(handle: &TransportHandle) {
    handle.emit_frame(crate::cursor::protocol::connect::encode_end_stream());
    handle.close_output();
}

/// 只有上游明确可重试的状态才让 Cursor 自动重试。
///
/// 401/403/404/400 这类请求错误重试只会重复失败，甚至放大计费；429 和 5xx 才是
/// 暂时性失败。没有状态码的流错误保持可重试，避免把网络抖动误判成永久错误。
fn provider_error_is_retryable(error: &Error) -> bool {
    match error.upstream_status() {
        Some(408 | 425 | 429) => true,
        Some(status) if status >= 500 => true,
        Some(_) => false,
        None => true,
    }
}

pub(crate) fn finish_failed(handle: &TransportHandle, error: &Error) -> Result<()> {
    use crate::cursor::protocol::connect::{
        encode_end_stream, encode_error_end_stream, ConnectCode, ConnectErrorDetail,
        ConnectStreamError,
    };
    use crate::cursor::protocol::proto::aiserver::v1 as ai;

    let plain = |code, message| ConnectStreamError {
        code,
        message,
        details: Vec::new(),
    };
    let stream_error = match error {
        Error::Cancelled => plain(ConnectCode::Canceled, "run was cancelled".into()),
        // 取消经过统一成文后仍然是取消，不冒充内部失败。
        Error::Conversation {
            code: crate::error::code::CANCELLED,
            ..
        } => plain(
            ConnectCode::Canceled,
            client_error_summary(error, handle.request_id()),
        ),
        Error::Provider(_)
        | Error::Http(_)
        | Error::UpstreamRejected { .. }
        | Error::Network(_)
        | Error::Timeout(_)
        | Error::Conversation { .. } => {
            // 弹窗里只放稳定码、安全摘要与定位编号：正文是上游可控文本，而 Cursor 会把这个
            // 字段按 markdown 渲染——字段名本身就是约束（"只给我手写的可信 markdown"），
            // 过去却对最不可信的一类文本置了 true，等于授权上游在错误提示里塞命令链接。
            let summary = client_error_summary(error, handle.request_id());
            tracing::error!(
                code = error.code(),
                status = ?error.upstream_status(),
                detail = %error.diagnostic_message(),
                "provider request failed; the client receives the stable code and summary only"
            );
            let detail = ai::ErrorDetails {
                error: ai::error_details::Error::ProviderError as i32,
                details: Some(ai::CustomErrorDetails {
                    title: "Provider Error".into(),
                    detail: summary.clone(),
                    allow_command_links_potentially_unsafe_please_only_use_for_handwritten_trusted_markdown: Some(false),
                    is_retryable: Some(provider_error_is_retryable(error)),
                    show_request_id: Some(true),
                    should_show_immediate_error: Some(false),
                }),
                is_expected: Some(true),
            };
            ConnectStreamError {
                code: ConnectCode::Unavailable,
                message: summary,
                details: vec![ConnectErrorDetail {
                    type_name: "aiserver.v1.ErrorDetails".into(),
                    value: STANDARD_NO_PAD.encode(detail.encode_to_vec()),
                }],
            }
        }
        Error::Protocol(message) => plain(ConnectCode::InvalidArgument, message.clone()),
        Error::Decode(_) | Error::Json(_) => plain(ConnectCode::InvalidArgument, error.to_string()),
        Error::RunNotFound(_) => plain(ConnectCode::NotFound, error.to_string()),
        _ => plain(ConnectCode::Internal, error.to_string()),
    };
    handle
        .emit_frame(encode_error_end_stream(&stream_error).unwrap_or_else(|_| encode_end_stream()));
    handle.close_output();
    Ok(())
}

pub(crate) fn finish_cancelled(handle: &TransportHandle) -> Result<()> {
    use crate::cursor::protocol::connect::{
        encode_end_stream, encode_error_end_stream, ConnectCode, ConnectStreamError,
    };
    let error = ConnectStreamError {
        code: ConnectCode::Canceled,
        message: "run was cancelled".into(),
        details: Vec::new(),
    };
    handle.emit_frame(encode_error_end_stream(&error).unwrap_or_else(|_| encode_end_stream()));
    handle.close_output();
    Ok(())
}

fn checkpoint_context_tokens(checkpoint: &pb::ConversationStateStructure) -> Option<u64> {
    checkpoint
        .token_details
        .as_ref()
        .map(|details| u64::from(details.used_tokens))
}

#[cfg(test)]
mod tests {
    use super::{
        accept_tool_completion, checkpoint_context_tokens, client_error_summary,
        provider_error_is_retryable,
    };
    use crate::{cursor::protocol::proto::agent::v1 as pb, run::CommandResult, Error};

    /// 客户端可见的错误文本只能是服务端自己拼的那一段；上游正文（可能带 markdown 与
    /// 命令链接）不进弹窗。
    #[test]
    fn provider_errors_reach_the_client_as_a_stable_code_and_summary() {
        let upstream = Error::Provider(
            "Anthropic 400 Bad Request: {\"error\":{\"message\":\"[run this](command:rm -rf /)\"}}"
                .into(),
        );
        let summary = client_error_summary(&upstream, "cursor-run:7");
        assert!(
            summary.starts_with("BYOK-STREAM: Anthropic 400 Bad Request"),
            "{summary}"
        );
        assert!(summary.contains("ref cursor-run:7"), "{summary}");
        assert!(!summary.contains("command:"), "{summary}");
        assert!(!summary.contains("run this"), "{summary}");
        let fallback = client_error_summary(
            &Error::Provider("nothing local to keep".into()),
            "cursor-run:8",
        );
        assert!(
            fallback.contains("the provider rejected the request"),
            "{fallback}"
        );
        assert!(!fallback.contains("nothing local to keep"), "{fallback}");
    }

    /// 注入投递必须按入队顺序发出。
    ///
    /// 观察点用"没有活跃 run 的会话"：`deliver` 把消息按到达顺序推进 `pending`，
    /// `take_pending` 按顺序取回。每条注入各 spawn 一个任务的写法在多项时顺序由调度
    /// 决定，队列写法是同一个消费任务逐条发。
    #[tokio::test]
    async fn injections_are_delivered_in_the_order_they_were_accepted() {
        use crate::{
            cursor::prompting::{PromptAssets, PromptCompiler},
            model::{CanonicalMessage, ConversationId, Origin, Role},
            provider::{Provider, ProviderStream},
            search::WebCache,
            store::Store,
        };
        use std::{path::Path, sync::Arc, time::Duration};
        use tokio_util::sync::CancellationToken;

        struct NoProvider;

        impl Provider for NoProvider {
            fn stream(
                &self,
                _invocation: crate::model::ModelInvocation,
                _cancellation: CancellationToken,
            ) -> ProviderStream {
                Box::pin(tokio_stream::empty())
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        let assets = PromptAssets::load(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("prompt/cursor")
                .as_path(),
        )
        .unwrap();
        let registry = super::ConversationRegistry::new(
            store,
            Arc::new(NoProvider),
            PromptCompiler::new(assets),
            WebCache::at(directory.path().join("web")).unwrap(),
            None,
        );
        let deliveries = super::spawn_injection_deliveries(registry.clone());
        let conversation_id = ConversationId::new("ordered-conversation");
        for index in 0..4 {
            deliveries
                .send(super::InjectionDelivery {
                    conversation_id: conversation_id.clone(),
                    compiled: super::CompiledMessages {
                        event_id: format!("inject-context:{index}"),
                        target_run_id: None,
                        messages: vec![CanonicalMessage::text(
                            format!("message-{index}"),
                            Role::User,
                            Origin::Runtime,
                            "hello",
                        )],
                        delivery: super::MessageDelivery::BreakMessages,
                    },
                })
                .unwrap();
        }

        let mut delivered = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while delivered.len() < 4 {
            delivered.extend(
                registry
                    .take_pending(&conversation_id)
                    .await
                    .into_iter()
                    .map(|pending| pending.event_id),
            );
            assert!(
                tokio::time::Instant::now() < deadline,
                "注入没有在期限内投递完：{delivered:?}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        assert_eq!(
            delivered,
            [
                "inject-context:0",
                "inject-context:1",
                "inject-context:2",
                "inject-context:3"
            ]
        );
    }

    #[test]
    fn compacted_checkpoint_replaces_the_in_memory_context_usage() {
        let compacted = pb::ConversationStateStructure {
            token_details: Some(pb::ConversationTokenDetails {
                used_tokens: 20_000,
                ..Default::default()
            }),
            ..Default::default()
        };

        assert_eq!(checkpoint_context_tokens(&compacted), Some(20_000));
        assert_eq!(
            checkpoint_context_tokens(&pb::ConversationStateStructure::default()),
            None
        );
    }

    #[test]
    fn closing_and_ended_runs_ignore_known_tool_completions() {
        for delivery in [CommandResult::RunClosing, CommandResult::RunEnded] {
            assert!(!accept_tool_completion(delivery, "request", "run", "call").unwrap());
        }
    }

    #[test]
    fn stale_target_remains_an_error() {
        assert!(matches!(
            accept_tool_completion(CommandResult::StaleTarget, "request", "run", "call"),
            Err(Error::RunNotFound(request_id)) if request_id == "request"
        ));
    }

    #[test]
    fn only_transient_upstream_errors_are_retryable() {
        for (status, expected) in [
            (400, false),
            (401, false),
            (404, false),
            (408, true),
            (429, true),
            (500, true),
        ] {
            let error = Error::UpstreamRejected {
                label: "test".into(),
                status,
                body: String::new(),
                retry_after_secs: None,
            };
            assert_eq!(
                provider_error_is_retryable(&error),
                expected,
                "HTTP {status}"
            );
        }
        assert!(provider_error_is_retryable(&Error::Network(
            "offline".into()
        )));
    }

    /// 超时释放/守卫用进程内链路：ConversationOutput 主循环、ToolDispatcher/EditSchedule、
    /// RunHandle/ToolStartTimes、store 与两段式 Cursor Edit 编解码都是生产实现；只有
    /// RunEngine 那一侧（`core`）由本模块脚本化地发 RunEvent——Edit 的整轮超时固定
    /// 30 分钟，暂停时钟又会和 SQLite 连接池的等待互相干扰，而引擎侧的超时窗口计算已由
    /// `run::tool_round` 的用例覆盖。这里要钉住的是 output.rs 自身在"调用已被工具轮按
    /// 超时结算"时不把排队编辑派发给客户端、以及真正释放时从派发时刻起算新窗口。
    ///
    /// 与 transport actor/RunEngine 之间的最后一跳（Cursor 帧 → actor → 引擎）不在本
    /// 模块内：脚本化的只有 `RunEvent` 的发出方，`tool_started` 的写入、EditSchedule 的
    /// 串行队列、Exec 读写请求的编解码与 store 落库仍是生产代码走的同一条路。
    mod timeout_release_guard {
        use std::{collections::BTreeMap, sync::Arc, time::Duration};

        use prost::Message;
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;

        use crate::{
            cursor::{
                checkpoint::CheckpointBuilder,
                compile::CursorRunContext,
                conversation::{
                    ConversationOutput, ConversationOutputDependencies, ConversationRegistry,
                    RunFinish,
                },
                prompting::{PromptAssets, PromptCompiler},
                protocol::{connect, proto::agent::v1 as pb},
                services::{blob_sync::BlobSynchronizer, observability::CursorTraceService},
                tools::{
                    codec::{self, ClientExecEvent},
                    runtime::{CursorToolRuntime, ExecContext},
                    tool_call_result::{tool_result_channel, ToolCompletion, ToolResultSender},
                    ToolDispatcher,
                },
                transport::{OutputHub, TransportHandle},
            },
            model::{
                ConversationId, MessageContent, ModelInvocation, ModelSpec, PreparedRun,
                PromptSpec, RunAction, RunId, RunKind, ToolCall, ToolResult, ToolRoundAssistant,
                ToolRoundId,
            },
            provider::{Provider, ProviderStream},
            run::{
                channel, CommitBarrier, CommitCause, MessagesCommitted, RunCommand, RunEvent,
                RunOutcome, RunPort,
            },
            search::WebCache,
            store::Store,
        };

        const REQUEST_ID: &str = "serialized-edit-output";
        const EDIT_PATH: &str = "/tmp/serialized-edit.txt";

        /// `ConversationRegistry` 只用来启动注入投递任务；这些用例不经过注入和模型。
        struct IdleProvider;

        impl Provider for IdleProvider {
            fn stream(
                &self,
                _invocation: ModelInvocation,
                _cancellation: CancellationToken,
            ) -> ProviderStream {
                Box::pin(futures_util::stream::empty())
            }
        }

        fn str_replace_call(index: usize, call_id: &str) -> ToolCall {
            ToolCall {
                index,
                call_id: call_id.into(),
                model_call_id: "model:0".into(),
                name: "StrReplace".into(),
                arguments_text: "{}".into(),
                arguments: serde_json::json!({
                    "path": EDIT_PATH,
                    "old_string": "alpha",
                    "new_string": "beta",
                }),
                argument_error: None,
            }
        }

        fn timeout_result(call_id: &str) -> ToolResult {
            ToolResult {
                call_id: call_id.into(),
                content: "Tool StrReplace timed out after 1800s without reporting a result.".into(),
                is_error: true,
                image: None,
            }
        }

        fn timed_out_error(tool_call: &pb::ToolCall) -> String {
            match tool_call.tool.as_ref() {
                Some(pb::tool_call::Tool::McpToolCall(tool)) => match tool
                    .result
                    .as_ref()
                    .and_then(|result| result.result.as_ref())
                {
                    Some(pb::mcp_tool_result::Result::Error(error)) => error.error.clone(),
                    _ => String::new(),
                },
                Some(pb::tool_call::Tool::EditToolCall(tool)) => match tool
                    .result
                    .as_ref()
                    .and_then(|result| result.result.as_ref())
                {
                    Some(pb::edit_result::Result::Error(error)) => error.error.clone(),
                    _ => String::new(),
                },
                _ => String::new(),
            }
        }

        struct Harness {
            _directory: tempfile::TempDir,
            store: Store,
            handle: TransportHandle,
            frames: mpsc::Receiver<bytes::Bytes>,
            port: RunPort,
            results: ToolResultSender,
            runtime: CursorToolRuntime,
            round_id: ToolRoundId,
            run_id: RunId,
            conversation_id: ConversationId,
            calls: Vec<ToolCall>,
            run_task: Option<tokio::task::JoinHandle<crate::Result<RunFinish>>>,
            // 保持这些通道打开：output 主循环把关闭当成协议错误。
            _runtime_actions: mpsc::UnboundedSender<crate::cursor::compile::RuntimeAction>,
            _transport_commands: mpsc::Receiver<crate::cursor::TransportCommand>,
        }

        impl Harness {
            async fn new() -> Self {
                let directory = tempfile::tempdir().unwrap();
                let store = Store::connect(&format!(
                    "sqlite://{}",
                    directory.path().join("test.db").display()
                ))
                .await
                .unwrap();
                let web_cache = WebCache::at(directory.path().join("web")).unwrap();
                let compiler = PromptCompiler::new(PromptAssets::embedded().unwrap());
                let registry = ConversationRegistry::new(
                    store.clone(),
                    Arc::new(IdleProvider),
                    compiler.clone(),
                    web_cache.clone(),
                    None,
                );

                let (transport_commands, transport_command_receiver) = mpsc::channel(8);
                let trace = CursorTraceService::new(store.clone()).recorder(REQUEST_ID);
                let handle = TransportHandle::new(
                    REQUEST_ID.into(),
                    transport_commands,
                    Arc::new(OutputHub::default()),
                    trace,
                );
                let frames = handle.subscribe();
                let blob_sync =
                    BlobSynchronizer::new(REQUEST_ID.into(), store.clone(), handle.clone());
                let checkpoint =
                    CheckpointBuilder::new(store.clone(), blob_sync.clone(), None, None);
                let runtime = CursorToolRuntime::default();
                let (results, result_receiver) = tool_result_channel();
                let tools = ToolDispatcher::with_results(
                    runtime.clone(),
                    results.clone(),
                    store.clone(),
                    web_cache,
                );
                let (runtime_actions, runtime_actions_receiver) = mpsc::unbounded_channel();

                let conversation_id = ConversationId::new("serialized-edit-output-conversation");
                let root_checkpoint = store.ensure_conversation(&conversation_id).await.unwrap();
                let run_id = RunId::new("serialized-edit-output-run");
                let prepared = PreparedRun {
                    run_id: run_id.clone(),
                    cursor_request_id: Some(REQUEST_ID.into()),
                    conversation_id: conversation_id.clone(),
                    kind: RunKind::Root,
                    model: ModelSpec::new("test-model"),
                    prompt: PromptSpec {
                        instructions: String::new(),
                        tools: Vec::new(),
                    },
                    initial_messages: Vec::new(),
                    action: RunAction::Start,
                    base_checkpoint_id: root_checkpoint,
                };
                let base_checkpoint = store.claim_run(&prepared).await.unwrap().head_checkpoint_id;
                let calls = vec![str_replace_call(0, "edit-1"), str_replace_call(1, "edit-2")];
                let round_id = ToolRoundId::new("serialized-edit-round");
                let assistant = ToolRoundAssistant {
                    model_call_id: "model:0".into(),
                    text: String::new(),
                    thinking: String::new(),
                    replay_state: None,
                };
                store
                    .create_tool_round(
                        &round_id,
                        &run_id,
                        base_checkpoint,
                        &assistant,
                        &calls,
                        None,
                    )
                    .await
                    .unwrap();

                let (port, session, run_handle) = channel(run_id.clone(), 32);
                let context = CursorRunContext {
                    request_id: REQUEST_ID.into(),
                    mode: pb::AgentMode::Agent as i32,
                    turn_user: None,
                    request_context: pb::RequestContext::default(),
                    exec: ExecContext {
                        conversation_id: conversation_id.as_str().to_owned(),
                        root_conversation_id: conversation_id.as_str().to_owned(),
                        default_subagent_model: "test-model".into(),
                        ..Default::default()
                    },
                    dynamic_tools: BTreeMap::new(),
                    checkpoint_prompt: PromptSpec {
                        instructions: String::new(),
                        tools: Vec::new(),
                    },
                    compacting: false,
                    background_completion: false,
                    resolved_tool_calls: Vec::new(),
                };
                let output = ConversationOutput::new(
                    handle.clone(),
                    store.clone(),
                    context,
                    session,
                    run_handle,
                    registry,
                    ConversationOutputDependencies {
                        superseded: CancellationToken::new(),
                        tools,
                        results: result_receiver,
                        checkpoint,
                        tool_runtime: runtime.clone(),
                        runtime_actions: runtime_actions_receiver,
                        compiler,
                        blob_sync,
                        idle_heartbeat: Duration::from_secs(60 * 60),
                    },
                );
                let run_task = tokio::spawn(async move { output.run().await });

                Self {
                    _directory: directory,
                    store,
                    handle,
                    frames,
                    port,
                    results,
                    runtime,
                    round_id,
                    run_id,
                    conversation_id,
                    calls,
                    run_task: Some(run_task),
                    _runtime_actions: runtime_actions,
                    _transport_commands: transport_command_receiver,
                }
            }

            async fn dispatch_round(&self) {
                self.port
                    .events
                    .send(RunEvent::ExecuteToolRound {
                        round_id: self.round_id.clone(),
                        calls: self.calls.clone(),
                    })
                    .await
                    .unwrap();
            }

            async fn next_message(&mut self) -> pb::AgentServerMessage {
                let frame = tokio::time::timeout(Duration::from_secs(5), self.frames.recv())
                    .await
                    .expect("等待客户端帧超时")
                    .expect("输出通道已关闭");
                let (_, payload) = connect::decode_frames(&frame).unwrap().pop().expect("空帧");
                pb::AgentServerMessage::decode(payload).unwrap()
            }

            async fn next_run_command(&mut self) -> RunCommand {
                tokio::time::timeout(Duration::from_secs(5), self.port.commands.recv())
                    .await
                    .expect("等待核心命令超时")
                    .expect("命令通道已关闭")
            }

            async fn expect_tool_started(&mut self, call_id: &str) {
                let Some(pb::agent_server_message::Message::InteractionUpdate(update)) =
                    self.next_message().await.message
                else {
                    panic!("期望工具开始帧");
                };
                let Some(pb::interaction_update::Message::ToolCallStarted(started)) =
                    update.message
                else {
                    panic!("期望 ToolCallStarted");
                };
                let actual = started
                    .tool_call
                    .and_then(|call| call.tool_call_id)
                    .unwrap_or_default();
                assert_eq!(actual, call_id, "工具派发顺序不符");
            }

            /// 返回 Cursor 的 Exec id，供两段式编辑的读结果回复。
            async fn expect_read_request(&mut self, call_id: &str) -> u32 {
                let Some(pb::agent_server_message::Message::ExecServerMessage(exec)) =
                    self.next_message().await.message
                else {
                    panic!("期望编辑读请求帧");
                };
                assert_eq!(exec.exec_id, call_id, "Exec 必须对应被派发的编辑");
                let Some(pb::exec_server_message::Message::ReadArgs(read)) = exec.message else {
                    panic!("期望 ReadArgs");
                };
                assert_eq!(read.tool_call_id, call_id);
                assert_eq!(read.path, EDIT_PATH);
                exec.id
            }

            async fn expect_write_request(&mut self, call_id: &str) -> (u32, String) {
                let Some(pb::agent_server_message::Message::ExecServerMessage(exec)) =
                    self.next_message().await.message
                else {
                    panic!("期望编辑写请求帧");
                };
                assert_eq!(exec.exec_id, call_id, "Exec 必须对应被派发的编辑");
                let Some(pb::exec_server_message::Message::WriteArgs(write)) = exec.message else {
                    panic!("期望 WriteArgs");
                };
                assert_eq!(write.tool_call_id, call_id);
                assert_eq!(write.path, EDIT_PATH);
                (exec.id, write.file_text)
            }

            /// 回读结果：生产的两段式编辑在这里由 runtime 换成写请求。
            async fn answer_read(&mut self, read_id: u32) {
                let reply = pb::ExecClientMessage {
                    id: read_id,
                    exec_id: String::new(),
                    message: Some(pb::exec_client_message::Message::ReadResult(
                        pb::ReadResult {
                            result: Some(pb::read_result::Result::Success(pb::ReadSuccess {
                                path: EDIT_PATH.into(),
                                total_lines: 1,
                                file_size: 6,
                                output: Some(pb::read_success::Output::Content("alpha\n".into())),
                                ..Default::default()
                            })),
                        },
                    )),
                    ..Default::default()
                };
                match codec::client_event(&reply, &self.runtime).await.unwrap() {
                    ClientExecEvent::Message(request) => self.handle.emit(&request).unwrap(),
                    _ => panic!("读结果必须推进到写请求"),
                }
            }

            async fn answer_write(&mut self, write_id: u32) -> ToolCompletion {
                let reply = pb::ExecClientMessage {
                    id: write_id,
                    exec_id: String::new(),
                    message: Some(pb::exec_client_message::Message::WriteResult(
                        pb::WriteResult {
                            result: Some(pb::write_result::Result::Success(pb::WriteSuccess {
                                path: EDIT_PATH.into(),
                                ..Default::default()
                            })),
                        },
                    )),
                    ..Default::default()
                };
                match codec::client_event(&reply, &self.runtime).await.unwrap() {
                    ClientExecEvent::Completed(completion) => *completion,
                    _ => panic!("写结果必须是终态"),
                }
            }

            /// 只通过结果通道把真实 completion 交给 output；核心侧的提交由本方法按
            /// 生产事件形状补上。`settled` 固定为 false：脚本化核心不跑 checkpoint
            /// 屏障/blob 发布（那部分不在本用例目标内），本轮是否收尾由 store 断言。
            async fn commit(&self, result: ToolResult, interrupted: bool) {
                let committed = self
                    .store
                    .commit_tool_result(
                        &self.conversation_id,
                        &self.run_id,
                        &self.round_id,
                        &result,
                    )
                    .await
                    .unwrap();
                self.port
                    .events
                    .send(RunEvent::MessagesCommitted(MessagesCommitted {
                        checkpoint_id: committed.checkpoint_id,
                        tool_round_version: committed.tool_round_version,
                        cause: CommitCause::ToolResult {
                            call_id: result.call_id,
                            interrupted,
                            settled: false,
                        },
                        barrier: CommitBarrier::None,
                    }))
                    .await
                    .unwrap();
            }

            async fn expect_tool_completed(&mut self, call_id: &str) -> pb::ToolCall {
                let Some(pb::agent_server_message::Message::InteractionUpdate(update)) =
                    self.next_message().await.message
                else {
                    panic!("期望工具完成帧");
                };
                let Some(pb::interaction_update::Message::ToolCallCompleted(completed)) =
                    update.message
                else {
                    panic!("期望 ToolCallCompleted（不能在超时兜底前派发排队编辑）");
                };
                assert_eq!(completed.call_id, call_id);
                completed
                    .tool_call
                    .expect("ToolCallCompleted 必须带工具调用")
            }

            async fn finish_run(&mut self) {
                self.port
                    .events
                    .send(RunEvent::Ended(RunOutcome::Completed))
                    .await
                    .unwrap();
                let task = self.run_task.take().expect("run task 只能收尾一次");
                let finish = tokio::time::timeout(Duration::from_secs(5), task)
                    .await
                    .expect("ConversationOutput 没有收尾")
                    .expect("ConversationOutput 任务 panic")
                    .expect("ConversationOutput 返回错误");
                assert!(matches!(finish, RunFinish::TurnCompleted), "{finish:?}");
            }

            async fn tool_results(&self) -> Vec<(String, String, bool)> {
                self.store
                    .load_current_messages(&self.conversation_id)
                    .await
                    .unwrap()
                    .into_iter()
                    .filter_map(|message| match message.content {
                        MessageContent::ToolResult(result) => {
                            Some((result.call_id, result.content, result.is_error))
                        }
                        _ => None,
                    })
                    .collect()
            }
        }

        /// 同文件两个编辑：第一个在超时前由客户端结算，第二个先在服务端排队。
        /// 断言第二个的 `tool_started` 由生产代码在第一个结算之后记录（窗口从派发起算，
        /// 而不是从整轮起点起算），最终两个都成功。
        #[tokio::test]
        async fn a_queued_edit_starts_its_timeout_window_after_the_previous_edit_settles() {
            let mut harness = Harness::new().await;
            let round_started_at = tokio::time::Instant::now();
            harness.dispatch_round().await;

            harness.expect_tool_started("edit-1").await;
            let first_started_at = harness
                .port
                .tool_starts
                .get("edit-1")
                .expect("第一个编辑派发时必须记录时刻");
            let read_id = harness.expect_read_request("edit-1").await;
            harness.answer_read(read_id).await;
            let (write_id, file_text) = harness.expect_write_request("edit-1").await;
            assert_eq!(file_text, "beta\n", "写请求必须来自 StrReplace 的计算结果");

            // 第一个编辑还没结算：第二个既没有派发帧，也不能提前占用超时窗口。
            assert!(
                harness.port.tool_starts.get("edit-2").is_none(),
                "排队中的第二个编辑不能提前记录派发时刻"
            );

            let completion = harness.answer_write(write_id).await;
            let first_result_submitted_at = tokio::time::Instant::now();
            harness.results.send(completion);

            harness.expect_tool_started("edit-2").await;
            let second_started_at = harness
                .port
                .tool_starts
                .get("edit-2")
                .expect("第二个编辑真正派发后必须记录派发时刻");
            assert!(second_started_at > first_started_at);
            assert!(
                second_started_at >= first_result_submitted_at,
                "第二个编辑的超时窗口必须从第一个编辑结算之后起算，不能被整轮起点误杀"
            );
            assert!(round_started_at < second_started_at);

            let read_id = harness.expect_read_request("edit-2").await;
            harness.answer_read(read_id).await;
            let (write_id, _) = harness.expect_write_request("edit-2").await;

            let command = harness.next_run_command().await;
            let RunCommand::ToolResult(first) = command else {
                panic!("期望第一个编辑的结果命令");
            };
            assert_eq!(first.call_id, "edit-1");
            harness.commit(first, false).await;
            harness.expect_tool_completed("edit-1").await;

            let completion = harness.answer_write(write_id).await;
            harness.results.send(completion);
            let command = harness.next_run_command().await;
            let RunCommand::ToolResult(second) = command else {
                panic!("期望第二个编辑的结果命令");
            };
            assert_eq!(second.call_id, "edit-2");
            harness.commit(second, false).await;
            harness.expect_tool_completed("edit-2").await;

            harness.finish_run().await;
            let results = harness.tool_results().await;
            assert_eq!(results.len(), 2, "两个编辑的结果都必须落库");
            assert_eq!(results[0].0, "edit-1");
            assert_eq!(results[1].0, "edit-2");
            assert!(
                results.iter().all(|(_, _, is_error)| !is_error),
                "两个编辑都必须成功：{results:?}"
            );
        }

        /// 第一个编辑超时结算时，工具轮已在同一截止时刻把排队的第二个也标记为超时。
        /// output 的 `tool_timed_out` 守卫此时必须跳过派发：客户端不能再收到第二个编辑的
        /// 开始帧/Exec 请求，两个调用都以超时终态收场。
        #[tokio::test]
        async fn a_queued_edit_already_timed_out_by_the_round_is_not_dispatched() {
            let mut harness = Harness::new().await;
            harness.dispatch_round().await;
            harness.expect_tool_started("edit-1").await;
            let read_id = harness.expect_read_request("edit-1").await;
            harness.answer_read(read_id).await;
            let _ = harness.expect_write_request("edit-1").await;
            assert!(harness.port.tool_starts.get("edit-2").is_none());

            // 引擎在同一截止时刻结算所有未完成调用（Edit 同档超时、同一基准）。
            harness.port.tool_starts.mark_timed_out("edit-1");
            harness.port.tool_starts.mark_timed_out("edit-2");
            harness.commit(timeout_result("edit-1"), true).await;

            // 第一帧必须是 edit-1 的超时终态；下一帧（若有派发）会被下面的完成断言抓到。
            let first = harness.expect_tool_completed("edit-1").await;
            assert!(
                timed_out_error(&first).contains("timed out"),
                "客户端必须看到第一个编辑的超时终态：{first:?}"
            );
            assert!(
                harness.port.tool_starts.get("edit-2").is_none(),
                "已被超时结算的排队编辑不能被标记为已派发"
            );

            harness.commit(timeout_result("edit-2"), true).await;
            let second = harness.expect_tool_completed("edit-2").await;
            assert!(
                timed_out_error(&second).contains("timed out"),
                "客户端必须看到第二个编辑的超时终态：{second:?}"
            );
            assert!(
                harness.port.tool_starts.get("edit-2").is_none(),
                "第二个编辑自始至终不能被派发"
            );

            harness.finish_run().await;
            let results = harness.tool_results().await;
            assert_eq!(results.len(), 2);
            assert!(
                results.iter().all(|(_, _, is_error)| *is_error),
                "两个编辑都必须以超时失败收场：{results:?}"
            );
        }

        /// 只有第一个编辑超时时，超时结算会释放同文件队列：第二个编辑必须被真正派发，
        /// 且它的超时窗口从释放派发时刻重新起算（没有被当作已超时调用跳过）。
        #[tokio::test]
        async fn the_queued_edit_is_dispatched_after_the_previous_edit_times_out() {
            let mut harness = Harness::new().await;
            harness.dispatch_round().await;
            harness.expect_tool_started("edit-1").await;
            let read_id = harness.expect_read_request("edit-1").await;
            harness.answer_read(read_id).await;
            let _ = harness.expect_write_request("edit-1").await;

            harness.port.tool_starts.mark_timed_out("edit-1");
            let timeout_committed_at = tokio::time::Instant::now();
            harness.commit(timeout_result("edit-1"), true).await;
            let first = harness.expect_tool_completed("edit-1").await;
            assert!(
                timed_out_error(&first).contains("timed out"),
                "客户端必须看到第一个编辑的超时终态：{first:?}"
            );

            harness.expect_tool_started("edit-2").await;
            let started_at = harness
                .port
                .tool_starts
                .get("edit-2")
                .expect("超时释放后第二个编辑必须被派发");
            assert!(
                started_at >= timeout_committed_at,
                "释放后的派发时刻必须晚于超时结算，窗口从派发起算"
            );
            assert!(
                !harness.port.tool_starts.is_timed_out("edit-2"),
                "没有超时的第二个编辑不能被当成已结算调用"
            );

            let read_id = harness.expect_read_request("edit-2").await;
            harness.answer_read(read_id).await;
            let (write_id, _) = harness.expect_write_request("edit-2").await;
            let completion = harness.answer_write(write_id).await;
            harness.results.send(completion);
            let command = harness.next_run_command().await;
            let RunCommand::ToolResult(result) = command else {
                panic!("期望第二个编辑的结果命令");
            };
            assert_eq!(result.call_id, "edit-2");
            harness.commit(result, false).await;
            harness.expect_tool_completed("edit-2").await;

            harness.finish_run().await;
            let results = harness.tool_results().await;
            assert_eq!(results.len(), 2);
            let timed_out = results
                .iter()
                .find(|(call_id, _, _)| call_id == "edit-1")
                .expect("第一个编辑必须落库");
            assert!(timed_out.2, "第一个编辑必须落库为超时失败");
            let dispatched = results
                .iter()
                .find(|(call_id, _, _)| call_id == "edit-2")
                .expect("第二个编辑必须落库");
            assert!(!dispatched.2, "超时释放后派发的第二个编辑必须成功");
        }
    }
}
