//! Compiles non-interrupting runtime information into append-only Messages.
use std::collections::BTreeMap;

use crate::{cursor::protocol::proto::agent::v1 as pb, Result};

pub(super) const FOLLOW_UP: &str = concat!(
    "Perform any necessary follow-up actions in response to the subagent completion above. ",
    "If no follow-up work is needed, no further action is required. ",
    "If you mention an agent or subagent in your response, link it with `[Name](id)` ",
    "instead of a generic label such as `[agent]`, `[worker]`, or `[subagent]`. ",
    "Don't repeat the same confirmation every time."
);

pub(super) const SHELL_FOLLOW_UP: &str = concat!(
    "Briefly inform the user about the task result and perform any follow-up actions (if needed). ",
    "If there's no follow-ups needed, don't explicitly say that."
);

#[derive(Debug)]
pub(crate) struct Projection {
    pub context: String,
    pub turn_user: pb::UserMessage,
}

/// 服务端自己发起唤醒时用的完成动作：字段与客户端发来的通知同源。
///
/// 身份由 `subagent_id` + `tool_call_id` 决定（`KIND:subagent_id:tool_call_id`），
/// 与客户端自己发送时的算法一致，所以两边天然去重；`title` 是父会话里那次 Task 的
/// 描述，`detail` 是子代理的收尾文本。
pub(crate) fn subagent_completion(
    subagent_id: &str,
    tool_call_id: &str,
    title: &str,
    detail: Option<&str>,
    status: pb::BackgroundTaskStatus,
) -> pb::BackgroundTaskCompletionAction {
    pb::BackgroundTaskCompletionAction {
        completions: vec![pb::BackgroundTaskCompletion {
            task_id: subagent_id.to_owned(),
            kind: pb::BackgroundTaskKind::Subagent as i32,
            status: status as i32,
            title: title.to_owned(),
            detail: detail.map(str::to_owned),
            output_path: None,
            thread_id: None,
            reason: pb::BackgroundTaskCompletionReason::TaskFinished as i32,
            subagent_id: Some(subagent_id.to_owned()),
            tool_call_id: Some(tool_call_id.to_owned()),
            notification_context: pb::BackgroundTaskNotificationContext::Unspecified as i32,
            ..Default::default()
        }],
    }
}

