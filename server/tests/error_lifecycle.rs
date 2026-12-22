//! Verifies unique persisted and streamed terminal outcomes.
#[path = "support/fake_provider.rs"]
mod fake_provider;
#[path = "support/fixtures.rs"]
mod fixtures;

use std::sync::Arc;

use cursor_server::{
    cursor::prompting::{PromptAssets, PromptCompiler},
    cursor::protocol::{connect, proto::agent::v1 as pb},
    cursor::{TransportCommand, TransportParent, TransportRegistry},
    model::MessageContent,
    provider::{FinishReason, ModelEvent},
    Error,
};
use prost::Message;

/// These tests assert that a terminal frame eventually reaches the stream, so
/// the wait only has to outlast a busy machine. A tight bound turns scheduler
/// noise into a red run without testing anything extra.
const TERMINAL_FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[tokio::test]
async fn abort_command_cancels_the_run_and_closes_output() {
    let (_directory, store) = fixtures::temp_store().await;
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store,
        Arc::new(fake_provider::FakeProvider::default()),
        PromptCompiler::new(assets),
    );
    let handle = registry.get_or_create("abort-request").await.unwrap();
    let mut output = handle.subscribe();

    handle.command(TransportCommand::Disconnect).await.unwrap();

    let frame = tokio::time::timeout(std::time::Duration::from_secs(1), output.recv())
        .await
        .unwrap()
        .expect("Abort must emit a terminal frame");
    let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
    assert_eq!(flags, connect::END_STREAM_FLAG);
    let payload: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(payload["error"]["code"], "canceled");
    assert_eq!(output.recv().await, None);
}

#[tokio::test]
async fn provider_failure_with_partial_output_is_not_retried_and_keeps_the_half_answer() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    provider.push_results(vec![
        Ok(ModelEvent::Start {
            model_call_id: "attempt-0".into(),
        }),
        Ok(ModelEvent::TextStart),
        Ok(ModelEvent::TextDelta("partial ".into())),
        Ok(ModelEvent::ToolCallStart {
            index: 0,
            call_id: "failed-tool".into(),
            name: "Read".into(),
        }),
        Ok(ModelEvent::ToolCallArgumentsDelta {
            index: 0,
            delta: "{\"path\":".into(),
        }),
        Err(Error::Provider("stream disconnected".into())),
    ]);
    // 流里已经产出内容：不再整轮重试。客户端会把失败尝试的半段输出保留成 step，
    // 重试会让同一段回答出现两次、上游按 token 重复计费，服务端历史也会与客户端分叉。
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let handle = registry.get_or_create("retry-request").await.unwrap();
    let mut output = handle.subscribe();
    handle
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(protocol_client_run("retry", "retry-user")),
        })
        .await
        .unwrap();

    let mut seqno = 1;
    let mut text = String::new();
    let mut failed_tool_completed = false;
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(60), output.recv())
            .await
            .unwrap()
            .unwrap();
        let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
        if flags & connect::END_STREAM_FLAG != 0 {
            break;
        }
        let server = pb::AgentServerMessage::decode(payload).unwrap();
        match server.message {
            Some(pb::agent_server_message::Message::KvServerMessage(kv)) => {
                handle
                    .command(TransportCommand::Append {
                        seqno,
                        message: Box::new(kv_ack(kv.id)),
                    })
                    .await
                    .unwrap();
                seqno += 1;
            }
            Some(pb::agent_server_message::Message::InteractionUpdate(update)) => {
                match update.message {
                    Some(pb::interaction_update::Message::TextDelta(delta)) => {
                        text.push_str(&delta.text);
                    }
                    Some(pb::interaction_update::Message::ToolCallCompleted(completed))
                        if completed.call_id == "failed-tool" =>
                    {
                        let tool = completed.tool_call.expect("failed tool completion");
                        failed_tool_completed = tool.completed_at_ms.is_some();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    assert_eq!(text, "partial ");
    // 这一轮不再有第二次尝试，没有后续 attempt 来关闭第一尝试里的工具卡；run 以失败
    // 结束，客户端按终态错误收尾。这里只钉住"半段文本保留、没有重复生成"。
    let _ = failed_tool_completed;
    assert_eq!(
        provider.requests().len(),
        1,
        "流内已经产出内容之后不允许整轮重试"
    );
    let messages = store
        .load_current_messages(&cursor_server::model::ConversationId::new(
            "protocol-failed-conversation",
        ))
        .await
        .unwrap();
    assert!(
        messages.iter().any(|message| {
            matches!(&message.content, MessageContent::Assistant { text, .. } if text == "partial ")
        }),
        "服务端必须保留客户端已经看到的半段回答"
    );
}

#[tokio::test]
async fn a_length_stop_persists_the_half_answer_and_still_reports_the_error() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "length-limited-with-text".into(),
        },
        ModelEvent::TextStart,
        ModelEvent::TextDelta("half an answer".into()),
        ModelEvent::TextEnd,
        ModelEvent::Done(FinishReason::Length),
    ]);
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let handle = registry.get_or_create("truncated-request").await.unwrap();
    let mut output = handle.subscribe();
    handle
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(client_run()),
        })
        .await
        .unwrap();

    let mut append_seqno = 1;
    let mut checkpoints = Vec::new();
    let mut text = String::new();
    let error_json = loop {
        let frame = tokio::time::timeout(TERMINAL_FRAME_TIMEOUT, output.recv())
            .await
            .unwrap()
            .expect("RunSSE closed before EndStream");
        let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
        if flags & connect::END_STREAM_FLAG != 0 {
            break serde_json::from_slice::<serde_json::Value>(&payload).unwrap();
        }
        let server = pb::AgentServerMessage::decode(payload).unwrap();
        match server.message {
            Some(pb::agent_server_message::Message::KvServerMessage(kv)) => {
                handle
                    .command(TransportCommand::Append {
                        seqno: append_seqno,
                        message: Box::new(kv_ack(kv.id)),
                    })
                    .await
                    .unwrap();
                append_seqno += 1;
            }
            Some(pb::agent_server_message::Message::ConversationCheckpointUpdate(state)) => {
                checkpoints.push(state);
            }
            Some(pb::agent_server_message::Message::InteractionUpdate(update)) => {
                if let Some(pb::interaction_update::Message::TextDelta(delta)) = update.message {
                    text.push_str(&delta.text);
                }
            }
            _ => {}
        }
    };

    assert_eq!(text, "half an answer", "用户看到的就是这半段");
    assert_eq!(
        error_json["error"]["code"], "unavailable",
        "截断仍然是一条结构化的上游错误"
    );
    assert_eq!(
        provider.requests().len(),
        1,
        "截断不重试：重试拿到的是同一份 prompt"
    );
    assert!(!checkpoints.is_empty(), "起手那次状态提交必须到达客户端");
    assert_eq!(
        checkpoints.len(),
        2,
        "失败前应额外发布含半段输出的 settled checkpoint，实际收到 {} 次状态",
        checkpoints.len()
    );
    assert!(
        checkpoints[1].root_prompt_messages_json.len()
            > checkpoints[0].root_prompt_messages_json.len(),
        "第二次 checkpoint 必须包含落库后的半段 assistant 消息"
    );
    let messages = store
        .load_current_messages(&cursor_server::model::ConversationId::new(
            "failed-conversation",
        ))
        .await
        .unwrap();
    assert!(
        messages.iter().any(|message| {
            matches!(
                &message.content,
                MessageContent::Assistant { text, .. } if text == "half an answer"
            )
        }),
        "服务端历史里要有用户看到的那半段回答"
    );
}

