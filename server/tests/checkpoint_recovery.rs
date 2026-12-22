//! Verifies Conversation recovery and resumable checkpoint state.
#[path = "support/fake_provider.rs"]
mod fake_provider;
#[path = "support/fixtures.rs"]
mod fixtures;

use std::{collections::HashSet, sync::Arc};

use cursor_server::{
    cursor::{
        prompting::{PromptAssets, PromptCompiler},
        protocol::{connect, proto::agent::v1 as pb},
        TransportCommand, TransportRegistry,
    },
    model::ProjectedContent,
    model::ToolRoundId,
    provider::{FinishReason, ModelEvent},
    store::{BlobEdge, BlobId},
};
use prost::Message;

#[tokio::test]
async fn v0_1_5_beta_1_schema_upgrades_to_checkpoints_without_losing_rows() {
    use std::borrow::Cow;

    use sqlx::{
        migrate::Migrator,
        sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    };

    static ALL_MIGRATIONS: Migrator = sqlx::migrate!("./migrations");

    let directory = tempfile::tempdir().unwrap();
    let database_path = directory.path().join("upgrade.db");
    let database_url = format!("sqlite://{}", database_path.display());
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&database_path)
                .create_if_missing(true)
                .foreign_keys(true),
        )
        .await
        .unwrap();
    // v0.1.5-beta.1 shipped migrations 0001 through 0004.
    let v0_1_5_beta_1 = Migrator {
        migrations: Cow::Owned(ALL_MIGRATIONS.iter().take(4).cloned().collect()),
        ..Migrator::DEFAULT
    };
    v0_1_5_beta_1.run(&pool).await.unwrap();

    sqlx::query(
        "INSERT INTO conversations(conversation_id, updated_at_ms)
         VALUES ('upgrade-conversation', 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO conversation_revisions(
            conversation_id, parent_revision_id, state_digest, created_at_ms
         ) VALUES ('upgrade-conversation', NULL, zeroblob(32), 2)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let revision_id: i64 = sqlx::query_scalar("SELECT last_insert_rowid()")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE conversations SET current_revision_id = ? WHERE conversation_id = 'upgrade-conversation'",
    )
    .bind(revision_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO messages(
            conversation_id, message_id, role, origin, payload_json, created_at_ms
         ) VALUES ('upgrade-conversation', 'message-1', 'user', 'user', '{}', 3)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO revision_messages(revision_id, ordinal, conversation_id, message_id)
         VALUES (?, 0, 'upgrade-conversation', 'message-1')",
    )
    .bind(revision_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO runs(
            run_id, conversation_id, base_revision_id, head_revision_id, run_kind, status,
            created_at_ms, updated_at_ms
         ) VALUES ('upgrade-run', 'upgrade-conversation', ?, ?, 'root', 'completed', 4, 4)",
    )
    .bind(revision_id)
    .bind(revision_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tool_rounds(
            round_id, run_id, base_revision_id, assistant_json, status, created_at_ms, updated_at_ms
         ) VALUES ('upgrade-round', 'upgrade-run', ?, '{}', 'settled', 5, 5)",
    )
    .bind(revision_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tool_round_calls(
            round_id, call_index, call_id, model_call_id, name, arguments_json, status,
            committed_revision_id
         ) VALUES ('upgrade-round', 0, 'upgrade-call', 'model-call', 'Read', '{}', 'completed', ?)",
    )
    .bind(revision_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO input_anchors(conversation_id, input_id, base_revision_id, created_at_ms)
         VALUES ('upgrade-conversation', 'input-1', ?, 6)",
    )
    .bind(revision_id)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let upgraded = cursor_server::store::Store::connect(&database_url)
        .await
        .unwrap();
    let current: i64 = sqlx::query_scalar(
        "SELECT current_checkpoint_id FROM conversations
         WHERE conversation_id = 'upgrade-conversation'",
    )
    .fetch_one(upgraded.pool())
    .await
    .unwrap();
    let linked_messages: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM checkpoint_messages WHERE checkpoint_id = ?")
            .bind(revision_id)
            .fetch_one(upgraded.pool())
            .await
            .unwrap();
    let run_checkpoints: (i64, i64) = sqlx::query_as(
        "SELECT base_checkpoint_id, head_checkpoint_id FROM runs WHERE run_id = 'upgrade-run'",
    )
    .fetch_one(upgraded.pool())
    .await
    .unwrap();
    let round_checkpoint: i64 = sqlx::query_scalar(
        "SELECT base_checkpoint_id FROM tool_rounds WHERE round_id = 'upgrade-round'",
    )
    .fetch_one(upgraded.pool())
    .await
    .unwrap();
    let committed_checkpoint: i64 = sqlx::query_scalar(
        "SELECT committed_checkpoint_id FROM tool_round_calls WHERE call_id = 'upgrade-call'",
    )
    .fetch_one(upgraded.pool())
    .await
    .unwrap();
    let anchor_checkpoint: i64 = sqlx::query_scalar(
        "SELECT base_checkpoint_id FROM input_anchors WHERE input_id = 'input-1'",
    )
    .fetch_one(upgraded.pool())
    .await
    .unwrap();

    assert_eq!(current, revision_id);
    assert_eq!(linked_messages, 1);
    assert_eq!(run_checkpoints, (revision_id, revision_id));
    assert_eq!(round_checkpoint, revision_id);
    assert_eq!(committed_checkpoint, revision_id);
    assert_eq!(anchor_checkpoint, revision_id);
}

