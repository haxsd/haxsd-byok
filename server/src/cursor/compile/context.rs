//! Compiles rules, skills, MCP metadata, and environment context.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
};

use prost::Message;
use serde_json::Value;

use crate::{
    cursor::{
        protocol::proto::agent::v1 as pb, services::context_sync::RequestContextSynchronizer,
        tools::runtime::McpRoute,
    },
    model::{normalize_tool_name, ToolDefinition},
    store::BlobId,
    Error, Result,
};

pub async fn hydrate(
    request: &pb::AgentRunRequest,
    context_sync: &RequestContextSynchronizer,
) -> Result<pb::RequestContext> {
    let conversation_id = request.conversation_id.as_deref().unwrap_or_default();
    let inline_context = request_context(request).cloned();
    let Some(parts) = request
        .action
        .as_ref()
        .and_then(|action| action.request_context_parts.as_ref())
    else {
        if let Some(context) = inline_context {
            return Ok(context);
        }
        if needs_client_context_pull(request) {
            return context_sync.load_and_cache(conversation_id).await;
        }
        return Ok(pb::RequestContext::default());
    };

    if let Some(current) = context_sync
        .refresh_if_missing(parts, conversation_id)
        .await?
    {
        let Some(mut context) = inline_context else {
            return Ok(current);
        };
        context.rules = current.rules;
        context.non_file_rules = current.non_file_rules;
        context.cloud_rule = current.cloud_rule;
        context.agent_skills = current.agent_skills;
        context.skill_options = current.skill_options;
        context.custom_subagents = current.custom_subagents;
        context.tools = current.tools;
        context.mcp_instructions = current.mcp_instructions;
        context.mcp_file_system_options = current.mcp_file_system_options;
        context.mcp_meta_tool_options = current.mcp_meta_tool_options;
        if context.env.is_none() {
            context.env = current.env;
        }
        if context.git_repos.is_empty() {
            context.git_repos = current.git_repos;
        }
        if context.debug_mode_config.is_none() {
            context.debug_mode_config = current.debug_mode_config;
        }
        return Ok(context);
    }

    if inline_context.is_none() && needs_client_context_pull(request) {
        return context_sync.load_and_cache(conversation_id).await;
    }
    let mut context = inline_context.unwrap_or_default();

    if let Some(part) = decode_part::<pb::RequestContextRulesPart>(
        "rules",
        &parts.rules_blob_id,
        parts.rules_byte_length,
        context_sync,
    )
    .await?
    {
        context.rules = part.rules;
        context.non_file_rules = part.non_file_rules;
        context.cloud_rule = part.cloud_rule;
    }
    if let Some(part) = decode_part::<pb::RequestContextSkillsPart>(
        "skills",
        &parts.skills_blob_id,
        parts.skills_byte_length,
        context_sync,
    )
    .await?
    {
        context.agent_skills = part.agent_skills;
        context.skill_options = part.skill_options;
    }
    if let Some(part) = decode_part::<pb::RequestContextSubagentsPart>(
        "subagents",
        &parts.subagents_blob_id,
        parts.subagents_byte_length,
        context_sync,
    )
    .await?
    {
        context.custom_subagents = part.custom_subagents;
    }
    if let Some(part) = decode_part::<pb::RequestContextMcpsPart>(
        "MCP",
        &parts.mcps_blob_id,
        parts.mcps_byte_length,
        context_sync,
    )
    .await?
    {
        context.tools = part.tools;
        context.mcp_instructions = part.mcp_instructions;
        context.mcp_file_system_options = part.mcp_file_system_options;
        context.mcp_meta_tool_options = part.mcp_meta_tool_options;
    }
    Ok(context)
}

fn is_summarize_user_message(action: &pb::UserMessageAction) -> bool {
    action
        .user_message
        .as_ref()
        .is_some_and(|user| user.text.trim() == "/summarize")
}

fn needs_client_context_pull(request: &pb::AgentRunRequest) -> bool {
    matches!(
        request
            .action
            .as_ref()
            .and_then(|action| action.action.as_ref()),
        Some(pb::conversation_action::Action::UserMessageAction(action))
            if !is_summarize_user_message(action)
    ) || matches!(
        request
            .action
            .as_ref()
            .and_then(|action| action.action.as_ref()),
        Some(
            pb::conversation_action::Action::ExecutePlanAction(_)
                | pb::conversation_action::Action::ResumeAction(_)
                | pb::conversation_action::Action::BackgroundTaskCompletionAction(_)
        )
    )
}

async fn decode_part<T: Message + Default>(
    name: &str,
    raw_id: &[u8],
    expected_length: u32,
    context_sync: &RequestContextSynchronizer,
) -> Result<Option<T>> {
    if raw_id.is_empty() {
        if expected_length != 0 {
            return Err(Error::Protocol(format!(
                "{name} context has a byte length but no BlobID"
            )));
        }
        return Ok(None);
    }
    let id = BlobId::from_bytes(raw_id)?;
    let data = context_sync.get(&id).await?.ok_or_else(|| {
        Error::Protocol(format!(
            "{name} context Blob is missing: {}",
            id.to_base64()
        ))
    })?;
    if data.len() != expected_length as usize {
        return Err(Error::Protocol(format!(
            "{name} context Blob length mismatch: expected {expected_length}, got {}",
            data.len()
        )));
    }
    T::decode(data.as_slice())
        .map(Some)
        .map_err(|error| Error::Protocol(format!("invalid {name} context Blob: {error}")))
}