#[tokio::test]
async fn cursor_provider_failures_share_the_stable_code_and_reference() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    provider.push_results(vec![
        Ok(ModelEvent::Start {
            model_call_id: "failure-call".into(),
        }),
        Err(Error::UpstreamRejected {
            label: "OpenAI Chat".into(),
            status: 400,
            body: "invalid api key sk-live-secret-999".into(),
            retry_after_secs: None,
        }),
    ]);
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store,
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let handle = registry.get_or_create("stable-code-request").await.unwrap();
    let mut output = handle.subscribe();
    handle
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(client_run()),
        })
        .await
        .unwrap();

    let mut seqno = 1;
    let terminal = loop {
        let frame = tokio::time::timeout(TERMINAL_FRAME_TIMEOUT, output.recv())
            .await
            .unwrap()
            .expect("RunSSE closed before EndStream");
        let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
        if flags & connect::END_STREAM_FLAG != 0 {
            break serde_json::from_slice::<serde_json::Value>(&payload).unwrap();
        }
        let server = pb::AgentServerMessage::decode(payload).unwrap();
        if let Some(pb::agent_server_message::Message::KvServerMessage(kv)) = server.message {
            handle
                .command(TransportCommand::Append {
                    seqno,
                    message: Box::new(kv_ack(kv.id)),
                })
                .await
                .unwrap();
            seqno += 1;
        }
    };

    assert_eq!(terminal["error"]["code"], "unavailable");
    let message = terminal["error"]["message"].as_str().unwrap();
    assert!(message.contains("BYOK-UPSTREAM_HTTP"), "{message}");
    assert!(message.contains("ref stable-code-request"), "{message}");
    assert!(!message.contains("sk-live-secret-999"), "{message}");
    assert!(!message.contains("invalid api key"), "{message}");
    assert_eq!(
        provider.requests().len(),
        1,
        "400 是确定性拒绝，不应把同一份请求重试八次"
    );
}

