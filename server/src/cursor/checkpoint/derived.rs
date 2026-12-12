//! Derives Todo, Plan, and related checkpoint state from Messages.
use std::collections::HashMap;

use prost::Message;

use crate::{
    cursor::{
        prompting::{fold_derived_state, fold_derived_state_from, DerivedState},
        protocol::proto::agent::v1 as pb,
    },
    model::{CanonicalMessage, MessageContent},
    store::BlobId,
    Error, Result,
};

use super::CheckpointBuilder;

impl CheckpointBuilder {
    pub(super) async fn build_derived_state(
        &self,
        messages: &[CanonicalMessage],
    ) -> Result<(Vec<BlobId>, Option<BlobId>)> {
        let changes = fold_derived_state(messages);
        let state = if changes.todos.is_some() && !self.base.todos.is_empty() {
            fold_derived_state_from(
                messages,
                DerivedState {
                    todos: Some(self.base_todo_state().await?),
                    plan: None,
                },
            )
        } else {
            changes
        };
        let todo_values = state.todos.as_ref().and_then(|value| {
            let items = value.get("todos").and_then(serde_json::Value::as_array);
            if items.is_none() {
                tracing::warn!(
                    "TodoWrite state is missing todos[]; keeping baseline todos unchanged"
                );
            }
            items
        });
        let mut todo_ids = if todo_values.is_none() {
            self.base
                .todos
                .iter()
                .map(|raw| BlobId::from_bytes(raw))
                .collect::<Result<Vec<_>>>()?
        } else {
            Vec::new()
        };
        for (index, todo) in todo_values.into_iter().flatten().enumerate() {
            let Some(content) = todo
                .get("content")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                tracing::warn!(index, "TodoWrite item is missing content; skipping entry");
                continue;
            };
            let id = todo
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("todo-{}", index + 1));
            let status = match todo
                .get("status")
                .and_then(serde_json::Value::as_str)
                .map(|value| value.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("in_progress" | "in-progress") => pb::TodoStatus::InProgress,
                Some("completed" | "done") => pb::TodoStatus::Completed,
                Some("cancelled" | "canceled") => pb::TodoStatus::Cancelled,
                Some("pending") => pb::TodoStatus::Pending,
                other => {
                    tracing::warn!(
                        status = ?other,
                        id = %id,
                        "unknown TodoWrite status; degrading to pending"
                    );
                    pb::TodoStatus::Pending
                }
            };
            let message = pb::TodoItem {
                id,
                content: content.into(),
                status: status as i32,
                created_at: 0,
                updated_at: 0,
                dependencies: todo
                    .get("dependencies")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string)
                    .collect(),
            };
            let mut encoded = Vec::new();
            message.encode(&mut encoded)?;
            let id = BlobId::digest(&encoded);
            if self.base.todos.get(index).map(|raw| raw.as_slice()) == Some(id.as_bytes()) {
                todo_ids.push(id);
            } else {
                todo_ids.push(self.sync.persist(&encoded, &[]).await?);
            }
        }
        let plan_id = if let Some(text) = state.plan.as_ref().and_then(|value| {
            let text = value
                .get("plan")
                .and_then(serde_json::Value::as_str)
                .or_else(|| value.as_str())
                .or_else(|| value.get("overview").and_then(serde_json::Value::as_str));
            if text.is_none() {
                tracing::warn!("plan state has no textual plan; keeping baseline plan");
            }
            text
        }) {
            let mut encoded = Vec::new();
            pb::ConversationPlan { plan: text.into() }.encode(&mut encoded)?;
            let id = BlobId::digest(&encoded);
            if self.base.plan.as_deref() == Some(id.as_bytes()) {
                Some(id)
            } else {
                Some(self.sync.persist(&encoded, &[]).await?)
            }
        } else {
            // 这一轮没折叠出计划：沿用基线里的那一份，与上面 todos 的回读一个道理。
            // 压缩/续写之后的 checkpoint 丢掉计划，模型下一轮看到的就是"没有计划"的状态，
            // 于是重新规划一遍；`self.base.plan` 指向的内容块本来就还挂在会话根上。
            self.base
                .plan
                .as_deref()
                .map(BlobId::from_bytes)
                .transpose()?
        };
        Ok((todo_ids, plan_id))
    }

    async fn base_todo_state(&self) -> Result<serde_json::Value> {
        let mut todos = Vec::with_capacity(self.base.todos.len());
        for raw_id in &self.base.todos {
            let id = BlobId::from_bytes(raw_id)?;
            let data = self.sync.get(&id).await?.ok_or_else(|| {
                Error::Protocol(format!("Cursor Todo Blob is missing: {}", id.to_base64()))
            })?;
            let todo = pb::TodoItem::decode(data.as_slice())?;
            let status = match pb::TodoStatus::try_from(todo.status) {
                Ok(pb::TodoStatus::InProgress) => "in_progress",
                Ok(pb::TodoStatus::Completed) => "completed",
                Ok(pb::TodoStatus::Cancelled) => "cancelled",
                Ok(pb::TodoStatus::Pending) => "pending",
                Ok(pb::TodoStatus::Unspecified) | Err(_) => {
                    tracing::warn!(
                        status = todo.status,
                        "unknown Cursor Todo status in checkpoint; degrading to pending"
                    );
                    "pending"
                }
            };
            todos.push(serde_json::json!({
                "id": todo.id,
                "content": todo.content,
                "status": status,
                "dependencies": todo.dependencies,
            }));
        }
        Ok(serde_json::json!({"merge": false, "todos": todos}))
    }
}

