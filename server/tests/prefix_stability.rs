//! Verifies append-only provider history and stable prompt prefixes.
#[path = "support/fake_provider.rs"]
mod fake_provider;
#[path = "support/fixtures.rs"]
mod fixtures;

use std::{collections::BTreeMap, sync::Arc};

use cursor_server::{
    cursor::{
        prompting::{Mode, PromptAssets, PromptCompiler},
        protocol::{connect, proto::agent::v1 as pb},
        TransportCommand, TransportRegistry,
    },
    model::{
        project_messages, CanonicalMessage, ContentPart, MessageContent, ModelSpec, Origin,
        ProjectedContent, Role, ToolCallContent, ToolDefinition, ToolResultContent,
    },
    provider::{FinishReason, ModelEvent},
};
use prost::Message;
use sha2::{Digest, Sha256};

#[test]
fn projecting_an_append_only_context_preserves_the_complete_prefix() {
    let first = vec![fixtures::user("u1", "one")];
    let mut second = first.clone();
    second.push(fixtures::user("u2", "two"));
    let projected_first = project_messages(&first).unwrap();
    let projected_second = project_messages(&second).unwrap();
    assert_eq!(projected_first, projected_second[..projected_first.len()]);
}

#[test]
fn every_tool_result_is_projected_as_string_content() {
    let object = serde_json::json!({"merge": false, "todos": []});
    let messages = vec![
        tool_result("object", object.clone()),
        tool_result("string", serde_json::Value::String("plain text".into())),
    ];
    let projected = project_messages(&messages).unwrap();

    let ProjectedContent::ToolResult(object_result) = &projected[0].content else {
        panic!("expected tool result")
    };
    let object_text = &object_result.content;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(object_text).unwrap(),
        object
    );
    let ProjectedContent::ToolResult(string_result) = &projected[1].content else {
        panic!("expected tool result")
    };
    assert_eq!(string_result.content, "plain text");
}

#[test]
fn projected_tool_result_prefixes_remain_stable() {
    let first = vec![named_tool_result("Grep", &"x".repeat(64 * 1024))];
    let mut second = first.clone();
    second.push(fixtures::user("u2", "continue"));

    let projected_first = project_messages(&first).unwrap();
    let projected_second = project_messages(&second).unwrap();

    assert_eq!(projected_first, projected_second[..projected_first.len()]);
}

#[test]
fn unbounded_tool_results_are_not_rewritten() {
    let original = "x".repeat(64 * 1024);
    let projected = project_messages(&[named_tool_result("Delete", &original)]).unwrap();
    let ProjectedContent::ToolResult(result) = &projected[0].content else {
        panic!("expected tool result")
    };
    assert_eq!(result.content, original);
}

#[test]
fn assistant_text_and_thinking_remain_separate_during_projection() {
    let messages = vec![CanonicalMessage {
        message_id: "assistant".into(),
        role: Role::Assistant,
        origin: Origin::Assistant,
        content: MessageContent::Assistant {
            text: "visible answer".into(),
            thinking: "private reasoning".into(),
            tool_round_id: Some("round".into()),
            replay_state: None,
            tool_calls: Vec::new(),
        },
        runtime_event_id: None,
    }];

    let projected = project_messages(&messages).unwrap();
    let ProjectedContent::Assistant { text, thinking, .. } = &projected[0].content else {
        panic!("expected assistant")
    };
    assert_eq!(text, "visible answer");
    assert_eq!(thinking, "private reasoning");
}

#[test]
fn split_tool_pairs_reconstruct_the_original_provider_assistant_message() {
    let messages = vec![
        assistant_tool_pair(
            "assistant-second",
            "model-call",
            1,
            "call-second",
            "visible answer",
            "complete reasoning",
        ),
        tool_result_with_call("result-second", "call-second", "second"),
        assistant_tool_pair("assistant-first", "model-call", 0, "call-first", "", ""),
        tool_result_with_call("result-first", "call-first", "first"),
    ];

    let projected = project_messages(&messages).unwrap();

    assert_eq!(projected.len(), 3);
    assert_eq!(projected[0].role, Role::Assistant);
    let ProjectedContent::Assistant {
        thinking, calls, ..
    } = &projected[0].content
    else {
        panic!("expected assistant")
    };
    assert_eq!(thinking, "complete reasoning");
    assert_eq!(calls[0].call_id, "call-first");
    assert_eq!(calls[1].call_id, "call-second");
    let ProjectedContent::ToolResult(second) = &projected[1].content else {
        panic!("expected tool result")
    };
    let ProjectedContent::ToolResult(first) = &projected[2].content else {
        panic!("expected tool result")
    };
    assert_eq!(second.call_id, "call-second");
    assert_eq!(first.call_id, "call-first");
}