#[tokio::test]
async fn unknown_tool_response_id_is_ignored_and_the_run_continues() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "model-call".into(),
        },
        ModelEvent::ToolCallStart {
            index: 0,
            call_id: "call-1".into(),
            name: "Read".into(),
        },
        ModelEvent::ToolCallArgumentsDelta {
            index: 0,
            delta: "{\"path\":\"/tmp/a\"}".into(),
        },
        ModelEvent::ToolCallEnd { index: 0 },
        ModelEvent::Done(FinishReason::ToolUse),
    ]);
    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "model-call-2".into(),
        },
        ModelEvent::TextStart,
        ModelEvent::TextDelta("done".into()),
        ModelEvent::TextEnd,
        ModelEvent::Done(FinishReason::Stop),
    ]);
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider),
        PromptCompiler::new(assets),
    );
    let handle = registry
        .get_or_create("protocol-failed-request")
        .await
        .unwrap();
    let mut output = handle.subscribe();
    handle
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(protocol_client_run("read it", "protocol-failed-user")),
        })
        .await
        .unwrap();

    let mut append_seqno = 1;
    let mut saw_turn_ended = false;
    let end_stream = loop {
        let frame = tokio::time::timeout(TERMINAL_FRAME_TIMEOUT, output.recv())
            .await
            .unwrap()
            .expect("RunSSE closed before Error EndStream");
        let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
        if flags & connect::END_STREAM_FLAG != 0 {
            break serde_json::from_slice::<serde_json::Value>(&payload).unwrap();
        }
        let server = pb::AgentServerMessage::decode(payload).unwrap();
        match server.message {
            Some(pb::agent_server_message::Message::KvServerMessage(kv)) => {
                handle
                    .command(TransportCommand::Append {
                        seqno: append_seqno,
                        message: Box::new(kv_ack(kv.id)),
                    })
                    .await
                    .unwrap();
                append_seqno += 1;
            }
            Some(pb::agent_server_message::Message::ExecServerMessage(exec)) => {
                // Unknown bridge ids are ignored; the valid response still completes the tool.
                for message in [
                    pb::ExecClientMessage {
                        id: exec.id + 1_000,
                        exec_id: String::new(),
                        message: None,
                        ..Default::default()
                    },
                    pb::ExecClientMessage {
                        id: exec.id,
                        exec_id: String::new(),
                        message: Some(pb::exec_client_message::Message::ReadResult(
                            pb::ReadResult {
                                result: Some(pb::read_result::Result::Success(pb::ReadSuccess {
                                    path: "/tmp/a".into(),
                                    output: Some(pb::read_success::Output::Content("value".into())),
                                    ..Default::default()
                                })),
                            },
                        )),
                        ..Default::default()
                    },
                ] {
                    handle
                        .command(TransportCommand::Append {
                            seqno: append_seqno,
                            message: Box::new(pb::AgentClientMessage {
                                message: Some(
                                    pb::agent_client_message::Message::ExecClientMessage(message),
                                ),
                            }),
                        })
                        .await
                        .unwrap();
                    append_seqno += 1;
                }
            }
            Some(pb::agent_server_message::Message::InteractionUpdate(update)) => {
                if matches!(
                    update.message,
                    Some(pb::interaction_update::Message::TurnEnded(_))
                ) {
                    saw_turn_ended = true;
                }
                if let Some(pb::interaction_update::Message::TextDelta(delta)) = update.message {
                    assert!(!delta.text.contains("unknown tool result"));
                    assert!(!delta.text.contains("protocol error"));
                }
            }
            _ => {}
        }
    };

    assert!(saw_turn_ended);
    assert_eq!(end_stream, serde_json::json!({}));
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), output.recv())
            .await
            .unwrap(),
        None
    );

    let (status, failure_summary): (String, Option<String>) =
        sqlx::query_as("SELECT status, failure_summary FROM runs WHERE cursor_request_id = ?")
            .bind("protocol-failed-request")
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(status, "completed");
    assert_eq!(failure_summary, None);
}

#[tokio::test]
async fn newer_run_request_on_one_bidi_stream_replaces_the_active_run() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "model-call".into(),
        },
        ModelEvent::ToolCallStart {
            index: 0,
            call_id: "call-1".into(),
            name: "Read".into(),
        },
        ModelEvent::ToolCallArgumentsDelta {
            index: 0,
            delta: "{\"path\":\"/tmp/a\"}".into(),
        },
        ModelEvent::ToolCallEnd { index: 0 },
        ModelEvent::Done(FinishReason::ToolUse),
    ]);
    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "replacement-model-call".into(),
        },
        ModelEvent::TextStart,
        ModelEvent::TextDelta("replacement completed".into()),
        ModelEvent::TextEnd,
        ModelEvent::Done(FinishReason::Stop),
    ]);
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let handle = registry
        .get_or_create("protocol-failed-request")
        .await
        .unwrap();
    let mut output = handle.subscribe();
    handle
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(protocol_client_run("read it", "first-user")),
        })
        .await
        .unwrap();

    let mut seqno = 1;
    let mut replacement_sent = false;
    let mut late_result_sent = false;
    let mut saw_abort = false;
    let mut cropped_state = None;
    let terminal_json = loop {
        let frame = tokio::time::timeout(TERMINAL_FRAME_TIMEOUT, output.recv())
            .await
            .unwrap()
            .expect("RunSSE closed before Error EndStream");
        let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
        if flags & connect::END_STREAM_FLAG != 0 {
            break serde_json::from_slice::<serde_json::Value>(&payload).unwrap();
        }
        let server = pb::AgentServerMessage::decode(payload).unwrap();
        match server.message {
            Some(pb::agent_server_message::Message::KvServerMessage(kv)) => {
                handle
                    .command(TransportCommand::Append {
                        seqno,
                        message: Box::new(kv_ack(kv.id)),
                    })
                    .await
                    .unwrap();
                seqno += 1;
            }
            Some(pb::agent_server_message::Message::ConversationCheckpointUpdate(mut state)) => {
                state.root_prompt_messages_json.truncate(1);
                state.turns.clear();
                state.pending_tool_calls.clear();
                cropped_state = Some(state);
            }
            Some(pb::agent_server_message::Message::ExecServerMessage(exec))
                if !replacement_sent =>
            {
                replacement_sent = true;
                let mut replacement =
                    protocol_client_run("use the cropped history", "replacement-user");
                let Some(pb::agent_client_message::Message::RunRequest(request)) =
                    replacement.message.as_mut()
                else {
                    unreachable!()
                };
                request.conversation_state = Some(
                    cropped_state
                        .clone()
                        .expect("first Run must publish a checkpoint before tools"),
                );
                handle
                    .command(TransportCommand::Append {
                        seqno,
                        message: Box::new(replacement),
                    })
                    .await
                    .unwrap();
                seqno += 1;
                handle
                    .command(TransportCommand::Append {
                        seqno,
                        message: Box::new(pb::AgentClientMessage {
                            message: Some(pb::agent_client_message::Message::ExecClientMessage(
                                pb::ExecClientMessage {
                                    id: exec.id,
                                    message: Some(pb::exec_client_message::Message::ReadResult(
                                        pb::ReadResult::default(),
                                    )),
                                    ..Default::default()
                                },
                            )),
                        }),
                    })
                    .await
                    .unwrap();
                seqno += 1;
                late_result_sent = true;
            }
            Some(pb::agent_server_message::Message::ExecServerControlMessage(control)) => {
                if matches!(
                    control.message,
                    Some(pb::exec_server_control_message::Message::Abort(_))
                ) {
                    saw_abort = true;
                }
            }
            _ => {}
        }
    };

    assert!(replacement_sent);
    assert!(late_result_sent);
    assert!(saw_abort);
    assert!(terminal_json.get("error").is_none(), "{terminal_json}");
    assert_eq!(provider.requests().len(), 2);
    let replacement_history = serde_json::to_string(&provider.requests()[1].history).unwrap();
    assert!(replacement_history.contains("use the cropped history"));
    assert!(!replacement_history.contains("read it"));
    let statuses: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM runs WHERE cursor_request_id = ? ORDER BY created_at_ms, run_id",
    )
    .bind("protocol-failed-request")
    .fetch_all(store.pool())
    .await
    .unwrap();
    assert_eq!(statuses, ["cancelled", "completed"]);
}