pub(crate) fn project(
    action: &pb::BackgroundTaskCompletionAction,
    mode: i32,
) -> Result<Option<Projection>> {
    if action.completions.is_empty() {
        tracing::debug!("background task completion action contains no completion; ignoring");
        return Ok(None);
    }

    let mut completions = BTreeMap::new();
    let mut has_shell = false;
    let mut has_subagent = false;
    for (index, completion) in action.completions.iter().enumerate() {
        if completion.record_only {
            continue;
        }
        let reason_line = match pb::BackgroundTaskCompletionReason::try_from(completion.reason) {
            Ok(
                pb::BackgroundTaskCompletionReason::TaskProgress
                | pb::BackgroundTaskCompletionReason::WorkerReparented,
            ) => continue,
            Ok(
                pb::BackgroundTaskCompletionReason::TaskFinished
                | pb::BackgroundTaskCompletionReason::Unspecified,
            ) => None,
            Ok(pb::BackgroundTaskCompletionReason::WorkerMessage) => Some("worker_message"),
            Ok(pb::BackgroundTaskCompletionReason::WorkerNeedsAttention) => {
                Some("worker_needs_attention")
            }
            Ok(pb::BackgroundTaskCompletionReason::ProjectSessionMessage) => {
                Some("project_session_message")
            }
            Err(_) => {
                tracing::warn!(
                    reason = completion.reason,
                    detail = %describe(action),
                    "ignoring background task completion with unknown reason"
                );
                continue;
            }
        };
        let (kind_label, kind_key, agent_id) =
            match pb::BackgroundTaskKind::try_from(completion.kind) {
                Ok(pb::BackgroundTaskKind::Shell) => {
                    has_shell = true;
                    ("shell", pb::BackgroundTaskKind::Shell.as_str_name(), None)
                }
                Ok(pb::BackgroundTaskKind::Subagent) => {
                    has_subagent = true;
                    // 与 Cursor 3.34.14 客户端镜像（subagentId || taskId）和官方服务端一致：
                    // 子代理通知未填 subagent_id 时回退到 task_id，不再误拒整轮 Run。
                    let agent_id = non_empty(completion.subagent_id.as_deref())
                        .or_else(|| non_empty(Some(completion.task_id.as_str())));
                    (
                        "subagent",
                        pb::BackgroundTaskKind::Subagent.as_str_name(),
                        agent_id,
                    )
                }
                Ok(pb::BackgroundTaskKind::Unspecified) | Err(_) => {
                    tracing::warn!(
                        kind = completion.kind,
                        detail = %describe(action),
                        "ignoring background task completion with unknown kind"
                    );
                    continue;
                }
            };
        let task_id = non_empty(Some(completion.task_id.as_str()));
        // 未知 status 就是「这条通知是什么结果」的真实不确定性。以前一律降级成「unknown」
        // 仍然放进投影，于是一条非终态事件也会被当成完成通知，触发一轮多余的模型调用。
        // 现在只放行确实可判定的结果。
        let status_label = match pb::BackgroundTaskStatus::try_from(completion.status) {
            Ok(pb::BackgroundTaskStatus::Success) => "success",
            Ok(pb::BackgroundTaskStatus::Error) => "error",
            Ok(pb::BackgroundTaskStatus::Aborted) => "aborted",
            // `Unspecified` 只与非终态 reason 一起出现时才是「一条消息」；与终态 reason 搭配
            // 等于服务端没告诉我们结果，那就不该凭空制造一个完成事件。
            Ok(pb::BackgroundTaskStatus::Unspecified) if reason_line.is_some() => "unknown",
            Ok(pb::BackgroundTaskStatus::Unspecified) | Err(_) => {
                tracing::warn!(
                    status = completion.status,
                    detail = %describe(action),
                    "ignoring background task completion without a terminal or message-only status"
                );
                continue;
            }
        };
        let tool_call_id = non_empty(completion.tool_call_id.as_deref());
        let task_identity = agent_id.or(task_id);
        let identity = match (task_identity, tool_call_id) {
            (Some(task), Some(call)) => format!("{kind_key}:{task}:{call}"),
            (Some(task), None) => format!("{kind_key}:{task}"),
            (None, Some(call)) => format!("{kind_key}:unknown:{call}"),
            (None, None) => format!("{kind_key}:unknown:{index}"),
        };
        if completions.contains_key(&identity) {
            tracing::debug!(
                identity = %identity,
                "ignoring duplicate background task completion in batch"
            );
            continue;
        }
        let context =
            completion_context(completion, kind_label, status_label, agent_id, reason_line);
        completions.insert(identity, (completion, context));
    }

    // 整批只有 record_only 或信息性/进度通知时返回 None，让调用方安全忽略，不要判死整轮 Run。
    let Some((first, _)) = completions.values().next() else {
        tracing::debug!(
            completions = action.completions.len(),
            "background task notification contains no actionable entry; ignoring the batch"
        );
        return Ok(None);
    };
    tracing::info!(
        completions = completions.len(),
        tasks = %completions.keys().cloned().collect::<Vec<_>>().join(" "),
        has_shell,
        has_subagent,
        "accepted a background task completion"
    );
    let text = match (has_shell, has_subagent) {
        (true, false) | (false, false) => SHELL_FOLLOW_UP.into(),
        (false, true) => FOLLOW_UP.into(),
        (true, true) => format!("{SHELL_FOLLOW_UP}\n\n{FOLLOW_UP}"),
    };
    Ok(Some(Projection {
        context: completions
            .values()
            .map(|(_, context)| context.as_str())
            .collect::<Vec<_>>()
            .join("\n\n"),
        turn_user: pb::UserMessage {
            text,
            message_id: format!(
                "background-completed:{}",
                completions.keys().cloned().collect::<Vec<_>>().join(":")
            ),
            mode,
            is_simulated_msg: Some(true),
            simulated_msg_reason: Some(pb::SimulatedMsgReason::BackgroundTaskCompletion as i32),
            simulated_message_metadata: Some(pb::user_message::SimulatedMessageMetadata {
                title: non_empty(Some(first.title.as_str())).map(str::to_owned),
                task_id: non_empty(Some(first.task_id.as_str())).map(str::to_owned),
                ..Default::default()
            }),
            ..Default::default()
        },
    }))
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

/// 拒绝一条后台完成通知时，把"这条通知里到底有什么"写进日志：每条 completion 的
/// kind / reason / status 原值，以及四个必需字段是否存在。只记存在性，不记内容。
fn describe(action: &pb::BackgroundTaskCompletionAction) -> String {
    action
        .completions
        .iter()
        .take(4)
        .map(|completion| {
            format!(
                "[kind={} reason={} status={} task_id={} title={} subagent_id={} tool_call_id={}]",
                completion.kind,
                completion.reason,
                completion.status,
                present(&completion.task_id),
                present(&completion.title),
                present(completion.subagent_id.as_deref().unwrap_or_default()),
                present(completion.tool_call_id.as_deref().unwrap_or_default()),
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn present(value: &str) -> &'static str {
    if value.trim().is_empty() {
        "no"
    } else {
        "yes"
    }
}

fn completion_context(
    completion: &pb::BackgroundTaskCompletion,
    kind_label: &str,
    status: &str,
    agent_id: Option<&str>,
    reason_line: Option<&str>,
) -> String {
    let mut fields = vec![format!("kind: {kind_label}"), format!("status: {status}")];
    optional_field(&mut fields, "reason", reason_line);
    optional_field(
        &mut fields,
        "task_id",
        non_empty(Some(completion.task_id.as_str())),
    );
    optional_field(
        &mut fields,
        "title",
        non_empty(Some(completion.title.as_str())),
    );
    optional_field(
        &mut fields,
        "tool_call_id",
        non_empty(completion.tool_call_id.as_deref()),
    );
    optional_field(&mut fields, "agent_id", agent_id);
    optional_field(&mut fields, "detail", completion.detail.as_deref());
    optional_field(
        &mut fields,
        "output_path",
        completion.output_path.as_deref(),
    );
    optional_field(&mut fields, "thread_id", completion.thread_id.as_deref());
    format!(
        "<system_notification>\nThe following task has finished. If you were already aware, ignore this notification and do not restate prior responses.\n\n<task>\n{}\n</task>\n</system_notification>",
        fields.join("\n")
    )
}

fn optional_field(fields: &mut Vec<String>, name: &str, value: Option<&str>) {
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        fields.push(format!("{name}: {value}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 服务端自己发起的唤醒要与客户端发来的通知同形状：同样的完成上下文、
    /// 同样的模拟轮标记、同样的事件身份——这样两条来源天然去重。
    #[test]
    fn a_server_side_wakeup_matches_the_client_notification_shape() {
        let action = subagent_completion(
            "child-id",
            "task-call",
            "研究多智能体模式",
            Some("child result"),
            pb::BackgroundTaskStatus::Success,
        );
        let projection = project(&action, pb::AgentMode::Agent as i32)
            .unwrap()
            .expect("server-side wakeup completes a task");
        assert!(projection.context.contains("kind: subagent"));
        assert!(projection.context.contains("agent_id: child-id"));
        assert!(projection.context.contains("child result"));
        assert_eq!(
            projection.turn_user.simulated_msg_reason,
            Some(pb::SimulatedMsgReason::BackgroundTaskCompletion as i32)
        );

        let event_id = format!(
            "background-completed:{}:child-id:task-call",
            pb::BackgroundTaskKind::Subagent.as_str_name()
        );
        let message = crate::cursor::compile::wakeup_message(&event_id, &projection.context)
            .expect("wakeup message");
        assert_eq!(message.runtime_event_id.as_deref(), Some(event_id.as_str()));
        let crate::model::MessageContent::Parts { parts } = &message.content else {
            panic!("wakeup message must be parts");
        };
        let [crate::model::ContentPart::Text { text }] = parts.as_slice() else {
            panic!("wakeup message must be one text part");
        };
        assert!(text.contains("kind: subagent"));
        assert!(text.contains("child result"));
        assert!(text.contains(FOLLOW_UP));
    }

    /// 只有进度/改派通知的批次没有可投影的完成事件：返回 None 让调用方忽略，
    /// 而不是报协议错误把整轮 run 判死。
    #[test]
    fn a_batch_without_a_finished_task_is_ignored() {
        let mut action = subagent_completion(
            "child-id",
            "task-call",
            "研究多智能体模式",
            None,
            pb::BackgroundTaskStatus::Success,
        );
        action.completions[0].reason = pb::BackgroundTaskCompletionReason::TaskProgress as i32;

        assert!(project(&action, pb::AgentMode::Agent as i32)
            .unwrap()
            .is_none());
    }

    /// 同一批里既有进度通知又有真正的完成通知：投影只看完成的那条。
    #[test]
    fn progress_notifications_ride_along_with_a_finished_task() {
        let mut action = subagent_completion(
            "child-id",
            "task-call",
            "研究多智能体模式",
            Some("child result"),
            pb::BackgroundTaskStatus::Success,
        );
        let mut progress = action.completions[0].clone();
        progress.reason = pb::BackgroundTaskCompletionReason::TaskProgress as i32;
        progress.tool_call_id = Some("progress-call".into());
        action.completions.push(progress);

        let projection = project(&action, pb::AgentMode::Agent as i32)
            .unwrap()
            .expect("one finished task is enough");
        assert!(projection.context.contains("tool_call_id: task-call"));
        assert!(!projection.context.contains("progress-call"));
    }

    /// 复现线上 `b1d81b7a`：Cursor 3.34.14 发出 subagent 完成通知时省略 `subagent_id`，
    /// 官方处理器按 `subagentId ?? taskId` 回退，不能再直接拒绝整轮 Run。
    #[test]
    fn subagent_completion_without_subagent_id_falls_back_to_task_id() {
        let action = pb::BackgroundTaskCompletionAction {
            completions: vec![pb::BackgroundTaskCompletion {
                task_id: "sub-123".into(),
                kind: pb::BackgroundTaskKind::Subagent as i32,
                status: pb::BackgroundTaskStatus::Success as i32,
                title: "Explore".into(),
                detail: Some("done".into()),
                reason: pb::BackgroundTaskCompletionReason::TaskFinished as i32,
                subagent_id: None,
                tool_call_id: Some("call-1".into()),
                ..Default::default()
            }],
        };
        let projection = project(&action, pb::AgentMode::Agent as i32)
            .unwrap()
            .expect("missing subagent_id falls back to task_id");
        assert!(projection.context.contains("agent_id: sub-123"));
        assert_eq!(
            projection.turn_user.message_id,
            "background-completed:BACKGROUND_TASK_KIND_SUBAGENT:sub-123:call-1"
        );
    }

    /// Cursor proto 中 `tool_call_id` 同样是 optional，缺失时仍能投影且不输出空字段。
    #[test]
    fn subagent_completion_without_tool_call_id_is_accepted() {
        let action = pb::BackgroundTaskCompletionAction {
            completions: vec![pb::BackgroundTaskCompletion {
                task_id: "sub-456".into(),
                kind: pb::BackgroundTaskKind::Subagent as i32,
                status: pb::BackgroundTaskStatus::Success as i32,
                title: "Inspect".into(),
                reason: pb::BackgroundTaskCompletionReason::TaskFinished as i32,
                subagent_id: Some("sub-456".into()),
                tool_call_id: None,
                ..Default::default()
            }],
        };
        let projection = project(&action, pb::AgentMode::Agent as i32)
            .unwrap()
            .expect("missing tool_call_id is still projected");
        assert!(projection.context.contains("agent_id: sub-456"));
        assert!(!projection.context.contains("tool_call_id:"));
        assert_eq!(
            projection.turn_user.message_id,
            "background-completed:BACKGROUND_TASK_KIND_SUBAGENT:sub-456"
        );
    }

    #[test]
    fn record_only_and_empty_batches_are_ignored() {
        let empty = pb::BackgroundTaskCompletionAction {
            completions: Vec::new(),
        };
        assert!(project(&empty, pb::AgentMode::Agent as i32)
            .unwrap()
            .is_none());

        let mut action = subagent_completion(
            "child-id",
            "task-call",
            "Task",
            None,
            pb::BackgroundTaskStatus::Success,
        );
        action.completions[0].record_only = true;
        assert!(project(&action, pb::AgentMode::Agent as i32)
            .unwrap()
            .is_none());
    }

    #[test]
    fn new_reasons_unknown_enums_and_duplicates_degrade_without_failing() {
        let mut msg = subagent_completion(
            "child-1",
            "call-1",
            "Worker",
            Some("need input"),
            pb::BackgroundTaskStatus::Success,
        );
        msg.completions[0].reason = pb::BackgroundTaskCompletionReason::WorkerMessage as i32;
        let mut reparented = msg.completions[0].clone();
        reparented.task_id = "child-2".into();
        reparented.reason = pb::BackgroundTaskCompletionReason::WorkerReparented as i32;
        let mut unknown_reason = msg.completions[0].clone();
        unknown_reason.task_id = "child-3".into();
        unknown_reason.reason = 99;
        let duplicate = msg.completions[0].clone();
        let unknown_status = pb::BackgroundTaskCompletion {
            task_id: "misc-status".into(),
            kind: pb::BackgroundTaskKind::Subagent as i32,
            status: 99,
            title: "Misc".into(),
            reason: pb::BackgroundTaskCompletionReason::TaskFinished as i32,
            tool_call_id: Some("call-misc".into()),
            ..Default::default()
        };
        // 未知 kind 无法判定它属于 Shell 还是子代理，绝不能降级成 Shell 完成去触发新一轮
        // 模型调用；未知 reason / 未知 status 同理，都只能被丢弃。
        let unknown_kind = pb::BackgroundTaskCompletion {
            task_id: "misc-kind".into(),
            kind: 99,
            status: pb::BackgroundTaskStatus::Success as i32,
            title: "Misc".into(),
            reason: pb::BackgroundTaskCompletionReason::TaskFinished as i32,
            tool_call_id: Some("call-misc-kind".into()),
            ..Default::default()
        };

        let action = pb::BackgroundTaskCompletionAction {
            completions: vec![
                msg.completions[0].clone(),
                reparented,
                unknown_reason,
                duplicate,
                unknown_status,
                unknown_kind.clone(),
            ],
        };
        let projection = project(&action, pb::AgentMode::Agent as i32)
            .unwrap()
            .expect("actionable entries survive unknown enums and duplicates");
        assert!(projection.context.contains("reason: worker_message"));
        assert!(projection.context.contains("status: success"));
        assert!(
            !projection.context.contains("misc-status"),
            "未知 status 的通知不能被当成完成事件：{}",
            projection.context
        );
        assert!(
            !projection.context.contains("misc-kind"),
            "未知 kind 的通知不能被当成 Shell 完成：{}",
            projection.context
        );

        let only_unknown_kind = pb::BackgroundTaskCompletionAction {
            completions: vec![unknown_kind],
        };
        assert!(project(&only_unknown_kind, pb::AgentMode::Agent as i32)
            .unwrap()
            .is_none());
    }

    /// 未知的 status 枚举值（客户端新增的「进行中」或「仅记录」状态）不能当成完成通知：
    /// 那样会凭空触发一轮 follow-up 与工具执行。
    #[test]
    fn a_lone_unknown_status_is_dropped_instead_of_starting_a_turn() {
        let action = pb::BackgroundTaskCompletionAction {
            completions: vec![pb::BackgroundTaskCompletion {
                task_id: "sub-unknown".into(),
                kind: pb::BackgroundTaskKind::Subagent as i32,
                status: 99,
                title: "Explore".into(),
                reason: pb::BackgroundTaskCompletionReason::TaskFinished as i32,
                subagent_id: Some("sub-unknown".into()),
                tool_call_id: Some("call-unknown".into()),
                ..Default::default()
            }],
        };
        assert!(project(&action, pb::AgentMode::Agent as i32)
            .unwrap()
            .is_none());
    }

    /// `Unspecified` 配上终态 reason 等于「服务端没说结果」：同样不能制造完成事件。
    #[test]
    fn an_unspecified_status_with_a_finished_reason_is_dropped() {
        let mut action = subagent_completion(
            "sub-unspecified",
            "call-unspecified",
            "Explore",
            Some("result"),
            pb::BackgroundTaskStatus::Unspecified,
        );
        action.completions[0].reason = pb::BackgroundTaskCompletionReason::TaskFinished as i32;
        assert!(project(&action, pb::AgentMode::Agent as i32)
            .unwrap()
            .is_none());
    }

    /// `Unspecified` 配非终态 reason（worker 发来一条消息）仍是真实事件，必须继续投影。
    #[test]
    fn an_unspecified_status_with_a_worker_message_still_projects() {
        let mut action = subagent_completion(
            "sub-message",
            "call-message",
            "Worker",
            Some("need input"),
            pb::BackgroundTaskStatus::Unspecified,
        );
        action.completions[0].reason = pb::BackgroundTaskCompletionReason::WorkerMessage as i32;
        let projection = project(&action, pb::AgentMode::Agent as i32)
            .unwrap()
            .expect("worker message is still actionable");
        assert!(projection.context.contains("status: unknown"));
        assert!(projection.context.contains("reason: worker_message"));
    }
}