#[test]
fn every_prompt_mode_loads_the_captured_tool_set() {
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    assert_eq!(assets.mode(Mode::Agent).tools.len(), 21);
    assert_eq!(
        assets
            .mode(Mode::Agent)
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        vec![
            "Shell",
            "Grep",
            "Delete",
            "WebSearch",
            "WebFetch",
            "GenerateImage",
            "EditNotebook",
            "TodoWrite",
            "StrReplace",
            "Write",
            "Read",
            "ReadLints",
            "Glob",
            "AskQuestion",
            "Task",
            "GetMcpTools",
            "FetchMcpResource",
            "SwitchMode",
            "CallMcpTool",
            "SembleSearch",
            "SembleFindRelated",
        ]
    );
    assert_mode(
        &assets,
        Mode::Ask,
        &[
            "AskQuestion",
            "CallMcpTool",
            "Delete",
            "FetchMcpResource",
            "Glob",
            "Grep",
            "Read",
            "ReadLints",
            "Shell",
            "StrReplace",
            "Task",
            "TodoWrite",
            "WebFetch",
            "WebSearch",
            "Write",
            "SembleSearch",
            "SembleFindRelated",
        ],
        "c32f928c75541e9299db6a4139b24a68264035ce33590fbddc3f775423313310",
    );
    assert_mode(
        &assets,
        Mode::Plan,
        &[
            "Shell",
            "Glob",
            "Grep",
            "Read",
            "TodoWrite",
            "ReadLints",
            "WebSearch",
            "WebFetch",
            "AskQuestion",
            "CreatePlan",
            "Task",
            "FetchMcpResource",
            "CallMcpTool",
            "SembleSearch",
            "SembleFindRelated",
        ],
        "647577349477d76feffe87317814288aba5257d8045a808f7cf0c5b9d0da5377",
    );
    assert_mode(
        &assets,
        Mode::Debug,
        &[
            "AskQuestion",
            "CallMcpTool",
            "Delete",
            "FetchMcpResource",
            "Glob",
            "Grep",
            "Read",
            "ReadLints",
            "Shell",
            "StrReplace",
            "Task",
            "TodoWrite",
            "WebFetch",
            "WebSearch",
            "Write",
            "SembleSearch",
            "SembleFindRelated",
        ],
        "c32f928c75541e9299db6a4139b24a68264035ce33590fbddc3f775423313310",
    );
    assert_mode(
        &assets,
        Mode::Multitask,
        &[
            "AskQuestion",
            "CallMcpTool",
            "Delete",
            "FetchMcpResource",
            "Glob",
            "Grep",
            "Read",
            "ReadLints",
            "Shell",
            "StrReplace",
            "SwitchMode",
            "Task",
            "TodoWrite",
            "WebFetch",
            "WebSearch",
            "Write",
            "GenerateImage",
            "SembleSearch",
            "SembleFindRelated",
        ],
        "b8f3305c584ed1a34d961bcbf19d4315a48607d81be56012f4b7a6d926de5b5b",
    );
    assert_mode(
        &assets,
        Mode::Subagent,
        &[
            "Shell",
            "Grep",
            "Delete",
            "WebSearch",
            "WebFetch",
            "GenerateImage",
            "ReadLints",
            "EditNotebook",
            "TodoWrite",
            "StrReplace",
            "Write",
            "Read",
            "Glob",
            "GetMcpTools",
            "FetchMcpResource",
            "SwitchMode",
            "UpdateCurrentStep",
            "CallMcpTool",
            "SembleSearch",
            "SembleFindRelated",
        ],
        "6de1ee86a131ca093c7143f54fffcba2fc14b32ff45fd6f5e0df1347058ad744",
    );
    assert_mode(
        &assets,
        Mode::Compaction,
        &[],
        "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945",
    );
    assert_eq!(
        schema_digest(&assets.mode(Mode::Agent).tools),
        "2a4dc182c4b977d72c5b19efa8cd743ea397259096b343da6932c531fc25a746"
    );
    let task = assets
        .mode(Mode::Agent)
        .tools
        .iter()
        .find(|tool| tool.name == "Task")
        .unwrap();
    assert!(task.description.contains(
        "When the user does not specify a number, launch at most three subagents in a single response. If the user explicitly requests more, you may launch the requested number."
    ));
    assert!(task.description.contains(
        "If the user explicitly requests parallel subagents, follow the number requested by the user."
    ));
    assert!(!task
        .description
        .chars()
        .any(|character| ('\u{4e00}'..='\u{9fff}').contains(&character)));
    let shell = assets
        .mode(Mode::Agent)
        .tools
        .iter()
        .find(|tool| tool.name == "Shell")
        .unwrap();
    assert!(
        shell.parameters["properties"]["block_until_ms"]["description"]
            .as_str()
            .unwrap()
            .contains("do not combine it with `nohup`, `&`, `disown`")
    );
    for mode in [
        Mode::Agent,
        Mode::Ask,
        Mode::Debug,
        Mode::Multitask,
        Mode::Subagent,
        Mode::Compaction,
    ] {
        assert!(!assets
            .mode(mode)
            .tools
            .iter()
            .any(|tool| tool.name == "CreatePlan" || tool.name == "PatchEdit"));
    }
}