#[tokio::test]
async fn parent_request_does_not_need_to_resolve_to_an_active_run() {
    // 没有子代理标记：这次运行仍是根运行，父头只用于子代理血缘。
    assert_run_starts_without_parent_dependency(
        "finished-parent-request",
        Some(TransportParent {
            request_id: Some("already-finished-parent".into()),
            tool_call_id: Some("original-tool-call".into()),
        }),
        None,
        ("root", None, None),
    )
    .await;
}

#[tokio::test]
async fn subagent_type_does_not_require_parent_metadata() {
    // 子代理标记就足以把它记成子代理运行；父头缺失时父血缘留空，而不是拒绝运行。
    assert_run_starts_without_parent_dependency(
        "parentless-subagent-request",
        None,
        Some("generalPurpose"),
        ("subagent", None, None),
    )
    .await;
}

async fn assert_run_starts_without_parent_dependency(
    request_id: &str,
    parent: Option<TransportParent>,
    subagent_type_name: Option<&str>,
    expected_lineage: (&str, Option<&str>, Option<&str>),
) {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "independent-model-call".into(),
        },
        ModelEvent::TextStart,
        ModelEvent::TextDelta("continued independently".into()),
        ModelEvent::TextEnd,
        ModelEvent::Done(FinishReason::Stop),
    ]);
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let mut message = protocol_client_run("continue", "independent-user");
    let Some(pb::agent_client_message::Message::RunRequest(request)) = message.message.as_mut()
    else {
        unreachable!()
    };
    request.conversation_id = Some(format!("{request_id}-conversation"));
    request.subagent_type_name = subagent_type_name.map(str::to_owned);

    let terminal_json = run_to_terminal(&registry, request_id, parent, message).await;

    assert!(terminal_json.get("error").is_none(), "{terminal_json}");
    assert_eq!(provider.requests().len(), 1);
    let row: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT run_kind, parent_run_id, parent_tool_call_id FROM runs WHERE cursor_request_id = ?",
    )
    .bind(request_id)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(
        (row.0.as_str(), row.1.as_deref(), row.2.as_deref()),
        expected_lineage
    );
}

/// 子代理带上父请求头、且父运行还在跑时，血缘落库：run_kind=subagent，父运行与
/// 父工具调用都记上。后台完成通知要靠这份血缘才知道该唤醒谁。
#[tokio::test]
async fn a_subagent_records_the_parent_run_it_belongs_to() {
    let (_directory, store) = fixtures::temp_store().await;
    // 正在运行的父运行：血缘只认还活着的父（子代理比父轮活得久是常态，
    // 那时父运行已经不是 running，血缘就只能留空）。
    let parent_conversation =
        cursor_server::model::ConversationId::new("lineage-parent-conversation");
    let checkpoint = store
        .ensure_conversation(&parent_conversation)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO runs
         (run_id, cursor_request_id, conversation_id, base_checkpoint_id, head_checkpoint_id,
          run_kind, status, created_at_ms, updated_at_ms)
         VALUES ('lineage-parent:parent-run', 'lineage-parent', ?, ?, ?, 'root', 'running', 0, 0)",
    )
    .bind(parent_conversation.as_str())
    .bind(checkpoint.0)
    .bind(checkpoint.0)
    .execute(store.pool())
    .await
    .unwrap();

    let provider = fake_provider::FakeProvider::default();
    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "lineage-child-call".into(),
        },
        ModelEvent::TextStart,
        ModelEvent::TextDelta("subagent finished".into()),
        ModelEvent::TextEnd,
        ModelEvent::Done(FinishReason::Stop),
    ]);
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );

    let terminal = run_to_terminal(
        &registry,
        "lineage-subagent",
        Some(TransportParent {
            request_id: Some("lineage-parent".into()),
            tool_call_id: Some("task-call-1".into()),
        }),
        subagent_run("explore the repository", "lineage-subagent-conversation"),
    )
    .await;

    assert!(terminal.get("error").is_none(), "{terminal}");
    let row: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT run_kind, parent_run_id, parent_tool_call_id FROM runs WHERE cursor_request_id = ?",
    )
    .bind("lineage-subagent")
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "subagent".into(),
            Some("lineage-parent:parent-run".into()),
            Some("task-call-1".into())
        )
    );
}

/// 把一条客户端消息送进传输层并等到 EndStream，返回终态 JSON。
///
/// 断言"这次请求有没有被准入、跑没跑完"的测试都走它，帧循环只留这一份。
async fn run_to_terminal(
    registry: &TransportRegistry,
    request_id: &str,
    parent: Option<TransportParent>,
    message: pb::AgentClientMessage,
) -> serde_json::Value {
    let handle = registry.get_or_create(request_id).await.unwrap();
    if let Some(parent) = parent {
        handle.set_parent(parent).unwrap();
    }
    let mut output = handle.subscribe();
    handle
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(message),
        })
        .await
        .unwrap();

    let mut seqno = 1;
    loop {
        let frame = tokio::time::timeout(TERMINAL_FRAME_TIMEOUT, output.recv())
            .await
            .unwrap()
            .expect("RunSSE closed before EndStream");
        let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
        if flags & connect::END_STREAM_FLAG != 0 {
            break serde_json::from_slice::<serde_json::Value>(&payload).unwrap();
        }
        let server = pb::AgentServerMessage::decode(payload).unwrap();
        if let Some(pb::agent_server_message::Message::KvServerMessage(kv)) = server.message {
            handle
                .command(TransportCommand::Append {
                    seqno,
                    message: Box::new(kv_ack(kv.id)),
                })
                .await
                .unwrap();
            seqno += 1;
        }
    }
}