#[tokio::test]
async fn checkpoint_dependencies_are_content_addressed_without_a_persistent_stream_outbox() {
    let (_directory, store) = fixtures::temp_store().await;
    let child = store.put_blob(b"message", &[]).await.unwrap();
    let root = store
        .put_blob(
            b"checkpoint",
            &[BlobEdge {
                child: child.clone(),
                field_name: "turns[0]".into(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(root, BlobId::digest(b"checkpoint"));
    assert_eq!(store.get_blob(&child).await.unwrap().unwrap(), b"message");

    // 依赖关系由**回收路径**自己看见：把所有内容块推到无根窗口之外，只把根登记成会话根，
    // 再跑一趟保留回收——根、以及经 `blob_edges` 可达的子块必须活下来，没有任何引用的
    // 那块必须被回收。以前这里用 `store.blob_closure()` 在 Rust 里重算一遍闭包，那是只有
    // 这个用例在用的死代码（10/P3-6）；真正决定生死的，是回收路径里那段递归 SQL。
    let orphan = store.put_blob(b"orphan", &[]).await.unwrap();
    sqlx::query("INSERT INTO conversation_blob_roots(conversation_id, blob_id) VALUES (?, ?)")
        .bind("checkpoint-conversation")
        .bind(root.as_bytes().as_slice())
        .execute(store.pool())
        .await
        .unwrap();
    // 三个块都过了无根窗口（`last_used_at_ms` 归零 = 很久没用过）；任取一个固定时刻即可，
    // 判据只看"比它早一个窗口"。
    sqlx::query("UPDATE blobs SET last_used_at_ms = 0")
        .execute(store.pool())
        .await
        .unwrap();
    store
        .prune_inactive_storage(1_700_000_000_000)
        .await
        .unwrap();

    assert!(
        store.get_blob(&root).await.unwrap().is_some(),
        "被会话根钉住的根块必须活下来"
    );
    assert!(
        store.get_blob(&child).await.unwrap().is_some(),
        "根经 blob_edges 可达的子块必须跟着活下来"
    );
    assert!(
        store.get_blob(&orphan).await.unwrap().is_none(),
        "没有任何引用的块必须被回收，否则这趟回收等于没跑"
    );

    let outbox: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'outbox'",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(outbox, 0);
}

#[tokio::test]
async fn eligible_pending_checkpoint_resumes_tools_before_the_next_model_call() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    provider.push(vec![
        ModelEvent::Start {
            model_call_id: "model-1".into(),
        },
        ModelEvent::ToolCallStart {
            index: 0,
            call_id: "read-1".into(),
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
            model_call_id: "model-2".into(),
        },
        ModelEvent::TextStart,
        ModelEvent::TextDelta("resumed".into()),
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

    let first = registry.get_or_create("first-run").await.unwrap();
    let mut first_output = first.subscribe();
    first
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(start_request()),
        })
        .await
        .unwrap();
    let mut first_seqno = 1;
    let mut sent_blob_ids = HashSet::new();
    let staged = loop {
        let server = next_message(&mut first_output).await;
        match server.message {
            Some(pb::agent_server_message::Message::KvServerMessage(kv)) => {
                if let Some(pb::kv_server_message::Message::SetBlobArgs(args)) = &kv.message {
                    sent_blob_ids.insert(args.blob_id.clone());
                }
                acknowledge(&first, &mut first_seqno, kv.id).await;
            }
            Some(pb::agent_server_message::Message::ConversationCheckpointUpdate(state))
                if state.pending_tool_calls.len() == 1 =>
            {
                break state;
            }
            _ => {}
        }
    };
    assert!(
        !sent_blob_ids.contains(
            BlobId::digest(&staged.encode_to_vec())
                .as_bytes()
                .as_slice()
        ),
        "ConversationStateStructure is inline and must not be sent as a Blob"
    );
    let staged_started_at_ms =
        serde_json::from_str::<serde_json::Value>(staged.pending_tool_calls.first().unwrap())
            .unwrap()["providerOptions"]["cursor"]["pendingToolCallStartedAtMs"]
            .as_u64()
            .unwrap();
    assert_eq!(provider.requests().len(), 1);
    first.disconnect().await;

    let resumed = registry.get_or_create("resumed-run").await.unwrap();
    let mut resumed_output = resumed.subscribe();
    let mut resumed_checkpoints = Vec::new();
    let mut resumed_set_blob_ids = HashSet::new();
    resumed
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(resume_request(staged.clone())),
        })
        .await
        .unwrap();
    let mut resumed_seqno = 1;
    let exec_id = loop {
        let server = next_message(&mut resumed_output).await;
        match server.message {
            Some(pb::agent_server_message::Message::KvServerMessage(kv)) => {
                if let Some(pb::kv_server_message::Message::SetBlobArgs(args)) = &kv.message {
                    resumed_set_blob_ids.insert(args.blob_id.clone());
                }
                acknowledge(&resumed, &mut resumed_seqno, kv.id).await;
            }
            Some(pb::agent_server_message::Message::ConversationCheckpointUpdate(state)) => {
                resumed_checkpoints.push(state);
            }
            Some(pb::agent_server_message::Message::ExecServerMessage(exec)) => break exec.id,
            _ => {}
        }
    };
    assert_eq!(
        provider.requests().len(),
        1,
        "resume must execute the pending batch before calling the model"
    );
    let resumed_run_id = store
        .active_run_for_cursor_request("resumed-run")
        .await
        .unwrap()
        .unwrap();
    let resumed_round = store
        .tool_round(&ToolRoundId::new(format!(
            "{}:round:resume",
            resumed_run_id.as_str()
        )))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resumed_round.created_at_ms, staged_started_at_ms);
    resumed
        .command(TransportCommand::Append {
            seqno: resumed_seqno,
            message: Box::new(read_result(exec_id)),
        })
        .await
        .unwrap();
    resumed_seqno += 1;

    let mut saw_settled_barrier_blob = false;
    let mut saw_settled_checkpoint = false;
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), resumed_output.recv())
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
                if let Some(pb::kv_server_message::Message::SetBlobArgs(args)) = &kv.message {
                    resumed_set_blob_ids.insert(args.blob_id.clone());
                }
                if !saw_settled_barrier_blob {
                    assert_eq!(
                        provider.requests().len(),
                        1,
                        "the next model call must wait for the settled Blob barrier"
                    );
                    saw_settled_barrier_blob = true;
                }
                acknowledge(&resumed, &mut resumed_seqno, kv.id).await;
            }
            Some(pb::agent_server_message::Message::ConversationCheckpointUpdate(state)) => {
                if state.pending_tool_calls.is_empty() {
                    saw_settled_checkpoint = true;
                }
                resumed_checkpoints.push(state);
            }
            Some(pb::agent_server_message::Message::InteractionUpdate(update))
                if matches!(
                    update.message,
                    Some(pb::interaction_update::Message::TextDelta(_))
                ) =>
            {
                assert!(
                    saw_settled_checkpoint,
                    "the next model round must not become visible before settled checkpoint"
                );
            }
            _ => {}
        }
    }
    assert!(saw_settled_barrier_blob);
    assert!(saw_settled_checkpoint);
    assert!(staged
        .root_prompt_messages_json
        .iter()
        .all(|id| !resumed_set_blob_ids.contains(id)));
    assert_eq!(provider.requests().len(), 2);
    assert!(resumed_checkpoints
        .last()
        .unwrap()
        .read_paths
        .iter()
        .any(|path| path == "/tmp/a"));

    let mut previous_steps = Vec::new();
    let mut saw_completed_read = false;
    for state in resumed_checkpoints {
        let Some(turn_id) = state.turns.last() else {
            continue;
        };
        let turn = pb::ConversationTurnStructure::decode(
            store
                .get_blob(&BlobId::from_bytes(turn_id).unwrap())
                .await
                .unwrap()
                .unwrap()
                .as_slice(),
        )
        .unwrap();
        let pb::conversation_turn_structure::Turn::AgentConversationTurn(turn) = turn.turn.unwrap()
        else {
            panic!("expected agent turn");
        };
        assert!(turn.steps.len() >= previous_steps.len());
        assert_eq!(
            previous_steps,
            turn.steps[..previous_steps.len()],
            "published Step BlobIDs must be an immutable prefix"
        );
        previous_steps = turn.steps.clone();
        for step_id in &turn.steps {
            let step = pb::ConversationStep::decode(
                store
                    .get_blob(&BlobId::from_bytes(step_id).unwrap())
                    .await
                    .unwrap()
                    .unwrap()
                    .as_slice(),
            )
            .unwrap();
            if let Some(pb::conversation_step::Message::ToolCall(call)) = step.message {
                if call.tool_call_id.as_deref() == Some("read-1") {
                    assert!(call.started_at_ms.is_some());
                    assert!(call.completed_at_ms.is_some());
                    saw_completed_read = true;
                }
            }
        }
    }
    assert!(
        saw_completed_read,
        "settled Turn must keep the typed result"
    );
}