#[test]
fn every_captured_mode_owns_and_renders_its_runtime_template() {
    let compiler = PromptCompiler::new(
        PromptAssets::load(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("prompt/cursor")
                .as_path(),
        )
        .unwrap(),
    );
    let values = BTreeMap::from([
        ("OPEN_FILES", String::new()),
        ("SELECTED_CONTEXT", String::new()),
        ("ACTION_CONTEXT", String::new()),
        ("TIMESTAMP", "Sunday, Aug 16, 2026, 11:31 PM (UTC+8)".into()),
        ("USER_QUERY", "question".into()),
        ("DEBUG_SERVER_ENDPOINT", "http://debug".into()),
        ("DEBUG_LOG_PATH", "/tmp/debug.log".into()),
        ("DEBUG_SESSION_ID", "session".into()),
    ]);
    for (mode, marker) in [
        (Mode::Agent, "You are still in **Agent Mode**"),
        (Mode::Ask, "Ask mode is active."),
        (Mode::Plan, "Plan mode is active."),
        (Mode::Debug, "You are now in **DEBUG MODE**"),
        (Mode::Multitask, "The user has engaged **Multitask Mode**"),
    ] {
        let rendered = compiler
            .runtime_message(mode, &values)
            .unwrap()
            .replace("\r\n", "\n");
        assert!(rendered.contains(marker), "missing {mode:?} marker");
        assert!(rendered.contains("<user_query>\nquestion\n</user_query>"));
        assert_eq!(rendered.matches("<user_query>").count(), 1);
    }
}

