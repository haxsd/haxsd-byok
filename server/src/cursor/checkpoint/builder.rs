//! Coordinates construction of a complete Cursor checkpoint.
use std::collections::HashSet;

use prost::Message;

use crate::{
    cursor::{
        checkpoint::{messages, PendingSteps},
        protocol::proto::agent::v1 as pb,
        services::blob_sync::BlobSynchronizer,
        transport::TransportHandle,
    },
    model::{CanonicalMessage, ToolCall, ToolDefinition, ToolRoundAssistant},
    store::{RunStatus, Store},
    Result,
};

use super::{derived, roots::RootFrontier, turns::TurnFrontier};

#[derive(Clone)]
pub struct CheckpointBuilder {
    pub(super) store: Store,
    pub(super) sync: BlobSynchronizer,
    pub(super) parent_tool_call_id: Option<String>,
    pub(super) base: pb::ConversationStateStructure,
    /// 本轮开始前的干净会话状态快照，用于在新建 turn 时锚定 `UserMessage.conversation_state_blob_id`。
    /// 只在本轮确定带有 `turn_user` 时在 `configure()` 阶段按需捕获（`ResumeAction` 轮不克隆），
    /// 并清空 `pending_tool_calls`，供客户端编辑重发或分叉回退（`engine.cjs::iQ`）直接还原。
    pub(super) pre_turn_state: Option<pb::ConversationStateStructure>,
    pub(super) model: String,
    pub(super) max_context_tokens: Option<u64>,
    pub(super) instructions: String,
    pub(super) tool_definitions: Vec<ToolDefinition>,
    pub(super) allowed_tools: Vec<String>,
    pub(super) dynamic_tools: HashSet<String>,
    pub(super) turn_user: Option<pb::UserMessage>,
    pub(super) roots: Option<RootFrontier>,
    pub(super) turn: Option<TurnFrontier>,
    pub(super) turns_initialized: bool,
    /// 每条历史消息的 token 量测：整条 run 里消息只增不改，重算 breakdown 时复用。
    pub(super) measure_cache: super::super::services::usage::MessageMeasureCache,
    /// 系统提示与工具定义那半量测：只随 `configure` 变，配置后算一次、每个 checkpoint 复用。
    pub(super) static_measures: Option<super::super::services::usage::StaticMeasures>,
}

impl CheckpointBuilder {
    pub fn new(
        store: Store,
        sync: BlobSynchronizer,
        parent_tool_call_id: Option<String>,
        base: Option<pb::ConversationStateStructure>,
    ) -> Self {
        Self {
            store,
            sync,
            parent_tool_call_id,
            base: base.unwrap_or_default(),
            pre_turn_state: None,
            model: String::new(),
            max_context_tokens: None,
            instructions: String::new(),
            tool_definitions: Vec::new(),
            allowed_tools: Vec::new(),
            dynamic_tools: HashSet::new(),
            turn_user: None,
            roots: None,
            turn: None,
            turns_initialized: false,
            measure_cache: Default::default(),
            static_measures: None,
        }
    }

    /// 接管请求带来的会话状态结构。
    ///
    /// 编译阶段只按 `request.conversation_state` 水合消息与 prefetched blob（`prepare`
    /// 不读 `base`），所以状态结构可以等编译完再**移动**进来：过去在构造 builder 时
    /// `clone()` 一份，长会话 + 多文件状态的每一轮都白拷一整份状态结构（审计 05/P2-1）。
    pub fn adopt(&mut self, state: Option<pb::ConversationStateStructure>) {
        self.base = state.unwrap_or_default();
        self.pre_turn_state = None;
    }

