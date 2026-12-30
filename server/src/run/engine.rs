//! Executes one Run across model cycles, Tool rounds, and message commits.
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::{
    model::{
        CanonicalMessage, MessageContent, Origin, PreparedRun, Role, RunAction, ToolRoundAssistant,
        ToolRoundId, Usage,
    },
    provider::{FinishReason, Provider},
    store::{BlobId, ContextUsageAnchor, RunStatus, Store},
};

use super::{
    consume_model_cycle,
    model_retry::{should_retry, MODEL_RETRY_DELAY},
    CommitBarrier, CommitCause, MessageBatch, MessagesCommitted, ModelCycleFailure,
    ModelCycleResult, RunCommand, RunEvent, RunFailure, RunOutcome, RunPort,
};

const MAX_AUTO_CONTINUES: u32 = 2;
const MAX_STOP_AUTO_CONTINUES: u32 = 1;
const AUTO_CONTINUE_MAX_CONTEXT_PERCENT: u64 = 80;
const AUTO_CONTINUE_PROMPT: &str = "Your previous response stopped at the output token limit while reasoning. Continue directly from your prior reasoning and provide your response or next tool call.";
const AUTO_CONTINUE_STOP_PROMPT: &str = "Your previous response ended after reasoning without producing an answer or tool call. Continue directly from your prior reasoning and provide your response or next tool call.";

pub struct RunEngine {
    store: Store,
    provider: Arc<dyn Provider>,
    images: ImageCache,
    background_wait: BackgroundWaitPolicy,
}

/// 同一次 Run 内按 `BlobId` 复用图片字节。
///
/// 每个模型轮都会按 checkpoint 重建整条 provider 可见历史，图片内容块却是同一批
/// 字节——内容寻址，写进 `blobs` 之后不再变。没有缓存时，一轮里每张图都要回库读一次
/// （截图类工具结果是 MB 级的），工具轮越多读得越多。缓存随 Run 一起消失，不会跨 run
/// 常驻，也不需要失效逻辑。
#[derive(Default)]
struct ImageCache {
    blobs: parking_lot::Mutex<std::collections::HashMap<BlobId, Arc<Vec<u8>>>>,
}

impl ImageCache {
    async fn data(&self, store: &Store, id: &BlobId) -> crate::Result<Arc<Vec<u8>>> {
        if let Some(data) = self.blobs.lock().get(id).cloned() {
            return Ok(data);
        }
        // 锁不跨 await：读库在锁外，取完再放进去（同一张图并发读到两次也无害，内容是
        // 同一份字节）。
        let data = Arc::new(store.get_blob(id).await?.ok_or_else(|| {
            crate::Error::Protocol(format!("Read image Blob is missing: {}", id.to_base64()))
        })?);
        self.blobs.lock().insert(id.clone(), data.clone());
        Ok(data)
    }

    async fn hydrate(
        &self,
        store: &Store,
        messages: &mut [crate::model::ProjectedMessage],
    ) -> crate::Result<()> {
        use crate::model::{ContentPart, ProjectedContent};

        for message in messages {
            let ProjectedContent::ToolResult(result) = &mut message.content else {
                continue;
            };
            let Some(image) = &result.image else {
                continue;
            };
            let id = BlobId::from_base64(&image.blob_id)?;
            let data = self.data(store, &id).await?;
            result.provider_parts = vec![
                ContentPart::Text {
                    text: result.content.clone(),
                },
                ContentPart::Image {
                    mime_type: image.mime_type.clone(),
                    data: (*data).clone(),
                },
            ];
        }
        Ok(())
    }
}

/// Provider-visible tail appended when the committed history ends with the
/// assistant, which happens when Cursor resumes a turn that had already
/// finished (for example after a cancelled follow-up).
const CONTINUE_MESSAGE_ID: &str = crate::model::CONTINUE_TAIL_MESSAGE_ID;
const CONTINUE_INSTRUCTION: &str = "Continue from where you left off.";

/// 父轮等后台子代理时的参数。
///
/// 截止条件看"子代理还有没有活动"，不看父轮已经等了多久：只要 45 分钟内还有模型调用
/// 或工具轮推进，就继续等。`ceiling` 是防永久挂住的绝对上限——活动查询取的是离散的
/// 时间戳，单次调用/工具一直不返回时它不会动，光有空闲阈值仍然可能永远等下去。
///
/// 测试可以传入更短的值（见 `TransportRegistry::with_background_wait`），不必真的等
/// 半小时去覆盖"活动刷新截止时间"。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundWaitPolicy {
    /// 重查子代理活动的间隔。
    pub poll: Duration,
    /// 子运行落成终态后，等它的完成消息投进来的宽限期。
    pub completion_grace: Duration,
    /// 这么久没有任何活动才认为子代理卡住了。
    pub idle_timeout: Duration,
    /// 父轮等待的绝对上限。
    pub ceiling: Duration,
    /// 等待期间向客户端发保活帧的间隔。
    pub heartbeat: Duration,
    /// 等待期间记录活动年龄的间隔。
    pub progress_log: Duration,
}

impl Default for BackgroundWaitPolicy {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(5),
            completion_grace: Duration::from_secs(2),
            idle_timeout: Duration::from_secs(45 * 60),
            ceiling: Duration::from_secs(6 * 60 * 60),
            heartbeat: Duration::from_secs(45),
            progress_log: Duration::from_secs(5 * 60),
        }
    }
}

/// 父轮该收尾了吗：子代理空闲超过阈值，或等待到了绝对上限。
///
/// 空闲起点取"最近活动"与"开始等待"的较晚者：父轮进入等待本身算一次活动，否则子
/// 代理在父轮收尾发言之前就已经静默很久时，父轮会被立刻收尾——又要靠客户端补发完成
/// 通知才能继续。
fn background_wait_expired(
    policy: &BackgroundWaitPolicy,
    now_ms: i64,
    last_activity_ms: i64,
    started_at_ms: i64,
) -> bool {
    let idle_since_ms = last_activity_ms.max(started_at_ms);
    now_ms.saturating_sub(idle_since_ms) >= duration_ms(policy.idle_timeout)
        || now_ms.saturating_sub(started_at_ms) >= duration_ms(policy.ceiling)
}

fn duration_ms(duration: Duration) -> i64 {
    duration.as_millis().min(i64::MAX as u128) as i64
}

/// 父轮收尾前等待后台子代理的结果。
enum BackgroundWait {
    /// 等到了完成消息并已写进历史：模型循环继续。
    Continued,
    /// 没有在跑的子代理了（或空闲/到等待上限）：照常收尾。
    Drained,
}

/// 溢出压缩阶梯的计数：**按"当前溢出 episode"**，不按整个 run 累计。
///
/// 阶梯本身保证同一个 episode 内最多压缩两次：第一次保留近期轮（provider 拒绝往往只是
/// 比估算器多算了一点）、第二次只留摘要、第三次才认定当前输入本身放不下而失败。
/// 一次成功的模型调用说明这次溢出已经解决，episode 随之结束——长轮次里几十分钟后的
/// 另一次溢出必须重新从"保留近期轮"开始，否则会因为本 run 早先溢出过就直接丢掉全部
/// 逐字历史（审计 09/F8）。
#[derive(Default)]
struct OverflowEpisode {
    compactions: u8,
}

impl OverflowEpisode {
    /// 这次拒绝该用哪种保留策略；`None` = 不再压缩，直接失败。
    fn retention(&self) -> Option<super::compaction::Retention> {
        match self.compactions {
            0 => Some(super::compaction::Retention::Window),
            1 => Some(super::compaction::Retention::None),
            _ => None,
        }
    }

    /// 模型调用成功：当前 episode 结束，计数回到起点。
    fn model_call_succeeded(&mut self) {
        self.compactions = 0;
    }

    /// 上游拒绝了这次请求：当前 episode 内往下走一级。
    fn provider_refused(&mut self) {
        self.compactions = self.compactions.saturating_add(1);
    }

    /// 一次预检压缩已经提交：下一次 provider 拒绝就是"压缩过仍放不下"，
    /// 应当直接走只留摘要的复用步骤，而不是再付一次摘要调用。
    fn preflight_compacted(&mut self) {
        self.compactions = self.compactions.max(1);
    }

    /// 当前 episode 内是否已经压过一次。
    ///
    /// 预检压缩提交后，下一轮的估算必须跳过：否则同一个 episode 里会立刻再估一次
    /// （此时校准锚点已被清空，按 1.0 复算），一旦仍超预算就白付第二次摘要调用，
    /// 再因为复核失败以 "context overflow after compaction" 结束。让上游当裁决者：
    /// 真放不下会拒绝，那时再走 `retention()` 的台阶。
    fn already_compacted(&self) -> bool {
        self.compactions > 0
    }
}

/// `auto_compact` 的输入。
///
/// 这些值来自不同生命周期（准备好的轮次、压缩基准、流端口、取消令牌），打包成结构体只是
/// 为了不让调用点排七个位置参数；就绪后立刻解构成局部变量，函数体不必到处写 `request.`。
struct CompactionRequest<'a> {
    prepared: &'a PreparedRun,
    checkpoint: crate::model::CheckpointId,
    messages: &'a [CanonicalMessage],
    client: &'a mut RunPort,
    cancellation: &'a CancellationToken,
    retention: super::compaction::Retention,
    /// Actual provider tokens per estimated token for the anchored prefix.
    calibration: f64,
    settings: &'a crate::store::CompactionSettings,
    /// Why this compaction ran, for the structured metric log.
    trigger: &'static str,
    /// Pressure estimate that opened the preflight path, when there was one.
    estimated_tokens: Option<u64>,
    accounted_tool_results: &'a HashSet<String>,
}

/// Resolved summarize-call configuration: model spec, the provider window the
/// call must fit, and the output cap actually requested.
struct SummaryTarget {
    model: crate::model::ModelSpec,
    context_window: Option<u64>,
    output_tokens: u64,
}

impl RunEngine {
    pub fn new(store: Store, provider: Arc<dyn Provider>) -> Self {
        Self {
            store,
            provider,
            images: ImageCache::default(),
            background_wait: BackgroundWaitPolicy::default(),
        }
    }

    /// 覆盖父轮等待后台子代理的参数。生产用默认值；测试传短值。
    pub fn with_background_wait(mut self, policy: BackgroundWaitPolicy) -> Self {
        self.background_wait = policy;
        self
    }