fn assert_mode(assets: &PromptAssets, mode: Mode, expected: &[&str], digest: &str) {
    assert_eq!(
        assets
            .mode(mode)
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(schema_digest(&assets.mode(mode).tools), digest);
}

fn schema_digest(tools: &[ToolDefinition]) -> String {
    hex::encode(Sha256::digest(serde_json::to_vec(tools).unwrap()))
}

#[test]
fn dynamic_mcp_tools_are_appended_after_the_stable_mode_tool_prefix() {
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let compiler = PromptCompiler::new(assets);
    let base = compiler
        .prompt_spec(Mode::Agent, &ModelSpec::new("model"), &[], false)
        .unwrap();
    let dynamic = compiler
        .prompt_spec(
            Mode::Agent,
            &ModelSpec::new("model"),
            &[ToolDefinition {
                name: "mcp_repo_lookup".into(),
                description: "lookup".into(),
                parameters: serde_json::json!({"type": "object"}),
                metadata: Default::default(),
            }],
            false,
        )
        .unwrap();
    assert_eq!(base.tools, dynamic.tools[..base.tools.len()]);
    assert_eq!(dynamic.tools.last().unwrap().name, "mcp_repo_lookup");
}

#[test]
fn dynamic_mcp_tool_cannot_replace_a_mode_tool() {
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let compiler = PromptCompiler::new(assets);
    let error = compiler
        .prompt_spec(
            Mode::Agent,
            &ModelSpec::new("model"),
            &[ToolDefinition {
                name: "Read".into(),
                description: "replacement".into(),
                parameters: serde_json::json!({"type": "object"}),
                metadata: Default::default(),
            }],
            false,
        )
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("dynamic MCP tool conflicts with a mode tool: Read"));
}

#[test]
fn image_generation_capability_controls_only_the_generate_image_definition() {
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let compiler = PromptCompiler::new(assets);
    let without = compiler
        .prompt_spec(Mode::Agent, &ModelSpec::new("model"), &[], false)
        .unwrap();
    let mut model = ModelSpec::new("model");
    model.supports_image_generation = true;
    let with = compiler
        .prompt_spec(Mode::Agent, &model, &[], false)
        .unwrap();

    assert!(!without
        .tools
        .iter()
        .any(|tool| tool.name == "GenerateImage"));
    assert!(with.tools.iter().any(|tool| tool.name == "GenerateImage"));
    assert_eq!(with.tools.len(), without.tools.len() + 1);
}

#[test]
fn agent_system_prompt_is_static_and_substitutes_the_model_name() {
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let compiler = PromptCompiler::new(assets);
    let mut model = ModelSpec::new("test-model-hash");
    model.display_name = Some("Test Model".into());
    let request = compiler
        .prompt_spec(Mode::Agent, &model, &[], false)
        .unwrap();
    let prompt = &request.instructions;
    assert!(prompt.contains("powered by Test Model"));
    assert!(!prompt.contains("test-model-hash"));
    assert!(!prompt.contains("{{FAKE_MODEL_NAME}}"));
    assert!(!prompt.contains("<user_info>"));
}

#[test]
fn subagent_uses_the_agent_prompt_and_only_the_captured_tool_delta() {
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let compiler = PromptCompiler::new(assets);
    let agent_prompt = compiler
        .prompt_spec(Mode::Agent, &ModelSpec::new("model"), &[], false)
        .unwrap();
    let subagent_prompt = compiler
        .prompt_spec(Mode::Subagent, &ModelSpec::new("model"), &[], false)
        .unwrap();
    assert!(agent_prompt
        .instructions
        .contains("Batch independent read-only tool calls and independent `Task` delegations"));
    assert!(!subagent_prompt.instructions.contains("`Task`"));
    assert_eq!(
        agent_prompt
            .instructions
            .replace(
                "Batch independent read-only tool calls and independent `Task` delegations",
                "Batch independent read-only tool calls"
            )
            .replace(
                "While background commands or subagents run",
                "While background commands run"
            ),
        subagent_prompt.instructions
    );

    let request = compiler
        .prompt_spec(Mode::Subagent, &ModelSpec::new("model"), &[], false)
        .unwrap();
    assert_eq!(
        request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        vec![
            "Shell",
            "Grep",
            "Delete",
            "WebSearch",
            "WebFetch",
            "ReadLints",
            "EditNotebook",
            "TodoWrite",
            "StrReplace",
            "Write",
            "Read",
            "Glob",
            "GetMcpTools",
            "FetchMcpResource",
            "SwitchMode",
            "UpdateCurrentStep",
            "CallMcpTool",
            "SembleSearch",
            "SembleFindRelated",
        ]
    );
    assert!(!request.tools.iter().any(|tool| tool.name == "Task"));

    let suppressed = compiler
        .prompt_spec(Mode::Subagent, &ModelSpec::new("model"), &[], true)
        .unwrap();
    assert!(!suppressed
        .tools
        .iter()
        .any(|tool| tool.name == "UpdateCurrentStep"));
}