    pub fn configure(
        &mut self,
        model: String,
        max_context_tokens: Option<u64>,
        instructions: String,
        tool_definitions: Vec<ToolDefinition>,
        dynamic_tools: HashSet<String>,
        turn_user: Option<pb::UserMessage>,
    ) {
        self.model = model;
        self.max_context_tokens = max_context_tokens;
        self.instructions = instructions;
        self.allowed_tools = tool_definitions
            .iter()
            .map(|tool| tool.name.clone())
            .collect();
        self.tool_definitions = tool_definitions;
        self.dynamic_tools = dynamic_tools;
        self.turn_user = turn_user;
        self.pre_turn_state = self
            .turn_user
            .as_ref()
            .map(|_| snapshot_pre_turn(&self.base));
        // 上面三项变了，量测必须跟着重算；下一次 breakdown 用到时再算。
        self.static_measures = None;
    }

    /// 系统提示 + 工具定义那半量测：`configure` 之后算一次，之后每个 checkpoint 复用，
    /// 不再每次提交都把全部工具序列化一遍。
    pub(super) fn static_measures(
        &mut self,
    ) -> Result<super::super::services::usage::StaticMeasures> {
        if let Some(measures) = self.static_measures {
            return Ok(measures);
        }
        let measures = super::super::services::usage::StaticMeasures::new(
            &self.instructions,
            &self.tool_definitions,
            &self.dynamic_tools,
        )?;
        self.static_measures = Some(measures);
        Ok(measures)
    }

    pub(crate) fn record_context_tokens(&mut self, used_tokens: Option<u64>) {
        let previous = self
            .base
            .token_details
            .as_ref()
            .map(|details| details.max_tokens as u64);
        let max_tokens = context_limit(self.max_context_tokens, previous);
        let Some(max_tokens) = max_tokens else {
            return;
        };
        let details = self.base.token_details.get_or_insert_with(Default::default);
        if let Some(used_tokens) = used_tokens {
            details.used_tokens = used_tokens.min(u32::MAX as u64) as u32;
        }
        details.max_tokens = max_tokens.min(u32::MAX as u64) as u32;
        details.prompt_context_usage_tree = None;
        details.prompt_context_usage_snapshot_blob_id = None;
    }

    pub async fn settled(
        &mut self,
        messages: &[CanonicalMessage],
        mode: i32,
        presentation: &PendingSteps,
    ) -> Result<pb::ConversationStateStructure> {
        self.build_state(messages, mode, Vec::new(), presentation)
            .await
    }

    /// 轻量微压缩（`tool-prune`）替换历史中的旧工具结果正文后重锚定 Cursor 根列表。
    ///
    /// 与 `compacted` 不同，这里不写入摘要槽或归档，也不清空 `file_states`；同时重置
    /// `measure_cache` 并更新 `token_details` 与 `self.base`，保证后续增量提交继续走 append。
    pub async fn pruned(
        &mut self,
        messages: &[CanonicalMessage],
        mode: i32,
        presentation: &PendingSteps,
    ) -> Result<pb::ConversationStateStructure> {
        self.record_background_subagents(presentation);
        self.apply_subagent_completions().await?;
        let root_ids = self.replace_roots(messages).await?;
        let turn_ids = self.project_turns(mode, presentation).await?;
        let (todo_ids, plan_id) = self.build_derived_state(messages).await?;
        self.base.todos = todo_ids.iter().map(|id| id.as_bytes().to_vec()).collect();
        self.base.plan = plan_id.as_ref().map(|id| id.as_bytes().to_vec());
        let communicate_update_states_by_parent_tool_call_id = self
            .parent_tool_call_id
            .as_ref()
            .and_then(|parent| {
                derived::update_current_step_state(messages).map(|state| (parent.clone(), state))
            })
            .into_iter()
            .collect();

        for path in &presentation.read_paths {
            if !self.base.read_paths.contains(path) {
                self.base.read_paths.push(path.clone());
            }
        }
        self.base.root_prompt_messages_json =
            root_ids.iter().map(|id| id.as_bytes().to_vec()).collect();
        self.base.turns = turn_ids.iter().map(|id| id.as_bytes().to_vec()).collect();
        self.base.pending_tool_calls.clear();
        self.base.mode = Some(mode);
        self.base.communicate_update_states_by_parent_tool_call_id =
            communicate_update_states_by_parent_tool_call_id;
        // `tool-prune` 就地修改了历史消息里的 ToolResult 正文，按 message_id 缓存的量测失效。
        self.measure_cache = Default::default();
        let projected = crate::model::project_messages(messages)?;
        let prompt = crate::model::PromptSpec {
            instructions: self.instructions.clone(),
            tools: self.tool_definitions.clone(),
        };
        self.record_context_tokens(Some(crate::model::estimate_context_tokens(
            &prompt, &projected,
        )));
        let statics = self.static_measures()?;
        if let Some(details) = self.base.token_details.as_mut() {
            details.breakdown = Some(crate::cursor::services::usage::breakdown(
                details.used_tokens,
                details.max_tokens,
                details.breakdown.as_ref(),
                statics,
                messages,
                &mut self.measure_cache,
            )?);
        }
        Ok(self.base.clone())
    }

