//! Verifies stable checkpoint Message encoding and recovery behavior.
use std::collections::HashSet;

use serde_json::{json, Value};

use crate::model::{
    project_messages, CanonicalMessage, ContentPart, MessageContent, Origin, ProjectedContent,
    ProjectedMessage, ProviderReplayState, Role, ToolCall, ToolCallContent, ToolResultContent,
    ToolRoundAssistant,
};

use super::{decode, decode_pending, encode::wire_message, stable_messages, staged_tool_round};

/// `CheckpointBuilder::compacted` locates the summary root by encoding that one
/// message on its own, while `replace_roots` persists the whole replacement
/// list. The summary slot must encode to the same bytes both ways, or the
/// summary archive would reference a blob that is not in the compacted state.
#[test]
fn the_summary_slot_encodes_the_same_alone_and_inside_a_tool_round_list() {
    let summary = CanonicalMessage::text(
        "runtime:summary:auto:run:1",
        Role::User,
        Origin::Runtime,
        "<conversation_summary>\nhand state\n</conversation_summary>",
    );
    let messages = vec![
        CanonicalMessage::text("u1", Role::User, Origin::Runtime, "read src/main.rs"),
        CanonicalMessage {
            message_id: "a1".into(),
            role: Role::Assistant,
            origin: Origin::Assistant,
            content: MessageContent::Assistant {
                text: String::new(),
                thinking: String::new(),
                tool_round_id: Some(crate::model::ToolRoundId::new("round")),
                replay_state: None,
                tool_calls: vec![ToolCallContent {
                    index: 0,
                    call_id: "call-1".into(),
                    name: "Read".into(),
                    arguments: json!({"path": "src/main.rs"}),
                }],
            },
            runtime_event_id: None,
        },
        CanonicalMessage {
            message_id: "t1".into(),
            role: Role::Tool,
            origin: Origin::Tool,
            content: MessageContent::ToolResult(ToolResultContent {
                call_id: "call-1".into(),
                name: "Read".into(),
                content: "file body".into(),
                is_error: false,
                image: None,
                provider_parts: Vec::new(),
            }),
            runtime_event_id: None,
        },
        summary.clone(),
    ];
    let whole = stable_messages("checkpoint prompt", &messages, "claude").unwrap();
    let alone = stable_messages(
        "checkpoint prompt",
        std::slice::from_ref(&summary),
        "claude",
    )
    .unwrap();
    assert_eq!(whole.len(), messages.len() + 1);
    assert_eq!(alone.len(), 2, "system root plus the summary");
    assert_eq!(
        alone[0], whole[0],
        "the system root is position independent"
    );
    assert_eq!(
        alone.last().unwrap(),
        whole.last().unwrap(),
        "the summary slot encodes differently on its own"
    );
}