/// Windows Cursor 的子代理 kickoff 不带 `message_id`（macOS 客户端会填）。
fn subagent_run(text: &str, conversation_id: &str) -> pb::AgentClientMessage {
    let mut message = protocol_client_run(text, "");
    let Some(pb::agent_client_message::Message::RunRequest(request)) = message.message.as_mut()
    else {
        unreachable!()
    };
    request.conversation_id = Some(conversation_id.into());
    request.subagent_type_name = Some("generalPurpose".into());
    message
}

/// 等该会话没有活跃 run：重试幂等的断言必须等上一轮结束再做。
async fn wait_until_idle(pool: &sqlx::SqlitePool, conversation_id: &str) {
    for _ in 0..50 {
        let active: Option<String> =
            sqlx::query_scalar("SELECT active_run_id FROM conversations WHERE conversation_id = ?")
                .bind(conversation_id)
                .fetch_optional(pool)
                .await
                .unwrap()
                .flatten();
        if active.is_none() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("conversation {conversation_id} never became idle");
}

/// Windows 子代理启动消息没有 `message_id`：不能因此拒绝请求。
///
/// 修复前这条路径返回 `Cursor user message action has no message_id`，客户端表现为
/// 子代理永远停在「Planning next moves」——主对话照常，只有子代理起不来。
#[tokio::test]
async fn subagent_run_without_message_id_starts_and_completes() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "subagent-model-call".into(),
        },
        ModelEvent::TextStart,
        ModelEvent::TextDelta("subagent finished".into()),
        ModelEvent::TextEnd,
        ModelEvent::Done(FinishReason::Stop),
    ]);
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    // 只带父工具调用 ID：Cursor 这两个头是分别发的，只出现一个也是合法请求。
    let terminal = run_to_terminal(
        &registry,
        "windows-subagent",
        Some(TransportParent {
            request_id: None,
            tool_call_id: Some("parent-task-call".into()),
        }),
        subagent_run("explore the repository", "windows-subagent-conversation"),
    )
    .await;

    assert!(terminal.get("error").is_none(), "{terminal}");
    assert_eq!(provider.requests().len(), 1);
    let row: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT run_kind, parent_run_id, parent_tool_call_id FROM runs WHERE cursor_request_id = ?",
    )
    .bind("windows-subagent")
    .fetch_one(store.pool())
    .await
    .unwrap();
    // 只有父工具调用 ID：父请求 ID 缺失，父运行就无从查起，只有工具调用记下来。
    assert_eq!(
        row,
        ("subagent".into(), None, Some("parent-task-call".into()))
    );
}

/// 同一条无 `message_id` 的 kickoff 换 request id 重试时要幂等；内容不同则各自成一条。
#[tokio::test]
async fn subagent_retries_without_message_id_stay_idempotent() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    let completed = || {
        vec![
            ModelEvent::Start {
                model_call_id: "retry-model-call".into(),
            },
            ModelEvent::TextStart,
            ModelEvent::TextDelta("done".into()),
            ModelEvent::TextEnd,
            ModelEvent::Done(FinishReason::Stop),
        ]
    };
    provider.push(completed());
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let conversation = "synthetic-retry-conversation";

    // 第一次尝试，以及客户端换了 request id 的重试：同一条无 id 消息要落到同一个运行时事件。
    let first = run_to_terminal(
        &registry,
        "synthetic-retry-a",
        None,
        subagent_run("same subagent task", conversation),
    )
    .await;
    assert!(first.get("error").is_none(), "{first}");
    wait_until_idle(store.pool(), conversation).await;
    provider.push(completed());
    let retry = run_to_terminal(
        &registry,
        "synthetic-retry-b",
        None,
        subagent_run("same subagent task", conversation),
    )
    .await;
    assert!(retry.get("error").is_none(), "{retry}");
    wait_until_idle(store.pool(), conversation).await;

    // 同一会话里内容不同的无 id 消息保有自己的身份，不会并进上一条。
    provider.push(completed());
    let other = run_to_terminal(
        &registry,
        "synthetic-retry-c",
        None,
        subagent_run("a different subagent task", conversation),
    )
    .await;
    assert!(other.get("error").is_none(), "{other}");

    let runtime_messages: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages
         WHERE conversation_id = ? AND message_id LIKE 'runtime:%'",
    )
    .bind(conversation)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(runtime_messages, 2);
}

