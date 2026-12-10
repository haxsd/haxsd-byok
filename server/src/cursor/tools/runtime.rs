//! Tracks running Tool executions and coordinates cancellation and cleanup.
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        Arc,
    },
};

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::{
    cursor::protocol::proto::agent::v1 as pb,
    model::{SubagentKind, ToolCall},
    Error, Result,
};

use super::{edit::EditWrite, tool_call_result::gate};

#[derive(Clone, Default)]
pub struct CursorToolRuntime {
    next_id: Arc<AtomicU32>,
    execs: Arc<Mutex<HashMap<u32, PendingExec>>>,
    interactions: Arc<Mutex<HashMap<u32, PendingInteraction>>>,
    completed: Arc<Mutex<HashMap<u32, String>>>,
    interrupted: Arc<Mutex<HashSet<u32>>>,
    /// 已完成的 Task 调用把两个身份连起来：客户端取消子代理时发的是 `agent_id`
    /// （子代理/子会话身份），而 Task 工具调用用的是模型生成的 `call_id`。后台 Task
    /// 的终态结果提交后 exec 已经移出 `execs`，只按 call id 扫活跃 exec 找不到目标。
    /// 这张表跨同一传输内的轮次共享（子代理可以比父轮活得久），在 actor 销毁时一起
    /// 释放，不做进程级全局取消。
    subagents: Arc<Mutex<HashMap<String, String>>>,
    /// 审批之后启动的搜索/抓取任务:它们不在 `execs` 里(`take_interaction` 已经把交互条目
    /// 摘掉了),但"停止/断连/换轮次"必须一样能中断它们。同步锁是为了让 guard 在 Drop 里
    /// 就能摘除条目。
    detached: Arc<parking_lot::Mutex<HashMap<String, CancellationToken>>>,
    /// `GetMcpTools` 发现的 MCP 工具路由，按 `(server, toolName)` 索引。
    /// 与 `subagents` 同生命周期：跨同一会话连续轮次共享，随 actor 销毁释放，
    /// 避免首轮发现后下一轮调用 `CallMcpTool` 时因为不在初始上下文里再次报找不到描述符。
    discovered_mcp_routes: Arc<Mutex<HashMap<(String, String), McpRoute>>>,
    /// 当前运行模型的上下文窗口上限（0 表示未配置 `None`），供工具结果闸门按窗口分档。
    context_window_tokens: Arc<AtomicU64>,
}

pub(crate) struct PendingExec {
    pub call: ToolCall,
    pub context: ExecContext,
    pub started_at_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub stage: ExecStage,
}

pub(crate) enum ExecStage {
    Direct,
    DynamicMcp(pb::McpToolDefinition),
    EditRead,
    EditWrite(EditWrite),
}

#[derive(Clone, Debug, Default)]
pub struct ExecContext {
    pub conversation_id: String,
    pub root_conversation_id: String,
    pub default_subagent_model: String,
    /// 按 `subagent_type` 选择模型；每个类型可以有自己的模型或禁用状态。
    /// 旧实现只取第一条 override，多个子代理类型会全部跑同一个模型。
    pub subagent_models: HashMap<SubagentKind, SubagentModel>,
    pub allow_subagents: bool,
    pub subagents_disabled: bool,
    pub terminals_folder: String,
    /// 客户端给出的 workspace 根(通常只有一个)。Semble 的本地 `repo` 参数只允许落在
    /// 这里面:服务端进程以用户全权限读盘,少了这条边界,一个没有审批的工具就能索引并
    /// 外发任意本地目录(见 `search::search_provider` 的 `check_repository`)。
    pub workspace_paths: Vec<String>,
    pub admin_command_denylist: Vec<String>,
    pub mcp_routes: HashMap<(String, String), McpRoute>,
}

#[derive(Clone, Debug)]
pub struct McpRoute {
    pub name: String,
    pub provider_identifier: String,
    pub tool_name: String,
    pub description: String,
}

#[derive(Clone, Debug)]
pub enum SubagentModel {
    Model(String),
    Disabled,
}