#[test]
fn pending_tool_round_is_one_complete_assistant_message_and_round_trips() {
    let replay_state = ProviderReplayState {
        provider_kind: "anthropic".into(),
        value: json!({"blocks":[{"type":"thinking","thinking":"why","signature":"sig"}]}),
    };
    let assistant = ToolRoundAssistant {
        text: "before tools".into(),
        thinking: "why".into(),
        model_call_id: "model-call".into(),
        replay_state: Some(replay_state.clone()),
    };
    let calls = vec![
        ToolCall {
            index: 0,
            call_id: "a".into(),
            model_call_id: "model-call".into(),
            name: "Read".into(),
            arguments_text: r#"{"path":"/a"}"#.into(),
            arguments: json!({"path":"/a"}),
            argument_error: Some("Read arguments are not valid JSON".into()),
        },
        ToolCall {
            index: 1,
            call_id: "b".into(),
            model_call_id: "model-call".into(),
            name: "Grep".into(),
            arguments_text: r#"{"pattern":"x"}"#.into(),
            arguments: json!({"pattern":"x"}),
            argument_error: None,
        },
    ];
    let pending = staged_tool_round(
        &assistant,
        &calls,
        "claude",
        &["Read".into(), "Grep".into()],
        &HashSet::new(),
        42,
    )
    .unwrap();
    let wire: Value = serde_json::from_str(&pending).unwrap();
    assert_eq!(wire["id"], "1");
    assert_eq!(
        wire["providerOptions"]["cursor"]["pendingToolExecutionContracts"]["a"]["toolIdentifier"],
        "READ"
    );
    assert_eq!(
        wire["providerOptions"]["cursor"]["pendingToolExecutionContracts"]["a"]["argumentError"],
        "Read arguments are not valid JSON"
    );
    assert_eq!(wire["role"], "assistant");
    assert_eq!(
        wire["providerOptions"]["cursor"]["pendingToolExecutionContracts"]
            .as_object()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        wire["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|part| part["type"] == "tool-call")
            .count(),
        2
    );

    let recovered = decode_pending(&pending).unwrap();
    assert_eq!(recovered.assistant.replay_state, Some(replay_state));
    assert_eq!(recovered.calls.len(), 2);
    assert_eq!(recovered.calls[0].call_id, "a");
    assert_eq!(
        recovered.calls[0].argument_error.as_deref(),
        Some("Read arguments are not valid JSON")
    );
    assert_eq!(recovered.calls[1].call_id, "b");
}

#[test]
fn cursor_wire_ids_are_projection_metadata_not_internal_message_ids() {
    let assistant = ProjectedMessage {
        message_id: "internal-assistant-id".into(),
        role: Role::Assistant,
        content: ProjectedContent::Assistant {
            text: "done".into(),
            thinking: String::new(),
            replay_state: None,
            calls: Vec::new(),
        },
    };
    let result = ProjectedMessage {
        message_id: "internal-result-id".into(),
        role: Role::Tool,
        content: ProjectedContent::ToolResult(ToolResultContent {
            call_id: "call-1".into(),
            name: "Read".into(),
            content: "ok".into(),
            is_error: false,
            image: None,
            provider_parts: Vec::new(),
        }),
    };

    assert_eq!(wire_message(&assistant, "model", None).unwrap()["id"], "1");
    assert_eq!(
        wire_message(&result, "model", None).unwrap()["id"],
        "call-1"
    );
}

#[test]
fn runtime_wire_identity_survives_checkpoint_hydration() {
    let wire = json!({
        "role": "user",
        "id": "runtime:subagent-completed:child-id",
        "content": "child completed",
    });
    let message = decode(
        serde_json::to_vec(&wire).unwrap().as_slice(),
        "cursor-root:blob-id:19".into(),
    )
    .unwrap();

    assert_eq!(message.message_id, "runtime:subagent-completed:child-id");
    assert_eq!(
        message.runtime_event_id.as_deref(),
        Some("subagent-completed:child-id")
    );
}

#[test]
fn request_context_identity_survives_checkpoint_hydration() {
    let wire = json!({
        "role": "user",
        "id": "request-context:digest",
        "content": "<rules>current rules</rules>",
    });
    let message = decode(
        serde_json::to_vec(&wire).unwrap().as_slice(),
        "cursor-root:blob-id:20".into(),
    )
    .unwrap();

    assert_eq!(message.message_id, "request-context:digest");
    assert_eq!(message.origin, crate::model::Origin::Prompt);
}

#[test]
fn cursor_user_image_uses_image_field() {
    let wire = json!({
        "role": "user",
        "id": "user-image",
        "content": [
            {"type":"text", "text":"look"},
            {"type":"image", "image":"AQID", "mimeType":"image/png"},
        ],
    });
    let message = decode(
        serde_json::to_vec(&wire).unwrap().as_slice(),
        "cursor-root:user-image".into(),
    )
    .unwrap();
    assert!(matches!(
        &message.content,
        MessageContent::Parts { parts }
            if parts[1] == ContentPart::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3],
            }
    ));

    let projected = project_messages(&[message]).unwrap();
    let encoded = wire_message(&projected[0], "model", None).unwrap();
    assert_eq!(encoded["content"][1]["image"], "AQID");
    assert!(encoded["content"][1].get("data").is_none());
}