    pub async fn staged_tool_round(
        &mut self,
        stable_messages: &[CanonicalMessage],
        mode: i32,
        assistant: &ToolRoundAssistant,
        calls: &[ToolCall],
        started_at_ms: u64,
        presentation: &PendingSteps,
    ) -> Result<pb::ConversationStateStructure> {
        let pending = messages::staged_tool_round(
            assistant,
            calls,
            &self.model,
            &self.allowed_tools,
            &self.dynamic_tools,
            started_at_ms,
        )?;
        self.build_state(stable_messages, mode, vec![pending], presentation)
            .await
    }

    pub async fn staged_final(
        &mut self,
        stable_messages: &[CanonicalMessage],
        mode: i32,
        assistant: &CanonicalMessage,
        started_at_ms: u64,
        presentation: &PendingSteps,
    ) -> Result<pb::ConversationStateStructure> {
        let pending = messages::staged_final(
            assistant,
            &self.model,
            &self.allowed_tools,
            &self.dynamic_tools,
            started_at_ms,
        )?;
        self.build_state(stable_messages, mode, vec![pending], presentation)
            .await
    }

    async fn build_state(
        &mut self,
        messages: &[CanonicalMessage],
        mode: i32,
        pending_tool_calls: Vec<String>,
        presentation: &PendingSteps,
    ) -> Result<pb::ConversationStateStructure> {
        self.record_background_subagents(presentation);
        self.apply_subagent_completions().await?;
        let root_ids = self.project_roots(messages).await?;
        let turn_ids = self.project_turns(mode, presentation).await?;
        let (todo_ids, plan_id) = self.build_derived_state(messages).await?;
        self.base.todos = todo_ids.iter().map(|id| id.as_bytes().to_vec()).collect();
        self.base.plan = plan_id.as_ref().map(|id| id.as_bytes().to_vec());
        let communicate_update_states_by_parent_tool_call_id = self
            .parent_tool_call_id
            .as_ref()
            .and_then(|parent| {
                derived::update_current_step_state(messages).map(|state| (parent.clone(), state))
            })
            .into_iter()
            .collect();

        for path in &presentation.read_paths {
            if !self.base.read_paths.contains(path) {
                self.base.read_paths.push(path.clone());
            }
        }
        let mut checkpoint = self.base.clone();
        checkpoint.root_prompt_messages_json =
            root_ids.iter().map(|id| id.as_bytes().to_vec()).collect();
        checkpoint.turns = turn_ids.iter().map(|id| id.as_bytes().to_vec()).collect();
        checkpoint.pending_tool_calls = pending_tool_calls;
        checkpoint.mode = Some(mode);
        checkpoint.communicate_update_states_by_parent_tool_call_id =
            communicate_update_states_by_parent_tool_call_id;
        let statics = self.static_measures()?;
        if let Some(details) = checkpoint.token_details.as_mut() {
            details.breakdown = Some(crate::cursor::services::usage::breakdown(
                details.used_tokens,
                details.max_tokens,
                details.breakdown.as_ref(),
                statics,
                messages,
                &mut self.measure_cache,
            )?);
        }
        Ok(checkpoint)
    }