fn tool_result(id: &str, output: serde_json::Value) -> CanonicalMessage {
    tool_result_with_call(id, &format!("call-{id}"), output)
}

fn tool_result_with_call(
    id: &str,
    call_id: &str,
    output: impl Into<serde_json::Value>,
) -> CanonicalMessage {
    let output = output.into();
    CanonicalMessage {
        message_id: id.into(),
        role: Role::Tool,
        origin: Origin::Tool,
        content: MessageContent::ToolResult(ToolResultContent {
            call_id: call_id.into(),
            name: "Tool".into(),
            content: output
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| output.to_string()),
            is_error: false,
            image: None,
            provider_parts: Vec::new(),
        }),
        runtime_event_id: None,
    }
}

fn named_tool_result(name: &str, output: &str) -> CanonicalMessage {
    CanonicalMessage {
        message_id: format!("result-{name}"),
        role: Role::Tool,
        origin: Origin::Tool,
        content: MessageContent::ToolResult(ToolResultContent {
            call_id: format!("call-{name}"),
            name: name.into(),
            content: output.into(),
            is_error: false,
            image: None,
            provider_parts: Vec::new(),
        }),
        runtime_event_id: None,
    }
}

fn assistant_tool_pair(
    id: &str,
    tool_round_id: &str,
    index: usize,
    call_id: &str,
    text: &str,
    thinking: &str,
) -> CanonicalMessage {
    CanonicalMessage {
        message_id: id.into(),
        role: Role::Assistant,
        origin: Origin::Assistant,
        content: MessageContent::Assistant {
            text: text.into(),
            thinking: thinking.into(),
            tool_round_id: Some(tool_round_id.into()),
            replay_state: None,
            tool_calls: vec![ToolCallContent {
                index,
                call_id: call_id.into(),
                name: "Tool".into(),
                arguments: serde_json::json!({}),
            }],
        },
        runtime_event_id: None,
    }
}

#[test]
fn local_cursor_prompts_have_tool_discipline_without_cloud_dead_instructions() {
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let compiler = PromptCompiler::new(assets);
    let model = ModelSpec::new("test-model");
    for mode in [
        Mode::Agent,
        Mode::Ask,
        Mode::Debug,
        Mode::Plan,
        Mode::Multitask,
        Mode::Subagent,
    ] {
        let prompt = compiler.prompt_spec(mode, &model, &[], false).unwrap();
        assert!(
            prompt.instructions.starts_with(
                "You are an AI coding assistant, powered by test-model. You operate in Cursor."
            ),
            "{mode:?} prompt header drifted"
        );
        assert!(
            prompt.instructions.contains("<tool_discipline>"),
            "{mode:?} missing <tool_discipline>"
        );
        for removed in ["<terminal_files_information>", "bc-id#changes", "Try Live"] {
            assert!(
                !prompt.instructions.contains(removed),
                "{mode:?} still contains dead instruction: {removed}"
            );
        }
    }
    // 工具定义与 instructions 一样会随每个请求下发；只查 instructions 会漏掉
    // Task 描述里残留的云端指令。
    let tools_text = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("prompt/cursor/tools.json"),
    )
    .unwrap();
    for removed in ["bc-id#changes", "Try Live"] {
        assert!(
            !tools_text.contains(removed),
            "tool definitions still contain dead instruction: {removed}"
        );
    }

    let ask_prompt = compiler.prompt_spec(Mode::Ask, &model, &[], false).unwrap();
    for disallowed in ["`Write`", "`StrReplace`", "`Task`"] {
        assert!(
            !ask_prompt.instructions.contains(disallowed),
            "Ask mode prompt must omit disallowed tool {disallowed}"
        );
    }
    let subagent_prompt = compiler
        .prompt_spec(Mode::Subagent, &model, &[], false)
        .unwrap();
    assert!(
        !subagent_prompt.instructions.contains("`Task`"),
        "Subagent mode prompt must omit unavailable Task tool"
    );
}

