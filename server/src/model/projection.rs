//! Projects canonical Messages into provider-visible model input.
use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

use super::{
    normalize_tool_name, CanonicalMessage, ContentPart, MessageContent, ProviderReplayState, Role,
    ToolCallContent, ToolResultContent,
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum ProjectedContent {
    Parts(Vec<ContentPart>),
    Assistant {
        text: String,
        thinking: String,
        replay_state: Option<ProviderReplayState>,
        calls: Vec<ToolCallContent>,
    },
    ToolResult(ToolResultContent),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProjectedMessage {
    pub message_id: String,
    pub role: Role,
    pub content: ProjectedContent,
}

pub fn project_messages(messages: &[CanonicalMessage]) -> Result<Vec<ProjectedMessage>> {
    Ok(project_messages_with_ends(messages)?
        .into_iter()
        .map(|(message, _)| message)
        .collect())
}

/// 投影完整历史，并返回每条投影消息在原切片中的排他结束下标。
pub fn project_messages_with_ends(
    messages: &[CanonicalMessage],
) -> Result<Vec<(ProjectedMessage, usize)>> {
    let mut projected = Vec::new();
    let mut index = 0;
    while index < messages.len() {
        if let Some((group, next)) = project_tool_round(messages, index)? {
            projected.extend(group.into_iter().map(|message| (message, next)));
            index = next;
        } else {
            projected.push((project_message(&messages[index]), index + 1));
            index += 1;
        }
    }
    Ok(projected)
}

/// 清理导入历史中永远不会收到结果的工具调用（如客户端异常中断遗留的悬空工具轮），
/// 保持 `project_messages` 为纯结构映射，不破坏后续轮次的前缀稳定性。
pub fn settle_tool_pairs(messages: &mut Vec<CanonicalMessage>) {
    let mut remove_indices: Vec<usize> = Vec::new();
    let mut index = 0;
    while index < messages.len() {
        let MessageContent::Assistant {
            tool_round_id: Some(group_id),
            tool_calls,
            ..
        } = &messages[index].content
        else {
            index += 1;
            continue;
        };
        if tool_calls.is_empty() {
            index += 1;
            continue;
        }

        let group_id = group_id.clone();
        let mut calls: HashSet<String> = HashSet::new();
        let mut paired: HashSet<String> = HashSet::new();
        let mut cursor = index;
        while cursor < messages.len() {
            let MessageContent::Assistant {
                tool_round_id: Some(candidate),
                tool_calls: part_calls,
                ..
            } = &messages[cursor].content
            else {
                break;
            };
            if candidate != &group_id || part_calls.is_empty() {
                break;
            }
            for call in part_calls {
                calls.insert(call.call_id.clone());
            }
            cursor += 1;

            while cursor < messages.len() {
                let MessageContent::ToolResult(result) = &messages[cursor].content else {
                    break;
                };
                if !calls.contains(&result.call_id) {
                    break;
                }
                paired.insert(result.call_id.clone());
                cursor += 1;
            }
        }

        for message in &mut messages[index..cursor] {
            if let MessageContent::Assistant { tool_calls, .. } = &mut message.content {
                tool_calls.retain(|call| paired.contains(&call.call_id));
            }
        }

        let first_retained = (index..cursor).find(|&pos| {
            matches!(
                &messages[pos].content,
                MessageContent::Assistant { tool_calls, .. } if !tool_calls.is_empty()
            )
        });

        for pos in index..cursor {
            let is_emptied_assistant = matches!(
                &messages[pos].content,
                MessageContent::Assistant { tool_calls, .. } if tool_calls.is_empty()
            );
            if !is_emptied_assistant {
                continue;
            }
            if let Some(target) = first_retained.filter(|&target| pos < target) {
                let (src_text, src_thinking, src_replay) = match &mut messages[pos].content {
                    MessageContent::Assistant {
                        text,
                        thinking,
                        tool_round_id,
                        replay_state,
                        ..
                    } => {
                        *tool_round_id = None;
                        (
                            std::mem::take(text),
                            std::mem::take(thinking),
                            replay_state.take(),
                        )
                    }
                    _ => unreachable!(),
                };
                if let MessageContent::Assistant {
                    text,
                    thinking,
                    replay_state,
                    ..
                } = &mut messages[target].content
                {
                    if !src_text.is_empty() {
                        if !text.is_empty() {
                            *text = format!("{src_text}\n\n{text}");
                        } else {
                            *text = src_text;
                        }
                    }
                    if !src_thinking.is_empty() {
                        if !thinking.is_empty() {
                            *thinking = format!("{src_thinking}{thinking}");
                        } else {
                            *thinking = src_thinking;
                        }
                    }
                    if let Some(earlier) = src_replay {
                        *replay_state = Some(match replay_state.take() {
                            Some(later) => earlier.merged_with(later),
                            None => earlier,
                        });
                    }
                }
                remove_indices.push(pos);
            } else if let MessageContent::Assistant {
                text,
                thinking,
                tool_round_id,
                replay_state,
                ..
            } = &mut messages[pos].content
            {
                *tool_round_id = None;
                if text.is_empty() && thinking.is_empty() && replay_state.is_none() {
                    remove_indices.push(pos);
                }
            }
        }

        index = cursor;
    }

    for pos in remove_indices.into_iter().rev() {
        messages.remove(pos);
    }
}

fn project_tool_round(
    messages: &[CanonicalMessage],
    start: usize,
) -> Result<Option<(Vec<ProjectedMessage>, usize)>> {
    let MessageContent::Assistant {
        tool_round_id: Some(group_id),
        tool_calls,
        ..
    } = &messages[start].content
    else {
        return Ok(None);
    };
    if tool_calls.is_empty() {
        return Ok(None);
    }

    let mut cursor = start;
    let mut text = String::new();
    let mut thinking = String::new();
    let mut replay_state = None;
    let mut calls = Vec::new();
    let mut results = Vec::new();
    let mut result_ids = HashSet::new();

    while cursor < messages.len() {
        let MessageContent::Assistant {
            text: part_text,
            thinking: part_thinking,
            tool_round_id: Some(candidate_group),
            replay_state: part_replay,
            tool_calls: part_calls,
        } = &messages[cursor].content
        else {
            break;
        };
        if candidate_group != group_id || part_calls.is_empty() {
            break;
        }
        text.push_str(part_text);
        thinking.push_str(part_thinking);
        if replay_state.is_none() {
            replay_state = part_replay.clone();
        } else if part_replay.is_some() {
            return Err(Error::Protocol(
                "tool round repeats provider replay state".into(),
            ));
        }
        calls.extend(part_calls.iter().map(normalized_tool_call));
        cursor += 1;

        while cursor < messages.len() {
            let MessageContent::ToolResult(result) = &messages[cursor].content else {
                break;
            };
            if !calls.iter().any(|call| call.call_id == result.call_id) {
                break;
            }
            if !result_ids.insert(result.call_id.clone()) {
                return Err(Error::Protocol(format!(
                    "duplicate tool result call_id: {}",
                    result.call_id
                )));
            }
            results.push((messages[cursor].message_id.clone(), result.clone()));
            cursor += 1;
        }
    }

    calls.sort_by_key(|call| call.index);
    for call in &calls {
        if !result_ids.contains(&call.call_id) {
            return Err(Error::Protocol(format!(
                "assistant tool call has no result call_id: {}",
                call.call_id
            )));
        }
    }

    let mut output = Vec::with_capacity(results.len() + 1);
    output.push(ProjectedMessage {
        message_id: messages[start].message_id.clone(),
        role: Role::Assistant,
        content: ProjectedContent::Assistant {
            text,
            thinking,
            replay_state,
            calls,
        },
    });
    output.extend(
        results
            .into_iter()
            .map(|(message_id, result)| ProjectedMessage {
                message_id,
                role: Role::Tool,
                content: ProjectedContent::ToolResult(normalized_tool_result(&result)),
            }),
    );
    Ok(Some((output, cursor)))
}

fn project_message(message: &CanonicalMessage) -> ProjectedMessage {
    let content = match &message.content {
        MessageContent::Parts { parts } => ProjectedContent::Parts(parts.clone()),
        MessageContent::Assistant {
            text,
            thinking,
            replay_state,
            tool_calls,
            ..
        } => ProjectedContent::Assistant {
            text: text.clone(),
            thinking: thinking.clone(),
            replay_state: replay_state.clone(),
            calls: tool_calls.iter().map(normalized_tool_call).collect(),
        },
        MessageContent::ToolResult(result) => {
            ProjectedContent::ToolResult(normalized_tool_result(result))
        }
    };
    ProjectedMessage {
        message_id: message.message_id.clone(),
        role: message.role.clone(),
        content,
    }
}

fn normalized_tool_call(call: &ToolCallContent) -> ToolCallContent {
    let mut call = call.clone();
    call.name = normalize_tool_name(&call.name);
    call
}

fn normalized_tool_result(result: &ToolResultContent) -> ToolResultContent {
    let mut result = result.clone();
    result.name = normalize_tool_name(&result.name);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Origin;
    use serde_json::json;

    #[test]
    fn tool_names_are_normalized_before_provider_dispatch() {
        let messages = [CanonicalMessage {
            message_id: "assistant-1".into(),
            role: Role::Assistant,
            origin: Origin::Assistant,
            content: MessageContent::Assistant {
                text: String::new(),
                thinking: String::new(),
                tool_round_id: None,
                replay_state: None,
                tool_calls: vec![ToolCallContent {
                    index: 0,
                    call_id: "call-1".into(),
                    name: "multi_tool_use.parallel".into(),
                    arguments: json!({}),
                }],
            },
            runtime_event_id: None,
        }];

        let projected = project_messages(&messages).unwrap();
        let ProjectedContent::Assistant { calls, .. } = &projected[0].content else {
            panic!("expected assistant projection");
        };
        assert_eq!(calls[0].name, "multi_tool_use_parallel");
    }

    fn call(index: usize, call_id: &str) -> ToolCallContent {
        ToolCallContent {
            index,
            call_id: call_id.into(),
            name: "Read".into(),
            arguments: json!({"path": "/a"}),
        }
    }

    fn assistant_round(
        message_id: &str,
        tool_round_id: &str,
        tool_calls: Vec<ToolCallContent>,
    ) -> CanonicalMessage {
        CanonicalMessage {
            message_id: message_id.into(),
            role: Role::Assistant,
            origin: Origin::Assistant,
            content: MessageContent::Assistant {
                text: "looking".into(),
                thinking: String::new(),
                tool_round_id: Some(tool_round_id.into()),
                replay_state: None,
                tool_calls,
            },
            runtime_event_id: None,
        }
    }

    fn tool_result(message_id: &str, call_id: &str) -> CanonicalMessage {
        CanonicalMessage {
            message_id: message_id.into(),
            role: Role::Tool,
            origin: Origin::Tool,
            content: MessageContent::ToolResult(ToolResultContent {
                call_id: call_id.into(),
                name: "Read".into(),
                content: "ok".into(),
                is_error: false,
                image: None,
                provider_parts: Vec::new(),
            }),
            runtime_event_id: None,
        }
    }

    #[test]
    fn settle_tool_pairs_drops_unanswered_calls_and_preserves_prefix_stability() {
        let mut messages = vec![
            assistant_round(
                "assistant",
                "round",
                vec![call(0, "call-answered"), call(1, "call-abandoned")],
            ),
            tool_result("result", "call-answered"),
        ];
        assert!(project_messages(&messages).is_err());

        settle_tool_pairs(&mut messages);
        let first = project_messages_with_ends(&messages).unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].1, 2);

        let mut extended = messages.clone();
        extended.push(CanonicalMessage::text(
            "u2",
            Role::User,
            Origin::User,
            "next",
        ));
        let second = project_messages(&extended).unwrap();
        assert_eq!(
            first
                .into_iter()
                .map(|(message, _)| message)
                .collect::<Vec<_>>(),
            second[..2]
        );
    }

    #[test]
    fn settle_tool_pairs_clears_tool_round_id_when_empty_and_migrates_metadata_across_parts() {
        let mut fully_emptied = vec![CanonicalMessage {
            message_id: "a1".into(),
            role: Role::Assistant,
            origin: Origin::Assistant,
            content: MessageContent::Assistant {
                text: "partial answer".into(),
                thinking: String::new(),
                tool_round_id: Some("r1".into()),
                replay_state: None,
                tool_calls: vec![call(0, "unpaired-1")],
            },
            runtime_event_id: None,
        }];
        settle_tool_pairs(&mut fully_emptied);
        assert_eq!(fully_emptied.len(), 1);
        assert!(matches!(
            &fully_emptied[0].content,
            MessageContent::Assistant {
                tool_round_id: None,
                tool_calls,
                text,
                ..
            } if tool_calls.is_empty() && text == "partial answer"
        ));

        let state = ProviderReplayState {
            provider_kind: "anthropic".into(),
            value: json!({ "blocks": [{ "type": "thinking", "thinking": "deep", "signature": "sig" }] }),
        };
        let mut multipart = vec![
            CanonicalMessage {
                message_id: "a1".into(),
                role: Role::Assistant,
                origin: Origin::Assistant,
                content: MessageContent::Assistant {
                    text: String::new(),
                    thinking: "deep".into(),
                    tool_round_id: Some("r2".into()),
                    replay_state: Some(state.clone()),
                    tool_calls: vec![call(0, "c-unpaired")],
                },
                runtime_event_id: None,
            },
            CanonicalMessage {
                message_id: "a2".into(),
                role: Role::Assistant,
                origin: Origin::Assistant,
                content: MessageContent::Assistant {
                    text: "running next".into(),
                    thinking: String::new(),
                    tool_round_id: Some("r2".into()),
                    replay_state: None,
                    tool_calls: vec![call(1, "c-paired")],
                },
                runtime_event_id: None,
            },
            tool_result("tr-1", "c-paired"),
        ];
        settle_tool_pairs(&mut multipart);
        assert_eq!(multipart.len(), 2);
        match &multipart[0].content {
            MessageContent::Assistant {
                thinking,
                replay_state,
                tool_calls,
                ..
            } => {
                assert_eq!(thinking, "deep");
                assert_eq!(replay_state.as_ref(), Some(&state));
                assert_eq!(tool_calls.len(), 1);
                assert_eq!(tool_calls[0].call_id, "c-paired");
            }
            other => panic!("unexpected content: {other:?}"),
        }
    }
}