fn client_run() -> pb::AgentClientMessage {
    pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                action: Some(pb::ConversationAction {
                    action: Some(pb::conversation_action::Action::UserMessageAction(
                        pb::UserMessageAction {
                            user_message: Some(pb::UserMessage {
                                text: "hello".into(),
                                message_id: "failed-user".into(),
                                mode: pb::AgentMode::Agent as i32,
                                ..Default::default()
                            }),
                            request_context: Some(pb::RequestContext::default()),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }),
                conversation_id: Some("failed-conversation".into()),
                run_id: Some("failed-request".into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
    }
}

fn protocol_client_run(text: &str, message_id: &str) -> pb::AgentClientMessage {
    pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                action: Some(pb::ConversationAction {
                    action: Some(pb::conversation_action::Action::UserMessageAction(
                        pb::UserMessageAction {
                            user_message: Some(pb::UserMessage {
                                text: text.into(),
                                message_id: message_id.into(),
                                mode: pb::AgentMode::Agent as i32,
                                ..Default::default()
                            }),
                            request_context: Some(pb::RequestContext::default()),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }),
                conversation_id: Some("protocol-failed-conversation".into()),
                run_id: Some("protocol-failed-request".into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
    }
}

fn kv_ack(id: u32) -> pb::AgentClientMessage {
    pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::KvClientMessage(
            pb::KvClientMessage {
                id,
                message: Some(pb::kv_client_message::Message::SetBlobResult(
                    pb::SetBlobResult { error: None },
                )),
            },
        )),
    }
}

#[tokio::test]
async fn pure_reasoning_length_stop_publishes_settled_checkpoint_and_replays_next_turn() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    let replay = cursor_server::model::ProviderReplayState {
        provider_kind: "openai_responses".into(),
        value: serde_json::json!({"items": [{"id": "rs_turn1", "type": "reasoning"}]}),
    };
    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "pure-reasoning-call".into(),
        },
        ModelEvent::ThinkingStart,
        ModelEvent::ThinkingDelta("deep reasoning step".into()),
        ModelEvent::ThinkingEnd,
        ModelEvent::ProviderReplayState(replay.clone()),
        ModelEvent::Usage(cursor_server::model::Usage {
            input_tokens: Some(85_000),
            context_input_tokens: Some(85_000),
            ..Default::default()
        }),
        ModelEvent::Done(FinishReason::Length),
    ]);
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );

    let conversation = "pure-reasoning-conv";
    let handle = registry.get_or_create("pure-reasoning-1").await.unwrap();
    let mut output = handle.subscribe();
    let turn1 = pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                action: Some(pb::ConversationAction {
                    action: Some(pb::conversation_action::Action::UserMessageAction(
                        pb::UserMessageAction {
                            user_message: Some(pb::UserMessage {
                                text: "solve hard problem".into(),
                                message_id: "pr-u1".into(),
                                mode: pb::AgentMode::Agent as i32,
                                ..Default::default()
                            }),
                            request_context: Some(pb::RequestContext::default()),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }),
                conversation_id: Some(conversation.into()),
                run_id: Some("pure-reasoning-1".into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    parameters: vec![pb::requested_model::ModelParameterValue {
                        id: "context".into(),
                        value: "100k".into(),
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
    };
    handle
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(turn1),
        })
        .await
        .unwrap();

    let mut append_seqno = 1;
    let mut checkpoints = Vec::new();
    let error_json = loop {
        let frame = tokio::time::timeout(TERMINAL_FRAME_TIMEOUT, output.recv())
            .await
            .unwrap()
            .expect("RunSSE closed before EndStream");
        let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
        if flags & connect::END_STREAM_FLAG != 0 {
            break serde_json::from_slice::<serde_json::Value>(&payload).unwrap();
        }
        let server = pb::AgentServerMessage::decode(payload).unwrap();
        match server.message {
            Some(pb::agent_server_message::Message::KvServerMessage(kv)) => {
                handle
                    .command(TransportCommand::Append {
                        seqno: append_seqno,
                        message: Box::new(kv_ack(kv.id)),
                    })
                    .await
                    .unwrap();
                append_seqno += 1;
            }
            Some(pb::agent_server_message::Message::ConversationCheckpointUpdate(state)) => {
                checkpoints.push(state);
            }
            _ => {}
        }
    };
    assert_eq!(error_json["error"]["code"], "unavailable");
    assert_eq!(
        checkpoints.len(),
        2,
        "纯推理截断也必须下发 settled checkpoint"
    );
    assert!(
        checkpoints[1].root_prompt_messages_json.len()
            > checkpoints[0].root_prompt_messages_json.len()
    );
    wait_until_idle(store.pool(), conversation).await;

    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "followup-call".into(),
        },
        ModelEvent::TextStart,
        ModelEvent::TextDelta("42".into()),
        ModelEvent::TextEnd,
        ModelEvent::Done(FinishReason::Stop),
    ]);
    let settled = checkpoints.pop().unwrap();
    let turn2 = pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                conversation_state: Some(settled),
                action: Some(pb::ConversationAction {
                    action: Some(pb::conversation_action::Action::UserMessageAction(
                        pb::UserMessageAction {
                            user_message: Some(pb::UserMessage {
                                text: "continue".into(),
                                message_id: "pr-u2".into(),
                                mode: pb::AgentMode::Agent as i32,
                                ..Default::default()
                            }),
                            request_context: Some(pb::RequestContext::default()),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }),
                conversation_id: Some(conversation.into()),
                run_id: Some("pure-reasoning-2".into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
    };
    let terminal2 = run_to_terminal(&registry, "pure-reasoning-2", None, turn2).await;
    assert!(terminal2.get("error").is_none(), "{terminal2}");

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1].history.iter().any(|message| matches!(
            &message.content,
            cursor_server::model::ProjectedContent::Assistant {
                thinking,
                replay_state,
                ..
            } if thinking == "deep reasoning step" && replay_state.as_ref() == Some(&replay)
        )),
        "续跑请求必须完整回放上一轮的纯推理与 ProviderReplayState"
    );
}