#[tokio::test]
async fn recovery_rejects_a_kv_get_payload_whose_hash_does_not_match_the_blob_id() {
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
    let handle = registry.get_or_create("bad-blob-run").await.unwrap();
    let mut output = handle.subscribe();
    let expected = BlobId::digest(b"expected");
    handle
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(resume_request(pb::ConversationStateStructure {
                root_prompt_messages_json: vec![expected.as_bytes().to_vec()],
                mode: Some(pb::AgentMode::Agent as i32),
                ..Default::default()
            })),
        })
        .await
        .unwrap();

    let get_id = loop {
        let server = next_message(&mut output).await;
        if let Some(pb::agent_server_message::Message::KvServerMessage(kv)) = server.message {
            if matches!(
                kv.message,
                Some(pb::kv_server_message::Message::GetBlobArgs(_))
            ) {
                break kv.id;
            }
        }
    };
    handle
        .command(TransportCommand::Append {
            seqno: 1,
            message: Box::new(pb::AgentClientMessage {
                message: Some(pb::agent_client_message::Message::KvClientMessage(
                    pb::KvClientMessage {
                        id: get_id,
                        message: Some(pb::kv_client_message::Message::GetBlobResult(
                            pb::GetBlobResult {
                                blob_data: Some(b"corrupt".to_vec()),
                                error: None,
                            },
                        )),
                    },
                )),
            }),
        })
        .await
        .unwrap();

    let error = loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), output.recv())
            .await
            .unwrap()
            .unwrap();
        let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
        if flags & connect::END_STREAM_FLAG != 0 {
            break serde_json::from_slice::<serde_json::Value>(&payload).unwrap();
        }
    };
    assert_eq!(error["error"]["code"], "invalid_argument");
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Blob hash mismatch"));
}