/// 把本地 md 规则目录(rules 服务的存储)合并进请求上下文,
/// 使 BYOK 运行在 IDE 未携带这些规则时也能消费它们。
/// 与 IDE 已发规则按内容去重;读取失败只告警,不影响运行。
///
/// 读目录是阻塞 IO（`create_dir_all` + 读 `meta.json` + 全目录遍历 + 每个 md 一次
/// `read_to_string`），而它每轮请求都跑一次、调用点在 `tokio::spawn` 出来的任务里
/// （`conversation/runtime.rs`）——直接跑就会占住 runtime 工作线程，代价随规则数量线性
/// 增长。放到 `spawn_blocking` 里；合并本身是内存操作，仍在调用线程上做。
pub async fn merge_local_rules(context: &mut pb::RequestContext, rules_dir: &Path) {
    let directory = rules_dir.to_path_buf();
    let records = match tokio::task::spawn_blocking(move || {
        crate::cursor::services::knowledge::RuleStore::open(directory.as_path().into())
            .and_then(|store| store.list())
    })
    .await
    {
        Ok(Ok(records)) => records,
        Ok(Err(error)) => {
            tracing::warn!(%error, "cannot read local rules; continuing without them");
            return;
        }
        Err(error) => {
            tracing::warn!(%error, "cannot scan local rules; continuing without them");
            return;
        }
    };
    let existing = context
        .rules
        .iter()
        .chain(context.non_file_rules.iter())
        .map(|rule| rule.content.trim().to_owned())
        .chain(context.cloud_rule.iter().map(|rule| rule.trim().to_owned()))
        .collect::<HashSet<_>>();
    for record in records {
        if record.knowledge.trim().is_empty() || existing.contains(record.knowledge.trim()) {
            continue;
        }
        context.non_file_rules.push(pb::CursorRule {
            content: record.knowledge,
            ..Default::default()
        });
    }
}

pub fn request_context(request: &pb::AgentRunRequest) -> Option<&pb::RequestContext> {
    let action = request.action.as_ref()?;
    action
        .request_context_parts
        .as_ref()
        .and_then(|parts| parts.dynamic_context.as_ref())
        .or_else(|| match action.action.as_ref()? {
            pb::conversation_action::Action::UserMessageAction(action) => {
                action.request_context.as_ref()
            }
            pb::conversation_action::Action::ResumeAction(action) => {
                action.request_context.as_ref()
            }
            pb::conversation_action::Action::ExecutePlanAction(action) => {
                action.request_context.as_ref()
            }
            _ => None,
        })
}

pub fn compile_context(context: &pb::RequestContext, today: &str) -> String {
    let mut sections = Vec::new();
    let mut transcripts = None;
    if let Some(env) = &context.env {
        let workspace = env
            .workspace_paths
            .first()
            .map(String::as_str)
            .unwrap_or("");
        let repo = context.git_repos.iter().find(|repo| repo.path == workspace);
        sections.push(format!(
            "<user_info>\nOS Version: {}\n\nShell: {}\n\nWorkspace Path: {}\n\nIs directory a git repo: {}\n\nTerminals folder: {}\n\nToday's date: {}\n\nNote: Prefer using absolute paths over relative paths as tool call args when possible.\n</user_info>",
            env.os_version,
            env.shell,
            workspace,
            repo.map(|repo| format!("Yes, at {}", repo.path)).unwrap_or_else(|| "No".into()),
            env.terminals_folder,
            today,
        ));
        if !env.agent_transcripts_folder.is_empty() {
            transcripts = Some(format!(
                "<agent_transcripts>\nAgent transcripts (past chats) live in {}. They have names like <uuid>.jsonl, cite parent chat transcripts to the user as [<title for chat <=6 words>\n](<uuid excluding .jsonl>). Don't discuss the folder structure.\n</agent_transcripts>",
                env.agent_transcripts_folder
            ));
        }
    }
    sections.extend(context.git_repos.iter().map(|repo| {
        format!(
            "<git_status>\nThis is the git status at the start of the conversation. Note that this status is a snapshot in time, and will not update during the conversation.\n\n\nGit repo: {}\n\n```\n{}\n```\n</git_status>",
            repo.path, repo.status
        )
    }));
    sections.extend(transcripts);
    let skill_contents = context
        .agent_skills
        .iter()
        .map(|skill| skill.content.as_str())
        .filter(|content| !content.is_empty())
        .collect::<HashSet<_>>();
    let mut rules = context
        .rules
        .iter()
        .chain(context.non_file_rules.iter())
        .filter(|rule| {
            !rule.content.trim().is_empty()
                && !is_skill_rule(rule)
                && !skill_contents.contains(rule.content.as_str())
        })
        .map(|rule| format!("<user_rule>\n{}\n</user_rule>", rule.content))
        .collect::<Vec<_>>();
    rules.extend(
        context
            .cloud_rule
            .iter()
            .map(|rule| format!("<user_rule>\n{rule}\n</user_rule>")),
    );
    if !rules.is_empty() {
        sections.push(format!("<rules>\n{}\n</rules>", rules.join("\n")));
    }
    let mut skills = context
        .agent_skills
        .iter()
        .filter(|skill| !skill.disable_model_invocation)
        .map(|skill| {
            format!(
                "<agent_skill fullPath=\"{}\">{}</agent_skill>",
                xml(&skill.full_path),
                xml(&skill.description),
            )
        })
        .collect::<Vec<_>>();
    // Cursor 目前把技能塞在 `rules`(fullPath 指向 SKILL.md)里,而不是
    // `agent_skills`。它们在上面的规则段被剔除,这里补回技能清单,
    // 否则模型既看不到技能也无法按需读取 SKILL.md。
    let listed = context
        .agent_skills
        .iter()
        .map(|skill| skill.full_path.trim())
        .collect::<HashSet<_>>();
    skills.extend(
        context
            .rules
            .iter()
            .chain(context.non_file_rules.iter())
            .filter(|rule| !listed.contains(rule.full_path.trim()))
            .filter_map(compile_skill_rule),
    );
    if !skills.is_empty() {
        sections.push(format!(
            "<agent_skills>\n<available_skills>\n{}\n</available_skills>\n{}\n</agent_skills>",
            skills.join("\n"),
            SKILL_USAGE
        ));
    }
    let subagents = context
        .custom_subagents
        .iter()
        .map(|agent| {
            format!(
                "<subagent name=\"{}\">{}</subagent>",
                xml(&agent.name),
                agent.description
            )
        })
        .collect::<Vec<_>>();
    if !subagents.is_empty() {
        sections.push(format!(
            "<subagents>\n{}\n</subagents>",
            subagents.join("\n")
        ));
    }
    {
        let mut coverage = McpCatalogCoverage::default();
        let servers = context
            .mcp_meta_tool_options
            .as_ref()
            .into_iter()
            .flat_map(|options| &options.mcp_descriptors)
            .filter_map(|server| compile_mcp_descriptor(server, context, &mut coverage))
            .collect::<Vec<_>>();
        if !servers.is_empty() {
            // Cursor 会把同一批 MCP 同时放进 context.tools 和 mcp_descriptors。
            // tools 已经作为函数定义发给模型时，目录里再写一遍 description/schema
            // 只会把开场上下文抬高一倍。
            let intro = mcp_meta_tools_intro(coverage);
            sections.push(format!(
                "<mcp_meta_tools>\n{intro}\n<mcp_meta_tool_servers>\n{}\n</mcp_meta_tool_servers>\n</mcp_meta_tools>",
                servers.join("\n")
            ));
        }
    }
    sections.join("\n\n")
}