    #[tracing::instrument(
        skip_all,
        fields(run_id = %prepared.run_id, conversation_id = %prepared.conversation_id)
    )]
    pub async fn run(
        &self,
        prepared: PreparedRun,
        mut client: RunPort,
        cancellation: CancellationToken,
    ) -> RunOutcome {
        let claimed = match self.store.claim_run(&prepared).await {
            Ok(claimed) => claimed,
            Err(error) => {
                let outcome = RunOutcome::Failed(error.into());
                client.phase.finish();
                let _ = client.events.send(RunEvent::Ended(outcome.clone())).await;
                tracing::info!(outcome = ?outcome, "Run claim failed");
                return outcome;
            }
        };
        let outcome = self
            .run_claimed(
                &prepared,
                claimed.head_checkpoint_id,
                &mut client,
                &cancellation,
            )
            .await;
        let usage = outcome.1;
        let outcome = outcome.0;
        let (status, failure) = match &outcome {
            RunOutcome::Completed => (RunStatus::Completed, None),
            RunOutcome::Cancelled => (RunStatus::Cancelled, None),
            RunOutcome::Failed(failure) => (
                RunStatus::Failed,
                Some((failure.category(), failure_message(failure))),
            ),
        };
        let failure_ref = failure
            .as_ref()
            .map(|(category, summary)| (*category, summary.as_str()));
        if let Err(error) = self
            .store
            .finish_run(&prepared.run_id, status, usage, failure_ref)
            .await
        {
            // runs 行停在 `running` 会让 UI 与列表永远显示"进行中"，还会因为
            // `store/retention.rs` 的 running 守卫推迟整个会话的回收。重试一次（同参数），
            // 再失败就写一个最小终态：终态本身比终态的精确内容更重要。
            tracing::warn!(
                run_id = %prepared.run_id,
                conversation_id = %prepared.conversation_id,
                %error,
                "failed to persist the Run outcome; retrying once"
            );
            if let Err(error) = self
                .store
                .finish_run(&prepared.run_id, status, usage, failure_ref)
                .await
            {
                tracing::error!(
                    run_id = %prepared.run_id,
                    conversation_id = %prepared.conversation_id,
                    %error,
                    "retry failed as well; writing a bare failed status"
                );
                if let Err(error) = self
                    .store
                    .finish_run(&prepared.run_id, RunStatus::Failed, None, None)
                    .await
                {
                    tracing::error!(
                        run_id = %prepared.run_id,
                        conversation_id = %prepared.conversation_id,
                        %error,
                        "Run status could not be persisted at all; the row stays running"
                    );
                }
            }
        }
        client.phase.finish();
        let _ = client.events.send(RunEvent::Ended(outcome.clone())).await;
        tracing::info!(outcome = ?outcome, usage = ?usage, "Run ended");
        outcome
    }

    async fn run_claimed(
        &self,
        prepared: &PreparedRun,
        mut checkpoint: crate::model::CheckpointId,
        client: &mut RunPort,
        cancellation: &CancellationToken,
    ) -> (RunOutcome, Option<Usage>) {
        let mut usage = None;
        // 这一轮里已经落库的工具调用（正常回报的，以及轮次超时后被补成 interrupted
        // 的）。客户端可能在那之后才把真正的结果送上来——那条结果不能算协议错误：
        // 它的调用已经收过尾了，再提交一次只会被 store 判成重复。
        let mut accounted_tool_results = HashSet::new();
        let mut context_usage_anchor = match self
            .store
            .latest_context_usage(prepared.conversation_id.as_str())
            .await
        {
            Ok(anchor) => anchor,
            Err(error) => return (RunOutcome::Failed(error.into()), usage),
        };
        let compaction_settings = match self.store.compaction_settings().await {
            Ok(settings) => settings,
            Err(error) => return (RunOutcome::Failed(error.into()), usage),
        };
        // Compaction budgets follow the provider's real limit when an
        // over-limit refusal reveals it, without mutating the user's model
        // configuration. The rest of the run keeps the routed model spec.
        let mut compaction_run = prepared.clone();
        tracing::info!(
            checkpoint_id = checkpoint.0,
            "Run claimed conversation ownership"
        );
        if !prepared.initial_messages.is_empty() {
            let mut changed = false;
            // 这一批要提交的消息：一次提交整批（store 侧只装载一次链、一个事务，审计 09/F2），
            // 所以先收集再一次性写。
            let mut pending: Vec<crate::model::CanonicalMessage> = Vec::new();
            for message in &prepared.initial_messages {
                // 后台完成通知是幂等投递：身份相同就说明这条通知已经送达过（服务端
                // 自己发的，或客户端发来的那一份）。这时不该跑模型——否则同一次子
                // 代理完成会得到两轮 follow-up，而且两份通知正文的差别会被 store 判
                // 成"同一身份内容不同"的冲突，把这一轮直接判死。
                if matches!(prepared.action, RunAction::BackgroundCompletion) {
                    match self
                        .store
                        .message(&prepared.conversation_id, &message.message_id)
                        .await
                    {
                        Ok(Some(_)) => {
                            tracing::info!(
                                conversation_id = %prepared.conversation_id,
                                message_id = %message.message_id,
                                "background completion was already delivered; this turn has nothing to do"
                            );
                            // 收集到这里的消息仍然要提交（与逐条提交时的顺序一致：
                            // 已经收下的那几条在遇到重复身份之前就写进去了）。
                            if !pending.is_empty() {
                                checkpoint = match self
                                    .store
                                    .append_messages_once(
                                        &prepared.conversation_id,
                                        &prepared.run_id,
                                        checkpoint,
                                        &pending,
                                    )
                                    .await
                                {
                                    Ok(appended) => {
                                        appended.into_iter().fold(checkpoint, |_, (next, _)| next)
                                    }
                                    Err(error) => return (RunOutcome::Failed(error.into()), usage),
                                };
                            }
                            // 仍然推一次已收敛的状态：客户端这一轮要看到一个
                            // "没有待办"的终态，否则它会把这一轮当成没结束。
                            //
                            // 这次提交是 `InitialMessages`（settled）而不是 `FinalTurn`：
                            // 这一轮没有新消息，收尾的 `Final` 提交会把"最后一条消息"当成
                            // 刚生成的 assistant（`checkpoint::worker::build_final`），
                            // 于是少算一个根、报 "Cursor stable history shrank"。终态帧
                            // 由 output 的 `Completed` 兜底补上（见
                            // `ConversationOutput::run_inner`）。
                            let (barrier, ready) = CommitBarrier::before_continue();
                            if emit(
                                client,
                                RunEvent::MessagesCommitted(MessagesCommitted {
                                    checkpoint_id: checkpoint,
                                    tool_round_version: 0,
                                    cause: CommitCause::InitialMessages,
                                    barrier,
                                }),
                            )
                            .await
                            .is_err()
                            {
                                return (client_failure(), usage);
                            }
                            if let Err(outcome) = wait_for_state_ready(ready, cancellation).await {
                                return (outcome, usage);
                            }
                            return (RunOutcome::Completed, usage);
                        }
                        Ok(None) => {}
                        Err(error) => return (RunOutcome::Failed(error.into()), usage),
                    }
                }
                pending.push(message.clone());
            }
            // 整批一次提交：过去每条 initial message 都要整链装载 + 一个事务，
            // 一批客户端初始消息的开销按条数放大（审计 09/F2）。
            if !pending.is_empty() {
                match self
                    .store
                    .append_messages_once(
                        &prepared.conversation_id,
                        &prepared.run_id,
                        checkpoint,
                        &pending,
                    )
                    .await
                {
                    Ok(appended) => {
                        for (next, inserted) in appended {
                            checkpoint = next;
                            changed |= inserted;
                        }
                    }
                    Err(error) => return (RunOutcome::Failed(error.into()), usage),
                }
            }
            if changed {
                let (barrier, ready) = CommitBarrier::before_continue();
                if emit(
                    client,
                    RunEvent::MessagesCommitted(MessagesCommitted {
                        checkpoint_id: checkpoint,
                        tool_round_version: 0,
                        cause: CommitCause::InitialMessages,
                        barrier,
                    }),
                )
                .await
                .is_err()
                {
                    return (client_failure(), usage);
                }
                if let Err(outcome) = wait_for_state_ready(ready, cancellation).await {
                    return (outcome, usage);
                }
            }
        }

        if let RunAction::Resume {
            pending_tool_round: Some(round),
        } = &prepared.action
        {
            checkpoint = match super::tool_round::execute(
                &self.store,
                prepared,
                client,
                cancellation,
                checkpoint,
                super::tool_round::ToolRound {
                    id: ToolRoundId::new(format!("{}:round:resume", prepared.run_id)),
                    assistant: round.assistant.clone(),
                    calls: round.calls.clone(),
                    recovered_started_at_ms: Some(round.started_at_ms),
                },
                Vec::new(),
                &mut accounted_tool_results,
            )
            .await
            {
                Ok(checkpoint) => checkpoint,
                Err(outcome) => return (outcome, usage),
            };
        }

        // A provider refusal for an over-limit prompt compacts twice at most:
        // the first compaction keeps the recent turns verbatim, and a second
        // refusal compacts with the summary alone — the replacement 1.0.22
        // sent. That ladder keeps the worst case equal to the old behaviour (a
        // short summary that recovers the conversation) instead of a failed
        // run. A third refusal means the current input itself does not fit, and
        // compacting again would only destroy history.
        let mut overflow = OverflowEpisode::default();
        let mut manual_summary_detail_retry = false;
        let mut manual_short_summary: Option<String> = None;
        let mut auto_continues = 0_u32;
        let mut stop_auto_continues = 0_u32;
        let mut tool_pruned_since_success = false;
        'model: loop {
            if cancellation.is_cancelled() {
                return (RunOutcome::Cancelled, usage);
            }
            let messages = match client.history.load(&self.store, checkpoint).await {
                Ok(messages) => messages,
                Err(error) => return (RunOutcome::Failed(error.into()), usage),
            };
            let history = match crate::model::project_messages(&messages) {
                Ok(history) => history,
                Err(error) => return (RunOutcome::Failed(error.into()), usage),
            };
            let compaction_estimate = (prepared.action != RunAction::Compact
                && compaction_settings.auto
                && !overflow.already_compacted())
            .then(|| {
                super::compaction::compaction_estimate(
                    &compaction_run,
                    &history,
                    context_usage_anchor,
                    &compaction_settings,
                )
            })
            .flatten();
            if let Some(estimate) = compaction_estimate {
                if emit(
                    client,
                    RunEvent::UsageSnapshot(context_usage_snapshot(estimate.tokens)),
                )
                .await
                .is_err()
                {
                    return (client_failure(), usage);
                }
                if !tool_pruned_since_success {
                    match super::compaction::try_prune_old_tool_results(
                        &compaction_run,
                        &messages,
                        estimate.calibration,
                        &compaction_settings,
                    ) {
                        Ok(Some(pruned)) => {
                            checkpoint = match self
                                .store
                                .replace_checkpoint(
                                    &prepared.conversation_id,
                                    &prepared.run_id,
                                    checkpoint,
                                    &pruned.messages,
                                )
                                .await
                            {
                                Ok(checkpoint) => checkpoint,
                                Err(error) => return (RunOutcome::Failed(error.into()), usage),
                            };
                            let run_id = prepared.run_id.to_string();
                            if let Err(error) = self
                                .store
                                .record_compaction_event(&crate::store::NewCompactionEvent {
                                    conversation_id: prepared.conversation_id.as_str(),
                                    run_id: &run_id,
                                    checkpoint_id: checkpoint.0,
                                    trigger: "tool-prune",
                                    retention: "window",
                                    estimated_tokens: Some(estimate.tokens as i64),
                                    calibration: Some(estimate.calibration),
                                    compactable_messages: pruned.pruned_count as i64,
                                    replacement_messages: pruned.messages.len() as i64,
                                    summary_chars: 0,
                                    archive_path: None,
                                })
                                .await
                            {
                                tracing::warn!(
                                    %error,
                                    "failed to record the tool-prune event; the pruned checkpoint is committed"
                                );
                            }
                            tracing::info!(
                                run_id = %prepared.run_id,
                                trigger = "tool-prune",
                                pruned_count = pruned.pruned_count,
                                freed_tokens = pruned.freed_tokens,
                                resulting_tokens = pruned.resulting_tokens,
                                "zero-llm tool result micro-compaction committed"
                            );
                            let (barrier, ready) = CommitBarrier::before_continue();
                            if emit(
                                client,
                                RunEvent::MessagesCommitted(MessagesCommitted {
                                    checkpoint_id: checkpoint,
                                    tool_round_version: 0,
                                    cause: CommitCause::ToolPrune,
                                    barrier,
                                }),
                            )
                            .await
                            .is_err()
                            {
                                return (client_failure(), usage);
                            }
                            if let Err(outcome) = wait_for_state_ready(ready, cancellation).await {
                                return (outcome, usage);
                            }
                            if emit(
                                client,
                                RunEvent::UsageSnapshot(context_usage_snapshot(
                                    pruned.resulting_tokens,
                                )),
                            )
                            .await
                            .is_err()
                            {
                                return (client_failure(), usage);
                            }
                            context_usage_anchor = None;
                            tool_pruned_since_success = true;
                            continue 'model;
                        }
                        Ok(None) => {}
                        Err(error) => return (RunOutcome::Failed(error.into()), usage),
                    }
                }
                match self
                    .auto_compact(CompactionRequest {
                        prepared: &compaction_run,
                        checkpoint,
                        messages: &messages,
                        client: &mut *client,
                        cancellation,
                        retention: super::compaction::Retention::Window,
                        calibration: estimate.calibration,
                        settings: &compaction_settings,
                        trigger: "preflight",
                        estimated_tokens: Some(estimate.tokens),
                        accounted_tool_results: &accounted_tool_results,
                    })
                    .await
                {
                    Ok((next_checkpoint, compaction_usage)) => {
                        checkpoint = next_checkpoint;
                        context_usage_anchor = None;
                        // The summary slot is now in the history: a following
                        // provider refusal must reuse it instead of paying for
                        // another summarize call over the same span.
                        overflow.preflight_compacted();
                        if let Some(compaction_usage) = compaction_usage {
                            accumulate_usage(&mut usage, compaction_usage);
                        }
                        continue 'model;
                    }
                    Err(outcome) => return (outcome, usage),
                }
            }
            let provider_call_index = match self.store.begin_provider_call(&prepared.run_id).await {
                Ok(index) => index,
                Err(error) => return (RunOutcome::Failed(error.into()), usage),
            };
            tracing::debug!(
                provider_call_index,
                checkpoint_id = checkpoint.0,
                "starting model call"
            );
            let mut history = history;
            // The manual `/summarize` path runs the summarize call on the same
            // resolved target as automatic compaction (summary model, output
            // cap, provider window) and trims its replayed history with the
            // same calibrated budget; keep the factor for the replacement
            // validation below.
            let manual_calibration = if prepared.action == RunAction::Compact {
                super::compaction::estimate_calibration(
                    &compaction_run,
                    &history,
                    context_usage_anchor,
                )
            } else {
                1.0
            };
            let summary_target = if prepared.action == RunAction::Compact {
                Some(
                    self.summary_target(&compaction_run, &compaction_settings)
                        .await,
                )
            } else {
                None
            };
            let previous_summary = summary_target
                .as_ref()
                .and_then(|_| super::compaction::latest_summary_message(&messages))
                .and_then(super::compaction::summary_text);
            let minimum_summary_chars = summary_target
                .as_ref()
                .map(|target| {
                    super::compaction::minimum_summary_chars(&messages).min(
                        usize::try_from(target.output_tokens.saturating_mul(4))
                            .unwrap_or(usize::MAX),
                    )
                })
                .unwrap_or(0);
            let summary_prompt = summary_target.as_ref().map(|_| crate::model::PromptSpec {
                instructions: if manual_summary_detail_retry {
                    format!(
                        "{}{}",
                        super::compaction::instructions(),
                        super::compaction::detail_retry_instructions(minimum_summary_chars)
                    )
                } else {
                    super::compaction::instructions().into()
                },
                tools: Vec::new(),
            });
            if let Err(error) = self.images.hydrate(&self.store, &mut history).await {
                return (RunOutcome::Failed(error.into()), usage);
            }
            // 观测层的上下文用量锚点只数持久化消息：下面追加的尾巴只对 provider 可见、
            // 不进库（`ModelInvocation::persisted_message_count` 按消息身份把它排除）。
            let anchored_messages = history.len();
            let mut history = if let Some(target) = &summary_target {
                // 手动 `/summarize` 与自动压缩用同一套按窗口裁剪的逻辑，否则大历史
                // 会把摘要调用本身撑爆，provider 直接拒绝这一轮。摘要请求自己的
                // 专用提示词也要从预算里扣掉。
                super::compaction::compaction_history(
                    history,
                    &super::compaction::SummaryInput {
                        context_window: target.context_window,
                        output_tokens: target.output_tokens,
                        prompt_tokens: summary_prompt
                            .as_ref()
                            .map(|prompt| crate::model::estimate_context_tokens(prompt, &[]))
                            .unwrap_or(0),
                        calibration: manual_calibration,
                    },
                    &compaction_settings,
                )
            } else {
                super::history::user_terminated(history, CONTINUE_MESSAGE_ID, CONTINUE_INSTRUCTION)
            };
            let model = match summary_target.as_ref() {
                Some(target) => target.model.clone(),
                None => cycle_model(
                    &prepared.action,
                    &prepared.model,
                    super::compaction::OUTPUT_TOKENS,
                ),
            };
            if let Err(error) = super::vision::prepare(
                &self.store,
                &*self.provider,
                prepared,
                &model,
                &mut history,
                cancellation,
            )
            .await
            {
                if matches!(error, crate::Error::Cancelled) || cancellation.is_cancelled() {
                    return (RunOutcome::Cancelled, usage);
                }
                return (RunOutcome::Failed(error.into()), usage);
            }
            let mut request = crate::model::ModelRequest {
                prompt: summary_prompt
                    .clone()
                    .unwrap_or_else(|| prepared.prompt.clone()),
                // 手动 `/summarize`（Compact）与自动压缩产出的是同一种东西——一段之后顶替
                // 历史、对模型可见的摘要——所以两者用同一份摘要规格，不能走调用方原样的模型
                // 规格（那会把思考打开并且不设输出上限）。
                model,
                history,
            };
            let estimated_input_tokens = super::compaction::estimated_tokens(
                &compaction_run,
                &request.history,
                context_usage_anchor,
            );
            let mut retries = 0_u32;
            let mut attempt_sequence = 0_u32;
            let mut pending_insertions = Vec::new();
            let cycle = 'attempt: loop {
                attempt_sequence = attempt_sequence.saturating_add(1);
                let call_id = if attempt_sequence == 1 {
                    format!("{}:{provider_call_index}", prepared.run_id)
                } else {
                    format!(
                        "{}:{provider_call_index}:retry-{}",
                        prepared.run_id,
                        attempt_sequence - 1
                    )
                };
                let invocation = crate::model::ModelInvocation {
                    // 手动 `/summarize` 与自动压缩是同一类调用：输入是被裁剪过的重放
                    // 历史，不能当上下文用量锚点。同一个循环也处理普通回合。
                    purpose: if prepared.action == RunAction::Compact {
                        crate::model::CallPurpose::CompactionSummary
                    } else {
                        crate::model::CallPurpose::Chat
                    },
                    client_source: crate::model::CallClient::Cursor,
                    call_id,
                    run_id: prepared.run_id.to_string(),
                    conversation_id: prepared.conversation_id.to_string(),
                    provider_call_index,
                    request: request.clone(),
                };
                let cycle_cancellation = cancellation.child_token();
                let cycle_events = client.events.clone();
                let cycle = consume_model_cycle(
                    self.provider.stream(invocation, cycle_cancellation.clone()),
                    (prepared.action != RunAction::Compact).then_some(&cycle_events),
                    &cycle_cancellation,
                );
                tokio::pin!(cycle);
                let cycle = loop {
                    tokio::select! {
                        biased;
                        command = client.commands.recv() => {
                            let interruption = match command {
                                Some(RunCommand::InsertMessages(insertion)) => {
                                    pending_insertions.push(insertion);
                                    continue;
                                }
                                Some(RunCommand::BreakMessages(messages)) => messages,
                                Some(RunCommand::Cancel) => {
                                    cycle_cancellation.cancel();
                                    let _ = cycle.await;
                                    let _ = emit(client, RunEvent::CycleInterrupted).await;
                                    return (RunOutcome::Cancelled, usage);
                                }
                                Some(RunCommand::ToolResult(result)) => {
                                    if late_tool_result(&result, &accounted_tool_results) {
                                        continue;
                                    }
                                    cycle_cancellation.cancel();
                                    let _ = cycle.await;
                                    let _ = emit(client, RunEvent::CycleInterrupted).await;
                                    return (
                                        RunOutcome::Failed(RunFailure::Protocol(
                                            "received a tool result while the model was running".into(),
                                        )),
                                        usage,
                                    );
                                }
                                None => {
                                    cycle_cancellation.cancel();
                                    let _ = cycle.await;
                                    let _ = emit(client, RunEvent::CycleInterrupted).await;
                                    return (client_failure(), usage);
                                }
                            };
                            cycle_cancellation.cancel();
                            let interrupted = cycle.await;
                            match interrupted {
                                Ok(cycle) => {
                                    if let Some(cycle_usage) = cycle.usage {
                                        update_context_usage_anchor(
                                            &mut context_usage_anchor,
                                            cycle_usage,
                                            anchored_messages,
                                        );
                                        accumulate_usage(&mut usage, cycle_usage);
                                    }
                                }
                                Err(failure) => {
                                    if let Some(cycle_usage) = failure.usage {
                                        update_context_usage_anchor(
                                            &mut context_usage_anchor,
                                            cycle_usage,
                                            anchored_messages,
                                        );
                                        accumulate_usage(&mut usage, cycle_usage);
                                    }
                                }
                            }
                            if emit(client, RunEvent::CycleInterrupted).await.is_err() {
                                return (client_failure(), usage);
                            }
                            checkpoint = match super::messages::append_batches(
                                &self.store,
                                prepared,
                                client,
                                cancellation,
                                checkpoint,
                                std::mem::take(&mut pending_insertions),
                            )
                            .await
                            {
                                Ok((checkpoint, _)) => checkpoint,
                                Err(outcome) => return (outcome, usage),
                            };
                            checkpoint = match super::messages::append_batches(
                                &self.store,
                                prepared,
                                client,
                                cancellation,
                                checkpoint,
                                vec![interruption],
                            )
                            .await
                            {
                                Ok((checkpoint, _)) => checkpoint,
                                Err(outcome) => return (outcome, usage),
                            };
                            continue 'model;
                        },
                        result = &mut cycle => break result,
                    }
                };
                match cycle {
                    Ok(cycle) => {
                        // 这一轮模型调用成了：当前溢出 episode 到此结束，阶梯计数回到
                        // 起点（`OverflowEpisode::model_call_succeeded`）。
                        overflow.model_call_succeeded();
                        tool_pruned_since_success = false;
                        if prepared.action == RunAction::Compact
                            && cycle.calls.is_empty()
                            && !manual_summary_detail_retry
                            && super::compaction::summary_needs_expansion(
                                &cycle.text,
                                minimum_summary_chars,
                            )
                        {
                            if let Some(cycle_usage) = cycle.usage {
                                update_context_usage_anchor(
                                    &mut context_usage_anchor,
                                    cycle_usage,
                                    anchored_messages,
                                );
                                accumulate_usage(&mut usage, cycle_usage);
                            }
                            manual_short_summary = Some(cycle.text.trim().to_string());
                            manual_summary_detail_retry = true;
                            request.prompt.instructions = format!(
                                "{}{}",
                                super::compaction::instructions(),
                                super::compaction::detail_retry_instructions(minimum_summary_chars)
                            );
                            if let Some(target) = &summary_target {
                                let compacted = super::compaction::compaction_history(
                                    request.history.clone(),
                                    &super::compaction::SummaryInput {
                                        context_window: target.context_window,
                                        output_tokens: target.output_tokens,
                                        prompt_tokens: crate::model::estimate_context_tokens(
                                            &request.prompt,
                                            &[],
                                        ),
                                        calibration: manual_calibration,
                                    },
                                    &compaction_settings,
                                );
                                if !compacted.is_empty() {
                                    request.history = compacted;
                                }
                            }
                            tracing::warn!(
                                summary_chars = cycle.text.chars().count(),
                                minimum_summary_chars,
                                "explicit compaction summary was too short; regenerating once"
                            );
                            continue 'attempt;
                        }
                        break 'attempt cycle;
                    }
                    Err(cycle_failure) => {
                        if let Some(cycle_usage) = cycle_failure.usage {
                            update_context_usage_anchor(
                                &mut context_usage_anchor,
                                cycle_usage,
                                anchored_messages,
                            );
                            accumulate_usage(&mut usage, cycle_usage);
                        }
                        if cancellation.is_cancelled() {
                            let _ = emit(client, RunEvent::CycleInterrupted).await;
                            return (RunOutcome::Cancelled, usage);
                        }
                        // The estimate that cleared the compaction check can
                        // still land over the real limit: it trails the
                        // provider's own count by whatever the request adds
                        // after the anchor was taken, and CJK-heavy content is
                        // counted far lower by the estimator than by the
                        // provider. The provider is the authority, so treat its
                        // refusal as the trigger the estimate missed. Without
                        // this a conversation that crosses the line is wedged:
                        // every retry rebuilds the same prompt and gets the
                        // same refusal.
                        let window_exhausted = exhausted_context_window(
                            &cycle_failure.failure,
                            cycle_failure.usage.as_ref(),
                            super::compaction::input_budget(&compaction_run, &compaction_settings),
                        );
                        let overflow_retention = overflow.retention();
                        // A provider error whose reported input usage already
                        // reached the budget is an overflow even when its prose
                        // matches none of the known phrases: some gateways wrap
                        // or translate the upstream message.
                        let provider_refusal = matches!(
                            &cycle_failure.failure,
                            RunFailure::Provider(message)
                                if super::compaction::is_context_overflow(message.message())
                        );
                        let usage_exhausted =
                            matches!(&cycle_failure.failure, RunFailure::Provider(_))
                                && cycle_failure
                                    .usage
                                    .as_ref()
                                    .and_then(|usage| {
                                        usage.context_input_tokens.or(usage.input_tokens)
                                    })
                                    .is_some_and(|tokens| {
                                        super::compaction::input_budget(
                                            &compaction_run,
                                            &compaction_settings,
                                        )
                                        .is_some_and(|budget| tokens >= budget)
                                    });
                        let overflow_refusal = prepared.action != RunAction::Compact
                            && (window_exhausted || provider_refusal || usage_exhausted);
                        // The provider is the authority on the real window; a
                        // refused prompt often carries it as prose. Learning it
                        // for this run keeps the next budget honest when the
                        // configured window was larger than the provider's.
                        // Only real overflow evidence may teach a window: an
                        // output-cap or unrelated 400 also contains limits, and
                        // adopting one as the context window would shrink every
                        // later compaction budget.
                        learn_provider_window(
                            &mut compaction_run,
                            overflow_refusal,
                            &cycle_failure.failure,
                        );
                        if let Some(retention) = overflow_retention.filter(|_| {
                            overflow_refusal && Self::can_overflow_compact(&cycle_failure)
                        }) {
                            tracing::warn!(
                                provider_call_index,
                                checkpoint_id = checkpoint.0,
                                keep_recent_turns = retention == super::compaction::Retention::Window,
                                window_exhausted,
                                usage_exhausted,
                                "provider rejected the prompt as over-limit; compacting and retrying"
                            );
                            overflow.provider_refused();
                            checkpoint = match super::messages::append_batches(
                                &self.store,
                                prepared,
                                client,
                                cancellation,
                                checkpoint,
                                std::mem::take(&mut pending_insertions),
                            )
                            .await
                            {
                                Ok((checkpoint, _)) => checkpoint,
                                Err(outcome) => return (outcome, usage),
                            };
                            let messages = match client.history.load(&self.store, checkpoint).await
                            {
                                Ok(messages) => messages,
                                Err(error) => return (RunOutcome::Failed(error.into()), usage),
                            };
                            let calibration = match crate::model::project_messages(&messages) {
                                Ok(history) => super::compaction::estimate_calibration(
                                    &compaction_run,
                                    &history,
                                    context_usage_anchor,
                                ),
                                Err(error) => {
                                    return (RunOutcome::Failed(error.into()), usage);
                                }
                            };
                            match self
                                .auto_compact(CompactionRequest {
                                    prepared: &compaction_run,
                                    checkpoint,
                                    messages: &messages,
                                    client: &mut *client,
                                    cancellation,
                                    retention,
                                    calibration,
                                    settings: &compaction_settings,
                                    trigger: "context-overflow",
                                    estimated_tokens: None,
                                    accounted_tool_results: &accounted_tool_results,
                                })
                                .await
                            {
                                Ok((next_checkpoint, compaction_usage)) => {
                                    checkpoint = next_checkpoint;
                                    context_usage_anchor = None;
                                    if let Some(compaction_usage) = compaction_usage {
                                        accumulate_usage(&mut usage, compaction_usage);
                                    }
                                    continue 'model;
                                }
                                Err(outcome) => return (outcome, usage),
                            }
                        }
                        if !should_retry(&cycle_failure, retries) {
                            if manual_short_summary.is_some()
                                && prepared.action == RunAction::Compact
                                && matches!(
                                    &cycle_failure.failure,
                                    RunFailure::Provider(_) | RunFailure::Truncated(_)
                                )
                            {
                                tracing::warn!(
                                    provider_call_index,
                                    retries,
                                    "detailed summary retry failed; keeping the first valid summary"
                                );
                                break 'attempt ModelCycleResult {
                                    model_call_id: format!(
                                        "{}:summary-detail-fallback",
                                        prepared.run_id
                                    ),
                                    text: manual_short_summary.clone().unwrap_or_default(),
                                    reasoning: String::new(),
                                    replay_state: None,
                                    calls: Vec::new(),
                                    usage: None,
                                    finish_reason: FinishReason::Stop,
                                };
                            }
                            if Self::can_auto_continue_pure_reasoning(
                                &prepared.action,
                                auto_continues,
                                &cycle_failure,
                                overflow_refusal,
                                compaction_run.model.context_window_tokens,
                                estimated_input_tokens,
                            ) {
                                auto_continues += 1;
                                tracing::info!(
                                    run_id = %prepared.run_id,
                                    provider_call_index,
                                    auto_continues,
                                    max_auto_continues = MAX_AUTO_CONTINUES,
                                    "pure-reasoning response stopped at length limit; persisting partial reasoning and auto-continuing"
                                );
                                checkpoint = match self
                                    .persist_auto_continue_turn(
                                        prepared,
                                        checkpoint,
                                        client,
                                        cancellation,
                                        &cycle_failure,
                                        provider_call_index,
                                        std::mem::take(&mut pending_insertions),
                                    )
                                    .await
                                {
                                    Ok(next) => next,
                                    Err(outcome) => return (outcome, usage),
                                };
                                continue 'model;
                            }
                            let message = failure_message(&cycle_failure.failure);
                            tracing::error!(
                                provider_call_index,
                                retries,
                                max_retries = super::model_retry::MAX_MODEL_RETRIES,
                                checkpoint_id = checkpoint.0,
                                %message,
                                "model call failed for good; ending the run"
                            );
                            // 上游彻底失败是用户最容易看到的那类报错，抓一份现场：
                            // 里面有系统代理指纹、Cursor 的代理配置与当时的日志尾部。
                            crate::diagnostics::capture(
                                "model_call_failed",
                                serde_json::json!({
                                    "provider_call_index": provider_call_index,
                                    "attempts": retries + 1,
                                    "retryable": cycle_failure.retryable,
                                    "category": cycle_failure.failure.category(),
                                    "checkpoint_id": checkpoint.0,
                                    "message": message,
                                }),
                            );
                            // 口径（2026-10-16 裁定，按默认口径落地）：已经流给客户端的
                            // 半段回答**不丢**。`max_tokens` 截断、流中断等任何不能重试的
                            // 失败都把这半段落成 assistant 消息：用户已经看到它，服务端历史
                            // 也要与之一致——否则下一轮模型看到的是一轮"什么都没发生"。
                            // 落库之后仍按失败收尾（客户端据此知道这轮没有正常结束）。
                            if Self::has_persisted_partial(&cycle_failure) {
                                if let Err(outcome) = self
                                    .persist_truncated_assistant(
                                        prepared,
                                        checkpoint,
                                        client,
                                        cancellation,
                                        &cycle_failure,
                                        provider_call_index,
                                    )
                                    .await
                                {
                                    return (outcome, usage);
                                }
                            }
                            return (RunOutcome::Failed(cycle_failure.failure), usage);
                        }
                        retries += 1;
                        let message = failure_message(&cycle_failure.failure);
                        tracing::warn!(
                            provider_call_index,
                            retries,
                            max_retries = super::model_retry::MAX_MODEL_RETRIES,
                            delay_ms = MODEL_RETRY_DELAY.as_millis() as u64,
                            %message,
                            checkpoint_id = checkpoint.0,
                            "model attempt failed; retrying from current checkpoint"
                        );
                        if emit(
                            client,
                            RunEvent::ModelAttemptFailed {
                                attempt: retries,
                                message,
                            },
                        )
                        .await
                        .is_err()
                        {
                            return (client_failure(), usage);
                        }

                        let delay = tokio::time::sleep(MODEL_RETRY_DELAY);
                        tokio::pin!(delay);
                        loop {
                            tokio::select! {
                                biased;
                                command = client.commands.recv() => {
                                    let interruption = match command {
                                        Some(RunCommand::InsertMessages(insertion)) => {
                                            pending_insertions.push(insertion);
                                            continue;
                                        }
                                        Some(RunCommand::BreakMessages(messages)) => messages,
                                        Some(RunCommand::Cancel) => {
                                            let _ = emit(client, RunEvent::CycleInterrupted).await;
                                            return (RunOutcome::Cancelled, usage);
                                        }
                                        Some(RunCommand::ToolResult(result)) => {
                                            if late_tool_result(&result, &accounted_tool_results) {
                                                continue;
                                            }
                                            return (
                                                RunOutcome::Failed(RunFailure::Protocol(
                                                    "received a tool result while waiting to retry the model".into(),
                                                )),
                                                usage,
                                            );
                                        }
                                        None => return (client_failure(), usage),
                                    };
                                    if emit(client, RunEvent::CycleInterrupted).await.is_err() {
                                        return (client_failure(), usage);
                                    }
                                    checkpoint = match super::messages::append_batches(
                                        &self.store,
                                        prepared,
                                        client,
                                        cancellation,
                                        checkpoint,
                                        std::mem::take(&mut pending_insertions),
                                    )
                                    .await
                                    {
                                        Ok((checkpoint, _)) => checkpoint,
                                        Err(outcome) => return (outcome, usage),
                                    };
                                    checkpoint = match super::messages::append_batches(
                                        &self.store,
                                        prepared,
                                        client,
                                        cancellation,
                                        checkpoint,
                                        vec![interruption],
                                    )
                                    .await
                                    {
                                        Ok((checkpoint, _)) => checkpoint,
                                        Err(outcome) => return (outcome, usage),
                                    };
                                    continue 'model;
                                }
                                _ = cancellation.cancelled() => {
                                    let _ = emit(client, RunEvent::CycleInterrupted).await;
                                    return (RunOutcome::Cancelled, usage);
                                }
                                _ = &mut delay => break,
                            }
                        }
                    }
                }
            };
            if !cycle.text.trim().is_empty() || !cycle.calls.is_empty() {
                auto_continues = 0;
                stop_auto_continues = 0;
            }
            if let Some(cycle_usage) = cycle.usage {
                update_context_usage_anchor(
                    &mut context_usage_anchor,
                    cycle_usage,
                    anchored_messages,
                );
                accumulate_usage(&mut usage, cycle_usage);
            }

            if prepared.action == RunAction::Compact {
                if !cycle.calls.is_empty() {
                    return (
                        RunOutcome::Failed(RunFailure::Protocol(
                            "compaction model returned tool calls".into(),
                        )),
                        usage,
                    );
                }
                let summary = cycle.text.trim().to_string();
                let summary = if summary.is_empty() {
                    if let Some(short_summary) = manual_short_summary.as_deref() {
                        short_summary.to_string()
                    } else {
                        return (
                            RunOutcome::Failed(RunFailure::Protocol(
                                "compaction model returned an empty summary".into(),
                            )),
                            usage,
                        );
                    }
                } else {
                    summary
                };
                let summary = if super::compaction::summary_needs_expansion(
                    &summary,
                    minimum_summary_chars,
                ) {
                    tracing::warn!(
                        summary_chars = summary.chars().count(),
                        minimum_summary_chars,
                        "explicit compaction summary is still short; added exact recent entries"
                    );
                    super::compaction::short_summary_addendum(&summary, &messages)
                } else if let Err(problem) = super::compaction::validate_handover(
                    &summary,
                    &super::compaction::handover_context(&messages),
                ) {
                    tracing::warn!(
                        %problem,
                        "explicit compaction handover failed the structure contract; added exact recent entries"
                    );
                    super::compaction::short_summary_addendum(&summary, &messages)
                } else {
                    summary
                };
                if emit(client, RunEvent::TextDelta(summary.clone()))
                    .await
                    .is_err()
                {
                    return (client_failure(), usage);
                }
                let summary =
                    super::compaction::carry_forward_summary(previous_summary.as_deref(), &summary);
                let summary = super::compaction::fit_summary_slot_to_tokens(
                    &summary,
                    super::compaction::summary_slot_token_budget(
                        &compaction_run,
                        manual_calibration,
                        &compaction_settings,
                    ),
                );
                let event_id = format!("summary:{}", prepared.run_id);
                let summary = super::compaction::with_context_anchors(&summary, &messages);
                let summary = super::compaction::with_exact_evidence(&summary, &messages);
                let archive = crate::model::archive_compaction_history(
                    &prepared.conversation_id.to_string(),
                    &prepared.run_id.to_string(),
                    &messages,
                );
                let summary = super::compaction::with_archive_anchor(&summary, archive.as_deref());
                let summary_message = super::compaction::summary_message(&event_id, &summary);
                let summary_message_id = summary_message.message_id.clone();
                let replacement = match super::compaction::replacement(
                    &compaction_run,
                    &messages,
                    summary_message,
                    super::compaction::Retention::Window,
                    manual_calibration,
                    &compaction_settings,
                ) {
                    Ok(replacement) => replacement,
                    Err(error) => return (RunOutcome::Failed(error.into()), usage),
                };
                checkpoint = match self
                    .store
                    .replace_checkpoint(
                        &prepared.conversation_id,
                        &prepared.run_id,
                        checkpoint,
                        &replacement,
                    )
                    .await
                {
                    Ok(checkpoint) => checkpoint,
                    Err(error) => return (RunOutcome::Failed(error.into()), usage),
                };
                let (barrier, ready) = CommitBarrier::before_continue();
                if emit(
                    client,
                    RunEvent::MessagesCommitted(MessagesCommitted {
                        checkpoint_id: checkpoint,
                        tool_round_version: 0,
                        cause: CommitCause::Compaction {
                            summary,
                            summary_message_id,
                        },
                        barrier,
                    }),
                )
                .await
                .is_err()
                {
                    return (client_failure(), usage);
                }
                if let Err(outcome) = wait_for_state_ready(ready, cancellation).await {
                    return (outcome, usage);
                }
                if !pending_insertions.is_empty() {
                    checkpoint = match super::messages::append_batches(
                        &self.store,
                        prepared,
                        client,
                        cancellation,
                        checkpoint,
                        pending_insertions,
                    )
                    .await
                    {
                        Ok((next, _)) => next,
                        Err(outcome) => return (outcome, usage),
                    };
                }
                client.phase.begin_finalizing();
                let closing_insertions = match super::messages::drain_accepted(client) {
                    Ok(insertions) => insertions,
                    Err(outcome) => return (outcome, usage),
                };
                if !closing_insertions.is_empty() {
                    let (next, inserted) = match super::messages::append_batches(
                        &self.store,
                        prepared,
                        client,
                        cancellation,
                        checkpoint,
                        closing_insertions,
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(outcome) => return (outcome, usage),
                    };
                    checkpoint = next;
                    if inserted {
                        let (barrier, ready) = CommitBarrier::before_continue();
                        if emit(
                            client,
                            RunEvent::MessagesCommitted(MessagesCommitted {
                                checkpoint_id: checkpoint,
                                tool_round_version: 0,
                                cause: CommitCause::RuntimeEvent {
                                    event_id: format!("closing-insertions:{checkpoint}"),
                                },
                                barrier,
                            }),
                        )
                        .await
                        .is_err()
                        {
                            return (client_failure(), usage);
                        }
                        if let Err(outcome) = wait_for_state_ready(ready, cancellation).await {
                            return (outcome, usage);
                        }
                    }
                }
                return (RunOutcome::Completed, usage);
            }

            if cycle.calls.is_empty() {
                if pending_insertions.is_empty()
                    && Self::can_auto_continue_pure_reasoning_stop(
                        &prepared.action,
                        stop_auto_continues,
                        &cycle,
                        compaction_run.model.context_window_tokens,
                        estimated_input_tokens,
                    )
                    && !self.has_background_work(prepared).await
                {
                    stop_auto_continues += 1;
                    tracing::warn!(
                        run_id = %prepared.run_id,
                        provider_call_index,
                        stop_auto_continues,
                        max_stop_auto_continues = MAX_STOP_AUTO_CONTINUES,
                        "model returned pure reasoning with Stop finish reason; persisting reasoning and auto-continuing once"
                    );
                    checkpoint = match self
                        .persist_auto_continue_parts(
                            prepared,
                            checkpoint,
                            client,
                            cancellation,
                            &cycle.text,
                            &cycle.reasoning,
                            &cycle.replay_state,
                            AUTO_CONTINUE_STOP_PROMPT,
                            provider_call_index,
                            Vec::new(),
                        )
                        .await
                    {
                        Ok(next) => next,
                        Err(outcome) => return (outcome, usage),
                    };
                    continue 'model;
                }
                let assistant = CanonicalMessage {
                    message_id: format!("{}:assistant:{provider_call_index}", prepared.run_id),
                    role: Role::Assistant,
                    origin: Origin::Assistant,
                    content: MessageContent::Assistant {
                        text: cycle.text,
                        thinking: cycle.reasoning,
                        tool_round_id: None,
                        replay_state: cycle.replay_state,
                        tool_calls: Vec::new(),
                    },
                    runtime_event_id: None,
                };
                checkpoint = match self
                    .store
                    .append_checkpoint(
                        &prepared.conversation_id,
                        &prepared.run_id,
                        checkpoint,
                        &[assistant],
                    )
                    .await
                {
                    Ok(checkpoint) => checkpoint,
                    Err(error) => return (RunOutcome::Failed(error.into()), usage),
                };
                if !pending_insertions.is_empty() {
                    let inserted = match super::messages::append_batches(
                        &self.store,
                        prepared,
                        client,
                        cancellation,
                        checkpoint,
                        pending_insertions,
                    )
                    .await
                    {
                        Ok((next, inserted)) => {
                            checkpoint = next;
                            inserted
                        }
                        Err(outcome) => return (outcome, usage),
                    };
                    if inserted {
                        continue 'model;
                    }
                }
                // 还有后台子代理在跑：这一轮先不收尾。父轮挂在这里等它们的完成消息
                // 被投递进来（InsertMessages），写进历史后回到模型循环继续干活。
                if self.has_background_work(prepared).await {
                    let mut waiting = Vec::new();
                    match self
                        .await_background_subagents(
                            prepared,
                            client,
                            cancellation,
                            &mut checkpoint,
                            &mut waiting,
                        )
                        .await
                    {
                        Ok(BackgroundWait::Continued) => continue 'model,
                        Ok(BackgroundWait::Drained) => {}
                        Err(outcome) => return (outcome, usage),
                    }
                }
                client.phase.begin_finalizing();
                let closing_insertions = match super::messages::drain_accepted(client) {
                    Ok(insertions) => insertions,
                    Err(outcome) => return (outcome, usage),
                };
                if !closing_insertions.is_empty() {
                    let (next, inserted) = match super::messages::append_batches(
                        &self.store,
                        prepared,
                        client,
                        cancellation,
                        checkpoint,
                        closing_insertions,
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(outcome) => return (outcome, usage),
                    };
                    checkpoint = next;
                    if inserted {
                        client.phase.resume_running();
                        continue 'model;
                    }
                }
                let (barrier, ready) = CommitBarrier::before_continue();
                if emit(
                    client,
                    RunEvent::MessagesCommitted(MessagesCommitted {
                        checkpoint_id: checkpoint,
                        tool_round_version: 0,
                        cause: CommitCause::FinalTurn,
                        barrier,
                    }),
                )
                .await
                .is_err()
                {
                    return (client_failure(), usage);
                }
                if let Err(outcome) = wait_for_state_ready(ready, cancellation).await {
                    return (outcome, usage);
                }
                return (RunOutcome::Completed, usage);
            }

            let round_id =
                ToolRoundId::new(format!("{}:round:{provider_call_index}", prepared.run_id));
            checkpoint = match super::tool_round::execute(
                &self.store,
                prepared,
                client,
                cancellation,
                checkpoint,
                super::tool_round::ToolRound {
                    id: round_id,
                    assistant: ToolRoundAssistant {
                        text: cycle.text,
                        thinking: cycle.reasoning,
                        model_call_id: cycle.model_call_id,
                        replay_state: cycle.replay_state,
                    },
                    calls: cycle.calls,
                    recovered_started_at_ms: None,
                },
                pending_insertions,
                &mut accounted_tool_results,
            )
            .await
            {
                Ok(checkpoint) => checkpoint,
                Err(outcome) => return (outcome, usage),
            };
        }
    }

    /// 这个 run 还有在跑的后台子代理吗。
    ///
    /// 查库失败按"没有"处理：宁可早收尾（完成通知会排进父会话的 pending，用户下次
    /// 开口时看到），也不能因为一次查询失败把父轮挂到空闲阈值或等待上限。
    /// 但失败必须留痕——这条路径过去连日志都没有，收尾早了完全看不出为什么。
    async fn has_background_work(&self, prepared: &PreparedRun) -> bool {
        match self
            .store
            .has_running_background_subagents(&prepared.run_id)
            .await
        {
            Ok(running) => running,
            Err(error) => {
                tracing::warn!(
                    run_id = %prepared.run_id,
                    conversation_id = %prepared.conversation_id,
                    %error,
                    "failed to check for running background subagents; finishing this turn now"
                );
                false
            }
        }
    }

    fn has_persisted_partial(failure: &ModelCycleFailure) -> bool {
        !failure.partial_text.trim().is_empty()
            || !failure.partial_reasoning.trim().is_empty()
            || failure.replay_state.is_some()
    }

    /// 已流出的完整工具调用必须先结算，不能直接压缩后继续模型调用：
    /// 压缩替换历史后客户端回报的工具结果会撞上 "model was running"，整轮判死。
    fn can_overflow_compact(failure: &ModelCycleFailure) -> bool {
        failure.partial_calls.is_empty()
    }

    fn supports_pure_reasoning_replay(provider_kind: &str) -> bool {
        matches!(
            provider_kind,
            "openai_responses" | "anthropic" | "claude-code"
        )
    }

    fn can_auto_continue_pure_reasoning(
        action: &RunAction,
        auto_continues: u32,
        cycle_failure: &ModelCycleFailure,
        overflow_refusal: bool,
        context_window_tokens: Option<u64>,
        estimated_input_tokens: u64,
    ) -> bool {
        if matches!(action, RunAction::Compact)
            || auto_continues >= MAX_AUTO_CONTINUES
            || overflow_refusal
            || !matches!(cycle_failure.failure, RunFailure::Truncated(_))
            || !cycle_failure.partial_text.trim().is_empty()
            || !cycle_failure.partial_calls.is_empty()
        {
            return false;
        }
        let Some(replay_state) = cycle_failure.replay_state.as_ref() else {
            return false;
        };
        if !Self::supports_pure_reasoning_replay(&replay_state.provider_kind) {
            return false;
        }
        if let Some(window) = context_window_tokens.filter(|window| *window > 0) {
            let input_used = cycle_failure
                .usage
                .as_ref()
                .and_then(|usage| usage.context_input_tokens.or(usage.input_tokens))
                .unwrap_or(estimated_input_tokens);
            let generated_used = cycle_failure.usage.as_ref().map_or(0, |usage| {
                usage
                    .output_tokens
                    .unwrap_or(0)
                    .max(usage.reasoning_tokens.unwrap_or(0))
            });
            let total_used = input_used.saturating_add(generated_used);
            if total_used.saturating_mul(100)
                >= window.saturating_mul(AUTO_CONTINUE_MAX_CONTEXT_PERCENT)
            {
                return false;
            }
        }
        true
    }

    fn can_auto_continue_pure_reasoning_stop(
        action: &RunAction,
        stop_auto_continues: u32,
        cycle: &ModelCycleResult,
        context_window_tokens: Option<u64>,
        estimated_input_tokens: u64,
    ) -> bool {
        if matches!(action, RunAction::Compact)
            || stop_auto_continues >= MAX_STOP_AUTO_CONTINUES
            || cycle.finish_reason != FinishReason::Stop
            || cycle.reasoning.trim().is_empty()
            || !cycle.text.trim().is_empty()
            || !cycle.calls.is_empty()
        {
            return false;
        }
        let Some(replay_state) = cycle.replay_state.as_ref() else {
            return false;
        };
        if !Self::supports_pure_reasoning_replay(&replay_state.provider_kind) {
            return false;
        }
        if let Some(window) = context_window_tokens.filter(|window| *window > 0) {
            let input_used = cycle
                .usage
                .as_ref()
                .and_then(|usage| usage.context_input_tokens.or(usage.input_tokens))
                .unwrap_or(estimated_input_tokens);
            let generated_used = cycle.usage.as_ref().map_or(0, |usage| {
                usage
                    .output_tokens
                    .unwrap_or(0)
                    .max(usage.reasoning_tokens.unwrap_or(0))
            });
            let total_used = input_used.saturating_add(generated_used);
            if total_used.saturating_mul(100)
                >= window.saturating_mul(AUTO_CONTINUE_MAX_CONTEXT_PERCENT)
            {
                return false;
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    async fn persist_auto_continue_turn(
        &self,
        prepared: &PreparedRun,
        checkpoint: crate::model::CheckpointId,
        client: &mut RunPort,
        cancellation: &CancellationToken,
        cycle_failure: &ModelCycleFailure,
        provider_call_index: u64,
        pending_insertions: Vec<MessageBatch>,
    ) -> Result<crate::model::CheckpointId, RunOutcome> {
        self.persist_auto_continue_parts(
            prepared,
            checkpoint,
            client,
            cancellation,
            &cycle_failure.partial_text,
            &cycle_failure.partial_reasoning,
            &cycle_failure.replay_state,
            AUTO_CONTINUE_PROMPT,
            provider_call_index,
            pending_insertions,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn persist_auto_continue_parts(
        &self,
        prepared: &PreparedRun,
        checkpoint: crate::model::CheckpointId,
        client: &mut RunPort,
        cancellation: &CancellationToken,
        text: &str,
        reasoning: &str,
        replay_state: &Option<crate::model::ProviderReplayState>,
        prompt_text: &str,
        provider_call_index: u64,
        pending_insertions: Vec<MessageBatch>,
    ) -> Result<crate::model::CheckpointId, RunOutcome> {
        let assistant = CanonicalMessage {
            message_id: format!("{}:assistant:{provider_call_index}", prepared.run_id),
            role: Role::Assistant,
            origin: Origin::Assistant,
            content: MessageContent::Assistant {
                text: text.to_owned(),
                thinking: reasoning.to_owned(),
                tool_round_id: None,
                replay_state: replay_state.clone(),
                tool_calls: Vec::new(),
            },
            runtime_event_id: None,
        };
        let event_id = format!("auto-continue:{}:{provider_call_index}", prepared.run_id);
        let mut prompt = CanonicalMessage::text(
            format!("runtime:{event_id}"),
            Role::User,
            Origin::Runtime,
            prompt_text,
        );
        prompt.runtime_event_id = Some(event_id);
        let mut checkpoint = self
            .store
            .append_checkpoint(
                &prepared.conversation_id,
                &prepared.run_id,
                checkpoint,
                &[assistant, prompt],
            )
            .await
            .map_err(|error| RunOutcome::Failed(error.into()))?;
        let (barrier, ready) = CommitBarrier::before_continue();
        emit(
            client,
            RunEvent::MessagesCommitted(MessagesCommitted {
                checkpoint_id: checkpoint,
                tool_round_version: 0,
                cause: CommitCause::RuntimeEvent {
                    event_id: format!("auto-continue:{provider_call_index}"),
                },
                barrier,
            }),
        )
        .await
        .map_err(|_| client_failure())?;
        wait_for_state_ready(ready, cancellation).await?;
        if !pending_insertions.is_empty() {
            checkpoint = super::messages::append_batches(
                &self.store,
                prepared,
                client,
                cancellation,
                checkpoint,
                pending_insertions,
            )
            .await?
            .0;
        }
        Ok(checkpoint)
    }

    /// 把被 `max_tokens` 截断的半段回答落成 assistant 消息，并推一次终态。
    ///
    /// 口径（按默认口径落地）：截断不丢文本。已经流给客户端的半段回答要进服务端历史，
    /// 下一轮模型看到的就是用户看到的那一段；提交用 `FinalTurn`——这条消息正是刚生成的
    /// assistant（`checkpoint::worker::build_final` 把最后一条当新消息），与正常收尾同形。
    /// 提交完成后调用方仍按失败收尾：客户端要能看出这一轮没有正常结束，
    /// 而不是正常结束。
    async fn persist_truncated_assistant(
        &self,
        prepared: &PreparedRun,
        checkpoint: crate::model::CheckpointId,
        client: &mut RunPort,
        cancellation: &CancellationToken,
        cycle_failure: &ModelCycleFailure,
        provider_call_index: u64,
    ) -> Result<(), RunOutcome> {
        // 压缩摘要的正文客户端从未看到，也不是普通 assistant 轮；把它落进真实会话
        // 会留下一条半截摘要，下一轮压缩还会把它计入。压缩失败就走失败收尾。
        if prepared.action == RunAction::Compact {
            tracing::warn!(
                run_id = %prepared.run_id,
                provider_call_index,
                "compaction output was truncated; discarding the partial summary"
            );
            return Ok(());
        }
        let message = CanonicalMessage {
            // 与正常收尾同一条身份规则：同一次 provider 调用只可能产出一条 assistant。
            message_id: format!("{}:assistant:{provider_call_index}", prepared.run_id),
            role: Role::Assistant,
            origin: Origin::Assistant,
            content: MessageContent::Assistant {
                text: cycle_failure.partial_text.clone(),
                thinking: cycle_failure.partial_reasoning.clone(),
                tool_round_id: None,
                replay_state: cycle_failure.replay_state.clone(),
                tool_calls: Vec::new(),
            },
            runtime_event_id: None,
        };
        let next = self
            .store
            .append_checkpoint(
                &prepared.conversation_id,
                &prepared.run_id,
                checkpoint,
                &[message],
            )
            .await
            .map_err(|error| RunOutcome::Failed(error.into()))?;
        tracing::warn!(
            run_id = %prepared.run_id,
            conversation_id = %prepared.conversation_id,
            provider_call_index,
            characters = cycle_failure.partial_text.chars().count(),
            thinking_chars = cycle_failure.partial_reasoning.chars().count(),
            has_replay_state = cycle_failure.replay_state.is_some(),
            "persisted the partial assistant message before ending the run"
        );
        let (barrier, ready) = CommitBarrier::before_continue();
        emit(
            client,
            RunEvent::MessagesCommitted(MessagesCommitted {
                checkpoint_id: next,
                tool_round_version: 0,
                cause: CommitCause::FinalTurn,
                barrier,
            }),
        )
        .await
        .map_err(|_| client_failure())?;
        wait_for_state_ready(ready, cancellation).await
    }

    /// 收尾前等后台子代理：父轮停在这里，等它们的完成消息被投递进来。
    ///
    /// 消息由上层（子代理运行结束时的唤醒）通过 `InsertMessages` 投进这条运行；
    /// 写进历史后回到模型循环，父代就带着子代理的结果继续工作。等不到也有两条出路：
    /// 子运行都结束了、或子代理长时间没有活动/到了等待上限——都按"没有后台活"收尾，
    /// 最坏情况等于没有这个特性。等待期间按 `heartbeat` 发保活帧，避免长等被客户端
    /// 或中间代理当成静默连接断开。
    async fn await_background_subagents(
        &self,
        prepared: &PreparedRun,
        client: &mut RunPort,
        cancellation: &CancellationToken,
        checkpoint: &mut crate::model::CheckpointId,
        pending: &mut Vec<MessageBatch>,
    ) -> Result<BackgroundWait, RunOutcome> {
        let policy = self.background_wait.clone();
        let started_at_ms = crate::store::now_ms();
        let waiting_since = tokio::time::Instant::now();
        let mut next_heartbeat = waiting_since + policy.heartbeat;
        let mut next_progress = waiting_since + policy.progress_log;
        let mut drained_since: Option<tokio::time::Instant> = None;
        tracing::info!(
            conversation_id = %prepared.conversation_id,
            run_id = %prepared.run_id,
            idle_timeout_secs = policy.idle_timeout.as_secs(),
            ceiling_secs = policy.ceiling.as_secs(),
            "parent turn is waiting for background subagents"
        );
        loop {
            if !pending.is_empty() {
                let batches = std::mem::take(pending);
                let (next, inserted) = super::messages::append_batches(
                    &self.store,
                    prepared,
                    client,
                    cancellation,
                    *checkpoint,
                    batches,
                )
                .await?;
                *checkpoint = next;
                if inserted {
                    return Ok(BackgroundWait::Continued);
                }
            }
            let activity = self
                .store
                .background_subagent_activity(&prepared.run_id)
                .await;
            let now_ms = crate::store::now_ms();
            let mut last_activity_ms = None;
            match activity {
                Ok(Some(last_activity)) => {
                    drained_since = None;
                    last_activity_ms = Some(last_activity);
                    if background_wait_expired(&policy, now_ms, last_activity, started_at_ms) {
                        let ceiling_reached =
                            now_ms.saturating_sub(started_at_ms) >= duration_ms(policy.ceiling);
                        if ceiling_reached {
                            tracing::warn!(
                                conversation_id = %prepared.conversation_id,
                                run_id = %prepared.run_id,
                                reason = "ceiling",
                                waited_secs = now_ms.saturating_sub(started_at_ms) / 1000,
                                last_activity_age_secs =
                                    now_ms.saturating_sub(last_activity) / 1000,
                                ceiling_secs = policy.ceiling.as_secs(),
                                "background subagents reached the absolute wait ceiling; ending the turn"
                            );
                        } else {
                            tracing::warn!(
                                conversation_id = %prepared.conversation_id,
                                run_id = %prepared.run_id,
                                reason = "idle",
                                last_activity_age_secs =
                                    now_ms.saturating_sub(last_activity) / 1000,
                                idle_timeout_secs = policy.idle_timeout.as_secs(),
                                "background subagents have been idle too long; ending the turn"
                            );
                        }
                        return Ok(BackgroundWait::Drained);
                    }
                    tracing::debug!(
                        run_id = %prepared.run_id,
                        last_activity_age_secs = now_ms.saturating_sub(last_activity) / 1000,
                        "background wait check"
                    );
                }
                Ok(None) => {
                    // 子代理的 run 落成终态、与它的完成消息投到我们这儿之间有一个很短的
                    // 窗口；直接收尾会把那条消息留到父会话的下一轮，所以先宽限一瞬。
                    let since = *drained_since.get_or_insert_with(tokio::time::Instant::now);
                    if since.elapsed() >= policy.completion_grace {
                        return Ok(BackgroundWait::Drained);
                    }
                    tracing::debug!(
                        run_id = %prepared.run_id,
                        "background wait check: no running subagents, waiting for the completion message"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        run_id = %prepared.run_id,
                        %error,
                        "failed to check background subagent activity; ending the turn"
                    );
                    return Ok(BackgroundWait::Drained);
                }
            }
            let now = tokio::time::Instant::now();
            if now >= next_progress {
                tracing::info!(
                    conversation_id = %prepared.conversation_id,
                    run_id = %prepared.run_id,
                    last_activity_age_secs = last_activity_ms
                        .map(|last_activity| now_ms.saturating_sub(last_activity) / 1000)
                        .unwrap_or(0),
                    waited_secs = now_ms.saturating_sub(started_at_ms) / 1000,
                    "parent turn is still waiting for background subagents"
                );
                next_progress = now + policy.progress_log;
            }
            if now >= next_heartbeat {
                if emit(client, RunEvent::Heartbeat).await.is_err() {
                    return Err(client_failure());
                }
                next_heartbeat = now + policy.heartbeat;
            }
            let wait = match drained_since {
                Some(since) => policy.completion_grace.saturating_sub(since.elapsed()),
                None => policy.poll,
            };
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    let _ = emit(client, RunEvent::CycleInterrupted).await;
                    return Err(RunOutcome::Cancelled);
                }
                _ = tokio::time::sleep(wait) => {}
                command = client.commands.recv() => match command {
                    Some(
                        RunCommand::InsertMessages(batch) | RunCommand::BreakMessages(batch),
                    ) => pending.push(batch),
                    Some(RunCommand::Cancel) => {
                        let _ = emit(client, RunEvent::CycleInterrupted).await;
                        return Err(RunOutcome::Cancelled);
                    }
                    // 收尾前没有待处理的工具调用，这里不该出现工具结果；忽略即可。
                    Some(RunCommand::ToolResult(_)) => {}
                    None => return Err(client_failure()),
                },
            }
        }
    }

    /// Output budget for the summarizer call.
    ///
    /// The summary stays provider-visible until the next compaction, so it is
    /// capped well below what the model could produce. Providers reject a
    /// `max_tokens` above the model's own output limit, so the requested value
    /// is clamped by the limit of the model that actually runs the summarize
    /// call: the configured summary model when one is configured, otherwise the
    /// conversation model (legacy behaviour). A configured summary model that
    /// declares no limit keeps the requested value; the conversation model's
    /// limit is unrelated to it.
    fn summary_output_tokens(
        settings: &crate::store::CompactionSettings,
        configured: Option<&crate::model::ModelConfig>,
        run_limit: Option<u64>,
    ) -> u64 {
        let requested = settings
            .summary_output_tokens
            .unwrap_or(super::compaction::OUTPUT_TOKENS);
        match configured {
            Some(model) => model
                .max_output_tokens()
                .map_or(requested, |limit| requested.min(limit)),
            None => run_limit.map_or(requested, |limit| requested.min(limit)),
        }
    }

    async fn configured_model(&self, hash: &str) -> Option<crate::model::ModelConfig> {
        let hash = hash.trim();
        if hash.is_empty() {
            return None;
        }
        match self.store.model(hash).await {
            Ok(model) => model,
            Err(error) => {
                tracing::warn!(%error, model_hash = hash, "failed to load the summary model");
                None
            }
        }
    }

    /// Resolved summarize-call configuration, shared by the request and its
    /// replay budget so the history is sized for the model that receives it.
    async fn summary_target(
        &self,
        prepared: &PreparedRun,
        settings: &crate::store::CompactionSettings,
    ) -> SummaryTarget {
        let configured = self.configured_model(&settings.summary_model_hash).await;
        // The conversation model's limit only matters when the summarize call
        // falls back to it; querying it otherwise would clamp a configured
        // summary model by an unrelated model's output cap.
        let run_limit = if configured.is_some() {
            None
        } else {
            self.store
                .model(&prepared.model.model_id)
                .await
                .ok()
                .flatten()
                .and_then(|model| model.max_output_tokens())
        };
        let output_tokens = Self::summary_output_tokens(settings, configured.as_ref(), run_limit);
        let mut model = summary_model(&prepared.model, output_tokens);
        let mut context_window = prepared.model.context_window_tokens;
        if let Some(target) = &configured {
            // The router resolves built-in models by this stable hash.
            model.model_id = target.model_hash.clone();
            model.display_name = Some(target.display_name.clone());
            if let Some(limit) = target.max_output_tokens() {
                model.max_output_tokens = Some(output_tokens.min(limit));
            }
            // The summarize call must fit the smaller of the learned
            // conversation window and the summary model's own declared window.
            context_window = match (context_window, target.context_window_tokens) {
                (Some(conversation), Some(summary)) => Some(conversation.min(summary)),
                (conversation, summary) => summary.or(conversation),
            };
        }
        SummaryTarget {
            model,
            context_window,
            output_tokens,
        }
    }

    async fn auto_compact(
        &self,
        request: CompactionRequest<'_>,
    ) -> std::result::Result<(crate::model::CheckpointId, Option<Usage>), RunOutcome> {
        let CompactionRequest {
            prepared,
            checkpoint,
            messages,
            client,
            cancellation,
            retention,
            calibration,
            settings,
            trigger,
            estimated_tokens,
            accounted_tool_results,
        } = request;
        let current_ids = prepared
            .initial_messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<HashSet<_>>();
        let (compactable, _) = super::compaction::partition(messages, &current_ids);
        let previous_summary = super::compaction::latest_summary_message(messages)
            .and_then(super::compaction::summary_text);
        if compactable.is_empty() {
            let projected = crate::model::project_messages(messages)
                .map_err(|error| RunOutcome::Failed(error.into()))?;
            let message = super::compaction::validate_compacted(
                prepared,
                &projected,
                calibration,
                settings,
            )
            .err()
            .unwrap_or_else(|| {
                "context overflow after compaction: no conversation history can be compacted".into()
            });
            return Err(RunOutcome::Failed(RunFailure::Protocol(message)));
        }

        emit(client, RunEvent::AutoCompactionStarted)
            .await
            .map_err(|_| client_failure())?;
        let mut pending_insertions = Vec::new();
        let mut break_messages = None;
        // Write the searchable archive before composing the summary slot: the
        // reuse step appends a digest of the span it drops, so the slot must
        // point at the archive written for this compaction, not only at the one
        // referenced by the earlier summarized span.
        let archive = crate::model::archive_compaction_history(
            &prepared.conversation_id.to_string(),
            &prepared.run_id.to_string(),
            &compactable,
        );
        // Second overflow step: when a summary slot already exists, drop the
        // retained turns around it instead of paying for another summarize call
        // over nearly the same history. The digest keeps the newest concrete
        // messages that this step drops.
        let reused_summary = if retention == super::compaction::Retention::None {
            super::compaction::latest_summary_message(messages)
                .and_then(super::compaction::summary_text)
        } else {
            None
        };
        let (summary, compaction_usage, event_id) = if let Some(existing) = reused_summary {
            tracing::warn!(
                "overflow ladder: reusing the existing summary and dropping the retained turns"
            );
            let summary = match super::compaction::digest_of(&compactable) {
                Some(digest) => format!(
                    "{existing}\n\nRecent context dropped by the summary-only compaction:\n{digest}"
                ),
                None => existing,
            };
            (
                summary,
                None,
                // 一次 run 里可能压缩多次（成功调用会清零台阶），用当前 checkpoint
                // 区分：常量 id 会让第二次 reuse 带着不同内容撞上同一个 runtime_event_id。
                format!("summary:auto:{}:reuse:{}", prepared.run_id, checkpoint.0),
            )
        } else {
            let target = self.summary_target(prepared, settings).await;
            let minimum_summary_chars = super::compaction::minimum_summary_chars(&compactable)
                .min(usize::try_from(target.output_tokens.saturating_mul(4)).unwrap_or(usize::MAX));
            let base_summary_instructions = super::compaction::instructions().to_string();
            let mut summary_prompt = crate::model::PromptSpec {
                instructions: base_summary_instructions.clone(),
                tools: Vec::new(),
            };
            let mut summary_input = super::compaction::SummaryInput {
                context_window: target.context_window,
                output_tokens: target.output_tokens,
                prompt_tokens: crate::model::estimate_context_tokens(&summary_prompt, &[]),
                calibration,
            };
            let mut summary_usage: Option<Usage> = None;
            let mut summary_call_index: Option<u64> = None;
            let mut short_summary: Option<String> = None;
            let handover_context = super::compaction::handover_context(&compactable);
            let mut attempts = 0_u8;
            // 下一次重试是否收紧重放：只有"提示超长"需要，瞬时故障原样重试。
            let mut tighten = false;
            let (summary, compaction_usage) = 'summary: loop {
                attempts = attempts.saturating_add(1);
                // A provider call per attempt keeps each request observable.
                let provider_call_index = self
                    .store
                    .begin_provider_call(&prepared.run_id)
                    .await
                    .map_err(|error| RunOutcome::Failed(error.into()))?;
                if summary_call_index.is_none() {
                    summary_call_index = Some(provider_call_index);
                }
                let mut history = crate::model::project_messages(&compactable)
                    .map(|history| {
                        // First attempt: the calibrated safe budget. Retry after an
                        // over-limit refusal: cut the replayed history roughly in
                        // half so the same overshoot cannot repeat.
                        if tighten {
                            super::compaction::compaction_history_tight(
                                history,
                                &summary_input,
                                settings,
                            )
                        } else {
                            super::compaction::compaction_history(history, &summary_input, settings)
                        }
                    })
                    .map_err(|error| RunOutcome::Failed(error.into()))?;
                if let Err(error) = self.images.hydrate(&self.store, &mut history).await {
                    return Err(RunOutcome::Failed(error.into()));
                }
                if let Err(error) = super::vision::prepare(
                    &self.store,
                    &*self.provider,
                    prepared,
                    &target.model,
                    &mut history,
                    cancellation,
                )
                .await
                {
                    if matches!(error, crate::Error::Cancelled) || cancellation.is_cancelled() {
                        return Err(RunOutcome::Cancelled);
                    }
                    tracing::warn!(
                        run_id = %prepared.run_id,
                        error = %error,
                        "vision fallback failed during auto-compaction; stripping images to continue"
                    );
                    super::vision::strip_images(&mut history);
                }
                let invocation = crate::model::ModelInvocation {
                    // 摘要调用的输入是被裁剪过的重放历史，不能当上下文用量锚点。
                    purpose: crate::model::CallPurpose::CompactionSummary,
                    client_source: crate::model::CallClient::Cursor,
                    call_id: format!("{}:{provider_call_index}", prepared.run_id),
                    run_id: prepared.run_id.to_string(),
                    conversation_id: prepared.conversation_id.to_string(),
                    provider_call_index,
                    request: crate::model::ModelRequest {
                        prompt: summary_prompt.clone(),
                        model: target.model.clone(),
                        history,
                    },
                };
                let cycle_cancellation = cancellation.child_token();
                let (silent_events, mut discarded_events) = tokio::sync::mpsc::channel(256);
                let drain =
                    tokio::spawn(async move { while discarded_events.recv().await.is_some() {} });
                let cycle = {
                    let cycle = consume_model_cycle(
                        self.provider.stream(invocation, cycle_cancellation.clone()),
                        Some(&silent_events),
                        &cycle_cancellation,
                    );
                    tokio::pin!(cycle);
                    loop {
                        tokio::select! {
                            biased;
                            command = client.commands.recv() => match command {
                                Some(RunCommand::InsertMessages(insertion)) => {
                                    pending_insertions.push(insertion);
                                }
                                Some(RunCommand::BreakMessages(messages)) => {
                                    cycle_cancellation.cancel();
                                    break_messages = Some(messages);
                                    break cycle.await;
                                }
                                Some(RunCommand::Cancel) => {
                                    cycle_cancellation.cancel();
                                    let _ = cycle.await;
                                    return Err(RunOutcome::Cancelled);
                                }
                                Some(RunCommand::ToolResult(result)) => {
                                    if late_tool_result(&result, accounted_tool_results) {
                                        continue;
                                    }
                                    cycle_cancellation.cancel();
                                    let _ = cycle.await;
                                    return Err(RunOutcome::Failed(RunFailure::Protocol(
                                        "received a tool result while automatic compaction was running".into(),
                                    )));
                                }
                                None => {
                                    cycle_cancellation.cancel();
                                    let _ = cycle.await;
                                    return Err(client_failure());
                                }
                            },
                            result = &mut cycle => break result,
                        }
                    }
                };
                drop(silent_events);
                let _ = drain.await;
                // A user interruption ends the compaction attempt: keep what was
                // summarized so far and use the fallback slot, exactly as before.
                if break_messages.is_some() {
                    let outcome = match cycle {
                        Ok(cycle) => cycle.usage,
                        Err(failure) => failure.usage,
                    };
                    if let Some(usage) = outcome {
                        accumulate_usage(&mut summary_usage, usage);
                    }
                    let summary = short_summary
                        .as_deref()
                        .map(|summary| {
                            super::compaction::short_summary_addendum(summary, &compactable)
                        })
                        .unwrap_or_else(|| super::compaction::fallback_summary(&compactable));
                    break 'summary (summary, summary_usage);
                }
                let outcome: Result<(), (String, bool, bool)> = match cycle {
                    Ok(cycle) if cycle.calls.is_empty() && !cycle.text.trim().is_empty() => {
                        let usage = cycle.usage;
                        if let Some(usage) = usage {
                            accumulate_usage(&mut summary_usage, usage);
                        }
                        let summary = cycle.text.trim().to_string();
                        if super::compaction::summary_needs_expansion(
                            &summary,
                            minimum_summary_chars,
                        ) {
                            let summary_chars = summary.chars().count();
                            short_summary = Some(summary);
                            if attempts < 2 {
                                summary_prompt.instructions = format!(
                                    "{base_summary_instructions}{}",
                                    super::compaction::detail_retry_instructions(
                                        minimum_summary_chars
                                    )
                                );
                                summary_input.prompt_tokens =
                                    crate::model::estimate_context_tokens(&summary_prompt, &[]);
                                tracing::warn!(
                                    summary_chars,
                                    minimum_summary_chars,
                                    "automatic compaction summary was too short; regenerating once"
                                );
                                continue 'summary;
                            }
                            let summary = super::compaction::short_summary_addendum(
                                short_summary.as_deref().unwrap_or_default(),
                                &compactable,
                            );
                            tracing::warn!(
                                summary_chars = summary.chars().count(),
                                minimum_summary_chars,
                                "automatic compaction summary is still short; added exact recent entries"
                            );
                            break 'summary (summary, summary_usage);
                        }
                        if let Err(problem) =
                            super::compaction::validate_handover(&summary, &handover_context)
                        {
                            let summary_chars = summary.chars().count();
                            short_summary = Some(summary);
                            if attempts < 2 {
                                summary_prompt.instructions = format!(
                                    "{base_summary_instructions}{}",
                                    super::compaction::structure_retry_instructions(&problem)
                                );
                                summary_input.prompt_tokens =
                                    crate::model::estimate_context_tokens(&summary_prompt, &[]);
                                tracing::warn!(
                                    summary_chars,
                                    %problem,
                                    "automatic compaction handover failed the structure contract; regenerating once"
                                );
                                continue 'summary;
                            }
                            let summary = super::compaction::short_summary_addendum(
                                short_summary.as_deref().unwrap_or_default(),
                                &compactable,
                            );
                            tracing::warn!(
                                summary_chars,
                                %problem,
                                "automatic compaction handover is still invalid; added exact recent entries"
                            );
                            break 'summary (summary, summary_usage);
                        }
                        break 'summary (summary, summary_usage);
                    }
                    Ok(cycle) => {
                        if let Some(usage) = cycle.usage {
                            accumulate_usage(&mut summary_usage, usage);
                        }
                        Err((
                            "automatic compaction returned no usable summary".to_string(),
                            true,
                            false,
                        ))
                    }
                    Err(failure) => {
                        if let Some(usage) = failure.usage {
                            accumulate_usage(&mut summary_usage, usage);
                        }
                        // 只有"提示超长"才值得收紧重放：把历史砍一半能救回这一次调用。
                        // 瞬时故障（500/timeout）原样重试——收紧只会无缘无故降低第二次
                        // 摘要的质量；鉴权、配额、坏请求本来就不该买第二次调用。
                        let overflow = matches!(
                            &failure.failure,
                            RunFailure::Provider(message)
                                if super::compaction::is_context_overflow(message.message())
                        );
                        let retryable = failure.retryable || overflow;
                        Err((
                            format!("automatic compaction model failed: {:?}", failure.failure),
                            retryable,
                            overflow,
                        ))
                    }
                };
                let retryable = outcome
                    .as_ref()
                    .err()
                    .is_some_and(|(_, retryable, _)| *retryable);
                if attempts < 2 && retryable {
                    // 只有超长才收紧重放；瞬时故障原样再试一次。
                    tighten = outcome
                        .as_ref()
                        .err()
                        .is_some_and(|(_, _, tighten)| *tighten);
                    tracing::warn!(
                        attempt = attempts,
                        tighten,
                        error = outcome.as_ref().err().map(|(message, _, _)| message),
                        "automatic compaction failed; retrying once"
                    );
                    continue 'summary;
                }
                tracing::warn!(
                    attempts,
                    retryable,
                    error = outcome.as_ref().err().map(|(message, _, _)| message),
                    "automatic compaction failed; using the fallback summary"
                );
                let summary = short_summary
                    .as_deref()
                    .map(|summary| super::compaction::short_summary_addendum(summary, &compactable))
                    .unwrap_or_else(|| super::compaction::fallback_summary(&compactable));
                break 'summary (summary, summary_usage);
            };
            let summary =
                super::compaction::carry_forward_summary(previous_summary.as_deref(), &summary);
            let event_id = format!(
                "summary:auto:{}:{}",
                prepared.run_id,
                summary_call_index.unwrap_or(0)
            );
            (summary, compaction_usage, event_id)
        };
        // Exact file anchors recovered from the shadowed tool calls survive
        // even when the summary model omitted them.
        let summary = super::compaction::fit_summary_slot_to_tokens(
            &summary,
            super::compaction::summary_slot_token_budget(prepared, calibration, settings),
        );
        let summary = super::compaction::with_context_anchors(&summary, messages);
        let summary = super::compaction::with_exact_evidence(&summary, messages);
        let summary = super::compaction::with_archive_anchor(&summary, archive.as_deref());
        let summary_message = super::compaction::summary_message(&event_id, &summary);
        let summary_message_id = summary_message.message_id.clone();
        let replacement = super::compaction::replacement(
            prepared,
            messages,
            summary_message,
            retention,
            calibration,
            settings,
        )
        .map_err(|error| RunOutcome::Failed(error.into()))?;
        let projected_replacement = crate::model::project_messages(&replacement)
            .map_err(|error| RunOutcome::Failed(error.into()))?;
        super::compaction::validate_compacted(
            prepared,
            &projected_replacement,
            calibration,
            settings,
        )
        .map_err(|message| RunOutcome::Failed(RunFailure::Protocol(message)))?;
        let summary_chars = summary.chars().count();
        tracing::info!(
            run_id = %prepared.run_id,
            trigger,
            estimated_tokens = estimated_tokens.unwrap_or(0),
            calibration,
            retention = ?retention,
            compactable_messages = compactable.len(),
            replacement_messages = replacement.len(),
            summary_chars,
            "compaction committed"
        );
        let mut checkpoint = self
            .store
            .replace_checkpoint(
                &prepared.conversation_id,
                &prepared.run_id,
                checkpoint,
                &replacement,
            )
            .await
            .map_err(|error| RunOutcome::Failed(error.into()))?;
        // 界面要能看到"这段历史被压缩过"：提交成功后留一条记录。观测写入是旁路，
        // 失败只留 warn——历史已经提交，不该因此把这一轮判死。
        let retention_label = match retention {
            super::compaction::Retention::Window => "window",
            super::compaction::Retention::None => "none",
        };
        let run_id = prepared.run_id.to_string();
        let archive_path = archive.as_ref().map(|path| path.display().to_string());
        if let Err(error) = self
            .store
            .record_compaction_event(&crate::store::NewCompactionEvent {
                conversation_id: prepared.conversation_id.as_str(),
                run_id: &run_id,
                checkpoint_id: checkpoint.0,
                trigger,
                retention: retention_label,
                estimated_tokens: estimated_tokens.map(|tokens| tokens as i64),
                calibration: Some(calibration),
                compactable_messages: compactable.len() as i64,
                replacement_messages: replacement.len() as i64,
                summary_chars: summary_chars as i64,
                archive_path: archive_path.as_deref(),
            })
            .await
        {
            tracing::warn!(%error, "failed to record the compaction event; the compaction itself is committed");
        }
        let (barrier, ready) = CommitBarrier::before_continue();
        emit(
            client,
            RunEvent::MessagesCommitted(MessagesCommitted {
                checkpoint_id: checkpoint,
                tool_round_version: 0,
                cause: CommitCause::Compaction {
                    summary,
                    summary_message_id,
                },
                barrier,
            }),
        )
        .await
        .map_err(|_| client_failure())?;
        wait_for_state_ready(ready, cancellation).await?;
        emit(client, RunEvent::AutoCompactionCompleted)
            .await
            .map_err(|_| client_failure())?;
        emit(client, RunEvent::UsageSnapshot(context_usage_snapshot(0)))
            .await
            .map_err(|_| client_failure())?;
        checkpoint = super::messages::append_batches(
            &self.store,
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
                &self.store,
                prepared,
                client,
                cancellation,
                checkpoint,
                vec![messages],
            )
            .await?
            .0;
        }
        Ok((checkpoint, compaction_usage))
    }
}