fn start_request() -> pb::AgentClientMessage {
    pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                action: Some(pb::ConversationAction {
                    action: Some(pb::conversation_action::Action::UserMessageAction(
                        pb::UserMessageAction {
                            user_message: Some(pb::UserMessage {
                                text: "read".into(),
                                message_id: "user-1".into(),
                                mode: pb::AgentMode::Agent as i32,
                                ..Default::default()
                            }),
                            request_context: Some(pb::RequestContext::default()),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }),
                conversation_id: Some("conversation".into()),
                run_id: Some("first-run".into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
    }
}

fn resume_request(state: pb::ConversationStateStructure) -> pb::AgentClientMessage {
    pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                action: Some(pb::ConversationAction {
                    action: Some(pb::conversation_action::Action::ResumeAction(
                        pb::ResumeAction {
                            request_context: Some(pb::RequestContext::default()),
                        },
                    )),
                    ..Default::default()
                }),
                conversation_state: Some(state),
                conversation_id: Some("conversation".into()),
                run_id: Some("resumed-run".into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
    }
}

fn read_result(id: u32) -> pb::AgentClientMessage {
    pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::ExecClientMessage(
            pb::ExecClientMessage {
                id,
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
        )),
    }
}

async fn next_message(
    output: &mut tokio::sync::mpsc::Receiver<bytes::Bytes>,
) -> pb::AgentServerMessage {
    let frame = tokio::time::timeout(std::time::Duration::from_secs(5), output.recv())
        .await
        .unwrap()
        .unwrap();
    let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
    assert_eq!(
        flags & connect::END_STREAM_FLAG,
        0,
        "unexpected EndStream: {}",
        String::from_utf8_lossy(&payload)
    );
    pb::AgentServerMessage::decode(payload).unwrap()
}

async fn acknowledge(handle: &cursor_server::cursor::TransportHandle, seqno: &mut i64, id: u32) {
    handle
        .command(TransportCommand::Append {
            seqno: *seqno,
            message: Box::new(pb::AgentClientMessage {
                message: Some(pb::agent_client_message::Message::KvClientMessage(
                    pb::KvClientMessage {
                        id,
                        message: Some(pb::kv_client_message::Message::SetBlobResult(
                            pb::SetBlobResult { error: None },
                        )),
                    },
                )),
            }),
        })
        .await
        .unwrap();
    *seqno += 1;
}

/// C01：ResumeAction 自己携带的请求上下文（parts 不提供）必须作为一条新的、带稳定
/// 身份的 `request-context:*` 事件追加在历史尾部；旧前缀逐字节不变，同一 resume 重试
/// 不重复追加，checkpoint 编解码后身份仍在。
#[tokio::test]
async fn resume_action_context_appends_one_stable_event_without_rewriting_the_prefix() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    for text in ["first turn", "resumed turn", "retried resume", "round trip"] {
        provider.push(vec![
            ModelEvent::Start {
                model_call_id: format!("call-{text}"),
            },
            ModelEvent::TextStart,
            ModelEvent::TextDelta(text.into()),
            ModelEvent::TextEnd,
            ModelEvent::Done(FinishReason::Stop),
        ]);
    }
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

    let (settled, _) = run_request_to_end(
        &registry,
        "context-first-run",
        start_request_with_context(request_context("context-a")),
    )
    .await;
    assert!(
        provider.requests()[0]
            .history
            .iter()
            .any(|message| contains_text(message, "context-a")),
        "第一轮必须携带上下文 A"
    );

    let (resumed_checkpoint, _) = run_request_to_end(
        &registry,
        "context-resume-run",
        resume_request_with_context(
            settled.clone(),
            "context-resume-run",
            request_context("context-b"),
        ),
    )
    .await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let first = &requests[0].history;
    let second = &requests[1].history;
    assert_eq!(
        first.as_slice(),
        &second[..first.len()],
        "Resume 追加新上下文时，旧历史必须逐字节保持前缀"
    );
    assert_eq!(
        context_occurrences(second, "context-b"),
        1,
        "ResumeAction.request_context 必须作为一条新的 request-context 事件进入历史"
    );

    // 同一条 resume 按原请求重试（客户端回带的仍是追加前的状态）：不得再追加一份 B。
    let (_, _) = run_request_to_end(
        &registry,
        "context-resume-retry",
        resume_request_with_context(
            settled,
            "context-resume-retry",
            request_context("context-b"),
        ),
    )
    .await;
    let retried = &provider.requests()[2].history;
    assert_eq!(
        first.as_slice(),
        &retried[..first.len()],
        "重试同样不能改写旧前缀"
    );
    assert_eq!(
        context_occurrences(retried, "context-b"),
        1,
        "同一 resume 重试必须按事件身份去重，而不是再追加一条"
    );

    // checkpoint round-trip：服务端发回的 checkpoint 里带着这条上下文的 wire 身份，
    // 下一次不带上下文的 Resume 仍应原样看到它。
    let (_, _) = run_request_to_end(
        &registry,
        "context-round-trip",
        resume_request_on_context(resumed_checkpoint, "context-round-trip"),
    )
    .await;
    let round_tripped = &provider.requests()[3].history;
    assert_eq!(
        context_occurrences(round_tripped, "context-b"),
        1,
        "request-context 的 wire 身份必须跨 checkpoint 编解码存活"
    );
    assert_eq!(
        first.as_slice(),
        &round_tripped[..first.len()],
        "round-trip 之后旧前缀仍然不变"
    );
}

/// C01：no-state/空-state Resume 的 base 是当前 checkpoint，但去重历史不能是空数组，
/// 否则同一份 context 每次重试都会再追加一条。A→B→A 仍应留下三个事件。
#[tokio::test]
async fn a_no_state_resume_context_is_deduplicated_against_the_current_chain() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    for text in ["first", "resume", "retry", "a-again"] {
        provider.push(vec![
            ModelEvent::Start {
                model_call_id: format!("call-{text}"),
            },
            ModelEvent::TextStart,
            ModelEvent::TextDelta(text.into()),
            ModelEvent::TextEnd,
            ModelEvent::Done(FinishReason::Stop),
        ]);
    }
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

    let _ = run_request_to_end(
        &registry,
        "no-state-first",
        start_request_with_context(request_context("context-a")),
    )
    .await;
    let _ = run_request_to_end(
        &registry,
        "no-state-resume",
        resume_request_without_state("no-state-resume", request_context("context-b")),
    )
    .await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        context_occurrences(&requests[1].history, "context-b"),
        1,
        "no-state Resume 也必须追加 B"
    );

    // 同一 resume 不带 state 重试：当前链里已经有 B，不能因为 history 为空再追加。
    let _ = run_request_to_end(
        &registry,
        "no-state-retry",
        resume_request_without_state("no-state-retry", request_context("context-b")),
    )
    .await;
    let retried = &provider.requests()[2].history;
    assert_eq!(
        context_occurrences(retried, "context-b"),
        1,
        "no-state Retry 必须按当前链去重，不能重复追加 B"
    );

    // A→B→A：最新是 B，回到 A 必须追加第三个事件；旧 B 只保留一份。
    let _ = run_request_to_end(
        &registry,
        "no-state-a-again",
        resume_request_without_state("no-state-a-again", request_context("context-a")),
    )
    .await;
    let again = &provider.requests()[3].history;
    assert_eq!(
        context_occurrences(again, "context-b"),
        1,
        "A→B→A 不能重复 B"
    );
    assert_eq!(
        context_occurrences(again, "context-a"),
        2,
        "A→B→A 应保留初始 A 和回到 A 的新事件"
    );
}