#[derive(Clone, Copy, Debug, Default)]
struct McpCatalogCoverage {
    exposed_as_function: bool,
    unexposed_with_schema: bool,
    unexposed_without_schema: bool,
}

fn mcp_meta_tools_intro(coverage: McpCatalogCoverage) -> &'static str {
    match (
        coverage.exposed_as_function,
        coverage.unexposed_with_schema,
        coverage.unexposed_without_schema,
    ) {
        (true, false, false) => {
            "The following MCP tools are available as callable functions. Prefer the matching function tool. Use CallMcpTool with the server identifier and tool name only when the function tool is unavailable. If a call returns an error, use it to correct the arguments or authentication and retry when appropriate."
        }
        (true, _, _) => {
            "The following MCP tools are available. When a matching function tool is available, prefer calling it directly. Otherwise call the tool with CallMcpTool using the server identifier and tool name (directly when <input_schema> is present, or after calling GetMcpTools when it is omitted). If a call returns an error, use it to correct the arguments or authentication and retry when appropriate."
        }
        (false, true, false) => {
            "The following MCP tools are available. Call a listed tool directly with CallMcpTool without calling GetMcpTools first. If a call returns an error, use it to correct the arguments or authentication and retry when appropriate."
        }
        (false, true, true) | (false, false, true) => {
            "The following MCP tools are available. Call a listed tool with CallMcpTool; if its entry includes <input_schema>, call it directly without calling GetMcpTools first, otherwise call GetMcpTools first to inspect its schema. If a call returns an error, use it to correct the arguments or authentication and retry when appropriate."
        }
        (false, false, false) => {
            "The following MCP tools are available. Call a listed tool directly with CallMcpTool without calling GetMcpTools first. If a call returns an error, use it to correct the arguments or authentication and retry when appropriate."
        }
    }
}

fn compile_mcp_descriptor(
    server: &pb::McpDescriptor,
    context: &pb::RequestContext,
    coverage: &mut McpCatalogCoverage,
) -> Option<String> {
    if server.server_identifier.trim().is_empty() {
        return None;
    }
    let tools = server
        .tools
        .iter()
        .filter(|tool| !tool.tool_name.trim().is_empty())
        .map(|tool| {
            let mut lines = vec![format!("<mcp_tool name=\"{}\">", xml(&tool.tool_name))];
            if let Some(path) = tool
                .definition_path
                .as_deref()
                .filter(|value| !value.trim().is_empty())
            {
                lines.push(format!("<definition_path>{}</definition_path>", xml(path)));
            }
            let exposed = find_exposed_mcp_function(context, server, &tool.tool_name);
            let keep_description = match exposed {
                Some(function) => function.description.trim().is_empty(),
                None => true,
            };
            if keep_description {
                if let Some(description) = tool
                    .description
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                {
                    lines.push(format!("<description>{}</description>", xml(description)));
                }
            }
            if exposed.is_some() {
                coverage.exposed_as_function = true;
            } else if let Some(schema) = mcp_input_schema(tool) {
                coverage.unexposed_with_schema = true;
                lines.push(format!("<input_schema>{}</input_schema>", xml(&schema)));
            } else {
                coverage.unexposed_without_schema = true;
            }
            lines.push("</mcp_tool>".into());
            lines.join("\n")
        })
        .collect::<Vec<_>>();
    if tools.is_empty() {
        return None;
    }
    Some(format!(
        "<mcp_meta_tool_server name=\"{}\" identifier=\"{}\">\n<tools>\n{}\n</tools>\n</mcp_meta_tool_server>",
        xml(if server.server_name.trim().is_empty() {
            &server.server_identifier
        } else {
            &server.server_name
        }),
        xml(&server.server_identifier),
        tools.join("\n"),
    ))
}

fn has_mcp_input_schema(tool: &pb::McpToolDefinition) -> bool {
    tool.input_schema_json
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
        || tool.input_schema.is_some()
}

fn find_exposed_mcp_function<'a>(
    context: &'a pb::RequestContext,
    server: &pb::McpDescriptor,
    tool_name: &str,
) -> Option<&'a pb::McpToolDefinition> {
    let tool_name = tool_name.trim();
    let server_id = server.server_identifier.trim();
    let server_name = server.server_name.trim();
    if tool_name.is_empty() || server_id.is_empty() {
        return None;
    }
    let expected_id = normalize_tool_name(&format!("{server_id}-{tool_name}"));
    let expected_name = (!server_name.is_empty() && server_name != server_id)
        .then(|| normalize_tool_name(&format!("{server_name}-{tool_name}")));
    context.tools.iter().find(|tool| {
        let wire_name = tool.name.trim();
        if wire_name.is_empty() || !has_mcp_input_schema(tool) {
            return false;
        }
        let normalized_name = normalize_tool_name(wire_name);
        if normalized_name == expected_id
            || expected_name
                .as_deref()
                .is_some_and(|expected| normalized_name == expected)
        {
            return true;
        }
        let wire_tool = tool.tool_name.trim();
        if wire_tool.is_empty() || wire_tool != tool_name {
            return false;
        }
        let provider = tool.provider_identifier.trim();
        !provider.is_empty()
            && (provider == server_id || (!server_name.is_empty() && provider == server_name))
    })
}

fn mcp_input_schema(tool: &pb::McpToolDescriptor) -> Option<String> {
    tool.input_schema_json
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(|value| {
            serde_json::from_str::<Value>(value)
                .map(|value| value.to_string())
                .unwrap_or_else(|_| value.to_string())
        })
        .or_else(|| {
            tool.input_schema
                .as_ref()
                .map(prost_value)
                .map(|value| value.to_string())
        })
}