/// 摘要调用用的模型规格：显式关掉思考，并把输出预算收紧到摘要上限。
///
/// 关闭必须是**显式**的（`Some(false)`）：摘要请求走的还是 `ProviderRouter`，那里会用
/// `ModelConfig::configure` 兜底，而 `None` 在它眼里是"调用方没表态"，会被模型配置的
/// 思考强度（Anthropic 默认 xhigh）重新打开——thinking 与正文共享 `max_tokens`，
/// 8K 摘要预算就被思考吃掉了。
fn summary_model(model: &crate::model::ModelSpec, output_tokens: u64) -> crate::model::ModelSpec {
    let mut summary = model.clone();
    summary.max_output_tokens = Some(output_tokens);
    summary.reasoning.enabled = Some(false);
    summary.reasoning.effort = None;
    summary.reasoning.thinking_budget_tokens = None;
    summary
}

/// 这一轮模型调用该用哪份规格。
///
/// 手动 `/summarize` 是 `RunAction::Compact`，它和自动压缩的区别只在触发者：产出的摘要
/// 同样会顶替历史、同样对后续模型可见。所以它也要走 `summary_model`——否则思考（模型配置
/// 默认 xhigh）会与正文抢同一份 `max_tokens`，8K 摘要预算被思考吃掉；而"不写上限"又会让
/// 64k 级模型按整段输出计费、把一段摘要写成几千 token。其它动作原样透传调用方的规格。
fn cycle_model(
    action: &RunAction,
    model: &crate::model::ModelSpec,
    summary_output_tokens: u64,
) -> crate::model::ModelSpec {
    match action {
        RunAction::Compact => summary_model(model, summary_output_tokens),
        _ => model.clone(),
    }
}