impl ExecContext {
    pub fn task_disabled(&self, call: &ToolCall) -> bool {
        if !call.name.eq_ignore_ascii_case("Task") {
            return false;
        }
        if self.subagents_disabled {
            return true;
        }
        let subagent_type = call
            .arguments
            .as_object()
            .and_then(|arguments| arguments.get("subagent_type"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("generalPurpose");
        matches!(
            self.subagent_models.get(&subagent_kind(subagent_type)),
            Some(SubagentModel::Disabled)
        )
    }

    pub fn prepare_call(&self, call: &ToolCall) -> Result<ToolCall> {
        if !call.name.eq_ignore_ascii_case("Task") {
            return Ok(call.clone());
        }
        let arguments = call
            .arguments
            .as_object()
            .ok_or_else(|| Error::Protocol("Task arguments must be a JSON object".into()))?;
        let subagent_type = arguments
            .get("subagent_type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("generalPurpose");
        if self.task_disabled(call) {
            return Ok(call.clone());
        }
        let model = match self.subagent_models.get(&subagent_kind(subagent_type)) {
            Some(SubagentModel::Model(model)) => model.clone(),
            Some(SubagentModel::Disabled) => unreachable!("disabled Task returned above"),
            None => arguments
                .get("model")
                .and_then(serde_json::Value::as_str)
                .filter(|model| *model != "inherit")
                .unwrap_or(&self.default_subagent_model)
                .to_string(),
        };
        if model.is_empty() {
            return Err(Error::Protocol(format!(
                "Task subagent type {subagent_type} has no model"
            )));
        }
        let mut prepared = call.clone();
        prepared
            .arguments
            .as_object_mut()
            .expect("Task arguments were validated")
            .insert("model".into(), serde_json::Value::String(model));
        Ok(prepared)
    }
}

fn subagent_kind(value: &str) -> SubagentKind {
    if value == "generalPurpose" {
        SubagentKind::GeneralPurpose
    } else {
        SubagentKind::Named(value.into())
    }
}

pub(crate) struct PendingInteraction {
    pub call: ToolCall,
    pub started_at_ms: u64,
}

/// `take_exec_unless_interrupted` 的三种结果。调用方对 `Interrupted`/`Missing` 都按"忽略
/// 这个终态事件"处理,不再制造致命协议错误。
pub(crate) enum ExecTake {
    Taken(Box<PendingExec>),
    Interrupted,
    Missing,
}

/// 审批之后启动的搜索/抓取任务的登记凭据:任务结束(含被 abort/panic)时摘除登记,
/// map 不会随会话增长;Drop 用同步锁,所以在任何上下文里都能摘。
pub(crate) struct DetachedCancellation {
    runtime: CursorToolRuntime,
    call_id: String,
    token: CancellationToken,
}

impl DetachedCancellation {
    pub(crate) fn token(&self) -> CancellationToken {
        self.token.clone()
    }
}

impl Drop for DetachedCancellation {
    fn drop(&mut self) {
        self.runtime.detached.lock().remove(&self.call_id);
    }
}

impl CursorToolRuntime {
    pub fn next_run(&self) -> Self {
        Self {
            next_id: self.next_id.clone(),
            execs: Arc::new(Mutex::new(HashMap::new())),
            interactions: Arc::new(Mutex::new(HashMap::new())),
            completed: Arc::new(Mutex::new(HashMap::new())),
            interrupted: self.interrupted.clone(),
            // 跨轮次共享：父轮结束后客户端可能在下一条流里取消上一轮派出的后台子代理。
            subagents: self.subagents.clone(),
            // 与 interrupted 一样跨轮次共享:旧轮次的搜索/抓取也要能被新轮次的停止路径中断。
            detached: self.detached.clone(),
            discovered_mcp_routes: self.discovered_mcp_routes.clone(),
            context_window_tokens: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn set_context_window_tokens(&self, tokens: Option<u64>) {
        self.context_window_tokens
            .store(tokens.unwrap_or(0), Ordering::Relaxed);
    }

    pub fn context_window_tokens(&self) -> Option<u64> {
        let tokens = self.context_window_tokens.load(Ordering::Relaxed);
        (tokens > 0).then_some(tokens)
    }

    pub async fn reserve_exec(&self, call: &ToolCall, context: &ExecContext) -> Result<u32> {
        self.reserve_exec_stage(call, context, ExecStage::Direct, None)
            .await
    }

    pub(crate) async fn reserve_dynamic_mcp(
        &self,
        call: &ToolCall,
        context: &ExecContext,
        definition: &pb::McpToolDefinition,
    ) -> Result<u32> {
        self.reserve_exec_stage(
            call,
            context,
            ExecStage::DynamicMcp(definition.clone()),
            None,
        )
        .await
    }

    pub(crate) async fn reserve_edit_read(
        &self,
        call: &ToolCall,
        context: &ExecContext,
    ) -> Result<u32> {
        self.reserve_exec_stage(call, context, ExecStage::EditRead, None)
            .await
    }

    pub(crate) async fn reserve_edit_write(
        &self,
        call: &ToolCall,
        context: &ExecContext,
        write: EditWrite,
        started_at_ms: u64,
    ) -> Result<u32> {
        self.reserve_exec_stage(
            call,
            context,
            ExecStage::EditWrite(write),
            Some(started_at_ms),
        )
        .await
    }

    async fn reserve_exec_stage(
        &self,
        call: &ToolCall,
        context: &ExecContext,
        stage: ExecStage,
        started_at_ms: Option<u64>,
    ) -> Result<u32> {
        let id = self.next_id()?;
        self.execs.lock().await.insert(
            id,
            PendingExec {
                call: call.clone(),
                context: context.clone(),
                started_at_ms: started_at_ms.unwrap_or_else(now_ms),
                stdout: String::new(),
                stderr: String::new(),
                stage,
            },
        );
        Ok(id)
    }

    pub async fn reserve_interaction(&self, call: &ToolCall) -> Result<u32> {
        let id = self.next_id()?;
        self.interactions.lock().await.insert(
            id,
            PendingInteraction {
                call: call.clone(),
                started_at_ms: now_ms(),
            },
        );
        Ok(id)
    }

    pub async fn exec_call(&self, id: u32) -> Option<ToolCall> {
        self.execs
            .lock()
            .await
            .get(&id)
            .map(|entry| entry.call.clone())
    }

    pub async fn append_stdout(&self, id: u32, data: &str) -> bool {
        let mut entries = self.execs.lock().await;
        let Some(entry) = entries.get_mut(&id) else {
            return false;
        };
        append_bounded(&mut entry.stdout, "Shell stdout", data);
        true
    }

    pub async fn append_stderr(&self, id: u32, data: &str) -> bool {
        let mut entries = self.execs.lock().await;
        let Some(entry) = entries.get_mut(&id) else {
            return false;
        };
        append_bounded(&mut entry.stderr, "Shell stderr", data);
        true
    }

    pub(crate) async fn take_exec(&self, id: u32) -> Option<PendingExec> {
        let pending = self.execs.lock().await.remove(&id);
        if let Some(pending) = &pending {
            self.completed
                .lock()
                .await
                .insert(id, pending.call.call_id.clone());
        }
        pending
    }

    /// 一次加锁完成"已打断?"与"取走 exec"两件事。
    ///
    /// `is_interrupted` 与 `take_exec` 原本是两次独立加锁,中间还有 await 让出点:用户插话
    /// 正好落在中间时,客户端推来的终态事件会走到 `take_exec` 拿到 None,而调用方把它当成
    /// 致命协议错误(`unknown terminal Exec id`),整轮随之失败 —— 尽管"打断后到达的终态
    /// 事件一律忽略"才是这里的设计意图(见 `codec/response.rs` 与 `stream_closed`)。
    pub(crate) async fn take_exec_unless_interrupted(&self, id: u32) -> ExecTake {
        let mut entries = self.execs.lock().await;
        if self.interrupted.lock().await.contains(&id) {
            entries.remove(&id);
            return ExecTake::Interrupted;
        }
        match entries.remove(&id) {
            Some(pending) => {
                let call_id = pending.call.call_id.clone();
                drop(entries);
                self.completed.lock().await.insert(id, call_id);
                ExecTake::Taken(Box::new(pending))
            }
            None => ExecTake::Missing,
        }
    }

    /// 登记一个审批之后启动的搜索/抓取任务,返回的 guard 在任务结束时摘除条目。
    pub(crate) fn track_detached(&self, call_id: &str) -> DetachedCancellation {
        let token = CancellationToken::new();
        self.detached
            .lock()
            .insert(call_id.to_owned(), token.clone());
        DetachedCancellation {
            runtime: self.clone(),
            call_id: call_id.to_owned(),
            token,
        }
    }

    fn cancel_detached(&self) {
        let mut detached = self.detached.lock();
        let tokens = detached.drain().map(|(_, token)| token).collect::<Vec<_>>();
        drop(detached);
        for token in tokens {
            token.cancel();
        }
    }

    pub(crate) async fn take_interaction(&self, id: u32) -> Option<PendingInteraction> {
        let pending = self.interactions.lock().await.remove(&id);
        if let Some(pending) = &pending {
            self.completed
                .lock()
                .await
                .insert(id, pending.call.call_id.clone());
        }
        pending
    }

    pub async fn completed_call(&self, id: u32) -> Option<String> {
        self.completed.lock().await.get(&id).cloned()
    }

    pub async fn is_interrupted(&self, id: u32) -> bool {
        self.interrupted.lock().await.contains(&id)
    }

    pub async fn clear_completed(&self) {
        self.completed.lock().await.clear();
    }

    pub async fn discard_exec(&self, id: u32) {
        self.execs.lock().await.remove(&id);
    }

    pub async fn discard_interaction(&self, id: u32) {
        self.interactions.lock().await.remove(&id);
    }

    pub async fn drain_running(&self) -> Vec<u32> {
        self.cancel_detached();
        let mut entries = self.execs.lock().await;
        let mut ids = entries.drain().map(|(id, _)| id).collect::<Vec<_>>();
        ids.sort_unstable();
        self.interactions.lock().await.clear();
        self.completed.lock().await.clear();
        self.interrupted.lock().await.clear();
        ids
    }

    pub async fn interrupt_for_run_replacement(&self) -> Vec<u32> {
        self.cancel_detached();
        let mut execs = self.execs.lock().await;
        let mut abort_ids = execs.keys().copied().collect::<Vec<_>>();
        let mut interrupted_ids = abort_ids.clone();
        execs.clear();
        drop(execs);

        let mut interactions = self.interactions.lock().await;
        interrupted_ids.extend(interactions.keys().copied());
        interactions.clear();
        drop(interactions);

        self.completed.lock().await.clear();
        self.interrupted.lock().await.extend(interrupted_ids);
        abort_ids.sort_unstable();
        abort_ids
    }

    pub async fn interrupt_for_message(&self) -> Vec<u32> {
        // 审批之后的抓取/搜索没有交互条目可以清,只能靠取消令牌停下:用户插话意味着这一轮
        // 的工具结果已经不要了,让它们在后台继续跑(最坏是 Semble 的整仓索引)没有意义。
        self.cancel_detached();
        let (abort_ids, interrupted_ids) = {
            let mut entries = self.execs.lock().await;
            let mut abort_ids = Vec::new();
            let mut interrupted_ids = Vec::new();
            entries.retain(|id, entry| {
                interrupted_ids.push(*id);
                let keep_running = entry.call.name.eq_ignore_ascii_case("Task");
                if !keep_running {
                    abort_ids.push(*id);
                }
                keep_running
            });
            (abort_ids, interrupted_ids)
        };
        let interaction_ids = {
            let mut interactions = self.interactions.lock().await;
            let ids = interactions.keys().copied().collect::<Vec<_>>();
            interactions.clear();
            ids
        };
        let mut interrupted = self.interrupted.lock().await;
        interrupted.extend(interrupted_ids);
        interrupted.extend(interaction_ids);
        let mut abort_ids = abort_ids;
        abort_ids.sort_unstable();
        abort_ids
    }

    pub async fn running_exec_ids(&self) -> Vec<u32> {
        let mut ids = self.execs.lock().await.keys().copied().collect::<Vec<_>>();
        ids.sort_unstable();
        ids
    }

    /// 所有活跃 Task exec 中 `call_id` 与给定值相同的 id。
    ///
    /// 取消子代理的 fallback 只能在恰好一个候选时使用；`call_id` 只在轮内唯一，出现多个
    /// 候选时不能任意挑一个（见 `CancelSubagentAction` 的调用点）。
    pub(crate) async fn running_task_exec_ids(&self, call_id: &str) -> Vec<u32> {
        let mut ids = self
            .execs
            .lock()
            .await
            .iter()
            .filter_map(|(id, entry)| {
                (entry.call.call_id == call_id && entry.call.name.eq_ignore_ascii_case("Task"))
                    .then_some(*id)
            })
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids
    }

    /// 按工具调用身份找活跃 exec（不区分工具类型）。
    pub(crate) async fn exec_id_for_call(&self, call_id: &str) -> Option<u32> {
        self.execs
            .lock()
            .await
            .iter()
            .find_map(|(id, entry)| (entry.call.call_id == call_id).then_some(*id))
    }

    /// 记下已提交的 Task 结果里的两个身份：`agent_id` → Task `call_id`。
    ///
    /// 后台 Task 的派发结果一提交 exec 就被摘走，取消动作只能靠这张表把客户端发来的
    /// 子代理身份还原成父工具调用。值覆盖写入：同一 agent id 被复用时以最新一次 Task
    /// 为准（组合了 `resume_agent_id` 的调用仍然属于最新父调用）。
    pub(crate) async fn remember_subagent(&self, agent_id: &str, tool_call_id: &str) {
        if agent_id.is_empty() || tool_call_id.is_empty() {
            return;
        }
        self.subagents
            .lock()
            .await
            .insert(agent_id.to_owned(), tool_call_id.to_owned());
    }

    /// 客户端取消用的子代理身份对应的父 Task 工具调用。
    pub(crate) async fn subagent_tool_call(&self, agent_id: &str) -> Option<String> {
        self.subagents.lock().await.get(agent_id).cloned()
    }

    /// 记住 `GetMcpTools` 成功返回的服务器与工具列表，供后续 `CallMcpTool` 直接路由。
    pub(crate) async fn remember_mcp_state(&self, result: &pb::McpStateExecResult) {
        let Some(pb::mcp_state_exec_result::Result::Success(success)) = result.result.as_ref()
        else {
            return;
        };
        let mut routes = self.discovered_mcp_routes.lock().await;
        for server in &success.servers {
            let server_id = server.server_identifier.trim();
            if server_id.is_empty() {
                continue;
            }
            let server_name = server.server_name.trim();
            let default_provider = if server_name.is_empty() {
                server_id
            } else {
                server_name
            };
            for tool in &server.tools {
                let tool_name = tool.tool_name.trim();
                if tool_name.is_empty() {
                    continue;
                }
                let route = McpRoute {
                    name: if tool.name.trim().is_empty() {
                        format!("{server_id}-{tool_name}")
                    } else {
                        tool.name.clone()
                    },
                    provider_identifier: if tool.provider_identifier.trim().is_empty() {
                        default_provider.to_owned()
                    } else {
                        tool.provider_identifier.clone()
                    },
                    tool_name: tool.tool_name.clone(),
                    description: tool.description.clone(),
                };
                routes.insert(
                    (server.server_identifier.clone(), tool.tool_name.clone()),
                    route.clone(),
                );
                if !server_name.is_empty() && server_name != server_id {
                    routes.insert((server.server_name.clone(), tool.tool_name.clone()), route);
                }
            }
        }
    }

    pub(crate) async fn mcp_route(&self, server: &str, tool: &str) -> Option<McpRoute> {
        self.discovered_mcp_routes
            .lock()
            .await
            .get(&(server.to_owned(), tool.to_owned()))
            .cloned()
    }

    fn next_id(&self) -> Result<u32> {
        self.next_id
            .fetch_add(1, Ordering::Relaxed)
            .checked_add(1)
            .ok_or_else(|| Error::Protocol("Cursor message id space exhausted".into()))
    }
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// 一个 Task 工具终态里的两个身份：`agent_id`（子代理/子会话身份）与 Task `call_id`。
pub(crate) fn task_identity_from_tool_call(call: &pb::ToolCall) -> Option<(&str, &str)> {
    let pb::tool_call::Tool::TaskToolCall(task) = call.tool.as_ref()? else {
        return None;
    };
    let pb::task_result::Result::Success(success) = task.result.as_ref()?.result.as_ref()? else {
        return None;
    };
    let agent_id = success.agent_id.as_deref().filter(|id| !id.is_empty())?;
    let call_id = call.tool_call_id.as_deref().filter(|id| !id.is_empty())?;
    Some((agent_id, call_id))
}

/// 把 `InterruptedPendingToolCallResolution` 还原成执行器认识的终态消息。
///
/// 协议里这一步只允许 shell/task 两种形状（`InterruptedPendingToolCallResolution`
/// 的 oneof）；它们正好是"取消时唯一结果载体"的两类调用。Task 用后端的
/// `TaskResult` 表达，执行侧的渲染入口吃的是 `SubagentResult`，这里做一次无损字段搬运，
/// 不引入第二套结果语义。
pub(crate) fn resolution_exec_message(
    resolution: &pb::InterruptedPendingToolCallResolution,
) -> Option<pb::exec_client_message::Message> {
    use pb::interrupted_pending_tool_call_resolution::Resolution;
    Some(match resolution.resolution.as_ref()? {
        Resolution::ShellResult(result) => {
            pb::exec_client_message::Message::ShellResult(result.clone())
        }
        Resolution::TaskResult(result) => {
            pb::exec_client_message::Message::SubagentResult(task_result_to_subagent(result))
        }
    })
}

fn task_result_to_subagent(result: &pb::TaskResult) -> pb::SubagentResult {
    let result = match result.result.as_ref() {
        Some(pb::task_result::Result::Success(success)) => {
            // `TaskSuccess.is_background` 是独立布尔值；执行侧渲染只看
            // `background_reason`。为保留"后台任务不当作被取消"的语义，原因未填但
            // 明确标了后台时补成 AgentRequest（渲染出的 ToolCall 也只在这里使用）。
            let background_reason = if success.is_background
                && success.background_reason == pb::SubagentBackgroundReason::Unspecified as i32
            {
                pb::SubagentBackgroundReason::AgentRequest as i32
            } else {
                success.background_reason
            };
            Some(pb::subagent_result::Result::Success(pb::SubagentSuccess {
                agent_id: success.agent_id.clone().unwrap_or_default(),
                final_message: success.result_suffix.clone(),
                tool_call_count: 0,
                background_reason,
                transcript_path: success.transcript_path.clone(),
            }))
        }
        Some(pb::task_result::Result::Error(error)) => {
            Some(pb::subagent_result::Result::Error(pb::SubagentError {
                agent_id: None,
                error: error.error.clone(),
            }))
        }
        None => None,
    };
    pb::SubagentResult { result }
}

/// 流式输出边到边收口:上限与 gate 的 `SHELL_STREAM_LIMIT` 是同一个数,不会出现
/// "服务端留一档、模型只看另一档"的两套数字。服务端不该把内存上界交给客户端字段
/// (`file_output_threshold_bytes`)决定,所以超出后立刻留头尾并标注省略;结果长度正好
/// 落在上限内,后面的 gate 再截一次就是空操作。
fn append_bounded(target: &mut String, name: &str, data: &str) {
    target.push_str(data);
    if target.len() <= gate::SHELL_STREAM_LIMIT {
        return;
    }
    let bounded = gate::truncate_edges(name, target, gate::SHELL_STREAM_LIMIT);
    *target = bounded;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 累积必须有上界:客户端是否遵守 40 000 字节的输出阈值,不该决定服务端内存。
    #[test]
    fn streamed_shell_output_is_capped_while_it_accumulates() {
        let mut stdout = String::new();
        for _ in 0..64 {
            append_bounded(&mut stdout, "Shell stdout", &"x".repeat(4096));
        }

        assert!(
            stdout.len() <= gate::SHELL_STREAM_LIMIT,
            "累积不得超过上限: {} 字节",
            stdout.len()
        );
        assert!(stdout.contains("truncated"), "超限要留下标注: {stdout}");

        // 内容已经在上限内,后面的 gate 不会再截一次(否则会出现两条标注)。
        assert_eq!(
            gate::truncate_edges("Shell stdout", &stdout, gate::SHELL_STREAM_LIMIT),
            stdout
        );
    }

    /// 截断必须落在 UTF-8 边界上:命令输出里中英文混排很常见。
    #[test]
    fn truncation_never_splits_a_character() {
        let mut stdout = String::new();
        for _ in 0..2000 {
            append_bounded(&mut stdout, "Shell stdout", "中文输出 mixed 🚀 ");
        }

        assert!(stdout.len() <= gate::SHELL_STREAM_LIMIT);
        assert!(stdout.starts_with("中文输出"));
        assert!(stdout.contains("truncated"));
    }

    fn call(call_id: &str) -> ToolCall {
        ToolCall {
            index: 0,
            call_id: call_id.into(),
            model_call_id: format!("model-{call_id}"),
            name: "WebFetch".into(),
            arguments_text: String::new(),
            arguments: serde_json::json!({"url": "https://example.com"}),
            argument_error: None,
        }
    }

    /// 用户插话与终态事件抢时序时,终态事件必须被判为"已打断"而不是"未知 id":
    /// 后者以前会变成致命协议错误,整轮跟着失败。
    #[tokio::test]
    async fn a_terminal_event_that_races_an_interrupt_is_not_reported_as_unknown() {
        let runtime = CursorToolRuntime::default();
        let id = runtime
            .reserve_exec(&call("c1"), &ExecContext::default())
            .await
            .unwrap();

        // 用户插话:把 exec 移出 execs 并记入 interrupted —— 正是"检查之后才落地"的结果。
        runtime.interrupt_for_message().await;
        assert!(runtime.is_interrupted(id).await);

        match runtime.take_exec_unless_interrupted(id).await {
            ExecTake::Interrupted => {}
            ExecTake::Taken(_) => panic!("被摘除的 exec 不该还能取到"),
            ExecTake::Missing => panic!("已打断的 id 不能被当成未知 id"),
        }
    }

    /// 完全没有登记过的 id 仍然只算"忽略",不再让整轮失败。
    #[tokio::test]
    async fn an_unregistered_terminal_event_is_missing_rather_than_fatal() {
        let runtime = CursorToolRuntime::default();
        assert!(matches!(
            runtime.take_exec_unless_interrupted(7).await,
            ExecTake::Missing
        ));
    }

    /// 审批之后启动的搜索/抓取必须随"停止/断连"一起被取消:它们不在 execs 里。
    #[tokio::test]
    async fn detached_search_work_is_cancelled_with_the_run() {
        let runtime = CursorToolRuntime::default();
        let guard = runtime.track_detached("fetch-call");
        let token = guard.token();
        assert!(!token.is_cancelled());

        runtime.drain_running().await;

        assert!(token.is_cancelled(), "断连时抓取任务必须被取消");
        drop(guard);
        assert!(runtime.detached.lock().is_empty(), "登记要随任务结束摘除");
    }

    /// 用户插话同样要停掉审批之后的抓取(以前这条路径只清 interactions)。
    #[tokio::test]
    async fn a_user_message_cancels_detached_search_work() {
        let runtime = CursorToolRuntime::default();
        // guard 必须活到插话之后:它的生命周期就是这次登记的存活期(实际由任务持有)。
        let guard = runtime.track_detached("search-call");
        let token = guard.token();

        runtime.interrupt_for_message().await;

        assert!(token.is_cancelled());
        drop(guard);
    }

    /// 多个 subagent_type 的 override 必须各取各的模型；旧实现只取第一条，
    /// 所有子代理都会跑同一个模型。
    #[test]
    fn task_model_override_is_selected_by_subagent_type() {
        let context = ExecContext {
            default_subagent_model: "default-model".into(),
            subagent_models: HashMap::from([
                (
                    SubagentKind::GeneralPurpose,
                    SubagentModel::Model("general-model".into()),
                ),
                (
                    SubagentKind::Named("explore".into()),
                    SubagentModel::Model("explore-model".into()),
                ),
            ]),
            ..ExecContext::default()
        };
        let call = |subagent_type: &str| ToolCall {
            index: 0,
            call_id: format!("task-{subagent_type}"),
            model_call_id: "model-call".into(),
            name: "Task".into(),
            arguments_text: String::new(),
            arguments: serde_json::json!({
                "subagent_type": subagent_type,
                "description": "test",
                "prompt": "test"
            }),
            argument_error: None,
        };

        for (subagent_type, expected) in [
            ("generalPurpose", "general-model"),
            ("explore", "explore-model"),
        ] {
            let prepared = context.prepare_call(&call(subagent_type)).unwrap();
            assert_eq!(
                prepared
                    .arguments
                    .get("model")
                    .and_then(|value| value.as_str()),
                Some(expected),
                "{subagent_type}"
            );
        }
    }
}