#[test]
fn runtime_templates_omit_contradictory_mode_exit_reminders() {
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let compiler = PromptCompiler::new(assets);
    let values = BTreeMap::from([
        ("OPEN_FILES", String::new()),
        ("SELECTED_CONTEXT", String::new()),
        ("ACTION_CONTEXT", String::new()),
        ("TIMESTAMP", "Sunday, Aug 16, 2026, 11:31 PM (UTC+8)".into()),
        ("USER_QUERY", "question".into()),
        ("DEBUG_SERVER_ENDPOINT", "http://debug".into()),
        ("DEBUG_LOG_PATH", "/tmp/debug.log".into()),
        ("DEBUG_SESSION_ID", "session".into()),
    ]);
    for mode in [
        Mode::Agent,
        Mode::Ask,
        Mode::Debug,
        Mode::Plan,
        Mode::Multitask,
    ] {
        let rendered = compiler.runtime_message(mode, &values).unwrap();
        assert!(
            !rendered.contains("You have EXITED your previous mode"),
            "{mode:?} still contains contradictory exit reminder"
        );
        assert!(
            !rendered.contains("exited Multitask Mode"),
            "{mode:?} still contains stale exited Multitask Mode block"
        );
    }
    let debug_runtime = compiler.runtime_message(Mode::Debug, &values).unwrap();
    assert!(
        !debug_runtime.contains("delete_file"),
        "Debug runtime still contains legacy delete_file reference"
    );
    assert!(
        debug_runtime.contains("`Delete`"),
        "Debug runtime should reference Delete tool"
    );
}