fn context_usage_snapshot(tokens: u64) -> Usage {
    Usage {
        input_tokens: Some(tokens),
        context_input_tokens: Some(tokens),
        output_tokens: Some(0),
        total_tokens: Some(tokens),
        cache_read_tokens: Some(0),
        cache_write_tokens: Some(0),
        reasoning_tokens: Some(0),
    }
}

fn update_context_usage_anchor(
    anchor: &mut Option<ContextUsageAnchor>,
    usage: Usage,
    message_count: usize,
) {
    if let Some(context_input_tokens) = usage.context_input_tokens {
        *anchor = Some(ContextUsageAnchor {
            context_input_tokens,
            message_count,
        });
    }
}

fn accumulate_usage(total: &mut Option<Usage>, usage: Usage) {
    match total {
        Some(total) => *total += usage,
        None => *total = Some(usage),
    }
}

pub(super) async fn wait_for_state_ready(
    ready: tokio::sync::oneshot::Receiver<std::result::Result<(), String>>,
    cancellation: &CancellationToken,
) -> std::result::Result<(), RunOutcome> {
    let result = tokio::select! {
        biased;
        result = ready => result,
        _ = cancellation.cancelled() => return Err(RunOutcome::Cancelled),
    };
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(RunOutcome::Failed(RunFailure::Client(error))),
        Err(_) => Err(client_failure()),
    }
}