async fn run_request_to_end(
    registry: &cursor_server::cursor::TransportRegistry,
    request_id: &str,
    request: pb::AgentClientMessage,
) -> (pb::ConversationStateStructure, Vec<pb::AgentServerMessage>) {
    let handle = registry.get_or_create(request_id).await.unwrap();
    let mut output = handle.subscribe();
    handle
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(request),
        })
        .await
        .unwrap();
    let mut append_seqno = 1;
    let mut state = None;
    let mut seen = Vec::new();
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(10), output.recv())
            .await
            .unwrap()
            .expect("RunSSE closed before EndStream");
        let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
        if flags & connect::END_STREAM_FLAG != 0 {
            assert_eq!(payload.as_ref(), b"{}", "run must end successfully");
            return (state.expect("run ended without a checkpoint"), seen);
        }
        let server = pb::AgentServerMessage::decode(payload).unwrap();
        if let Some(pb::agent_server_message::Message::ConversationCheckpointUpdate(update)) =
            &server.message
        {
            state = Some(update.clone());
        }
        if let Some(pb::agent_server_message::Message::KvServerMessage(kv)) = &server.message {
            acknowledge(&handle, &mut append_seqno, kv.id).await;
        }
        // 后台完成 / 执行计划这类不带 `request_context_parts` 的动作，服务端会向客户端要
        // 请求上下文（`compile/context.rs::hydrate` → `context_sync.load`）。真实客户端会回
        // `RequestContextResult`；测试里的假客户端必须照做，否则这一轮会一直等上下文。
        if let Some(pb::agent_server_message::Message::ExecServerMessage(exec)) = &server.message {
            if matches!(
                &exec.message,
                Some(pb::exec_server_message::Message::RequestContextArgs(_))
            ) {
                reply_request_context(&handle, &mut append_seqno, exec).await;
            }
        }
        seen.push(server);
    }
}

async fn reply_request_context(
    handle: &cursor_server::cursor::TransportHandle,
    append_seqno: &mut i64,
    exec: &pb::ExecServerMessage,
) {
    handle
        .command(TransportCommand::Append {
            seqno: *append_seqno,
            message: Box::new(pb::AgentClientMessage {
                message: Some(pb::agent_client_message::Message::ExecClientMessage(
                    pb::ExecClientMessage {
                        id: exec.id,
                        exec_id: exec.exec_id.clone(),
                        message: Some(pb::exec_client_message::Message::RequestContextResult(
                            pb::RequestContextResult {
                                result: Some(pb::request_context_result::Result::Success(
                                    pb::RequestContextSuccess {
                                        request_context: Some(pb::RequestContext::default()),
                                        served_from_disk_cache: None,
                                    },
                                )),
                            },
                        )),
                        ..Default::default()
                    },
                )),
            }),
        })
        .await
        .unwrap();
    *append_seqno += 1;
}