pub(super) fn update_current_step_state(
    messages: &[CanonicalMessage],
) -> Option<pb::CommunicateUpdateTurnState> {
    let result_indices = messages
        .iter()
        .filter_map(|message| match &message.content {
            MessageContent::ToolResult(result) => {
                update_message_index(&result.content).map(|index| (result.call_id.as_str(), index))
            }
            _ => None,
        })
        .collect::<HashMap<_, _>>();
    let mut state = pb::CommunicateUpdateTurnState::default();
    for message in messages {
        let MessageContent::Assistant { tool_calls, .. } = &message.content else {
            continue;
        };
        for call in tool_calls {
            if normalize(&call.name) != "updatecurrentstep" {
                continue;
            }
            if let (Some(step), Some(message_index)) = (
                call.arguments
                    .get("current_step")
                    .and_then(serde_json::Value::as_str),
                result_indices.get(call.call_id.as_str()),
            ) {
                state.history.push(pb::CommunicateUpdateHistoryEntry {
                    step: step.into(),
                    message_index: *message_index,
                });
            }
            if let Some(summary) = call
                .arguments
                .get("final_summary")
                .and_then(serde_json::Value::as_str)
            {
                state.final_summary = Some(summary.into());
            }
            if let Some(subtitle) = call
                .arguments
                .get("completed_subtitle")
                .and_then(serde_json::Value::as_str)
            {
                state.completed_subtitle = Some(subtitle.into());
            }
        }
    }
    (!state.history.is_empty()
        || state.final_summary.is_some()
        || state.completed_subtitle.is_some())
    .then_some(state)
}

