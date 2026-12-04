//! Defines provider-independent model requests and streaming responses.
use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::{ModelSpec, ProjectedContent, ProjectedMessage, ToolDefinition};

const PROVIDER_TOOL_CALL_ID_MAX_CHARS: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PromptSpec {
    pub instructions: String,
    pub tools: Vec<ToolDefinition>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ModelRequest {
    pub prompt: PromptSpec,
    pub model: ModelSpec,
    pub history: Vec<ProjectedMessage>,
}

/// 一次模型调用在业务上的用途。
///
/// 自动压缩的摘要调用与普通对话共用 `llm_calls`：它确实是一次 provider 调用，用量也要
/// 计费统计。但它的输入是被裁剪过的重放历史，不代表会话当前的上下文长度；上下文用量
/// 锚点只读 [`CallPurpose::Chat`] 的行，否则摘要调用之后的估算会按"重放输入"起算。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallPurpose {
    #[default]
    Chat,
    CompactionSummary,
    /// 由本机网关替不支持图片的模型生成图片描述；不是会话的上下文锚点。
    Vision,
}

impl CallPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::CompactionSummary => "compaction-summary",
            Self::Vision => "vision",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ModelInvocation {
    pub client_source: super::CallClient,
    pub call_id: String,
    pub run_id: String,
    pub conversation_id: String,
    pub provider_call_index: u64,
    /// 这次调用是普通对话还是压缩摘要；只有普通对话会更新上下文用量锚点。
    pub purpose: CallPurpose,
    pub request: ModelRequest,
}

/// provider 可见、但**不会持久化**的瞬时尾巴消息身份。
///
/// run 侧在历史以 assistant 结尾时追加它（`run::history::user_terminated`）：provider 把
/// assistant 结尾的历史读成 prefill、Anthropic 直接拒绝，所以必须补一条 user 消息；但它
/// 不进库，所以它也不是 provider 历史与持久化历史的公共前缀的一部分。
pub const CONTINUE_TAIL_MESSAGE_ID: &str = "runtime:continue";
pub const COMPACTION_TAIL_MESSAGE_ID: &str = "compaction:instruction";

const TRANSIENT_TAIL_MESSAGE_IDS: [&str; 2] =
    [CONTINUE_TAIL_MESSAGE_ID, COMPACTION_TAIL_MESSAGE_ID];

impl ModelInvocation {
    /// 观测层写上下文用量锚点（`llm_calls.message_count`）用的"已持久化消息条数"。
    ///
    /// 锚点的语义是"这条**持久化**前缀 + 当时 provider 报的 input tokens"：下一个 run 拿
    /// 它当切片起点（`run::compaction::estimated_tokens`），只有计到持久化历史为止才对。
    /// `request.history.len()` 会把上面那条瞬时尾巴算进去，于是下标偏大一位——切片正好
    /// 从"锚点之后第一条新消息"的**下一条**开始，那条消息的 token 既不在锚点里、也不在
    /// 增量里（审计 09/F7）。尾巴只可能出现在末尾，所以这里只看最后一条。
    pub fn persisted_message_count(&self) -> usize {
        let history = &self.request.history;
        let transient = history.last().is_some_and(|message| {
            TRANSIENT_TAIL_MESSAGE_IDS.contains(&message.message_id.as_str())
        });
        history.len() - usize::from(transient)
    }
}

pub(crate) fn normalize_provider_tool_call_ids(history: &mut [ProjectedMessage]) {
    for message in history {
        match &mut message.content {
            ProjectedContent::Assistant { calls, .. } => {
                for call in calls {
                    truncate_tool_call_id(&mut call.call_id);
                }
            }
            ProjectedContent::ToolResult(result) => {
                truncate_tool_call_id(&mut result.call_id);
            }
            ProjectedContent::Parts(_) => {}
        }
    }
}