    /// 后台子代理跑完之后把终态补进会话状态。
    ///
    /// `record_background_subagents` 只写派发的那一刻（`Backgrounded`），终态记在子代理
    /// 自己的 run 上；客户端靠这个状态把任务气泡标成完成，所以每次重建状态时对齐一次。
    async fn apply_subagent_completions(&mut self) -> Result<()> {
        if self.base.subagent_runs_by_parent_tool_call_id.is_empty() {
            return Ok(());
        }
        // 已经是终态的那些不必再问库：`finished_child_runs` 内部按 id 逐条查，
        // 每个 checkpoint 都带上全部历史子代理的话，长会话里就是每个提交一条 SQL ×
        // 子代理数。先按本地状态过滤，库那次查询只收还在跑（或状态未知）的 id。
        let tool_call_ids = self
            .base
            .subagent_runs_by_parent_tool_call_id
            .iter()
            .filter(|(_, state)| state.completed_timestamp_ms.is_none())
            .map(|(tool_call_id, _)| tool_call_id.clone())
            .collect::<Vec<_>>();
        if tool_call_ids.is_empty() {
            return Ok(());
        }
        for (tool_call_id, status, completed_at_ms) in
            self.store.finished_child_runs(&tool_call_ids).await?
        {
            let Some(state) = self
                .base
                .subagent_runs_by_parent_tool_call_id
                .get_mut(&tool_call_id)
            else {
                continue;
            };
            if state.completed_timestamp_ms.is_some() {
                continue;
            }
            state.status = match status {
                RunStatus::Completed => pb::SubagentRunStatus::Success as i32,
                RunStatus::Failed => pb::SubagentRunStatus::Error as i32,
                // `Running` 到不了这里：状态来自 `finished_child_runs`，它的 SQL 只挑
                // completed / failed / cancelled。留着这一臂是因为 `RunStatus` 必须穷尽匹配，
                // 真到了这里也只会把卡片标成"已中止"，不会谎报成功。
                RunStatus::Cancelled | RunStatus::Running => pb::SubagentRunStatus::Aborted as i32,
            };
            state.completed_timestamp_ms = Some(completed_at_ms);
            state.completion_reason = Some(pb::BackgroundTaskCompletionReason::TaskFinished as i32);
        }
        Ok(())
    }

    fn record_background_subagents(&mut self, presentation: &PendingSteps) {
        for step in &presentation.steps {
            let Some(pb::conversation_step::Message::ToolCall(call)) = step.message.as_ref() else {
                continue;
            };
            self.record_background_subagent(call);
        }
    }

    /// 新动作里已解析的 pending Task 结果：补进同一份"父调用 → 子代理"状态。
    ///
    /// 这些结果不是当前轮实时派发的（它们随新用户动作到来），所以不会经过
    /// `presentation`；但客户端要靠同一份状态把任务气泡标成完成/后台。
    pub(crate) fn record_resolved_tool_calls(&mut self, calls: &[pb::ToolCall]) {
        for call in calls {
            self.record_background_subagent(call);
        }
    }

    fn record_background_subagent(&mut self, call: &pb::ToolCall) {
        let Some(pb::tool_call::Tool::TaskToolCall(task)) = call.tool.as_ref() else {
            return;
        };
        let (Some(args), Some(result)) = (task.args.as_ref(), task.result.as_ref()) else {
            return;
        };
        let Some(pb::task_result::Result::Success(success)) = result.result.as_ref() else {
            return;
        };
        if !success.is_background {
            return;
        }
        let Some(agent_id) = success.agent_id.as_ref().filter(|id| !id.is_empty()) else {
            return;
        };
        let Some(tool_call_id) = call.tool_call_id.as_ref().filter(|id| !id.is_empty()) else {
            return;
        };
        let started_at_ms = call
            .started_at_ms
            .unwrap_or_else(crate::cursor::tools::runtime::now_ms);
        let last_used_timestamp_ms = call.completed_at_ms.unwrap_or(started_at_ms);
        self.base
            .subagent_states
            .entry(agent_id.clone())
            .and_modify(|state| state.last_used_timestamp_ms = last_used_timestamp_ms)
            .or_insert_with(|| pb::SubagentPersistedState {
                conversation_state: None,
                created_timestamp_ms: started_at_ms,
                last_used_timestamp_ms,
                subagent_type: args.subagent_type.clone(),
                model_id: args.model.clone(),
                environment: args.environment,
                cloud_subagent: None,
                first_class_bc_id: None,
                cloud_requested_environment_build_id: None,
                machine: args.machine.clone(),
            });
        self.base.subagent_runs_by_parent_tool_call_id.insert(
            tool_call_id.clone(),
            pb::SubagentRunState {
                parent_tool_call_id: tool_call_id.clone(),
                subagent_id: Some(agent_id.clone()),
                environment: args.environment,
                status: pb::SubagentRunStatus::Backgrounded as i32,
                title: Some(args.description.clone()),
                detail: success.result_suffix.clone(),
                transcript_path: success.transcript_path.clone(),
                output_path: None,
                completed_timestamp_ms: None,
                completion_reason: None,
            },
        );
    }