#[test]
fn repeated_cursor_wire_ids_do_not_merge_distinct_tool_rounds() {
    fn assistant(call_id: &str, internal_id: &str) -> CanonicalMessage {
        let wire = json!({
            "role": "assistant",
            "id": "1",
            "content": [{
                "type": "tool-call",
                "toolCallId": call_id,
                "toolName": "Read",
                "args": {"path": format!("/{call_id}")},
            }],
        });
        decode(
            serde_json::to_vec(&wire).unwrap().as_slice(),
            internal_id.into(),
        )
        .unwrap()
    }
    fn result(call_id: &str, internal_id: &str) -> CanonicalMessage {
        let wire = json!({
            "role": "tool",
            "id": call_id,
            "content": [{
                "type": "tool-result",
                "toolCallId": call_id,
                "toolName": "Read",
                "result": "ok",
            }],
        });
        decode(
            serde_json::to_vec(&wire).unwrap().as_slice(),
            internal_id.into(),
        )
        .unwrap()
    }

    let messages = vec![
        assistant("a", "cursor-root:a"),
        result("a", "cursor-root:a-result"),
        assistant("b", "cursor-root:b"),
        result("b", "cursor-root:b-result"),
    ];
    assert_ne!(messages[0].message_id, messages[2].message_id);
    let projected = project_messages(&messages).unwrap();
    assert_eq!(projected.len(), 4);
    assert!(matches!(
        &projected[0].content,
        ProjectedContent::Assistant { calls, .. } if calls[0].call_id == "a"
    ));
    assert!(matches!(
        &projected[2].content,
        ProjectedContent::Assistant { calls, .. } if calls[0].call_id == "b"
    ));
}

#[test]
fn opaque_cursor_reasoning_signature_round_trips_without_decoding() {
    let signature = "opaque-url-safe_signature-value";
    let wire = json!({
        "role": "assistant",
        "id": "1",
        "content": [{"type":"reasoning", "text":"", "signature":signature}],
    });
    let message = decode(
        serde_json::to_vec(&wire).unwrap().as_slice(),
        "cursor-root:opaque".into(),
    )
    .unwrap();
    let MessageContent::Assistant { replay_state, .. } = &message.content else {
        panic!("expected assistant");
    };
    assert_eq!(
        replay_state.as_ref().unwrap().provider_kind,
        "cursor_opaque"
    );
    let projected = project_messages(&[message]).unwrap();
    let encoded = wire_message(&projected[0], "model", None).unwrap();
    assert_eq!(encoded["content"][0]["signature"], signature);
}