/// 上游只接受成对的 tool call 与 tool output（OpenAI Responses / Anthropic 会直接 400）。
///
/// 客户端历史里会合法地出现「单边」调用：Antigravity 的 `exit_plan_mode` 这类控制工具会被
/// 写进模型内容，但客户端不执行、也不回 `functionResponse`；反过来，被取消的工具也可能只
/// 留下结果。回放前按 `call_id` 清掉无法配对的调用和结果，避免整轮请求被上游拒绝。
pub(crate) fn drop_dangling_tool_history(history: &mut Vec<ProjectedMessage>) {
    let call_ids: HashSet<String> = history
        .iter()
        .filter_map(|message| match &message.content {
            ProjectedContent::Assistant { calls, .. } => {
                Some(calls.iter().map(|call| call.call_id.clone()))
            }
            _ => None,
        })
        .flatten()
        .collect();
    let result_ids: HashSet<String> = history
        .iter()
        .filter_map(|message| match &message.content {
            ProjectedContent::ToolResult(result) => Some(result.call_id.clone()),
            _ => None,
        })
        .collect();
    history.retain_mut(|message| match &mut message.content {
        ProjectedContent::Assistant {
            text,
            thinking,
            calls,
            ..
        } => {
            calls.retain(|call| result_ids.contains(&call.call_id));
            !(text.is_empty() && thinking.is_empty() && calls.is_empty())
        }
        ProjectedContent::ToolResult(result) => call_ids.contains(&result.call_id),
        ProjectedContent::Parts(_) => true,
    });
}

fn truncate_tool_call_id(call_id: &mut String) {
    if let Some((end, _)) = call_id.char_indices().nth(PROVIDER_TOOL_CALL_ID_MAX_CHARS) {
        call_id.truncate(end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ContentPart, Role, ToolCallContent, ToolResultContent};
    use serde_json::json;

    fn user(text: &str) -> ProjectedMessage {
        ProjectedMessage {
            message_id: "user".into(),
            role: Role::User,
            content: ProjectedContent::Parts(vec![ContentPart::Text { text: text.into() }]),
        }
    }

    fn assistant(text: &str, calls: &[(&str, &str)]) -> ProjectedMessage {
        ProjectedMessage {
            message_id: "assistant".into(),
            role: Role::Assistant,
            content: ProjectedContent::Assistant {
                text: text.into(),
                thinking: String::new(),
                replay_state: None,
                calls: calls
                    .iter()
                    .enumerate()
                    .map(|(index, (call_id, name))| ToolCallContent {
                        index,
                        call_id: (*call_id).into(),
                        name: (*name).into(),
                        arguments: json!({}),
                    })
                    .collect(),
            },
        }
    }

    fn tool_result(call_id: &str) -> ProjectedMessage {
        ProjectedMessage {
            message_id: "tool".into(),
            role: Role::Tool,
            content: ProjectedContent::ToolResult(ToolResultContent {
                call_id: call_id.into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
                image: None,
                provider_parts: Vec::new(),
            }),
        }
    }

    #[test]
    fn drops_tool_calls_without_outputs() {
        let mut history = vec![
            user("hi"),
            assistant("", &[("call-1", "exit_plan_mode")]),
            user("go"),
            assistant("", &[("call-2", "read")]),
            tool_result("call-2"),
            assistant("done", &[]),
        ];
        drop_dangling_tool_history(&mut history);
        assert_eq!(history.len(), 5);
        assert!(
            matches!(&history[2].content, ProjectedContent::Assistant { calls, .. } if calls.len() == 1 && calls[0].call_id == "call-2")
        );
    }

    #[test]
    fn drops_tool_results_without_calls() {
        let mut history = vec![user("hi"), tool_result("call-9"), assistant("done", &[])];
        drop_dangling_tool_history(&mut history);
        assert_eq!(history.len(), 2);
        assert!(matches!(&history[0].content, ProjectedContent::Parts(_)));
    }

    #[test]
    fn keeps_paired_calls_and_results() {
        let mut history = vec![
            user("hi"),
            assistant("", &[("call-1", "read"), ("call-2", "write")]),
            tool_result("call-1"),
            tool_result("call-2"),
            assistant("done", &[]),
        ];
        drop_dangling_tool_history(&mut history);
        assert_eq!(history.len(), 5);
    }
}