/// `CallMcpTool` 按 `(server, toolName)` 找路由，覆盖客户端送来的三条路径（先到先得）：
/// 1. `context.mcp_meta_tool_options.mcp_descriptors`
/// 2. `context.mcp_file_system_options.mcp_descriptors` 与 `request.mcp_file_system_options.mcp_descriptors`
/// 3. 动态 MCP 定义（`mcp_tools` / `context.tools`，含 `cursor-ide-browser` 等内置服务），
///    按派生的 `server_identifier`（剥去 `-{tool_name}` 后缀）与 `provider_identifier` 双键建路由，
///    避免 `serverName != serverIdentifier` 时按标识符调 `CallMcpTool` 找不到描述符。
///
/// 都没有的仍按工具错误返回，不交给客户端去猜。
pub fn mcp_routes(
    request: &pb::AgentRunRequest,
    context: &pb::RequestContext,
    dynamic: &BTreeMap<String, (pb::McpToolDefinition, ToolDefinition)>,
) -> HashMap<(String, String), McpRoute> {
    let mut routes = HashMap::new();
    if let Some(options) = context.mcp_meta_tool_options.as_ref() {
        insert_descriptor_routes(&mut routes, &options.mcp_descriptors);
    }
    if let Some(options) = context.mcp_file_system_options.as_ref() {
        insert_descriptor_routes(&mut routes, &options.mcp_descriptors);
    }
    if let Some(options) = request.mcp_file_system_options.as_ref() {
        insert_descriptor_routes(&mut routes, &options.mcp_descriptors);
    }
    for (definition, _) in dynamic.values() {
        insert_dynamic_mcp_route(&mut routes, definition);
    }
    routes
}

fn insert_descriptor_routes(
    routes: &mut HashMap<(String, String), McpRoute>,
    descriptors: &[pb::McpDescriptor],
) {
    for server in descriptors {
        if server.server_identifier.trim().is_empty() {
            continue;
        }
        let provider_identifier = if server.server_name.trim().is_empty() {
            server.server_identifier.clone()
        } else {
            server.server_name.clone()
        };
        for tool in &server.tools {
            if tool.tool_name.trim().is_empty() {
                continue;
            }
            let route = McpRoute {
                name: format!("{}-{}", server.server_identifier, tool.tool_name),
                provider_identifier: provider_identifier.clone(),
                tool_name: tool.tool_name.clone(),
                description: tool.description.clone().unwrap_or_default(),
            };
            routes
                .entry((server.server_identifier.clone(), tool.tool_name.clone()))
                .or_insert_with(|| route.clone());
            if !server.server_name.trim().is_empty()
                && server.server_name != server.server_identifier
            {
                routes
                    .entry((server.server_name.clone(), tool.tool_name.clone()))
                    .or_insert(route);
            }
        }
    }
}

fn insert_dynamic_mcp_route(
    routes: &mut HashMap<(String, String), McpRoute>,
    definition: &pb::McpToolDefinition,
) {
    if definition.tool_name.trim().is_empty() {
        return;
    }
    let derived_server = definition
        .name
        .strip_suffix(&format!("-{}", definition.tool_name))
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let provider_raw = definition.provider_identifier.trim();
    let Some(provider_identifier) = (!provider_raw.is_empty())
        .then_some(definition.provider_identifier.as_str())
        .or(derived_server)
    else {
        return;
    };
    let route = McpRoute {
        name: definition.name.clone(),
        provider_identifier: provider_identifier.to_string(),
        tool_name: definition.tool_name.clone(),
        description: definition.description.clone(),
    };
    if let Some(server_identifier) = derived_server {
        routes
            .entry((server_identifier.to_string(), definition.tool_name.clone()))
            .or_insert_with(|| route.clone());
    }
    if !provider_raw.is_empty() {
        routes
            .entry((
                definition.provider_identifier.clone(),
                definition.tool_name.clone(),
            ))
            .or_insert(route);
    }
}

fn is_skill_rule(rule: &pb::CursorRule) -> bool {
    // 技能路径可能来自 Windows 或 POSIX 客户端,按两种分隔符取文件名,
    // 免得同一个请求在不同平台上被判定成规则或技能。
    rule.full_path
        .rsplit(['/', '\\'])
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("SKILL.md"))
}

/// 说明技能清单的用法:清单只给路径和描述,正文由模型按需 Read。
const SKILL_USAGE: &str = "A skill is a folder with a SKILL.md file. The text above is its description. Before starting work that matches a skill, read that skill's SKILL.md with the Read tool and follow it.";

/// 把以 `rules` 形式送来的技能(`fullPath` 指向 SKILL.md)转成技能清单条目。
fn compile_skill_rule(rule: &pb::CursorRule) -> Option<String> {
    let full_path = rule.full_path.trim();
    if full_path.is_empty() || !is_skill_rule(rule) {
        return None;
    }
    if frontmatter_value(&rule.frontmatter, "disable-model-invocation")
        .or_else(|| frontmatter_value(&rule.frontmatter, "disable_model_invocation"))
        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    let description = frontmatter_value(&rule.frontmatter, "description")
        .or_else(|| frontmatter_value(&rule.content, "description"))
        .unwrap_or_default();
    Some(format!(
        "<agent_skill fullPath=\"{}\">{}</agent_skill>",
        xml(full_path),
        xml(&description)
    ))
}

/// 读取 YAML front matter 里的单行或折叠/字面量标量。
fn frontmatter_value(text: &str, key: &str) -> Option<String> {
    let lines = frontmatter_lines(text)?;
    let (index, raw) = lines.iter().enumerate().find_map(|(index, line)| {
        line.strip_prefix(key)
            .and_then(|rest| rest.strip_prefix(':'))
            .map(|rest| (index, rest.trim()))
    })?;
    let inline = raw.trim_matches(['"', '\'']);
    if !inline.is_empty() && !inline.starts_with(['>', '|']) {
        return Some(inline.to_owned());
    }
    let block = lines[index + 1..]
        .iter()
        .take_while(|line| line.trim().is_empty() || line.starts_with([' ', '\t']))
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!block.is_empty()).then_some(block)
}

fn frontmatter_lines(text: &str) -> Option<Vec<&str>> {
    let mut lines = text.lines().skip_while(|line| line.trim().is_empty());
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut block = Vec::new();
    for line in lines {
        let trimmed = line.trim_end();
        if trimmed == "---" || trimmed == "..." {
            return Some(block);
        }
        block.push(trimmed);
    }
    Some(block)
}