    pub async fn publish(
        &self,
        handle: &TransportHandle,
        checkpoint: &pb::ConversationStateStructure,
    ) -> Result<()> {
        if let Some(conversation) = handle.conversation_id() {
            let roots = checkpoint_blob_roots(checkpoint)?;
            self.store
                .retain_conversation_blobs(conversation, &roots)
                .await?;
        }
        tracing::debug!(
            request_id = self.sync.request_id(),
            stable_roots = checkpoint.root_prompt_messages_json.len(),
            pending_assistants = checkpoint.pending_tool_calls.len(),
            "publishing Cursor checkpoint"
        );
        let result = handle.emit(&pb::AgentServerMessage {
            ttft_breakdown: None,
            message: Some(
                pb::agent_server_message::Message::ConversationCheckpointUpdate(checkpoint.clone()),
            ),
        });
        if let Some(trace) = handle.trace() {
            trace.artifact(
                "checkpoint",
                "byok_server",
                &checkpoint.encode_to_vec(),
                serde_json::json!({
                    "root_message_count": checkpoint.root_prompt_messages_json.len(),
                    "turn_count": checkpoint.turns.len(),
                    "pending_tool_call_count": checkpoint.pending_tool_calls.len(),
                    "emit_status": if result.is_ok() { "sent" } else { "error" },
                }),
            );
        }
        result
    }
}

pub(super) fn snapshot_pre_turn(
    state: &pb::ConversationStateStructure,
) -> pb::ConversationStateStructure {
    let mut snapshot = state.clone();
    snapshot.pending_tool_calls.clear();
    snapshot
}

pub(super) fn checkpoint_blob_roots(
    state: &pb::ConversationStateStructure,
) -> Result<Vec<crate::store::BlobId>> {
    let mut states = vec![state];
    let mut ids = HashSet::new();
    while let Some(state) = states.pop() {
        let mut raw = Vec::new();
        raw.extend(state.root_prompt_messages_json.iter());
        raw.extend(state.turns.iter());
        raw.extend(state.todos.iter());
        raw.extend(state.summary.iter());
        raw.extend(state.plan.iter());
        raw.extend(state.summary_archive.iter());
        raw.extend(state.summary_archives.iter());
        raw.extend(state.file_states.values());
        raw.extend(state.subagent_state_refs.values());
        for file in state.file_states_v2.values() {
            raw.extend(file.content.iter());
            raw.extend(file.initial_content.iter());
        }
        if let Some(details) = &state.token_details {
            raw.extend(details.prompt_context_usage_snapshot_blob_id.iter());
        }
        for value in raw {
            if !value.is_empty() {
                ids.insert(crate::store::BlobId::from_bytes(value)?);
            }
        }
        for subagent in state.subagent_states.values() {
            if let Some(child) = &subagent.conversation_state {
                states.push(child);
            }
        }
    }
    Ok(ids.into_iter().collect())
}

fn context_limit(selected: Option<u64>, previous: Option<u64>) -> Option<u64> {
    selected.or(previous.filter(|tokens| *tokens != 0))
}