fn update_message_index(output: &str) -> Option<u32> {
    let value: serde_json::Value = serde_json::from_str(output).ok()?;
    value
        .get("success")
        .and_then(|success| success.get("message_index"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|index| u32::try_from(index).ok())
}

fn normalize(name: &str) -> String {
    name.chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::{
        cursor::{services::blob_sync::BlobSynchronizer, transport::test_registry},
        store::Store,
    };

    use super::*;

    /// 一个只有库里那条记录的 builder：这一轮的派生状态只用到 `base`、`sync` 与 store。
    async fn test_builder() -> (tempfile::TempDir, CheckpointBuilder) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        let (_registry_directory, registry) = test_registry().await;
        let handle = registry.get_or_create("derived-state").await.unwrap();
        let mut output = handle.subscribe();
        let sync = BlobSynchronizer::new("derived-state".into(), store.clone(), handle);
        let ack_sync = sync.clone();
        tokio::spawn(async move {
            while let Some(frame) = output.recv().await {
                let Ok(frames) = crate::cursor::protocol::connect::decode_frames(&frame) else {
                    continue;
                };
                for (flags, payload) in frames {
                    if flags & crate::cursor::protocol::connect::END_STREAM_FLAG != 0 {
                        continue;
                    }
                    if let Ok(server) = pb::AgentServerMessage::decode(payload) {
                        if let Some(pb::agent_server_message::Message::KvServerMessage(kv)) =
                            server.message
                        {
                            let _ = ack_sync
                                .handle_client(pb::KvClientMessage {
                                    id: kv.id,
                                    message: Some(pb::kv_client_message::Message::SetBlobResult(
                                        pb::SetBlobResult { error: None },
                                    )),
                                })
                                .await;
                        }
                    }
                }
            }
        });
        (directory, CheckpointBuilder::new(store, sync, None, None))
    }

    /// 这一轮没有新的计划时，checkpoint 必须沿用基线里的计划。
    ///
    /// 压缩/续写之后把 `plan` 抹成空，等于告诉模型"上一轮没有定过计划"，它会重新规划一遍
    /// ——而计划的正文块本来就还挂在会话根上，没有任何理由丢。
    #[tokio::test]
    async fn a_checkpoint_without_a_new_plan_keeps_the_baseline_plan() {
        let (_directory, mut builder) = test_builder().await;
        let base_plan = BlobId::digest(b"previous plan").as_bytes().to_vec();
        builder.base.plan = Some(base_plan.clone());

        let (todos, plan) = builder.build_derived_state(&[]).await.unwrap();

        assert!(todos.is_empty());
        assert_eq!(
            plan,
            Some(BlobId::from_bytes(&base_plan).unwrap()),
            "没有新计划时必须沿用基线里的那一份"
        );
    }

    /// 反方向：基线里没有计划时，没折叠出计划就保持没有（不许凭空造一份）。
    #[tokio::test]
    async fn a_builder_without_a_baseline_plan_reports_none() {
        let (_directory, builder) = test_builder().await;

        let (todos, plan) = builder.build_derived_state(&[]).await.unwrap();

        assert!(todos.is_empty());
        assert!(plan.is_none());
    }

    #[tokio::test]
    async fn malformed_todowrite_and_empty_plan_degrade_safely() {
        let (_directory, mut builder) = test_builder().await;
        let base_plan = BlobId::digest(b"baseline plan").as_bytes().to_vec();
        builder.base.plan = Some(base_plan.clone());

        let messages = vec![
            CanonicalMessage {
                message_id: "call-todo".into(),
                role: crate::model::Role::Assistant,
                origin: crate::model::Origin::Runtime,
                content: MessageContent::Assistant {
                    text: String::new(),
                    thinking: String::new(),
                    tool_round_id: None,
                    replay_state: None,
                    tool_calls: vec![
                        crate::model::ToolCallContent {
                            index: 0,
                            call_id: "c1".into(),
                            name: "TodoWrite".into(),
                            arguments: serde_json::json!({
                                "todos": [
                                    {"status": "future_state", "content": "keep going"},
                                    {"id": "bad", "status": "pending"}
                                ]
                            }),
                        },
                        crate::model::ToolCallContent {
                            index: 1,
                            call_id: "c2".into(),
                            name: "CreatePlan".into(),
                            arguments: serde_json::json!({"title": "no body"}),
                        },
                    ],
                },
                runtime_event_id: None,
            },
            CanonicalMessage {
                message_id: "res-1".into(),
                role: crate::model::Role::Tool,
                origin: crate::model::Origin::Runtime,
                content: MessageContent::ToolResult(crate::model::ToolResultContent {
                    call_id: "c1".into(),
                    name: "TodoWrite".into(),
                    content: "ok".into(),
                    is_error: false,
                    image: None,
                    provider_parts: Vec::new(),
                }),
                runtime_event_id: None,
            },
            CanonicalMessage {
                message_id: "res-2".into(),
                role: crate::model::Role::Tool,
                origin: crate::model::Origin::Runtime,
                content: MessageContent::ToolResult(crate::model::ToolResultContent {
                    call_id: "c2".into(),
                    name: "CreatePlan".into(),
                    content: "ok".into(),
                    is_error: false,
                    image: None,
                    provider_parts: Vec::new(),
                }),
                runtime_event_id: None,
            },
        ];

        let (todos, plan) = builder.build_derived_state(&messages).await.unwrap();
        assert_eq!(todos.len(), 1);
        let stored = builder.sync.get(&todos[0]).await.unwrap().unwrap();
        let decoded = pb::TodoItem::decode(stored.as_slice()).unwrap();
        assert_eq!(decoded.id, "todo-1");
        assert_eq!(decoded.content, "keep going");
        assert_eq!(decoded.status, pb::TodoStatus::Pending as i32);
        assert_eq!(plan, Some(BlobId::from_bytes(&base_plan).unwrap()));
    }

    #[tokio::test]
    async fn unknown_checkpoint_todo_status_degrades_to_pending() {
        let (_directory, mut builder) = test_builder().await;
        let mut encoded = Vec::new();
        pb::TodoItem {
            id: "t1".into(),
            content: "legacy item".into(),
            status: 99,
            created_at: 0,
            updated_at: 0,
            dependencies: Vec::new(),
        }
        .encode(&mut encoded)
        .unwrap();
        let blob_id = builder.sync.persist(&encoded, &[]).await.unwrap();
        builder.base.todos = vec![blob_id.as_bytes().to_vec()];

        let state = builder.base_todo_state().await.unwrap();
        assert_eq!(state["todos"][0]["status"], "pending");
    }
}