pub fn selected_context(user: &pb::UserMessage) -> Option<String> {
    let selected = user.selected_context.as_ref()?;
    let mut sections = selected.extra_context.clone();
    sections.extend(
        selected
            .files
            .iter()
            .map(|file| format!("<file path=\"{}\">\n{}\n</file>", file.path, file.content)),
    );
    sections.extend(
        selected
            .code_selections
            .iter()
            .map(|value| format!("<code path=\"{}\">\n{}\n</code>", value.path, value.content)),
    );
    sections.extend(selected.terminals.iter().map(|value| {
        format!(
            "<terminal title=\"{}\">\n{}\n</terminal>",
            value.title.as_deref().unwrap_or_default(),
            value.content
        )
    }));
    sections.extend(selected.terminal_selections.iter().map(|value| {
        format!(
            "<terminal_selection title=\"{}\">\n{}\n</terminal_selection>",
            value.title.as_deref().unwrap_or_default(),
            value.content
        )
    }));
    sections.extend(selected.cursor_rules.iter().filter_map(|value| {
        value.rule.as_ref().map(|rule| {
            format!(
                "<rule path=\"{}\">\n{}\n</rule>",
                rule.full_path, rule.content
            )
        })
    }));
    sections.extend(selected.cursor_commands.iter().map(|value| {
        format!(
            "<command name=\"{}\">\n{}\n</command>",
            value.name, value.content
        )
    }));
    sections.extend(selected.selected_skills.iter().map(|value| {
        format!(
            "<skill path=\"{}\">\n{}\n{}\n</skill>",
            value.full_path, value.description, value.content
        )
    }));
    sections.extend(selected.external_links.iter().map(|value| {
        format!(
            "External link: {}{}",
            value.url,
            value
                .pdf_content
                .as_deref()
                .map(|content| format!("\n{content}"))
                .unwrap_or_default()
        )
    }));
    Some(sections.join("\n\n"))
}

pub fn dynamic_mcp(
    request: &pb::AgentRunRequest,
    context: &pb::RequestContext,
) -> Result<BTreeMap<String, (pb::McpToolDefinition, ToolDefinition)>> {
    let direct = request
        .mcp_tools
        .iter()
        .flat_map(|tools| tools.mcp_tools.iter());
    let contextual = context.tools.iter();
    let mut output = BTreeMap::new();
    for wire in direct.chain(contextual) {
        if wire.name.is_empty() {
            return Err(Error::Protocol(
                "MCP tool definition is missing name".into(),
            ));
        }
        let parameters = match wire.input_schema_json.as_deref() {
            Some(json) if !json.trim().is_empty() => serde_json::from_str(json)?,
            _ => prost_value(wire.input_schema.as_ref().ok_or_else(|| {
                Error::Protocol(format!("MCP tool {} is missing input schema", wire.name))
            })?),
        };
        let parameters = normalize_mcp_parameters(&wire.name, parameters)?;
        let name = normalize_tool_name(&wire.name);
        let definition = ToolDefinition {
            name: name.clone(),
            description: wire.description.clone(),
            parameters,
            metadata: Default::default(),
        };
        if output
            .insert(name.clone(), (wire.clone(), definition))
            .is_some()
        {
            return Err(Error::Protocol(format!(
                "duplicate MCP tool name after normalization: {name}"
            )));
        }
    }
    Ok(output)
}

fn normalize_mcp_parameters(tool_name: &str, mut parameters: Value) -> Result<Value> {
    let schema = parameters
        .as_object_mut()
        .ok_or_else(|| invalid_mcp_parameters(tool_name))?;
    match schema.get("type") {
        Some(Value::String(schema_type)) if schema_type == "object" => return Ok(parameters),
        Some(_) => return Err(invalid_mcp_parameters(tool_name)),
        None => {}
    }
    let object_only_union = ["allOf", "anyOf", "oneOf"].into_iter().any(|keyword| {
        schema
            .get(keyword)
            .and_then(Value::as_array)
            .is_some_and(|branches| {
                !branches.is_empty()
                    && branches.iter().all(|branch| {
                        branch
                            .as_object()
                            .and_then(|branch| branch.get("type"))
                            .and_then(Value::as_str)
                            == Some("object")
                    })
            })
    });
    if !object_only_union {
        return Err(invalid_mcp_parameters(tool_name));
    }
    // OpenAI-compatible function schemas (and the corresponding schema
    // validators used by other providers) require the root schema to declare
    // an object type. Cursor's app-control MCP sometimes sends an object-only
    // `allOf`/`anyOf`/`oneOf` schema without that root annotation. Preserve the
    // combination while adding the annotation to the model-facing copy.
    schema.insert("type".into(), Value::String("object".into()));
    Ok(parameters)
}

fn invalid_mcp_parameters(tool_name: &str) -> Error {
    Error::Protocol(format!(
        "MCP tool {tool_name} input schema must describe an object"
    ))
}

fn prost_value(value: &prost_types::Value) -> Value {
    use prost_types::value::Kind;
    match value.kind.as_ref() {
        None | Some(Kind::NullValue(_)) => Value::Null,
        Some(Kind::NumberValue(value)) => serde_json::Number::from_f64(*value)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        Some(Kind::StringValue(value)) => Value::String(value.clone()),
        Some(Kind::BoolValue(value)) => Value::Bool(*value),
        Some(Kind::StructValue(value)) => Value::Object(
            value
                .fields
                .iter()
                .map(|(key, value)| (key.clone(), prost_value(value)))
                .collect(),
        ),
        Some(Kind::ListValue(value)) => {
            Value::Array(value.values.iter().map(prost_value).collect())
        }
    }
}

fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(content: &str) -> pb::CursorRule {
        pb::CursorRule {
            content: content.into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn merge_local_rules_appends_and_dedupes_by_content() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("a.md"), "shared rule").unwrap();
        std::fs::write(directory.path().join("b.md"), "local only rule").unwrap();
        std::fs::write(directory.path().join("c.md"), "   \n").unwrap();

        let mut context = pb::RequestContext {
            non_file_rules: vec![rule("  shared rule  ")],
            ..Default::default()
        };
        merge_local_rules(&mut context, directory.path()).await;

        let contents = context
            .non_file_rules
            .iter()
            .map(|rule| rule.content.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            contents,
            ["  shared rule  ", "local only rule"],
            "IDE-sent duplicate is kept once and blank local rules are skipped"
        );
    }

    #[tokio::test]
    async fn merge_local_rules_survives_a_missing_directory() {
        let directory = tempfile::tempdir().unwrap();
        let mut context = pb::RequestContext::default();
        merge_local_rules(&mut context, &directory.path().join("nested/rules")).await;
        assert!(context.non_file_rules.is_empty());
    }

    fn skill_rule(path: &str, frontmatter: &str, content: &str) -> pb::CursorRule {
        pb::CursorRule {
            full_path: path.into(),
            frontmatter: frontmatter.into(),
            content: content.into(),
            ..Default::default()
        }
    }

    fn mcp_descriptor(server: &str, tool: &str, schema: &str) -> pb::McpDescriptor {
        pb::McpDescriptor {
            server_name: server.into(),
            server_identifier: server.into(),
            tools: vec![pb::McpToolDescriptor {
                tool_name: tool.into(),
                description: Some(format!("Describe {tool}")),
                input_schema_json: Some(schema.into()),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn mcp_meta_tools_dedup_covers_exposed_unexposed_mixed_schemaless_and_suffix_boundaries() {
        let schema = r#"{"type":"object","properties":{"q":{"type":"string"}}}"#;
        let wire_tool = |name: &str, description: &str| pb::McpToolDefinition {
            name: name.into(),
            provider_identifier: "demo".into(),
            tool_name: name.strip_prefix("demo-").unwrap_or(name).into(),
            description: description.into(),
            input_schema_json: Some(schema.into()),
            ..Default::default()
        };

        // 1. 全部暴露为函数工具：省略 description 与 input_schema，引导语指向函数工具。
        let all_exposed = pb::RequestContext {
            tools: vec![wire_tool("demo-search", "Search demo docs")],
            mcp_meta_tool_options: Some(pb::McpMetaToolOptions {
                enabled: true,
                mcp_descriptors: vec![mcp_descriptor("demo", "search", schema)],
            }),
            ..Default::default()
        };
        let text = compile_context(&all_exposed, "2026-09-28");
        assert!(
            text.contains("as callable functions. Prefer the matching function tool"),
            "{text}"
        );
        assert!(
            !text.contains("<input_schema>") && !text.contains("Describe search"),
            "{text}"
        );

        // 2. 未暴露且带内联 schema：保持原提示与 schema。
        let none_exposed = pb::RequestContext {
            mcp_meta_tool_options: Some(pb::McpMetaToolOptions {
                enabled: true,
                mcp_descriptors: vec![mcp_descriptor("demo", "search", schema)],
            }),
            ..Default::default()
        };
        let text = compile_context(&none_exposed, "2026-09-28");
        assert!(
            text.contains(
                "Call a listed tool directly with CallMcpTool without calling GetMcpTools first"
            ),
            "{text}"
        );
        assert!(
            text.contains("<input_schema>") && text.contains("Describe search"),
            "{text}"
        );

        // 3. 未暴露且无内联 schema：不得宣称 callable functions，需提示先调 GetMcpTools。
        let mut schemaless = mcp_descriptor("demo", "search", "");
        schemaless.tools[0].input_schema_json = None;
        let text = compile_context(
            &pb::RequestContext {
                mcp_meta_tool_options: Some(pb::McpMetaToolOptions {
                    enabled: true,
                    mcp_descriptors: vec![schemaless],
                }),
                ..Default::default()
            },
            "2026-09-28",
        );
        assert!(text.contains("otherwise call GetMcpTools first"), "{text}");
        assert!(!text.contains("callable functions"), "{text}");

        // 4. 混合暴露：函数工具省略 schema，另一未暴露 server 保留 schema，引导语同时说明两者。
        let mixed = pb::RequestContext {
            tools: vec![wire_tool("demo-search", "")],
            mcp_meta_tool_options: Some(pb::McpMetaToolOptions {
                enabled: true,
                mcp_descriptors: vec![
                    mcp_descriptor("demo", "search", schema),
                    mcp_descriptor("other", "fetch", schema),
                ],
            }),
            ..Default::default()
        };
        let text = compile_context(&mixed, "2026-09-28");
        assert!(
            text.contains("prefer calling it directly") && text.contains("GetMcpTools"),
            "{text}"
        );
        assert_eq!(text.matches("<input_schema>{").count(), 1, "{text}");
        // 函数工具无 description 时保留描述符里的描述：
        assert!(text.contains("Describe search"), "{text}");

        // 5. 后缀碰撞（demo-file-read 不得误删未暴露的 read）与带点号名称对称归一化。
        let collision = pb::RequestContext {
            tools: vec![wire_tool("demo-file-read", "Read file")],
            mcp_meta_tool_options: Some(pb::McpMetaToolOptions {
                enabled: true,
                mcp_descriptors: vec![pb::McpDescriptor {
                    server_name: "demo".into(),
                    server_identifier: "demo".into(),
                    tools: vec![
                        pb::McpToolDescriptor {
                            tool_name: "file-read".into(),
                            description: Some("file".into()),
                            input_schema_json: Some(schema.into()),
                            ..Default::default()
                        },
                        pb::McpToolDescriptor {
                            tool_name: "read".into(),
                            description: Some("short".into()),
                            input_schema_json: Some(schema.into()),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
            }),
            ..Default::default()
        };
        let text = compile_context(&collision, "2026-09-28");
        assert_eq!(
            text.matches("<input_schema>{").count(),
            1,
            "read schema must survive: {text}"
        );
        assert!(
            text.contains("<description>short</description>")
                && !text.contains("<description>file</description>"),
            "{text}"
        );

        let dotted = pb::RequestContext {
            tools: vec![pb::McpToolDefinition {
                name: "demo_srv-read_file".into(),
                provider_identifier: String::new(),
                tool_name: String::new(),
                description: "Read dotted".into(),
                input_schema_json: Some(schema.into()),
                ..Default::default()
            }],
            mcp_meta_tool_options: Some(pb::McpMetaToolOptions {
                enabled: true,
                mcp_descriptors: vec![mcp_descriptor("demo.srv", "read.file", schema)],
            }),
            ..Default::default()
        };
        let text = compile_context(&dotted, "2026-09-28");
        assert!(
            !text.contains("<input_schema>") && !text.contains("Describe read.file"),
            "{text}"
        );
    }

    #[test]
    fn skill_rules_sent_as_rules_are_listed_as_skills() {
        let context = pb::RequestContext {
            rules: vec![skill_rule(
                r"C:\Users\me\.cursor\skills\brainstorming\SKILL.md",
                "---\nname: brainstorming\ndescription: \"Use before any creative work\"\n---",
                "---\nname: brainstorming\ndescription: \"Use before any creative work\"\n---\n\n# Brainstorming\n",
            )],
            ..Default::default()
        };

        let text = compile_context(&context, "2026-09-28");
        assert!(
            text.contains(
                "<agent_skill fullPath=\"C:\\Users\\me\\.cursor\\skills\\brainstorming\\SKILL.md\">Use before any creative work</agent_skill>"
            ),
            "skill rule should be listed as a skill: {text}"
        );
        assert!(
            !text.contains("<user_rule>"),
            "skill content should not be injected as a rule: {text}"
        );
    }

    #[test]
    fn skills_sent_through_agent_skills_are_not_listed_twice() {
        let path = r"C:\Users\me\.cursor\skills\brand\SKILL.md";
        let context = pb::RequestContext {
            agent_skills: vec![pb::AgentSkill {
                full_path: path.into(),
                content: "brand body".into(),
                description: "Brand voice".into(),
                ..Default::default()
            }],
            rules: vec![skill_rule(
                path,
                "---\ndescription: Brand voice\n---",
                "brand body",
            )],
            ..Default::default()
        };

        let text = compile_context(&context, "2026-09-28");
        assert_eq!(text.matches("<agent_skill ").count(), 1, "{text}");
        assert!(
            text.contains(r#"fullPath="C:\Users\me\.cursor\skills\brand\SKILL.md">Brand voice<"#),
            "{text}"
        );
    }

    #[test]
    fn skill_without_frontmatter_is_still_listed_with_its_description_from_content() {
        let rule = skill_rule(
            "/home/me/.cursor/skills/env-doctor/SKILL.md",
            "",
            "---\nname: env-doctor\ndescription: >\n  Diagnose local project\n  environment issues\n---\n\n# Env doctor\n",
        );
        assert_eq!(
            compile_skill_rule(&rule).as_deref(),
            Some(
                "<agent_skill fullPath=\"/home/me/.cursor/skills/env-doctor/SKILL.md\">Diagnose local project environment issues</agent_skill>"
            )
        );
    }

    #[test]
    fn skill_disabled_for_model_invocation_is_skipped() {
        let rule = skill_rule(
            "/home/me/.cursor/skills/hidden/SKILL.md",
            "---\ndescription: Hidden\ndisable-model-invocation: true\n---",
            "hidden",
        );
        assert_eq!(compile_skill_rule(&rule), None);
    }

    #[test]
    fn rule_that_is_not_a_skill_is_kept_as_a_rule() {
        let context = pb::RequestContext {
            rules: vec![pb::CursorRule {
                full_path: "/repo/AGENTS.md".into(),
                content: "project rule".into(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let text = compile_context(&context, "2026-09-28");
        assert!(
            text.contains("<user_rule>\nproject rule\n</user_rule>"),
            "{text}"
        );
        assert!(!text.contains("<agent_skill "), "{text}");
    }

    #[test]
    fn normalize_mcp_parameters_accepts_object_only_all_of_without_root_type() {
        let parameters = serde_json::json!({
            "allOf": [
                {"type": "object", "properties": {"a": {"type": "string"}}},
                {"type": "object", "properties": {"b": {"type": "string"}}}
            ]
        });
        let normalized = normalize_mcp_parameters("demo_all_of", parameters).unwrap();
        assert_eq!(normalized["type"], "object");
        assert!(normalized.get("allOf").is_some());
    }

    struct ContextFixture {
        sync: RequestContextSynchronizer,
        store: crate::store::Store,
        frames: tokio::sync::mpsc::Receiver<bytes::Bytes>,
        _directory: tempfile::TempDir,
    }

    async fn context_fixture() -> ContextFixture {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::store::Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        let (commands, _commands) = tokio::sync::mpsc::channel(4);
        let output = std::sync::Arc::new(crate::cursor::transport::OutputHub::default());
        let trace = crate::cursor::services::observability::CursorTraceService::new(store.clone())
            .recorder("request");
        let handle = crate::cursor::transport::TransportHandle::new(
            "request".into(),
            commands,
            output,
            trace,
        );
        let frames = handle.subscribe();
        let sync = RequestContextSynchronizer::new(handle, store.clone());
        ContextFixture {
            sync,
            store,
            frames,
            _directory: directory,
        }
    }

    fn rich_context() -> pb::RequestContext {
        pb::RequestContext {
            env: Some(pb::RequestContextEnv {
                os_version: "Windows 10".into(),
                workspace_paths: vec![r"C:\repo".into()],
                shell: "powershell".into(),
                terminals_folder: r"C:\terminals".into(),
                time_zone: "Asia/Shanghai".into(),
                ..Default::default()
            }),
            git_repos: vec![pb::GitRepoInfo {
                path: r"C:\repo".into(),
                status: "clean".into(),
                ..Default::default()
            }],
            rules: vec![pb::CursorRule {
                full_path: r"C:\repo\AGENTS.md".into(),
                content: "repo rule".into(),
                ..Default::default()
            }],
            agent_skills: vec![pb::AgentSkill {
                full_path: r"C:\repo\.cursor\skills\demo\SKILL.md".into(),
                description: "Demo skill".into(),
                content: "skill body".into(),
                ..Default::default()
            }],
            tools: vec![pb::McpToolDefinition {
                name: "demo-lookup".into(),
                provider_identifier: "demo".into(),
                tool_name: "lookup".into(),
                description: "Lookup item".into(),
                input_schema_json: Some(r#"{"type":"object","properties":{}}"#.into()),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn run_request(
        action: pb::conversation_action::Action,
        parts: Option<pb::RequestContextPartReferences>,
    ) -> pb::AgentRunRequest {
        pb::AgentRunRequest {
            conversation_id: Some("conv-1".into()),
            action: Some(pb::ConversationAction {
                action: Some(action),
                request_context_parts: parts,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    async fn answer_context_request(
        fixture: &mut ContextFixture,
        context: pb::RequestContext,
    ) -> pb::RequestContextArgs {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), fixture.frames.recv())
            .await
            .expect("expected RequestContextArgs frame")
            .expect("frame channel stays open");
        let (_flags, payload) = crate::cursor::protocol::connect::decode_frames(&frame)
            .unwrap()
            .pop()
            .unwrap();
        let message = pb::AgentServerMessage::decode(payload).unwrap();
        let Some(pb::agent_server_message::Message::ExecServerMessage(exec)) = message.message
        else {
            panic!("expected ExecServerMessage");
        };
        assert_eq!(exec.id, 0);
        let Some(pb::exec_server_message::Message::RequestContextArgs(args)) = exec.message else {
            panic!("expected RequestContextArgs");
        };
        fixture
            .sync
            .handle_client(&pb::ExecClientMessage {
                id: 0,
                message: Some(pb::exec_client_message::Message::RequestContextResult(
                    pb::RequestContextResult {
                        result: Some(pb::request_context_result::Result::Success(
                            pb::RequestContextSuccess {
                                request_context: Some(context),
                                ..Default::default()
                            },
                        )),
                    },
                )),
                ..Default::default()
            })
            .await;
        args
    }

    #[tokio::test]
    async fn hydrate_pulls_and_caches_client_context_for_actions_without_inline_or_parts() {
        let actions = vec![
            pb::conversation_action::Action::UserMessageAction(pb::UserMessageAction {
                user_message: Some(pb::UserMessage {
                    text: "hello".into(),
                    message_id: "m1".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            pb::conversation_action::Action::ExecutePlanAction(pb::ExecutePlanAction {
                plan_file_content: Some("1. step".into()),
                ..Default::default()
            }),
            pb::conversation_action::Action::ResumeAction(pb::ResumeAction::default()),
        ];

        for action in actions {
            let mut fixture = context_fixture().await;
            let expected = rich_context();
            let request = run_request(action, None);
            let sync = fixture.sync.clone();
            let task = tokio::spawn(async move { hydrate(&request, &sync).await });

            let args = answer_context_request(&mut fixture, expected.clone()).await;
            assert_eq!(args.notes_session_id.as_deref(), Some("conv-1"));

            let hydrated = task.await.unwrap().unwrap();
            assert_eq!(hydrated, expected);

            // 确认 4 个 part 已被缓存进 blobs 表。
            for bytes in [
                pb::RequestContextRulesPart {
                    rules: expected.rules.clone(),
                    non_file_rules: expected.non_file_rules.clone(),
                    cloud_rule: expected.cloud_rule.clone(),
                }
                .encode_to_vec(),
                pb::RequestContextSkillsPart {
                    agent_skills: expected.agent_skills.clone(),
                    skill_options: expected.skill_options.clone(),
                }
                .encode_to_vec(),
                pb::RequestContextSubagentsPart {
                    custom_subagents: expected.custom_subagents.clone(),
                }
                .encode_to_vec(),
                pb::RequestContextMcpsPart {
                    tools: expected.tools.clone(),
                    mcp_instructions: expected.mcp_instructions.clone(),
                    mcp_file_system_options: expected.mcp_file_system_options.clone(),
                    mcp_meta_tool_options: expected.mcp_meta_tool_options.clone(),
                }
                .encode_to_vec(),
            ] {
                let id = BlobId::digest(&bytes);
                assert!(fixture.store.get_blob(&id).await.unwrap().is_some());
            }
        }
    }

    #[tokio::test]
    async fn hydrate_skips_client_pull_for_summarize_actions() {
        let actions = vec![
            pb::conversation_action::Action::UserMessageAction(pb::UserMessageAction {
                user_message: Some(pb::UserMessage {
                    text: " /summarize ".into(),
                    message_id: "sum-1".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            pb::conversation_action::Action::SummarizeAction(pb::SummarizeAction::default()),
        ];

        for action in actions {
            let mut fixture = context_fixture().await;
            let request = run_request(action, None);
            let hydrated = hydrate(&request, &fixture.sync).await.unwrap();
            assert_eq!(hydrated, pb::RequestContext::default());
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), fixture.frames.recv())
                    .await
                    .is_err(),
                "summarize must not emit RequestContextArgs"
            );
        }
    }

    #[tokio::test]
    async fn hydrate_preserves_env_and_git_repos_when_parts_lack_dynamic_context() {
        let expected = rich_context();
        let rules_bytes = pb::RequestContextRulesPart {
            rules: expected.rules.clone(),
            non_file_rules: expected.non_file_rules.clone(),
            cloud_rule: expected.cloud_rule.clone(),
        }
        .encode_to_vec();
        let rules_id = BlobId::digest(&rules_bytes);
        let parts = pb::RequestContextPartReferences {
            rules_blob_id: rules_id.as_bytes().to_vec(),
            rules_byte_length: rules_bytes.len() as u32,
            dynamic_context: None,
            ..Default::default()
        };
        let action = pb::conversation_action::Action::UserMessageAction(pb::UserMessageAction {
            user_message: Some(pb::UserMessage {
                text: "hello".into(),
                message_id: "m1".into(),
                ..Default::default()
            }),
            request_context: None,
            ..Default::default()
        });

        // 1. miss 路径：blob 不在本地，refresh_if_missing 拉回 full context 时必须保留 env 与 git_repos。
        {
            let mut fixture = context_fixture().await;
            let request = run_request(action.clone(), Some(parts.clone()));
            let sync = fixture.sync.clone();
            let task = tokio::spawn(async move { hydrate(&request, &sync).await });
            answer_context_request(&mut fixture, expected.clone()).await;
            let hydrated = task.await.unwrap().unwrap();
            assert_eq!(
                hydrated.env.as_ref().map(|env| env.time_zone.as_str()),
                Some("Asia/Shanghai")
            );
            assert_eq!(hydrated.git_repos.len(), 1);
            assert_eq!(hydrated.rules.len(), 1);
        }

        // 2. hit 路径：blob 已命中本地，但既无 dynamic_context 也无 inline request_context，仍须拉取。
        {
            let mut fixture = context_fixture().await;
            fixture.store.put_blob(&rules_bytes, &[]).await.unwrap();
            let request = run_request(action, Some(parts));
            let sync = fixture.sync.clone();
            let task = tokio::spawn(async move { hydrate(&request, &sync).await });
            answer_context_request(&mut fixture, expected.clone()).await;
            let hydrated = task.await.unwrap().unwrap();
            assert_eq!(
                hydrated.env.as_ref().map(|env| env.time_zone.as_str()),
                Some("Asia/Shanghai")
            );
            assert_eq!(hydrated.git_repos.len(), 1);
            assert_eq!(hydrated.rules.len(), 1);
        }
    }
}