#[tokio::test]
async fn idle_heartbeat_fires_while_model_stream_is_quiet() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    let ready = provider.push_gated(vec![
        ModelEvent::Start {
            model_call_id: "quiet-call".into(),
        },
        ModelEvent::TextStart,
        ModelEvent::TextDelta("done".into()),
        ModelEvent::TextEnd,
        ModelEvent::Done(FinishReason::Stop),
    ]);
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let policy = cursor_server::run::BackgroundWaitPolicy {
        heartbeat: std::time::Duration::from_millis(35),
        ..Default::default()
    };
    let registry = TransportRegistry::with_background_wait(
        store,
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
        policy,
    );

    let handle = registry.get_or_create("idle-hb-run").await.unwrap();
    let mut output = handle.subscribe();
    let request = pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                action: Some(pb::ConversationAction {
                    action: Some(pb::conversation_action::Action::UserMessageAction(
                        pb::UserMessageAction {
                            user_message: Some(pb::UserMessage {
                                text: "think slowly".into(),
                                message_id: "hb-u1".into(),
                                mode: pb::AgentMode::Agent as i32,
                                ..Default::default()
                            }),
                            request_context: Some(pb::RequestContext::default()),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }),
                conversation_id: Some("idle-hb-conv".into()),
                run_id: Some("idle-hb-run".into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
    };
    handle
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(request),
        })
        .await
        .unwrap();

    let mut append_seqno = 1;
    let mut saw_heartbeat = false;
    let terminal = loop {
        let frame = tokio::time::timeout(TERMINAL_FRAME_TIMEOUT, output.recv())
            .await
            .unwrap()
            .expect("RunSSE closed before EndStream");
        let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
        if flags & connect::END_STREAM_FLAG != 0 {
            break serde_json::from_slice::<serde_json::Value>(&payload).unwrap();
        }
        let server = pb::AgentServerMessage::decode(payload).unwrap();
        match server.message {
            Some(pb::agent_server_message::Message::KvServerMessage(kv)) => {
                handle
                    .command(TransportCommand::Append {
                        seqno: append_seqno,
                        message: Box::new(kv_ack(kv.id)),
                    })
                    .await
                    .unwrap();
                append_seqno += 1;
            }
            Some(pb::agent_server_message::Message::InteractionUpdate(update))
                if matches!(
                    update.message,
                    Some(pb::interaction_update::Message::Heartbeat(_))
                ) && !saw_heartbeat =>
            {
                saw_heartbeat = true;
                ready.notify_one();
            }
            _ => {}
        }
    };

    assert!(saw_heartbeat, "长静默模型调用期间必须下发 idle heartbeat");
    assert!(terminal.get("error").is_none(), "{terminal}");
}