pub(super) async fn emit(client: &RunPort, event: RunEvent) -> Result<(), ()> {
    client.events.send(event).await.map_err(|_| ())
}

pub(super) fn client_failure() -> RunOutcome {
    RunOutcome::Failed(RunFailure::Client("client event channel closed".into()))
}

/// 迟到的工具结果：它的调用已经收过尾（正常回报，或轮次超时后被补成 interrupted）。
///
/// 超时收轮之后客户端仍可能把真正的结果送上来；那条结果不能当成协议错误，否则一次
/// 超时会被"迟到结果"二次放大成整轮失败。
fn late_tool_result(result: &crate::model::ToolResult, accounted: &HashSet<String>) -> bool {
    let late = accounted.contains(&result.call_id);
    if late {
        tracing::debug!(
            call_id = %result.call_id,
            "ignoring a tool result the round already accounted for"
        );
    }
    late
}

fn failure_message(failure: &RunFailure) -> String {
    match failure {
        // runs.failure_summary 是桌面端"查看详情"读的那一份：保留稳定码，
        // 文本主体仍是原来的完整原因。
        RunFailure::Provider(failure) => format!("{}: {}", failure.code(), failure.message()),
        _ => failure.message().to_owned(),
    }
}

/// 撞长度上限的这一轮，是不是"输入已经把窗口打满"而不是"输出被截断"。
///
/// provider 层把 `max_tokens` 与 `model_context_window_exceeded` 归一成同一个
/// `FinishReason::Length`（`provider/anthropic.rs` 的 stop_reason 映射），run 层拿不到
/// 原文，只能按 provider 自己报的用量分流：prompt 已经吃满可用预算的那一次，压缩是唯一
/// 出路——不压缩的话下一轮带着同一份超限 prompt 再来一遍，用户看到的是同一个错误重复
/// 出现；prompt 远未吃满的那一次是输出被截断，压缩不解决问题，维持终态失败。
///
/// 用量或窗口预算缺失时一律按"输出被截断"处理：宁可保持旧的终态失败，也不要在信息
/// 不足时自动改写历史。
fn exhausted_context_window(
    failure: &RunFailure,
    usage: Option<&Usage>,
    input_budget: Option<u64>,
) -> bool {
    if !matches!(failure, RunFailure::Truncated(_)) {
        return false;
    }
    let (Some(usage), Some(budget)) = (usage, input_budget) else {
        return false;
    };
    usage
        .context_input_tokens
        .or(usage.input_tokens)
        .is_some_and(|tokens| tokens >= budget)
}