fn request_context(marker: &str) -> pb::RequestContext {
    // 不用 env：`compile_context` 的 user_info 会带当前日期，跨午夜会让同一份上下文的
    // 编译文本变化，去重测试变成偶发 flake。rule 文本没有日期，是稳定的上下文载体。
    pb::RequestContext {
        non_file_rules: vec![pb::CursorRule {
            content: marker.into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn resume_request_without_state(
    request_id: &str,
    context: pb::RequestContext,
) -> pb::AgentClientMessage {
    let mut request = resume_request(pb::ConversationStateStructure::default());
    if let Some(pb::agent_client_message::Message::RunRequest(request)) = &mut request.message {
        request.conversation_state = None;
        request.conversation_id = Some("context-conversation".into());
        request.run_id = Some(request_id.into());
        request.action = Some(pb::ConversationAction {
            action: Some(pb::conversation_action::Action::ResumeAction(
                pb::ResumeAction {
                    request_context: Some(context),
                },
            )),
            ..Default::default()
        });
    }
    request
}

fn start_request_with_context(context: pb::RequestContext) -> pb::AgentClientMessage {
    pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                action: Some(pb::ConversationAction {
                    action: Some(pb::conversation_action::Action::UserMessageAction(
                        pb::UserMessageAction {
                            user_message: Some(pb::UserMessage {
                                text: "start".into(),
                                message_id: "context-user-1".into(),
                                mode: pb::AgentMode::Agent as i32,
                                ..Default::default()
                            }),
                            request_context: Some(context),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }),
                conversation_id: Some("context-conversation".into()),
                run_id: Some("context-first-run".into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
    }
}

fn resume_request_with_context(
    state: pb::ConversationStateStructure,
    request_id: &str,
    context: pb::RequestContext,
) -> pb::AgentClientMessage {
    let mut request = resume_request(state);
    if let Some(pb::agent_client_message::Message::RunRequest(request)) = &mut request.message {
        request.run_id = Some(request_id.into());
        request.conversation_id = Some("context-conversation".into());
        request.action = Some(pb::ConversationAction {
            action: Some(pb::conversation_action::Action::ResumeAction(
                pb::ResumeAction {
                    request_context: Some(context),
                },
            )),
            ..Default::default()
        });
    }
    request
}

fn resume_request_on_context(
    state: pb::ConversationStateStructure,
    request_id: &str,
) -> pb::AgentClientMessage {
    let mut request = resume_request(state);
    if let Some(pb::agent_client_message::Message::RunRequest(request)) = &mut request.message {
        request.run_id = Some(request_id.into());
        request.conversation_id = Some("context-conversation".into());
    }
    request
}

fn context_occurrences(history: &[cursor_server::model::ProjectedMessage], needle: &str) -> usize {
    history
        .iter()
        .filter(|message| {
            matches!(&message.content, ProjectedContent::Parts(_))
                && contains_text(message, needle)
                && message.message_id.contains("request-context")
        })
        .count()
}

fn contains_text(message: &cursor_server::model::ProjectedMessage, needle: &str) -> bool {
    match &message.content {
        ProjectedContent::Parts(parts) => parts.iter().any(|part| match part {
            cursor_server::model::ContentPart::Text { text } => text.contains(needle),
            _ => false,
        }),
        _ => false,
    }
}

/// 客户端携带**空** `conversation_state` 的后台完成 / 执行计划事件不得把已有历史叉到空根。
///
/// 只有普通用户消息（编辑第 0 轮重发）才把空 state 读成"回退到空根"；后台完成与执行计划
/// 在真实客户端上也可能不带 state，把它们当成历史重写会把整段对话丢掉。
#[tokio::test]
async fn empty_state_on_background_completion_and_execute_plan_preserves_history() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    for reply in ["answer-0", "background-follow-up", "plan-follow-up"] {
        provider.push(vec![
            ModelEvent::Start {
                model_call_id: format!("call-{reply}"),
            },
            ModelEvent::TextStart,
            ModelEvent::TextDelta(reply.into()),
            ModelEvent::TextEnd,
            ModelEvent::Done(FinishReason::Stop),
        ]);
    }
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

    let _ = run_request_to_end(
        &registry,
        "empty-state-turn-0",
        user_message_request(
            "empty-state-guard",
            "empty-state-turn-0",
            "m0",
            "keep turn zero",
            None,
        ),
    )
    .await;

    let _ = run_request_to_end(
        &registry,
        "empty-state-background",
        background_completion_request("empty-state-guard", "empty-state-background"),
    )
    .await;
    let background_history = &provider.requests()[1].history;
    assert!(
        background_history
            .iter()
            .any(|message| contains_text(message, "keep turn zero")),
        "an empty-state background completion must keep the existing history"
    );

    let _ = run_request_to_end(
        &registry,
        "empty-state-execute-plan",
        execute_plan_request("empty-state-guard", "empty-state-execute-plan"),
    )
    .await;
    let plan_history = &provider.requests()[2].history;
    assert!(
        plan_history
            .iter()
            .any(|message| contains_text(message, "keep turn zero")),
        "an empty-state execute-plan must keep the existing history"
    );
}

fn empty_state_request(
    conversation_id: &str,
    run_id: &str,
    action: pb::conversation_action::Action,
) -> pb::AgentClientMessage {
    pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                // 空 ConversationStateStructure：既没有 turns，也没有 root 条目。
                conversation_state: Some(pb::ConversationStateStructure::default()),
                action: Some(pb::ConversationAction {
                    action: Some(action),
                    ..Default::default()
                }),
                conversation_id: Some(conversation_id.into()),
                run_id: Some(run_id.into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
    }
}

fn background_completion_request(conversation_id: &str, run_id: &str) -> pb::AgentClientMessage {
    empty_state_request(
        conversation_id,
        run_id,
        pb::conversation_action::Action::BackgroundTaskCompletionAction(
            pb::BackgroundTaskCompletionAction {
                completions: vec![pb::BackgroundTaskCompletion {
                    task_id: "task-1".into(),
                    kind: pb::BackgroundTaskKind::Shell as i32,
                    status: pb::BackgroundTaskStatus::Success as i32,
                    title: "background shell".into(),
                    detail: Some("done".into()),
                    output_path: None,
                    thread_id: None,
                    reason: pb::BackgroundTaskCompletionReason::TaskFinished as i32,
                    subagent_id: None,
                    tool_call_id: Some("tool-call-1".into()),
                    notification_context: pb::BackgroundTaskNotificationContext::Unspecified as i32,
                    ..Default::default()
                }],
            },
        ),
    )
}

fn execute_plan_request(conversation_id: &str, run_id: &str) -> pb::AgentClientMessage {
    empty_state_request(
        conversation_id,
        run_id,
        pb::conversation_action::Action::ExecutePlanAction(pb::ExecutePlanAction {
            request_context: None,
            plan: None,
            plan_file_uri: None,
            plan_file_content: Some("1. do the thing".into()),
            execution_mode: pb::AgentMode::Agent as i32,
            kickoff_message_id: None,
            plan_id: Some("plan-1".into()),
            plan_file_path: None,
        }),
    )
}

fn user_message_request(
    conversation_id: &str,
    run_id: &str,
    message_id: &str,
    text: &str,
    state: Option<pb::ConversationStateStructure>,
) -> pb::AgentClientMessage {
    pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                conversation_state: state,
                action: Some(pb::ConversationAction {
                    action: Some(pb::conversation_action::Action::UserMessageAction(
                        pb::UserMessageAction {
                            user_message: Some(pb::UserMessage {
                                text: text.into(),
                                message_id: message_id.into(),
                                mode: pb::AgentMode::Agent as i32,
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }),
                conversation_id: Some(conversation_id.into()),
                run_id: Some(run_id.into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
    }
}

fn collect_set_blobs(
    events: &[pb::AgentServerMessage],
    blobs: &mut std::collections::HashMap<Vec<u8>, Vec<u8>>,
) {
    for server in events {
        if let Some(pb::agent_server_message::Message::KvServerMessage(kv)) = &server.message {
            if let Some(pb::kv_server_message::Message::SetBlobArgs(set)) = &kv.message {
                blobs.insert(set.blob_id.clone(), set.blob_data.clone());
            }
        }
    }
}

fn decode_turn_user_message(
    blobs: &std::collections::HashMap<Vec<u8>, Vec<u8>>,
    turn_blob_id: &[u8],
) -> pb::UserMessage {
    let turn_bytes = blobs
        .get(turn_blob_id)
        .expect("turn blob must have been SetBlob'd to client");
    let wrapper = pb::ConversationTurnStructure::decode(turn_bytes.as_slice()).unwrap();
    let Some(pb::conversation_turn_structure::Turn::AgentConversationTurn(turn)) = wrapper.turn
    else {
        panic!("expected agent conversation turn");
    };
    let user_bytes = blobs
        .get(&turn.user_message)
        .expect("user message blob must have been SetBlob'd to client");
    pb::UserMessage::decode(user_bytes.as_slice()).unwrap()
}

#[tokio::test]
async fn each_turn_stamps_pre_turn_conversation_state_blob_id_and_retains_it() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    for reply in ["reply-0", "reply-1"] {
        provider.push(vec![
            ModelEvent::Start {
                model_call_id: format!("call-{reply}"),
            },
            ModelEvent::TextStart,
            ModelEvent::TextDelta(reply.into()),
            ModelEvent::TextEnd,
            ModelEvent::Done(FinishReason::Stop),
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
        Arc::new(provider),
        PromptCompiler::new(assets),
    );
    let mut blobs = std::collections::HashMap::new();

    let (turn0_state, events0) = run_request_to_end(
        &registry,
        "anchor-run-0",
        user_message_request("anchor-conv", "anchor-run-0", "u0", "first turn", None),
    )
    .await;
    collect_set_blobs(&events0, &mut blobs);
    assert_eq!(turn0_state.turns.len(), 1);
    let user0 = decode_turn_user_message(&blobs, &turn0_state.turns[0]);
    assert_eq!(user0.conversation_state_blob_id.len(), 32);
    let pre_state_0_bytes = blobs
        .get(&user0.conversation_state_blob_id)
        .expect("Turn 0 pre-turn snapshot blob must be sent via SetBlob");
    let pre_state_0 = pb::ConversationStateStructure::decode(pre_state_0_bytes.as_slice()).unwrap();
    assert!(pre_state_0.turns.is_empty());
    assert!(pre_state_0.root_prompt_messages_json.is_empty());
    assert!(pre_state_0.pending_tool_calls.is_empty());

    let mut dirty_turn0_state = turn0_state.clone();
    dirty_turn0_state
        .pending_tool_calls
        .push("{\"role\":\"assistant\",\"content\":[]}".into());
    let (turn1_state, events1) = run_request_to_end(
        &registry,
        "anchor-run-1",
        user_message_request(
            "anchor-conv",
            "anchor-run-1",
            "u1",
            "second turn",
            Some(dirty_turn0_state),
        ),
    )
    .await;
    collect_set_blobs(&events1, &mut blobs);
    assert_eq!(turn1_state.turns.len(), 2);
    let user1 = decode_turn_user_message(&blobs, &turn1_state.turns[1]);
    assert_eq!(user1.conversation_state_blob_id.len(), 32);
    let pre_state_1_bytes = blobs
        .get(&user1.conversation_state_blob_id)
        .expect("Turn 1 pre-turn snapshot blob must be sent via SetBlob");
    let pre_state_1 = pb::ConversationStateStructure::decode(pre_state_1_bytes.as_slice()).unwrap();
    assert_eq!(pre_state_1.turns, turn0_state.turns);
    assert_eq!(
        pre_state_1.root_prompt_messages_json,
        turn0_state.root_prompt_messages_json
    );
    assert!(
        pre_state_1.pending_tool_calls.is_empty(),
        "pre-turn snapshot must clear pending_tool_calls like engine.cjs iQ expects"
    );

    // 等运行收尾后把所有 blob 的最后使用时间拨零再执行回收：pre_state_0 / pre_state_1 必须经
    // `user_message.conversation_state_blob_id` 边继续存活。
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let active: Option<String> =
            sqlx::query_scalar("SELECT active_run_id FROM conversations WHERE conversation_id = ?")
                .bind("anchor-conv")
                .fetch_optional(store.pool())
                .await
                .unwrap()
                .flatten();
        if active.is_none() || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    sqlx::query("UPDATE blobs SET last_used_at_ms = 0")
        .execute(store.pool())
        .await
        .unwrap();
    store
        .prune_inactive_storage(1_700_000_000_000)
        .await
        .unwrap();

    let pre0_id = BlobId::from_bytes(&user0.conversation_state_blob_id).unwrap();
    let pre1_id = BlobId::from_bytes(&user1.conversation_state_blob_id).unwrap();
    assert!(
        store.get_blob(&pre0_id).await.unwrap().is_some(),
        "Turn 0 pre-turn snapshot must survive pruning via blob_edges"
    );
    assert!(
        store.get_blob(&pre1_id).await.unwrap().is_some(),
        "Turn 1 pre-turn snapshot must survive pruning via blob_edges"
    );
}

#[tokio::test]
async fn edit_resend_on_later_turn_and_turn_zero_rewinds_provider_history() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    for reply in ["answer-0", "answer-1", "answer-1-edited", "answer-0-edited"] {
        provider.push(vec![
            ModelEvent::Start {
                model_call_id: format!("call-{reply}"),
            },
            ModelEvent::TextStart,
            ModelEvent::TextDelta(reply.into()),
            ModelEvent::TextEnd,
            ModelEvent::Done(FinishReason::Stop),
        ]);
    }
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
    let mut blobs = std::collections::HashMap::new();

    let (turn0_state, events0) = run_request_to_end(
        &registry,
        "edit-run-0",
        user_message_request("edit-conv", "edit-run-0", "m0", "original turn 0", None),
    )
    .await;
    collect_set_blobs(&events0, &mut blobs);
    let user0 = decode_turn_user_message(&blobs, &turn0_state.turns[0]);
    let pre_state_0 = pb::ConversationStateStructure::decode(
        blobs
            .get(&user0.conversation_state_blob_id)
            .unwrap()
            .as_slice(),
    )
    .unwrap();

    let (turn1_state, events1) = run_request_to_end(
        &registry,
        "edit-run-1",
        user_message_request(
            "edit-conv",
            "edit-run-1",
            "m1",
            "original turn 1",
            Some(turn0_state),
        ),
    )
    .await;
    collect_set_blobs(&events1, &mut blobs);
    let user1 = decode_turn_user_message(&blobs, &turn1_state.turns[1]);
    let pre_state_1 = pb::ConversationStateStructure::decode(
        blobs
            .get(&user1.conversation_state_blob_id)
            .unwrap()
            .as_slice(),
    )
    .unwrap();

    // 按 engine.cjs::iQ 路径 ① 还原到 Turn 1 之前再重发：不能带回旧的 Turn 1。
    let (edited_turn1_state, events1_edited) = run_request_to_end(
        &registry,
        "edit-run-1b",
        user_message_request(
            "edit-conv",
            "edit-run-1b",
            "m1-edited",
            "edited turn 1",
            Some(pre_state_1),
        ),
    )
    .await;
    collect_set_blobs(&events1_edited, &mut blobs);
    let requests = provider.requests();
    let edit1_history = &requests[2].history;
    assert!(edit1_history
        .iter()
        .any(|msg| contains_text(msg, "original turn 0")));
    assert!(!edit1_history
        .iter()
        .any(|msg| contains_text(msg, "original turn 1")));
    assert!(edit1_history
        .iter()
        .any(|msg| contains_text(msg, "edited turn 1")));
    let user1_edited = decode_turn_user_message(&blobs, &edited_turn1_state.turns[1]);
    assert_eq!(
        user1_edited.conversation_state_blob_id,
        user1.conversation_state_blob_id
    );

    // 按 engine.cjs::iQ 路径 ① 还原到 Turn 0 之前（空 ConversationStateStructure）再重发：
    // 必须退回空历史，不能沿用本地库里已有的历史。
    let (_edited_turn0_state, _events0_edited) = run_request_to_end(
        &registry,
        "edit-run-0b",
        user_message_request(
            "edit-conv",
            "edit-run-0b",
            "m0-edited",
            "edited turn 0",
            Some(pre_state_0),
        ),
    )
    .await;
    let requests = provider.requests();
    let edit0_history = &requests[3].history;
    assert!(!edit0_history
        .iter()
        .any(|msg| contains_text(msg, "original turn 0")));
    assert!(!edit0_history
        .iter()
        .any(|msg| contains_text(msg, "edited turn 1")));
    assert!(edit0_history
        .iter()
        .any(|msg| contains_text(msg, "edited turn 0")));
}

#[tokio::test]
async fn fork_from_turn_hydrates_into_new_conversation_and_continues() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    for reply in ["parent-0", "parent-1", "fork-followup"] {
        provider.push(vec![
            ModelEvent::Start {
                model_call_id: format!("call-{reply}"),
            },
            ModelEvent::TextStart,
            ModelEvent::TextDelta(reply.into()),
            ModelEvent::TextEnd,
            ModelEvent::Done(FinishReason::Stop),
        ]);
    }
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
    let mut blobs = std::collections::HashMap::new();

    let (turn0_state, events0) = run_request_to_end(
        &registry,
        "fork-src-0",
        user_message_request("fork-src-conv", "fork-src-0", "p0", "parent q0", None),
    )
    .await;
    collect_set_blobs(&events0, &mut blobs);
    let (turn1_state, events1) = run_request_to_end(
        &registry,
        "fork-src-1",
        user_message_request(
            "fork-src-conv",
            "fork-src-1",
            "p1",
            "parent q1",
            Some(turn0_state),
        ),
    )
    .await;
    collect_set_blobs(&events1, &mut blobs);

    // 模拟 Cursor 从 turn 0 之后分叉（读取 turn 1 的 conversation_state_blob_id）：
    // 创建新会话 fork-dst-conv 并发送第一条分叉消息。
    let user1 = decode_turn_user_message(&blobs, &turn1_state.turns[1]);
    let forked_base = pb::ConversationStateStructure::decode(
        blobs
            .get(&user1.conversation_state_blob_id)
            .unwrap()
            .as_slice(),
    )
    .unwrap();
    let (fork_state, fork_events) = run_request_to_end(
        &registry,
        "fork-dst-0",
        user_message_request(
            "fork-dst-conv",
            "fork-dst-0",
            "f0",
            "forked branch question",
            Some(forked_base),
        ),
    )
    .await;
    collect_set_blobs(&fork_events, &mut blobs);

    let requests = provider.requests();
    let fork_history = &requests[2].history;
    assert!(fork_history
        .iter()
        .any(|msg| contains_text(msg, "parent q0")));
    assert!(!fork_history
        .iter()
        .any(|msg| contains_text(msg, "parent q1")));
    assert!(fork_history
        .iter()
        .any(|msg| contains_text(msg, "forked branch question")));

    assert_eq!(fork_state.turns.len(), 2);
    let forked_user = decode_turn_user_message(&blobs, &fork_state.turns[1]);
    assert_eq!(forked_user.conversation_state_blob_id.len(), 32);
    assert!(blobs.contains_key(&forked_user.conversation_state_blob_id));
}