/// 单轮里的多个 Anthropic 思考签名按原序合并成一份回放状态，编解码往返不丢段。
#[test]
fn multiple_anthropic_reasoning_signatures_round_trip_in_order() {
    let wire = json!({
        "role": "assistant",
        "id": "1",
        "content": [
            {"type":"reasoning", "text":"first thought", "signature": envelope("a")},
            {"type":"reasoning", "text":"second thought", "signature": envelope("b")},
            {"type":"text", "text":"done"},
        ],
    });
    let message = decode(
        serde_json::to_vec(&wire).unwrap().as_slice(),
        "cursor-root:multi".into(),
    )
    .unwrap();
    let MessageContent::Assistant {
        thinking,
        replay_state,
        ..
    } = &message.content
    else {
        panic!("expected assistant");
    };
    assert_eq!(thinking, "first thoughtsecond thought");
    let expect_blocks = json!([
        {"type":"thinking","thinking":"first thought","signature":"a"},
        {"type":"thinking","thinking":"second thought","signature":"b"},
    ]);
    assert_eq!(
        replay_state.as_ref().unwrap().value["blocks"],
        expect_blocks
    );
    let expected_replay = replay_state.as_ref().unwrap().clone();

    let projected = project_messages(&[message]).unwrap();
    let encoded = wire_message(&projected[0], "model", None).unwrap();
    let reasons = encoded["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|part| part["type"] == "reasoning")
        .collect::<Vec<_>>();
    assert_eq!(
        reasons.len(),
        1,
        "one combined envelope, not one per segment"
    );
    assert_eq!(reasons[0]["signature"], envelope("a:b"));

    let redecoded = decode(
        serde_json::to_vec(&encoded).unwrap().as_slice(),
        "cursor-root:multi".into(),
    )
    .unwrap();
    let MessageContent::Assistant { replay_state, .. } = &redecoded.content else {
        panic!("expected assistant");
    };
    assert_eq!(replay_state.as_ref(), Some(&expected_replay));
}

/// 客户端原样带回的多个 opaque 签名按段写出、按序读回，逐字节不变。
#[test]
fn multiple_opaque_cursor_signatures_round_trip_one_part_per_segment() {
    let wire = json!({
        "role": "assistant",
        "id": "1",
        "content": [
            {"type":"reasoning", "text":"why", "signature":"opaque-a"},
            {"type":"reasoning", "text":"", "signature":"opaque-b"},
        ],
    });
    let message = decode(
        serde_json::to_vec(&wire).unwrap().as_slice(),
        "cursor-root:opaque-multi".into(),
    )
    .unwrap();
    let MessageContent::Assistant { replay_state, .. } = &message.content else {
        panic!("expected assistant");
    };
    assert_eq!(
        replay_state.as_ref().unwrap().opaque_segments(),
        vec!["opaque-a".to_string(), "opaque-b".to_string()]
    );

    let projected = project_messages(&[message]).unwrap();
    let encoded = wire_message(&projected[0], "model", None).unwrap();
    let reasons = encoded["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|part| part["type"] == "reasoning")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(reasons.len(), 2);
    assert_eq!(reasons[0]["signature"], "opaque-a");
    assert_eq!(reasons[0]["text"], "why");
    assert_eq!(reasons[1]["signature"], "opaque-b");
    assert_eq!(reasons[1]["text"], "");

    let redecoded = decode(
        serde_json::to_vec(&encoded).unwrap().as_slice(),
        "cursor-root:opaque-multi".into(),
    )
    .unwrap();
    let MessageContent::Assistant {
        thinking,
        replay_state,
        ..
    } = &redecoded.content
    else {
        panic!("expected assistant");
    };
    assert_eq!(thinking, "why");
    assert_eq!(
        replay_state.as_ref().unwrap().opaque_segments(),
        vec!["opaque-a".to_string(), "opaque-b".to_string()]
    );
}

/// 回放信封串：`cursor_opaque` 之外的签名都按整个 `ProviderReplayState` base64 存放。
fn envelope(tag: &str) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine};

    let blocks = tag
        .split(':')
        .map(|signature| {
            json!({
                "type": "thinking",
                "thinking": match signature {
                    "a" => "first thought",
                    _ => "second thought",
                },
                "signature": signature,
            })
        })
        .collect::<Vec<_>>();
    format!(
        "{}{}",
        super::REPLAY_ENVELOPE_PREFIX,
        STANDARD.encode(
            serde_json::to_vec(&ProviderReplayState {
                provider_kind: "anthropic".into(),
                value: json!({"blocks": blocks}),
            })
            .unwrap()
        )
    )
}