/// Adopts a provider-reported context limit for the rest of the run.
///
/// Called only with real overflow evidence (`overflow_refusal`): an unrelated
/// 400, an output-cap rejection, or a rate limit may quote a number too, and
/// treating it as the context window would shrink every later compaction
/// budget. `provider_context_limit` additionally refuses messages that talk
/// about output caps. The mutation stays on the run-local compaction spec; the
/// routed model configuration and the rest of the run are untouched.
fn learn_provider_window(
    compaction_run: &mut PreparedRun,
    overflow_refusal: bool,
    failure: &RunFailure,
) {
    if !overflow_refusal {
        return;
    }
    let RunFailure::Provider(message) = failure else {
        return;
    };
    let Some(limit) = super::compaction::provider_context_limit(message.message()) else {
        return;
    };
    if compaction_run.model.context_window_tokens == Some(limit) {
        return;
    }
    tracing::warn!(
        previous = ?compaction_run.model.context_window_tokens,
        provider_limit = limit,
        "provider reported its real context limit; using it for compaction budgets"
    );
    compaction_run.model.context_window_tokens = Some(limit);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 父轮等待的截止条件看"子代理还有没有活动"：30 分钟过去但活动刚刷新就不收尾；
    /// 真正空闲超过阈值、或到了绝对上限才收尾。
    #[test]
    fn background_wait_deadline_follows_subagent_activity() {
        let policy = BackgroundWaitPolicy::default();
        let second = 1_000;
        let minute = 60 * second;
        assert_eq!(policy.idle_timeout, Duration::from_secs(45 * 60));
        assert_eq!(policy.ceiling, Duration::from_secs(6 * 60 * 60));

        // 旧上限是 30 分钟；现在已经过去 31 分钟，但子代理 1 秒前还有活动：继续等。
        assert!(!background_wait_expired(
            &policy,
            31 * minute,
            31 * minute - second,
            0
        ));
        // 子代理已经 46 分钟没有活动：收尾。
        assert!(background_wait_expired(&policy, 50 * minute, 4 * minute, 0));
        // 44 分钟没有活动：仍在空闲阈值内。
        assert!(!background_wait_expired(
            &policy,
            60 * minute,
            16 * minute,
            0
        ));
        // 开始等待本身算一次活动：父轮刚进来时即便子代理上次活动很旧，也先给满一个
        // 空闲窗口，不会立刻收尾。
        assert!(!background_wait_expired(
            &policy,
            50 * minute,
            minute,
            50 * minute
        ));
        // 绝对上限：活动一直在刷新也收尾，防止永久挂住。
        let ceiling = duration_ms(policy.ceiling);
        assert!(background_wait_expired(
            &policy,
            ceiling + second,
            ceiling,
            0
        ));
    }

    /// 阈值可注入：测试用秒级值也能覆盖同样的语义，不必真的等半小时。
    #[test]
    fn background_wait_policy_is_injectable() {
        let policy = BackgroundWaitPolicy {
            idle_timeout: Duration::from_secs(1),
            ceiling: Duration::from_secs(60),
            ..BackgroundWaitPolicy::default()
        };
        assert!(!background_wait_expired(&policy, 1_500, 1_000, 0));
        assert!(background_wait_expired(&policy, 2_000, 1_000, 0));
    }

    /// 溢出压缩阶梯（审计 09/F8）：计数按"当前溢出 episode"走——一次成功的模型调用就
    /// 清零，同一 run 里第二次**相距很远**的溢出仍然先用保留近期轮的压缩，而不是因为
    /// 本 run 早先溢出过就直接跳到"只留摘要"。
    #[test]
    fn a_successful_model_call_resets_the_overflow_ladder() {
        let mut episode = OverflowEpisode::default();
        assert_eq!(
            episode.retention(),
            Some(crate::run::compaction::Retention::Window),
            "第一次溢出保留近期轮"
        );
        episode.provider_refused();
        assert_eq!(
            episode.retention(),
            Some(crate::run::compaction::Retention::None),
            "同一 episode 内第二次只留摘要"
        );
        episode.provider_refused();
        assert_eq!(episode.retention(), None, "第三次不再压缩，直接失败");

        // 模型调用成功 = episode 结束：下一次溢出重新从"保留近期轮"开始。
        episode.model_call_succeeded();
        assert_eq!(
            episode.retention(),
            Some(crate::run::compaction::Retention::Window),
            "跨 episode 不再累计"
        );
        episode.provider_refused();
        assert_eq!(
            episode.retention(),
            Some(crate::run::compaction::Retention::None)
        );
    }

    /// 摘要调用必须拿到"显式关思考"的规格：这一轮之后还会经过 `ProviderRouter` 里的
    /// `ModelConfig::configure`，只有 `Some(false)` 能活过它；`None` 会被模型配置的
    /// 思考强度重新打开（见 `model::configuration` 的同名用例与 `provider::anthropic`
    /// 的发出侧断言）。
    #[test]
    fn the_summarizer_runs_without_reasoning() {
        let mut model = crate::model::ModelSpec::new("claude-sonnet-4");
        model.reasoning.enabled = Some(true);
        model.reasoning.effort = Some("xhigh".into());
        model.reasoning.thinking_budget_tokens = Some(8_192);

        let summary = summary_model(&model, 8_192);

        assert_eq!(summary.model_id, "claude-sonnet-4");
        assert_eq!(summary.max_output_tokens, Some(8_192));
        assert_eq!(summary.reasoning.enabled, Some(false));
        assert_eq!(summary.reasoning.effort, None);
        assert_eq!(summary.reasoning.thinking_budget_tokens, None);
        assert_eq!(model.reasoning.enabled, Some(true), "原规格不被改动");
    }

    /// 手动 `/summarize` 与自动压缩产出同一种摘要，因此必须拿到同一份规格：显式关思考，
    /// 并且把输出收紧到摘要预算——否则 64k 级模型会把"没写上限"当成可以写很长。
    #[test]
    fn a_manual_summarize_uses_the_summary_spec() {
        let mut model = crate::model::ModelSpec::new("claude-sonnet-4");
        model.reasoning.enabled = Some(true);
        model.reasoning.effort = Some("xhigh".into());
        model.reasoning.thinking_budget_tokens = Some(32_000);
        model.max_output_tokens = Some(64_000);

        let compact = cycle_model(&RunAction::Compact, &model, 8_192);

        assert_eq!(compact.model_id, "claude-sonnet-4");
        assert_eq!(compact.max_output_tokens, Some(8_192));
        assert_eq!(compact.reasoning.enabled, Some(false));
        assert_eq!(compact.reasoning.effort, None);
        assert_eq!(compact.reasoning.thinking_budget_tokens, None);
        assert_eq!(model.max_output_tokens, Some(64_000), "原规格不被改动");
    }

    /// 普通 cycle 不套摘要规则：调用方的规格（思考强度、64k 上限）原样进入请求。
    #[test]
    fn a_normal_cycle_keeps_the_caller_spec() {
        let mut model = crate::model::ModelSpec::new("claude-sonnet-4");
        model.reasoning.enabled = Some(true);
        model.reasoning.effort = Some("xhigh".into());
        model.max_output_tokens = Some(64_000);

        let normal = cycle_model(&RunAction::Start, &model, 8_192);

        assert_eq!(normal.max_output_tokens, Some(64_000));
        assert_eq!(normal.reasoning.enabled, Some(true));
        assert_eq!(normal.reasoning.effort.as_deref(), Some("xhigh"));
    }

    fn usage(tokens: Option<u64>) -> Usage {
        Usage {
            input_tokens: tokens,
            context_input_tokens: tokens,
            ..Default::default()
        }
    }

    /// `max_tokens` 与 `model_context_window_exceeded` 在 provider 层归一成同一个
    /// `FinishReason::Length`；这里按 provider 自己报的用量分流：prompt 吃满预算的
    /// 那次回到压缩阶梯，其余情况维持终态失败。
    #[test]
    fn a_length_stop_only_compacts_when_the_prompt_filled_the_budget() {
        let budget = Some(super::super::compaction::context_budget(200_000));
        let truncated = RunFailure::Truncated("model stopped".into());

        assert!(exhausted_context_window(
            &truncated,
            Some(&usage(Some(199_000))),
            budget
        ));
        assert!(!exhausted_context_window(
            &truncated,
            Some(&usage(Some(12_000))),
            budget
        ));
        // 信息不足时不改道：没有用量、没有窗口预算。
        assert!(!exhausted_context_window(&truncated, None, budget));
        assert!(!exhausted_context_window(
            &truncated,
            Some(&usage(Some(199_000))),
            None
        ));
        // 其它失败类型（含上游拒绝的文案）不走这条分流。
        assert!(!exhausted_context_window(
            &RunFailure::Provider("Anthropic 400 Bad Request: prompt is too long".into()),
            Some(&usage(Some(199_000))),
            budget
        ));
    }

    /// 同一张图片在一次 Run 里只回库读一次。
    ///
    /// 水化第二次之前把内容块删掉：缓存命中就不该再回库——旧实现每个模型轮都会重新读
    /// 一遍，这里会以 "Read image Blob is missing" 失败。
    #[tokio::test]
    async fn hydrated_images_are_read_from_the_store_once_per_run() {
        use crate::model::{
            ContentPart, ProjectedContent, ProjectedMessage, Role, ToolImageReference,
            ToolResultContent,
        };

        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        let data = vec![7_u8; 4_096];
        let blob = store.put_blob(&data, &[]).await.unwrap();
        let messages = || {
            vec![ProjectedMessage {
                message_id: "tool-result".into(),
                role: Role::Tool,
                content: ProjectedContent::ToolResult(ToolResultContent {
                    call_id: "call".into(),
                    name: "Read".into(),
                    content: "captured".into(),
                    is_error: false,
                    image: Some(ToolImageReference {
                        blob_id: blob.to_base64(),
                        mime_type: "image/png".into(),
                        path: "/tmp/a.png".into(),
                    }),
                    provider_parts: Vec::new(),
                }),
            }]
        };
        let image_data = |messages: &[ProjectedMessage]| {
            let ProjectedContent::ToolResult(result) = &messages[0].content else {
                panic!("expected a tool result")
            };
            let [ContentPart::Text { .. }, ContentPart::Image { data, .. }] =
                result.provider_parts.as_slice()
            else {
                panic!("expected hydrated text and image parts")
            };
            data.clone()
        };

        let cache = ImageCache::default();
        let mut first = messages();
        cache.hydrate(&store, &mut first).await.unwrap();
        assert_eq!(image_data(&first), data);

        sqlx::query("DELETE FROM blobs WHERE blob_id = ?")
            .bind(blob.as_bytes().as_slice())
            .execute(store.pool())
            .await
            .unwrap();
        let mut second = messages();
        cache
            .hydrate(&store, &mut second)
            .await
            .expect("第二次水化应该命中缓存，而不是回库");
        assert_eq!(image_data(&second), data);
    }

    /// 轮次收尾后客户端才送到的结果按"已收尾"处理，不能升级成协议错误。
    #[test]
    fn results_for_calls_the_round_already_settled_are_late() {
        let accounted = HashSet::from(["call-1".to_string()]);
        let result = |call_id: &str| crate::model::ToolResult {
            call_id: call_id.into(),
            content: "late".into(),
            is_error: false,
            image: None,
        };

        assert!(late_tool_result(&result("call-1"), &accounted));
        assert!(!late_tool_result(&result("call-2"), &accounted));
    }

    fn prepared_run() -> PreparedRun {
        let mut model = crate::model::ModelSpec::new("model");
        model.context_window_tokens = Some(1_000_000);
        PreparedRun {
            run_id: crate::model::RunId::new("run"),
            cursor_request_id: None,
            conversation_id: crate::model::ConversationId::new("conversation"),
            kind: crate::model::RunKind::Root,
            model,
            prompt: crate::model::PromptSpec {
                instructions: String::new(),
                tools: Vec::new(),
            },
            initial_messages: Vec::new(),
            action: crate::model::RunAction::Start,
            base_checkpoint_id: crate::model::CheckpointId(1),
        }
    }

    fn summary_model_config(limit: Option<u64>) -> crate::model::ModelConfig {
        crate::model::ModelConfig {
            model_hash: "summary-hash".into(),
            sort_order: 0,
            display_name: "Summary".into(),
            group_name: None,
            model_type: crate::model::ModelType::OpenAi,
            model_family: Default::default(),
            base_url: "https://example.com/v1/chat/completions".into(),
            use_full_url: true,
            api_key: "key".into(),
            tooltip_data: String::new(),
            model_id: "summary-model".into(),
            reasoning_effort: None,
            openai_endpoint: crate::model::OPENAI_CHAT_ENDPOINT.into(),
            openai_extra_params_enabled: false,
            openai_extra_params: serde_json::json!({}),
            custom_headers_enabled: false,
            custom_headers: serde_json::json!({}),
            anthropic_extra_params_enabled: false,
            anthropic_extra_params: serde_json::json!({}),
            context_window_tokens: Some(8_000),
            max_completion_tokens: limit,
            anthropic_max_tokens: None,
            anthropic_thinking_effort: None,
            thinking_budget_tokens: None,
            supports_images: true,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    /// A6: a successful preflight compaction is already one rung down the
    /// ladder, so a following provider refusal reuses the summary instead of
    /// buying a second summarize call.
    #[test]
    fn a_preflight_compaction_advances_the_overflow_ladder() {
        let mut episode = OverflowEpisode::default();
        assert!(
            !episode.already_compacted(),
            "a fresh episode checks pressure"
        );
        episode.preflight_compacted();
        assert!(
            episode.already_compacted(),
            "the same episode must not run the pressure check again after compacting"
        );
        assert_eq!(
            episode.retention(),
            Some(crate::run::compaction::Retention::None),
            "a following refusal must reuse the summary slot"
        );
        // A successful model call still ends the episode.
        episode.model_call_succeeded();
        assert_eq!(
            episode.retention(),
            Some(crate::run::compaction::Retention::Window)
        );
        assert!(
            !episode.already_compacted(),
            "a later overflow in the same run checks pressure again"
        );
    }

    /// A4: only real overflow evidence may teach a provider window; an
    /// output-cap rejection contains a limit too and must not be adopted.
    #[test]
    fn only_overflow_evidence_teaches_a_provider_window() {
        let over_limit =
            RunFailure::Provider("prompt is too long: 210000 tokens > 200000 maximum".into());

        let mut unrelated = prepared_run();
        learn_provider_window(&mut unrelated, false, &over_limit);
        assert_eq!(
            unrelated.model.context_window_tokens,
            Some(1_000_000),
            "a non-overflow failure never teaches a window"
        );

        let mut overflow = prepared_run();
        learn_provider_window(&mut overflow, true, &over_limit);
        assert_eq!(overflow.model.context_window_tokens, Some(200_000));

        let mut output_cap = prepared_run();
        learn_provider_window(
            &mut output_cap,
            true,
            &RunFailure::Provider("max_tokens: 16384 > 8192 maximum for this model".into()),
        );
        assert_eq!(
            output_cap.model.context_window_tokens,
            Some(1_000_000),
            "an output-cap limit is not a context window"
        );
    }

    /// A9: the output cap follows the model that actually runs the summarize
    /// call; only the no-summary-model path keeps the conversation clamp.
    #[test]
    fn summary_output_cap_follows_the_model_that_runs_the_summarize_call() {
        let requested = |tokens: Option<u64>| crate::store::CompactionSettings {
            summary_output_tokens: tokens,
            ..Default::default()
        };
        let summary_model = summary_model_config(Some(16_000));

        assert_eq!(
            RunEngine::summary_output_tokens(
                &requested(Some(32_000)),
                Some(&summary_model),
                Some(64_000)
            ),
            16_000,
            "the summary model's own limit wins"
        );

        let unlimited = summary_model_config(None);
        assert_eq!(
            RunEngine::summary_output_tokens(
                &requested(Some(32_000)),
                Some(&unlimited),
                Some(64_000)
            ),
            32_000,
            "a summary model without a declared limit must not borrow the conversation limit"
        );

        assert_eq!(
            RunEngine::summary_output_tokens(&requested(Some(32_000)), None, Some(8_192)),
            8_192,
            "without a summary model the conversation model still clamps"
        );
        assert_eq!(
            RunEngine::summary_output_tokens(&requested(None), Some(&summary_model), None),
            8_192,
            "the default requested cap is OUTPUT_TOKENS"
        );
    }

    #[test]
    fn pure_reasoning_auto_continue_enforces_all_safety_guards() {
        let base_replay = crate::model::ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: serde_json::json!({"items": [{"id": "rs_1"}]}),
        };
        let make_failure = |provider_kind: Option<&str>, text: &str, input_tokens: Option<u64>| {
            ModelCycleFailure {
                failure: RunFailure::Truncated("length".into()),
                partial_text: text.into(),
                partial_reasoning: "thinking...".into(),
                replay_state: provider_kind.map(|kind| crate::model::ProviderReplayState {
                    provider_kind: kind.into(),
                    value: base_replay.value.clone(),
                }),
                partial_calls: Vec::new(),
                usage: input_tokens.map(|tokens| Usage {
                    input_tokens: Some(tokens),
                    context_input_tokens: Some(tokens),
                    ..Default::default()
                }),
                retryable: false,
            }
        };

        assert!(RunEngine::can_auto_continue_pure_reasoning(
            &RunAction::Start,
            0,
            &make_failure(Some("openai_responses"), "", Some(79_999)),
            false,
            Some(100_000),
            0,
        ));
        assert!(RunEngine::can_auto_continue_pure_reasoning(
            &RunAction::Start,
            1,
            &make_failure(Some("anthropic"), "", None),
            false,
            None,
            0,
        ));
        // 第 3 次（已经 auto_continues == 2）拒绝
        assert!(!RunEngine::can_auto_continue_pure_reasoning(
            &RunAction::Start,
            2,
            &make_failure(Some("openai_responses"), "", Some(10_000)),
            false,
            Some(100_000),
            0,
        ));
        // >= 80% 上下文窗口拒绝
        assert!(!RunEngine::can_auto_continue_pure_reasoning(
            &RunAction::Start,
            0,
            &make_failure(Some("openai_responses"), "", Some(80_000)),
            false,
            Some(100_000),
            0,
        ));
        // openai_chat / antigravity / 缺失 replay_state / 有正文 / Compact / overflow 均拒绝
        assert!(!RunEngine::can_auto_continue_pure_reasoning(
            &RunAction::Start,
            0,
            &make_failure(Some("openai_chat"), "", Some(10_000)),
            false,
            Some(100_000),
            0,
        ));
        assert!(!RunEngine::can_auto_continue_pure_reasoning(
            &RunAction::Start,
            0,
            &make_failure(Some("antigravity"), "", Some(10_000)),
            false,
            Some(100_000),
            0,
        ));
        assert!(!RunEngine::can_auto_continue_pure_reasoning(
            &RunAction::Start,
            0,
            &make_failure(None, "", Some(10_000)),
            false,
            Some(100_000),
            0,
        ));
        assert!(!RunEngine::can_auto_continue_pure_reasoning(
            &RunAction::Start,
            0,
            &make_failure(Some("openai_responses"), "half answer", Some(10_000)),
            false,
            Some(100_000),
            0,
        ));
        assert!(!RunEngine::can_auto_continue_pure_reasoning(
            &RunAction::Compact,
            0,
            &make_failure(Some("openai_responses"), "", Some(10_000)),
            false,
            Some(100_000),
            0,
        ));
        assert!(!RunEngine::can_auto_continue_pure_reasoning(
            &RunAction::Start,
            0,
            &make_failure(Some("openai_responses"), "", Some(10_000)),
            true,
            Some(100_000),
            0,
        ));
        // 已产出半截工具调用时拒绝自动续轮
        let mut with_calls = make_failure(Some("openai_responses"), "", Some(10_000));
        with_calls.partial_calls.push(crate::model::ToolCall {
            index: 0,
            call_id: "call-1".into(),
            model_call_id: "m1".into(),
            name: "Read".into(),
            arguments_text: "{}".into(),
            arguments: serde_json::json!({}),
            argument_error: None,
        });
        assert!(!RunEngine::can_auto_continue_pure_reasoning(
            &RunAction::Start,
            0,
            &with_calls,
            false,
            Some(100_000),
            0,
        ));
        // input + output_tokens >= 80% 拒绝，usage 缺失时回退 estimated_input_tokens >= 80% 拒绝
        let mut with_output = make_failure(Some("openai_responses"), "", Some(70_000));
        if let Some(usage) = with_output.usage.as_mut() {
            usage.output_tokens = Some(10_000);
        }
        assert!(!RunEngine::can_auto_continue_pure_reasoning(
            &RunAction::Start,
            0,
            &with_output,
            false,
            Some(100_000),
            0,
        ));
        assert!(!RunEngine::can_auto_continue_pure_reasoning(
            &RunAction::Start,
            0,
            &make_failure(Some("anthropic"), "", None),
            false,
            Some(100_000),
            80_000,
        ));
    }

    #[test]
    fn pure_reasoning_stop_auto_continue_enforces_all_safety_guards() {
        let replay = crate::model::ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: serde_json::json!({"items": [{"type": "reasoning"}]}),
        };
        let make_cycle = |provider_kind: Option<&str>,
                          reasoning: &str,
                          text: &str,
                          finish_reason: FinishReason,
                          input_tokens: Option<u64>| {
            ModelCycleResult {
                model_call_id: "m1".into(),
                text: text.into(),
                reasoning: reasoning.into(),
                replay_state: provider_kind.map(|kind| crate::model::ProviderReplayState {
                    provider_kind: kind.into(),
                    value: replay.value.clone(),
                }),
                calls: Vec::new(),
                usage: input_tokens.map(|tokens| Usage {
                    input_tokens: Some(tokens),
                    context_input_tokens: Some(tokens),
                    ..Default::default()
                }),
                finish_reason,
            }
        };

        // 正常触发：纯思考 + Stop + 非 openai_chat replay_state + 上下文 < 80%
        assert!(RunEngine::can_auto_continue_pure_reasoning_stop(
            &RunAction::Start,
            0,
            &make_cycle(
                Some("openai_responses"),
                "thinking...",
                "",
                FinishReason::Stop,
                Some(79_999),
            ),
            Some(100_000),
            0,
        ));
        assert!(RunEngine::can_auto_continue_pure_reasoning_stop(
            &RunAction::Start,
            0,
            &make_cycle(
                Some("anthropic"),
                "thinking...",
                "",
                FinishReason::Stop,
                None
            ),
            None,
            0,
        ));
        // 最多 1 次：已触发过即拒绝，避免死循环
        assert!(!RunEngine::can_auto_continue_pure_reasoning_stop(
            &RunAction::Start,
            1,
            &make_cycle(
                Some("openai_responses"),
                "thinking...",
                "",
                FinishReason::Stop,
                Some(10_000),
            ),
            Some(100_000),
            0,
        ));
        // 空思考/空响应拒绝
        assert!(!RunEngine::can_auto_continue_pure_reasoning_stop(
            &RunAction::Start,
            0,
            &make_cycle(
                Some("openai_responses"),
                "   ",
                "",
                FinishReason::Stop,
                Some(10_000),
            ),
            Some(100_000),
            0,
        ));
        // 有正文拒绝
        assert!(!RunEngine::can_auto_continue_pure_reasoning_stop(
            &RunAction::Start,
            0,
            &make_cycle(
                Some("openai_responses"),
                "thinking...",
                "answer",
                FinishReason::Stop,
                Some(10_000),
            ),
            Some(100_000),
            0,
        ));
        // 有工具调用拒绝
        let mut with_call = make_cycle(
            Some("openai_responses"),
            "thinking...",
            "",
            FinishReason::ToolUse,
            Some(10_000),
        );
        with_call.calls.push(crate::model::ToolCall {
            index: 0,
            call_id: "call-1".into(),
            model_call_id: "m1".into(),
            name: "Shell".into(),
            arguments_text: "{}".into(),
            arguments: serde_json::json!({}),
            argument_error: None,
        });
        assert!(!RunEngine::can_auto_continue_pure_reasoning_stop(
            &RunAction::Start,
            0,
            &with_call,
            Some(100_000),
            0,
        ));
        // 非 Stop 拒绝（Length 走原有 auto-continue）
        assert!(!RunEngine::can_auto_continue_pure_reasoning_stop(
            &RunAction::Start,
            0,
            &make_cycle(
                Some("openai_responses"),
                "thinking...",
                "",
                FinishReason::Length,
                Some(10_000),
            ),
            Some(100_000),
            0,
        ));
        // openai_chat / antigravity / 缺失 replay_state / Compact / >= 80% 上下文均拒绝
        assert!(!RunEngine::can_auto_continue_pure_reasoning_stop(
            &RunAction::Start,
            0,
            &make_cycle(
                Some("openai_chat"),
                "thinking...",
                "",
                FinishReason::Stop,
                Some(10_000),
            ),
            Some(100_000),
            0,
        ));
        assert!(!RunEngine::can_auto_continue_pure_reasoning_stop(
            &RunAction::Start,
            0,
            &make_cycle(
                Some("antigravity"),
                "thinking...",
                "",
                FinishReason::Stop,
                Some(10_000),
            ),
            Some(100_000),
            0,
        ));
        assert!(!RunEngine::can_auto_continue_pure_reasoning_stop(
            &RunAction::Start,
            0,
            &make_cycle(None, "thinking...", "", FinishReason::Stop, Some(10_000)),
            Some(100_000),
            0,
        ));
        assert!(!RunEngine::can_auto_continue_pure_reasoning_stop(
            &RunAction::Compact,
            0,
            &make_cycle(
                Some("openai_responses"),
                "thinking...",
                "",
                FinishReason::Stop,
                Some(10_000),
            ),
            Some(100_000),
            0,
        ));
        assert!(!RunEngine::can_auto_continue_pure_reasoning_stop(
            &RunAction::Start,
            0,
            &make_cycle(
                Some("openai_responses"),
                "thinking...",
                "",
                FinishReason::Stop,
                Some(80_000),
            ),
            Some(100_000),
            0,
        ));
        assert!(!RunEngine::can_auto_continue_pure_reasoning_stop(
            &RunAction::Start,
            0,
            &make_cycle(
                Some("anthropic"),
                "thinking...",
                "",
                FinishReason::Stop,
                None
            ),
            Some(100_000),
            80_000,
        ));
    }

    #[test]
    fn overflow_compaction_is_blocked_after_a_streamed_tool_call() {
        let mut failure = ModelCycleFailure {
            failure: RunFailure::Truncated("length".into()),
            partial_text: String::new(),
            partial_reasoning: String::new(),
            replay_state: None,
            partial_calls: vec![crate::model::ToolCall {
                index: 0,
                call_id: "call-1".into(),
                model_call_id: "model-call".into(),
                name: "Shell".into(),
                arguments_text: "{}".into(),
                arguments: serde_json::json!({}),
                argument_error: None,
            }],
            usage: None,
            retryable: false,
        };
        assert!(!RunEngine::can_overflow_compact(&failure));
        failure.partial_calls.clear();
        assert!(RunEngine::can_overflow_compact(&failure));
    }
}