#[tokio::test]
async fn legacy_mode_pulls_client_context_on_first_turn_and_keeps_prefix_stable() {
    let (_store_dir, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    for call_id in ["call-1", "call-2"] {
        provider.push(vec![
            ModelEvent::Start {
                model_call_id: call_id.into(),
            },
            ModelEvent::TextStart,
            ModelEvent::TextDelta("ok".into()),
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

    let client_context = pb::RequestContext {
        env: Some(pb::RequestContextEnv {
            os_version: "Windows 10".into(),
            workspace_paths: vec![r"C:\workspace\demo".into()],
            shell: "powershell".into(),
            terminals_folder: r"C:\terminals".into(),
            time_zone: "Asia/Shanghai".into(),
            ..Default::default()
        }),
        git_repos: vec![pb::GitRepoInfo {
            path: r"C:\workspace\demo".into(),
            status: "M src/main.rs".into(),
            ..Default::default()
        }],
        rules: vec![pb::CursorRule {
            full_path: r"C:\workspace\demo\AGENTS.md".into(),
            content: "Follow repository AGENTS rules.".into(),
            ..Default::default()
        }],
        agent_skills: vec![pb::AgentSkill {
            full_path: r"C:\workspace\demo\.cursor\skills\demo\SKILL.md".into(),
            description: "Demo skill description".into(),
            content: "Demo skill body".into(),
            ..Default::default()
        }],
        tools: vec![pb::McpToolDefinition {
            name: "demo-search".into(),
            provider_identifier: "demo".into(),
            tool_name: "search".into(),
            description: "Search demo docs".into(),
            input_schema_json: Some(
                r#"{"type":"object","properties":{"q":{"type":"string"}}}"#.into(),
            ),
            ..Default::default()
        }],
        ..Default::default()
    };

    let run_turn = |message_id: &str, text: &str, run_id: &str| pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                conversation_id: Some("legacy-conv".into()),
                run_id: Some(run_id.into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    ..Default::default()
                }),
                action: Some(pb::ConversationAction {
                    action: Some(pb::conversation_action::Action::UserMessageAction(
                        pb::UserMessageAction {
                            user_message: Some(pb::UserMessage {
                                text: text.into(),
                                message_id: message_id.into(),
                                mode: pb::AgentMode::Agent as i32,
                                ..Default::default()
                            }),
                            request_context: None,
                            ..Default::default()
                        },
                    )),
                    request_context_parts: None,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
    };

    let mut context_requests = Vec::new();
    for (message_id, text, run_id) in [
        ("u1", "列出你能用的 skill 和上下文", "run-1"),
        ("u2", "继续", "run-2"),
    ] {
        let handle = registry.get_or_create(run_id).await.unwrap();
        let mut output = handle.subscribe();
        let mut append_seqno = 0;
        handle
            .command(TransportCommand::Append {
                seqno: append_seqno,
                message: Box::new(run_turn(message_id, text, run_id)),
            })
            .await
            .unwrap();
        append_seqno += 1;

        loop {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(5), output.recv())
                .await
                .expect("run finishes within timeout")
                .expect("output channel stays open");
            let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
            if flags & connect::END_STREAM_FLAG != 0 {
                break;
            }
            match pb::AgentServerMessage::decode(payload).unwrap().message {
                Some(pb::agent_server_message::Message::ExecServerMessage(exec)) => {
                    assert_eq!(exec.id, 0);
                    let Some(pb::exec_server_message::Message::RequestContextArgs(args)) =
                        exec.message
                    else {
                        panic!("expected RequestContextArgs");
                    };
                    context_requests.push(args.notes_session_id.clone());
                    handle
                        .command(TransportCommand::Append {
                            seqno: append_seqno,
                            message: Box::new(pb::AgentClientMessage {
                                message: Some(pb::agent_client_message::Message::ExecClientMessage(
                                    pb::ExecClientMessage {
                                        id: 0,
                                        exec_id: exec.exec_id,
                                        message: Some(
                                            pb::exec_client_message::Message::RequestContextResult(
                                                pb::RequestContextResult {
                                                    result: Some(
                                                        pb::request_context_result::Result::Success(
                                                            pb::RequestContextSuccess {
                                                                request_context: Some(
                                                                    client_context.clone(),
                                                                ),
                                                                ..Default::default()
                                                            },
                                                        ),
                                                    ),
                                                },
                                            ),
                                        ),
                                        ..Default::default()
                                    },
                                )),
                            }),
                        })
                        .await
                        .unwrap();
                    append_seqno += 1;
                }
                Some(pb::agent_server_message::Message::KvServerMessage(kv)) => {
                    handle
                        .command(TransportCommand::Append {
                            seqno: append_seqno,
                            message: Box::new(pb::AgentClientMessage {
                                message: Some(pb::agent_client_message::Message::KvClientMessage(
                                    pb::KvClientMessage {
                                        id: kv.id,
                                        message: Some(
                                            pb::kv_client_message::Message::SetBlobResult(
                                                pb::SetBlobResult { error: None },
                                            ),
                                        ),
                                    },
                                )),
                            }),
                        })
                        .await
                        .unwrap();
                    append_seqno += 1;
                }
                _ => {}
            }
        }
    }

    assert_eq!(
        context_requests,
        vec![Some("legacy-conv".into()), Some("legacy-conv".into())]
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);

    let first_text = |req: &cursor_server::model::ModelRequest| {
        req.history
            .iter()
            .filter_map(|msg| match &msg.content {
                ProjectedContent::Parts(parts) => Some(
                    parts
                        .iter()
                        .filter_map(|part| match part {
                            ContentPart::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let turn1_all = first_text(&requests[0]);
    for expected in [
        "<user_info>",
        "Windows 10",
        r"C:\workspace\demo",
        "<git_status>",
        "M src/main.rs",
        "<rules>",
        "Follow repository AGENTS rules.",
        "<agent_skills>",
        "Demo skill description",
        "(UTC+8)",
    ] {
        assert!(
            turn1_all.contains(expected),
            "first turn missing {expected}: {turn1_all}"
        );
    }
    assert!(
        requests[0]
            .prompt
            .tools
            .iter()
            .any(|tool| tool.name == "demo-search"),
        "dynamic MCP tool must be included on first turn"
    );

    // 前缀稳定性：第 1 轮完整 history 是第 2 轮的精确前缀，且只有 1 条 request-context 消息。
    assert_eq!(
        requests[0].history,
        requests[1].history[..requests[0].history.len()]
    );
    assert_eq!(
        requests[1]
            .history
            .iter()
            .filter(|msg| msg.message_id.starts_with("request-context:"))
            .count(),
        1
    );

    registry.shutdown().await;
}