/// staged（中间阶段）编码同样必须把 `role` 放在首字段。
///
/// 客户端 `engine.cjs` 的若干路径对 wire 字符串做前缀判断；`providerOptions` 在
/// `WireMessage` 里排在 `role`/`content`/`id` 之后，但只要结构体字段顺序被改动、
/// 或有人把 `providerOptions` 塞到最前面，前缀就变成 `{"providerOptions"`，
/// 那些判断会静默失效。这里对 `staged_tool_round` 与 `staged_final` 各断言一次。
#[test]
fn staged_wire_messages_place_role_first_with_provider_options() {
    let allowed_tools = vec!["Read".to_string()];
    let dynamic_tools = HashSet::new();
    let calls = vec![ToolCall {
        index: 0,
        call_id: "call-1".into(),
        model_call_id: "call-round-1".into(),
        name: "Read".into(),
        arguments_text: r#"{"path":"src/main.rs","offset":10}"#.into(),
        arguments: json!({"path": "src/main.rs", "offset": 10}),
        argument_error: None,
    }];
    let assistant = ToolRoundAssistant {
        text: "reading".into(),
        thinking: String::new(),
        model_call_id: "call-round-1".into(),
        replay_state: None,
    };

    let staged_round = staged_tool_round(
        &assistant,
        &calls,
        "test-model",
        &allowed_tools,
        &dynamic_tools,
        1_700_000_000_000,
    )
    .unwrap();
    assert!(
        staged_round.starts_with(r#"{"role":"assistant""#),
        "staged tool round must lead with role: {staged_round}"
    );
    let round_json: Value = serde_json::from_str(&staged_round).unwrap();
    assert_eq!(round_json["role"], json!("assistant"));
    // assistant 的 wire `id` 固定为字面量 `"1"`（与客户端自身形状一致），
    // `model_call_id` 不作为 wire id 出现。断言它只用于避免误以为改的是 id。
    assert_eq!(round_json["id"], json!("1"));
    assert!(
        round_json.get("providerOptions").is_some(),
        "a staged tool round carries providerOptions: {staged_round}"
    );

    let final_message = CanonicalMessage {
        message_id: "call-final-1".into(),
        role: Role::Assistant,
        origin: Origin::Assistant,
        content: MessageContent::Assistant {
            text: "done".into(),
            thinking: "hmm".into(),
            tool_round_id: None,
            replay_state: None,
            tool_calls: Vec::new(),
        },
        runtime_event_id: None,
    };
    let staged_final = super::staged_final(
        &final_message,
        "test-model",
        &allowed_tools,
        &dynamic_tools,
        1_700_000_000_000,
    )
    .unwrap();
    assert!(
        staged_final.starts_with(r#"{"role":"assistant""#),
        "staged final must lead with role: {staged_final}"
    );
    let final_json: Value = serde_json::from_str(&staged_final).unwrap();
    assert_eq!(final_json["role"], json!("assistant"));
    assert_eq!(final_json["id"], json!("1"));
    assert!(
        final_json.get("providerOptions").is_some(),
        "a staged final carries providerOptions: {staged_final}"
    );
}

#[test]
fn serialized_wire_messages_place_role_first_for_all_roles() {
    let messages = vec![
        CanonicalMessage::text("u1", Role::User, Origin::User, "hello"),
        CanonicalMessage {
            message_id: "a1".into(),
            role: Role::Assistant,
            origin: Origin::Assistant,
            content: MessageContent::Assistant {
                text: String::new(),
                thinking: String::new(),
                tool_round_id: Some(crate::model::ToolRoundId::new("round")),
                replay_state: None,
                tool_calls: vec![ToolCallContent {
                    index: 0,
                    call_id: "call-1".into(),
                    name: "Read".into(),
                    arguments: json!({"path": "src/main.rs"}),
                }],
            },
            runtime_event_id: None,
        },
        CanonicalMessage {
            message_id: "t1".into(),
            role: Role::Tool,
            origin: Origin::Tool,
            content: MessageContent::ToolResult(ToolResultContent {
                call_id: "call-1".into(),
                name: "Read".into(),
                content: "file body".into(),
                is_error: false,
                image: None,
                provider_parts: Vec::new(),
            }),
            runtime_event_id: None,
        },
    ];
    let wire = stable_messages("system prompt", &messages, "model").unwrap();
    let expected_prefixes: [&[u8]; 4] = [
        br#"{"role":"system""#,
        br#"{"role":"user""#,
        br#"{"role":"assistant""#,
        br#"{"role":"tool""#,
    ];
    assert_eq!(wire.len(), expected_prefixes.len());
    for (entry, prefix) in wire.iter().zip(expected_prefixes) {
        assert!(
            entry.starts_with(prefix),
            "expected leading {:?}, got {}",
            String::from_utf8_lossy(prefix),
            String::from_utf8_lossy(entry)
        );
    }
}

#[test]
fn system_wire_message_encodes_content_as_string_and_round_trips() {
    let messages = vec![
        CanonicalMessage::text("u1", Role::User, Origin::User, "hello"),
        CanonicalMessage {
            message_id: "a1".into(),
            role: Role::Assistant,
            origin: Origin::Assistant,
            content: MessageContent::Assistant {
                text: "calling read".into(),
                thinking: String::new(),
                tool_round_id: Some(crate::model::ToolRoundId::new("round")),
                replay_state: None,
                tool_calls: vec![ToolCallContent {
                    index: 0,
                    call_id: "call-1".into(),
                    name: "Read".into(),
                    arguments: json!({"path": "src/main.rs"}),
                }],
            },
            runtime_event_id: None,
        },
        CanonicalMessage {
            message_id: "t1".into(),
            role: Role::Tool,
            origin: Origin::Tool,
            content: MessageContent::ToolResult(ToolResultContent {
                call_id: "call-1".into(),
                name: "Read".into(),
                content: "file body".into(),
                is_error: false,
                image: None,
                provider_parts: Vec::new(),
            }),
            runtime_event_id: None,
        },
    ];
    let wire = stable_messages("system prompt", &messages, "model").unwrap();
    assert_eq!(wire.len(), 4);
    assert!(
        wire[0].starts_with(br#"{"role":"system""#),
        "system message must lead with role: {}",
        String::from_utf8_lossy(&wire[0])
    );
    let system: Value = serde_json::from_slice(&wire[0]).unwrap();
    assert_eq!(system["role"], json!("system"));
    assert_eq!(system["content"], json!("system prompt"));
    assert!(system["content"].is_string());

    let decoded = decode(&wire[0], "internal-system".into()).unwrap();
    assert_eq!(decoded.role, Role::System);
    assert_eq!(decoded.origin, Origin::Prompt);
    assert!(matches!(
        &decoded.content,
        MessageContent::Parts { parts }
            if parts == &vec![ContentPart::Text { text: "system prompt".into() }]
    ));

    let user: Value = serde_json::from_slice(&wire[1]).unwrap();
    assert_eq!(user["role"], json!("user"));
    assert!(user["content"].is_array());
    assert_eq!(user["content"][0]["type"], json!("text"));
    assert_eq!(user["content"][0]["text"], json!("hello"));

    let assistant: Value = serde_json::from_slice(&wire[2]).unwrap();
    assert_eq!(assistant["role"], json!("assistant"));
    assert!(assistant["content"].is_array());
    assert!(assistant["content"]
        .as_array()
        .unwrap()
        .iter()
        .all(Value::is_object));
    assert_eq!(assistant["content"][1]["type"], json!("tool-call"));

    let tool: Value = serde_json::from_slice(&wire[3]).unwrap();
    assert_eq!(tool["role"], json!("tool"));
    assert!(tool["content"].is_array());
    assert_eq!(tool["content"][0]["type"], json!("tool-result"));
    assert!(tool["content"][0]["experimental_content"].is_array());
    assert_eq!(
        tool["content"][0]["experimental_content"][0]["type"],
        json!("text")
    );
}