#[tokio::test]
async fn pure_reasoning_length_stop_auto_continues_and_completes_same_run() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    let replay = cursor_server::model::ProviderReplayState {
        provider_kind: "openai_responses".into(),
        value: serde_json::json!({"items": [{"id": "rs_turn1", "type": "reasoning"}]}),
    };
    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "auto-cont-1".into(),
        },
        ModelEvent::ThinkingStart,
        ModelEvent::ThinkingDelta("long reasoning phase 1".into()),
        ModelEvent::ThinkingEnd,
        ModelEvent::ProviderReplayState(replay.clone()),
        ModelEvent::Usage(cursor_server::model::Usage {
            input_tokens: Some(1_000),
            context_input_tokens: Some(1_000),
            ..Default::default()
        }),
        ModelEvent::Done(FinishReason::Length),
    ]);
    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "auto-cont-2".into(),
        },
        ModelEvent::TextStart,
        ModelEvent::TextDelta("42".into()),
        ModelEvent::TextEnd,
        ModelEvent::Done(FinishReason::Stop),
    ]);

    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store,
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let terminal = run_to_terminal(
        &registry,
        "auto-cont-run",
        None,
        pb::AgentClientMessage {
            message: Some(pb::agent_client_message::Message::RunRequest(
                pb::AgentRunRequest {
                    action: Some(pb::ConversationAction {
                        action: Some(pb::conversation_action::Action::UserMessageAction(
                            pb::UserMessageAction {
                                user_message: Some(pb::UserMessage {
                                    text: "solve hard math".into(),
                                    message_id: "ac-u1".into(),
                                    mode: pb::AgentMode::Agent as i32,
                                    ..Default::default()
                                }),
                                request_context: Some(pb::RequestContext::default()),
                                ..Default::default()
                            },
                        )),
                        ..Default::default()
                    }),
                    conversation_id: Some("auto-cont-conv".into()),
                    run_id: Some("auto-cont-run".into()),
                    requested_model: Some(pb::RequestedModel {
                        model_id: "test-model".into(),
                        parameters: vec![pb::requested_model::ModelParameterValue {
                            id: "context".into(),
                            value: "100k".into(),
                        }],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert!(terminal.get("error").is_none(), "{terminal}");

    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "同轮应自动发起第 2 次续写调用");
    assert_eq!(
        requests[0].history,
        requests[1].history[..requests[0].history.len()],
        "自动续写必须严格保持 append-only 前缀稳定"
    );
    assert!(requests[1].history.iter().any(|message| matches!(
        &message.content,
        cursor_server::model::ProjectedContent::Assistant {
            thinking,
            replay_state,
            ..
        } if thinking == "long reasoning phase 1" && replay_state.as_ref() == Some(&replay)
    )));
    assert!(requests[1].history.iter().any(|message| matches!(
        &message.content,
        cursor_server::model::ProjectedContent::Parts(parts)
            if parts.iter().any(|part| matches!(
                part,
                cursor_server::model::ContentPart::Text { text }
                    if text.contains("Continue directly from your prior reasoning")
            ))
    )));
}

#[tokio::test]
async fn pure_reasoning_auto_continue_caps_at_two_and_publishes_settled_checkpoint() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    for idx in 1..=3_u32 {
        let replay = cursor_server::model::ProviderReplayState {
            provider_kind: "openai_responses".into(),
            value: serde_json::json!({"items": [{"id": format!("rs_{idx}"), "type": "reasoning"}]}),
        };
        provider.push(vec![
            ModelEvent::Start {
                model_call_id: format!("cap-call-{idx}"),
            },
            ModelEvent::ThinkingStart,
            ModelEvent::ThinkingDelta(format!("thinking round {idx}")),
            ModelEvent::ThinkingEnd,
            ModelEvent::ProviderReplayState(replay),
            ModelEvent::Done(FinishReason::Length),
        ]);
    }
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let handle = registry.get_or_create("cap-run-1").await.unwrap();
    let mut output = handle.subscribe();
    let conversation = "cap-conv";
    let request = pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                action: Some(pb::ConversationAction {
                    action: Some(pb::conversation_action::Action::UserMessageAction(
                        pb::UserMessageAction {
                            user_message: Some(pb::UserMessage {
                                text: "too hard".into(),
                                message_id: "cap-u1".into(),
                                mode: pb::AgentMode::Agent as i32,
                                ..Default::default()
                            }),
                            request_context: Some(pb::RequestContext::default()),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }),
                conversation_id: Some(conversation.into()),
                run_id: Some("cap-run-1".into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
    };
    handle
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(request),
        })
        .await
        .unwrap();

    let mut append_seqno = 1;
    let mut checkpoints = Vec::new();
    let error_json = loop {
        let frame = tokio::time::timeout(TERMINAL_FRAME_TIMEOUT, output.recv())
            .await
            .unwrap()
            .expect("RunSSE closed before EndStream");
        let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
        if flags & connect::END_STREAM_FLAG != 0 {
            break serde_json::from_slice::<serde_json::Value>(&payload).unwrap();
        }
        let server = pb::AgentServerMessage::decode(payload).unwrap();
        match server.message {
            Some(pb::agent_server_message::Message::KvServerMessage(kv)) => {
                handle
                    .command(TransportCommand::Append {
                        seqno: append_seqno,
                        message: Box::new(kv_ack(kv.id)),
                    })
                    .await
                    .unwrap();
                append_seqno += 1;
            }
            Some(pb::agent_server_message::Message::ConversationCheckpointUpdate(state)) => {
                checkpoints.push(state);
            }
            _ => {}
        }
    };
    assert_eq!(error_json["error"]["code"], "unavailable");
    assert_eq!(
        provider.requests().len(),
        3,
        "1 次初始 + 最多 2 次自动续写 = 3 次总调用"
    );
    assert!(
        checkpoints.len() >= 2,
        "超过上限后仍必须下发 settled checkpoint"
    );
    wait_until_idle(store.pool(), conversation).await;

    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "cap-call-4".into(),
        },
        ModelEvent::TextStart,
        ModelEvent::TextDelta("done".into()),
        ModelEvent::TextEnd,
        ModelEvent::Done(FinishReason::Stop),
    ]);
    let settled = checkpoints.pop().unwrap();
    let terminal2 = run_to_terminal(
        &registry,
        "cap-run-2",
        None,
        pb::AgentClientMessage {
            message: Some(pb::agent_client_message::Message::RunRequest(
                pb::AgentRunRequest {
                    conversation_state: Some(settled),
                    action: Some(pb::ConversationAction {
                        action: Some(pb::conversation_action::Action::UserMessageAction(
                            pb::UserMessageAction {
                                user_message: Some(pb::UserMessage {
                                    text: "continue".into(),
                                    message_id: "cap-u2".into(),
                                    mode: pb::AgentMode::Agent as i32,
                                    ..Default::default()
                                }),
                                request_context: Some(pb::RequestContext::default()),
                                ..Default::default()
                            },
                        )),
                        ..Default::default()
                    }),
                    conversation_id: Some(conversation.into()),
                    run_id: Some("cap-run-2".into()),
                    requested_model: Some(pb::RequestedModel {
                        model_id: "test-model".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert!(terminal2.get("error").is_none(), "{terminal2}");
    let requests = provider.requests();
    let final_history = &requests.last().unwrap().history;
    assert!(final_history.iter().any(|message| matches!(
        &message.content,
        cursor_server::model::ProjectedContent::Assistant {
            thinking,
            replay_state: Some(state),
            ..
        } if thinking == "thinking round 3"
            && state.value == serde_json::json!({"items": [{"id": "rs_3", "type": "reasoning"}]})
    )));
}

#[tokio::test]
async fn pure_reasoning_length_stop_does_not_auto_continue_for_openai_chat() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    let replay = cursor_server::model::ProviderReplayState {
        provider_kind: "openai_chat".into(),
        value: serde_json::json!({"reasoning_content": "deepseek chat thinking"}),
    };
    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "chat-no-ac".into(),
        },
        ModelEvent::ThinkingStart,
        ModelEvent::ThinkingDelta("deepseek chat thinking".into()),
        ModelEvent::ThinkingEnd,
        ModelEvent::ProviderReplayState(replay),
        ModelEvent::Done(FinishReason::Length),
    ]);
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store,
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let terminal = run_to_terminal(
        &registry,
        "chat-no-ac-run",
        None,
        pb::AgentClientMessage {
            message: Some(pb::agent_client_message::Message::RunRequest(
                pb::AgentRunRequest {
                    action: Some(pb::ConversationAction {
                        action: Some(pb::conversation_action::Action::UserMessageAction(
                            pb::UserMessageAction {
                                user_message: Some(pb::UserMessage {
                                    text: "hello".into(),
                                    message_id: "cn-u1".into(),
                                    mode: pb::AgentMode::Agent as i32,
                                    ..Default::default()
                                }),
                                request_context: Some(pb::RequestContext::default()),
                                ..Default::default()
                            },
                        )),
                        ..Default::default()
                    }),
                    conversation_id: Some("chat-no-ac-conv".into()),
                    run_id: Some("chat-no-ac-run".into()),
                    requested_model: Some(pb::RequestedModel {
                        model_id: "test-model".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_eq!(terminal["error"]["code"], "unavailable");
    assert_eq!(provider.requests().len(), 1, "openai_chat 不得触发自动续写");
}
