//! Correlates Tool completion events and gates final result delivery.
use std::collections::BTreeMap;

use crate::{cursor::protocol::proto::agent::v1 as pb, model::limit_tool_result_text_for_window};

const KIB: usize = 1024;
const READ_CONTENT_LIMIT: usize = 64 * KIB;
const READ_BINARY_LIMIT: usize = 32 * KIB;
pub(crate) const SHELL_STREAM_LIMIT: usize = 16 * KIB;
const SHELL_INTERLEAVED_LIMIT: usize = 32 * KIB;
const GREP_CONTENT_LIMIT: usize = 32 * KIB;
const GREP_MATCH_LIMIT: usize = 2 * KIB;
const GREP_MATCHES_PER_FILE: usize = 100;
const GREP_TOTAL_MATCHES: usize = 300;
const GREP_LIST_LIMIT: usize = 300;
const GLOB_FILE_LIMIT: usize = 200;
const EDIT_RESULT_LIMIT: usize = 32 * KIB;
const PATCH_EDIT_RESULT_LIMIT: usize = 4 * KIB;
const MCP_TEXT_LIMIT: usize = 32 * KIB;
const MCP_CONTENT_ITEM_LIMIT: usize = 20;
const MCP_STRUCTURED_LIMIT: usize = 32 * KIB;
const MCP_BINARY_LIMIT: usize = 32 * KIB;
const MCP_RESOURCE_LIMIT: usize = 200;
const MCP_RESOURCE_DESCRIPTION_LIMIT: usize = KIB;
const WEB_FETCH_LIMIT: usize = 32 * KIB;
const WEB_SEARCH_LIMIT: usize = 16 * KIB;
const WEB_SEARCH_TITLE_LIMIT: usize = 512;
const WEB_SEARCH_SNIPPET_LIMIT: usize = 2 * KIB;

/// Where a spilled full result goes when the size gate omits bytes.
enum SpillTarget<'a> {
    /// No write: the provider copy carries no path.
    #[cfg(test)]
    None,
    /// Runtime path: the managed data directory, named by the tool call id.
    Call(&'a str),
    /// Test path: an explicit directory.
    #[cfg(test)]
    Directory(&'a std::path::Path),
}

#[cfg(test)]
pub(super) fn tool_completion(
    tool_name: &str,
    tool: &mut pb::tool_call::Tool,
    content: &mut String,
) {
    gate_completion(tool_name, tool, content, SpillTarget::None, None);
}

/// Gate variant for ToolCompletion: `call_id` names the spilled full result
/// when the size gate omits bytes, and the truncation notice carries that path.
pub(super) fn tool_completion_with_spill(
    tool_name: &str,
    tool: &mut pb::tool_call::Tool,
    content: &mut String,
    call_id: &str,
    context_window_tokens: Option<u64>,
) {
    gate_completion(
        tool_name,
        tool,
        content,
        SpillTarget::Call(call_id),
        context_window_tokens,
    );
}

/// Test variant that spills into an explicit directory instead of the managed
/// data directory.
#[cfg(test)]
pub(super) fn tool_completion_with_spill_in(
    tool_name: &str,
    tool: &mut pb::tool_call::Tool,
    content: &mut String,
    directory: &std::path::Path,
) {
    tool_completion_with_spill_in_for_window(tool_name, tool, content, directory, None);
}

#[cfg(test)]
pub(super) fn tool_completion_with_spill_in_for_window(
    tool_name: &str,
    tool: &mut pb::tool_call::Tool,
    content: &mut String,
    directory: &std::path::Path,
    context_window_tokens: Option<u64>,
) {
    gate_completion(
        tool_name,
        tool,
        content,
        SpillTarget::Directory(directory),
        context_window_tokens,
    );
}

fn scale_bytes(base: usize, context_window_tokens: Option<u64>) -> usize {
    match context_window_tokens {
        Some(window) if window <= 64_000 => base / 2,
        Some(window) if window >= 400_000 => base.saturating_mul(2),
        _ => base,
    }
}

fn scale_shell_bytes(base: usize, context_window_tokens: Option<u64>) -> usize {
    match context_window_tokens {
        Some(window) if window <= 64_000 => base / 2,
        Some(window) if window >= 400_000 => base.saturating_mul(3) / 2,
        _ => base,
    }
}

fn scale_patch_edit_bytes(context_window_tokens: Option<u64>) -> usize {
    match context_window_tokens {
        Some(window) if window >= 400_000 => PATCH_EDIT_RESULT_LIMIT.saturating_mul(2),
        _ => PATCH_EDIT_RESULT_LIMIT,
    }
}

/// The canonical name the gate uses for limits and for spilled file names.
///
/// `tool_name` is the string the model wrote, while dispatch, approval resume,
/// and interaction encoding all resolve `webfetch`/`web_fetch`/`Web-Fetch`-style
/// aliases by their normalized name. The size table uses canonical literals, so
/// matching the raw name here would open an alias back door (untrusted page
/// text entering the context uncut). The decoded pb variant is the dispatched
/// result, so the alias problem disappears by construction; only
/// `EditToolCall`/`McpToolCall` still need the name to pick a sub-limit below.
///
/// One resolver feeds both the truncation limit and the spill decision, so a
/// truncated alias keeps pointing at its full result.
pub(crate) fn replay_name(tool_name: &str, tool: &pb::tool_call::Tool) -> &'static str {
    use pb::tool_call::Tool;
    match tool {
        Tool::ShellToolCall(_) => "Shell",
        Tool::ReadToolCall(_) => "Read",
        Tool::GrepToolCall(_) => "Grep",
        Tool::GlobToolCall(_) => "Glob",
        Tool::WebFetchToolCall(_) => "WebFetch",
        Tool::WebSearchToolCall(_) => "WebSearch",
        Tool::GenerateImageToolCall(_) => "GenerateImage",
        Tool::ReadMcpResourceToolCall(_) => "FetchMcpResource",
        Tool::ListMcpResourcesToolCall(_) => "ListMcpResources",
        Tool::GetMcpToolsToolCall(_) => "GetMcpTools",
        Tool::EditToolCall(_) => edit_replay_name(tool_name),
        Tool::McpToolCall(mcp) => mcp_replay_name(tool_name, mcp),
        // 其余变体在上限表里没有条目 —— 与按名字查表"未命中即不裁剪"一致。
        _ => "",
    }
}

fn gate_completion(
    tool_name: &str,
    tool: &mut pb::tool_call::Tool,
    content: &mut String,
    spill: SpillTarget<'_>,
    context_window_tokens: Option<u64>,
) {
    use pb::tool_call::Tool;

    let replay_name = replay_name(tool_name, tool);
    match tool {
        Tool::ShellToolCall(tool) => gate_shell(tool, context_window_tokens),
        Tool::GrepToolCall(tool) => gate_grep(tool, context_window_tokens),
        Tool::GlobToolCall(tool) => gate_glob(tool),
        Tool::ReadToolCall(tool) => gate_read(tool, context_window_tokens),
        Tool::EditToolCall(tool) => gate_edit(tool_name, tool, context_window_tokens),
        Tool::McpToolCall(tool) => gate_mcp(tool, context_window_tokens),
        Tool::ListMcpResourcesToolCall(tool) => gate_mcp_resources(tool),
        Tool::ReadMcpResourceToolCall(tool) => gate_mcp_resource(tool, context_window_tokens),
        Tool::GetMcpToolsToolCall(tool) => gate_mcp_tools(tool, context_window_tokens),
        Tool::WebFetchToolCall(tool) => gate_web_fetch(tool, context_window_tokens),
        Tool::WebSearchToolCall(tool) => gate_web_search(tool, context_window_tokens),
        Tool::GenerateImageToolCall(tool) => gate_generate_image(tool),
        _ => {}
    }
    *content = match spill {
        #[cfg(test)]
        SpillTarget::None => {
            limit_tool_result_text_for_window(replay_name, content, None, context_window_tokens)
        }
        SpillTarget::Call(call_id) => limit_tool_result_text_for_window(
            replay_name,
            content,
            Some(call_id),
            context_window_tokens,
        ),
        #[cfg(test)]
        SpillTarget::Directory(directory) => {
            crate::model::limit_tool_result_text_in_dir_for_window(
                replay_name,
                content,
                "test-call",
                directory,
                context_window_tokens,
            )
        }
    };
}

/// `EditToolCall` 覆盖 write/strreplace/editnotebook 三个名字,上限表却按名字分两档
/// (补丁式编辑 4 KiB、整文件编辑 32 KiB),所以这里仍要看名字——但只看归一化后的名字。
fn edit_replay_name(tool_name: &str) -> &'static str {
    match normalized(tool_name).as_str() {
        "patchedit" => "PatchEdit",
        "patcheditlines" => "PatchEditLines",
        "patcheditspan" => "PatchEditSpan",
        "strreplace" => "StrReplace",
        "editnotebook" => "EditNotebook",
        "edit" => "Edit",
        _ => "Write",
    }
}

/// Semble 的结果也走 MCP 卡片,所以 `McpToolCall` 对应上限表里的多个条目(都是 32 KiB);
/// 认出具体名字只是让截断文案里出现的是用户认识的那个工具。动态 MCP 工具同样走 32 KiB 上限与
/// 溢写落盘（未命中具体静态别名时归到 `CallMcpTool`），避免单个大页面/检索返回把上下文一次撑爆；
/// 只有 `cursor-byok-compat` 占位错误卡片保持不裁剪。
fn mcp_replay_name(tool_name: &str, tool: &pb::McpToolCall) -> &'static str {
    if tool
        .args
        .as_ref()
        .is_some_and(|args| args.provider_identifier == "cursor-byok-compat")
    {
        return "";
    }
    match normalized(tool_name).as_str() {
        "semblesearch" => "SembleSearch",
        "semblefindrelated" => "SembleFindRelated",
        "callmcptool" | "calldynamictool" => "CallMcpTool",
        "fetchmcpresource" | "readmcpresource" => "FetchMcpResource",
        "listmcpresources" => "ListMcpResources",
        "getmcptools" | "getdynamictools" => "GetMcpTools",
        _ => "CallMcpTool",
    }
}

fn normalized(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn exec_message(
    message: &mut pb::exec_client_message::Message,
    context_window_tokens: Option<u64>,
) {
    use pb::exec_client_message::Message;
    match message {
        Message::ShellResult(result) | Message::MiniSweAgentBashResult(result) => {
            gate_shell_result(result, context_window_tokens)
        }
        _ => {}
    }
}

fn gate_shell(tool: &mut pb::ShellToolCall, context_window_tokens: Option<u64>) {
    if let Some(result) = tool.result.as_mut() {
        gate_shell_result(result, context_window_tokens);
    }
}

fn gate_shell_result(result: &mut pb::ShellResult, context_window_tokens: Option<u64>) {
    use pb::shell_result::Result;
    let stream_limit = scale_shell_bytes(SHELL_STREAM_LIMIT, context_window_tokens);
    let interleaved_limit = scale_shell_bytes(SHELL_INTERLEAVED_LIMIT, context_window_tokens);
    match result.result.as_mut() {
        Some(Result::Success(success)) => {
            success.stdout = truncate_edges("Shell stdout", &success.stdout, stream_limit);
            success.stderr = truncate_edges("Shell stderr", &success.stderr, stream_limit);
            if let Some(interleaved) = success.interleaved_output.as_mut() {
                *interleaved =
                    truncate_edges("Shell interleaved output", interleaved, interleaved_limit);
            }
        }
        Some(Result::Failure(failure)) => {
            failure.stdout = truncate_edges("Shell stdout", &failure.stdout, stream_limit);
            failure.stderr = truncate_edges("Shell stderr", &failure.stderr, stream_limit);
            if let Some(interleaved) = failure.interleaved_output.as_mut() {
                *interleaved =
                    truncate_edges("Shell interleaved output", interleaved, interleaved_limit);
            }
        }
        _ => {}
    }
}

fn gate_read(tool: &mut pb::ReadToolCall, context_window_tokens: Option<u64>) {
    let Some(pb::read_tool_result::Result::Success(success)) = tool
        .result
        .as_mut()
        .and_then(|result| result.result.as_mut())
    else {
        return;
    };
    let Some(output) = success.output.as_mut() else {
        return;
    };
    let content_limit = scale_bytes(READ_CONTENT_LIMIT, context_window_tokens);
    let binary_limit = scale_bytes(READ_BINARY_LIMIT, context_window_tokens);
    match output {
        pb::read_tool_success::Output::Content(value) => {
            let next = truncate_text("Read", value, content_limit);
            if next != *value {
                *value = next;
                success.exceeded_limit = true;
            }
        }
        pb::read_tool_success::Output::Data(value) if value.len() > binary_limit => {
            let notice = truncation_notice("Read binary data", binary_limit, 0, value.len());
            success.output = Some(pb::read_tool_success::Output::Content(notice));
            success.exceeded_limit = true;
        }
        _ => {}
    }
}

fn gate_glob(tool: &mut pb::GlobToolCall) {
    let Some(pb::glob_tool_result::Result::Success(success)) = tool
        .result
        .as_mut()
        .and_then(|result| result.result.as_mut())
    else {
        return;
    };
    let original = success.files.len();
    if original <= GLOB_FILE_LIMIT {
        if success.total_files <= 0 {
            success.total_files = original as i32;
        }
        return;
    }
    success.files.truncate(GLOB_FILE_LIMIT);
    success.total_files = success.total_files.max(original as i32);
    success.client_truncated = true;
}

fn gate_grep(tool: &mut pb::GrepToolCall, context_window_tokens: Option<u64>) {
    let Some(pb::grep_result::Result::Success(success)) = tool
        .result
        .as_mut()
        .and_then(|result| result.result.as_mut())
    else {
        return;
    };
    let mut budget = GrepBudget {
        content_bytes: scale_bytes(GREP_CONTENT_LIMIT, context_window_tokens),
        content_limit: scale_bytes(GREP_CONTENT_LIMIT, context_window_tokens),
        match_limit: scale_bytes(GREP_MATCH_LIMIT, context_window_tokens),
        matches: GREP_TOTAL_MATCHES,
    };
    let mut workspace_names = success
        .workspace_results
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    workspace_names.sort_unstable();
    for name in workspace_names {
        if let Some(result) = success.workspace_results.get_mut(&name) {
            gate_grep_union(result, &mut budget);
        }
    }
    if let Some(result) = success.active_editor_result.as_mut() {
        gate_grep_union(result, &mut budget);
    }
}

struct GrepBudget {
    content_bytes: usize,
    content_limit: usize,
    match_limit: usize,
    matches: usize,
}

fn gate_grep_union(result: &mut pb::GrepUnionResult, budget: &mut GrepBudget) {
    use pb::grep_union_result::Result;
    match result.result.as_mut() {
        Some(Result::Content(content)) => gate_grep_content(content, budget),
        Some(Result::Files(files)) => {
            let original = files.files.len();
            if original > GREP_LIST_LIMIT {
                files.files.truncate(GREP_LIST_LIMIT);
                files.client_truncated = true;
            }
            if files.total_files <= 0 {
                files.total_files = original as i32;
            }
        }
        Some(Result::Count(counts)) => {
            let original = counts.counts.len();
            if original > GREP_LIST_LIMIT {
                counts.counts.truncate(GREP_LIST_LIMIT);
                counts.client_truncated = true;
            }
            if counts.total_files <= 0 {
                counts.total_files = original as i32;
            }
        }
        None => {}
    }
}

fn gate_grep_content(content: &mut pb::GrepContentResult, budget: &mut GrepBudget) {
    if content
        .matches
        .iter()
        .flat_map(|file| &file.matches)
        .any(is_grep_notice)
    {
        return;
    }
    let original_bytes = grep_content_bytes(&content.matches);
    let original_files = content.matches.len();
    let mut truncated = false;
    let mut files = Vec::with_capacity(original_files);

    for file in &content.matches {
        if budget.matches == 0 || budget.content_bytes == 0 {
            truncated = true;
            break;
        }
        let mut next = pb::GrepFileMatch {
            file: file.file.clone(),
            matches: Vec::new(),
        };
        for matched in &file.matches {
            if is_grep_notice(matched) {
                next.matches.push(matched.clone());
                continue;
            }
            if next.matches.len() >= GREP_MATCHES_PER_FILE
                || budget.matches == 0
                || budget.content_bytes == 0
            {
                truncated = true;
                break;
            }
            let mut next_match = matched.clone();
            let original = next_match.content.clone();
            next_match.content = truncate_text("Grep match", &original, budget.match_limit);
            if next_match.content != original {
                next_match.content_truncated = true;
                truncated = true;
            }
            if next_match.content.len() > budget.content_bytes {
                next_match.content =
                    truncate_text("Grep", &next_match.content, budget.content_bytes);
                next_match.content_truncated = true;
                truncated = true;
            }
            if next_match.content.trim().is_empty() {
                truncated = true;
                break;
            }
            budget.content_bytes = budget
                .content_bytes
                .saturating_sub(next_match.content.len());
            budget.matches -= 1;
            next.matches.push(next_match);
        }
        if next.matches.len() < file.matches.len() {
            truncated = true;
        }
        if !next.matches.is_empty() {
            files.push(next);
        }
    }
    if files.len() < original_files {
        truncated = true;
    }
    if truncated {
        content.client_truncated = true;
        add_grep_notice(&mut files, original_bytes, budget.content_limit);
    }
    content.matches = files;
}

fn add_grep_notice(
    files: &mut Vec<pb::GrepFileMatch>,
    original_bytes: usize,
    content_limit: usize,
) {
    if files
        .iter()
        .flat_map(|file| &file.matches)
        .any(is_grep_notice)
    {
        return;
    }
    loop {
        let used = grep_content_bytes(files);
        let notice = truncation_notice("Grep", content_limit, used, original_bytes);
        if used.saturating_add(notice.len()) <= content_limit {
            let matched = pb::GrepContentMatch {
                line_number: 0,
                content: notice,
                content_truncated: true,
                is_context_line: true,
            };
            if let Some(file) = files.last_mut() {
                file.matches.push(matched);
            } else {
                files.push(pb::GrepFileMatch {
                    file: "[truncated]".into(),
                    matches: vec![matched],
                });
            }
            return;
        }
        let Some(file) = files.last_mut() else {
            return;
        };
        file.matches.pop();
        if file.matches.is_empty() {
            files.pop();
        }
    }
}

fn is_grep_notice(matched: &pb::GrepContentMatch) -> bool {
    matched.line_number == 0
        && matched.content_truncated
        && matched
            .content
            .starts_with("[truncated: Grep result exceeded")
}

fn grep_content_bytes(files: &[pb::GrepFileMatch]) -> usize {
    files
        .iter()
        .flat_map(|file| &file.matches)
        .map(|matched| matched.content.len())
        .sum()
}

fn gate_edit(tool_name: &str, tool: &mut pb::EditToolCall, context_window_tokens: Option<u64>) {
    let Some(pb::edit_result::Result::Success(success)) = tool
        .result
        .as_mut()
        .and_then(|result| result.result.as_mut())
    else {
        return;
    };
    // 与 replay 上限同一套归一化判定,否则别名拼写会出现"pb 卡片按 32 KiB 截、模型可见文本
    // 按 4 KiB 截"的第三种边界。
    let limit = match normalized(tool_name).as_str() {
        "patchedit" | "patcheditlines" | "patcheditspan" | "strreplace" => {
            scale_patch_edit_bytes(context_window_tokens)
        }
        _ => scale_bytes(EDIT_RESULT_LIMIT, context_window_tokens),
    };
    if let Some(diff) = success.diff_string.as_mut() {
        *diff = truncate_text(tool_name, diff, limit);
        success.before_full_file_content = None;
        success.after_full_file_content.clear();
    } else {
        success.before_full_file_content = None;
        success.after_full_file_content =
            truncate_text(tool_name, &success.after_full_file_content, limit);
    }
}

fn gate_mcp(tool: &mut pb::McpToolCall, context_window_tokens: Option<u64>) {
    let Some(pb::mcp_tool_result::Result::Success(success)) = tool
        .result
        .as_mut()
        .and_then(|result| result.result.as_mut())
    else {
        return;
    };
    if success.content.iter().any(is_mcp_notice) {
        return;
    }
    let structured_limit = scale_bytes(MCP_STRUCTURED_LIMIT, context_window_tokens);
    let text_limit = scale_bytes(MCP_TEXT_LIMIT, context_window_tokens);
    let mut notices = Vec::new();
    if structured_json_len(&success.structured_content) > structured_limit {
        let original = structured_json_len(&success.structured_content);
        success.structured_content = truncated_struct(original, structured_limit);
        notices.push(truncation_notice(
            "MCP structured_content",
            structured_limit,
            0,
            original,
        ));
    }
    let original_items = success.content.len();
    if original_items > MCP_CONTENT_ITEM_LIMIT {
        success.content.truncate(MCP_CONTENT_ITEM_LIMIT);
        notices.push(format!(
            "[truncated: MCP content items exceeded {MCP_CONTENT_ITEM_LIMIT} items; showing {MCP_CONTENT_ITEM_LIMIT} of {original_items} items]"
        ));
    }
    let original_text_bytes = success.content.iter().fold(0usize, |total, item| {
        let bytes = match item.content.as_ref() {
            Some(pb::mcp_tool_result_content_item::Content::Text(text)) => text.text.len(),
            _ => 0,
        };
        total.saturating_add(bytes)
    });
    let mut remaining_text = text_limit;
    let mut text_truncated = false;
    let mut content = Vec::with_capacity(success.content.len() + notices.len());
    for mut item in std::mem::take(&mut success.content) {
        // MCP images are sent to the client as inline binary data. Truncating
        // an encoded image at an arbitrary byte boundary corrupts the image
        // and makes the client's image/screenshot fallback fail. The model
        // receives only the textual MCP summary below, which is bounded by
        // MCP_TEXT_LIMIT, so the image does not need this text-result gate.
        if let Some(pb::mcp_tool_result_content_item::Content::Text(text)) = item.content.as_mut() {
            let original = text.text.clone();
            let next = truncate_text("MCP content item", &original, text_limit);
            if remaining_text == 0 {
                text_truncated |= !next.is_empty();
                continue;
            }
            text.text = truncate_text("MCP text", &next, remaining_text);
            text_truncated |= text.text != next;
            remaining_text = remaining_text.saturating_sub(text.text.len());
        }
        content.push(item);
    }
    if text_truncated {
        notices.push(truncation_notice(
            "MCP text",
            text_limit,
            text_limit.saturating_sub(remaining_text),
            original_text_bytes,
        ));
    }
    content.extend(notices.into_iter().map(mcp_notice));
    success.content = content;
}

fn mcp_notice(text: String) -> pb::McpToolResultContentItem {
    pb::McpToolResultContentItem {
        content: Some(pb::mcp_tool_result_content_item::Content::Text(
            pb::McpTextContent {
                text,
                output_location: None,
            },
        )),
    }
}

fn is_mcp_notice(item: &pb::McpToolResultContentItem) -> bool {
    matches!(
        item.content.as_ref(),
        Some(pb::mcp_tool_result_content_item::Content::Text(text))
            if text.text.starts_with("[truncated:")
    )
}

fn structured_json_len(value: &Option<prost_types::Struct>) -> usize {
    value
        .as_ref()
        .and_then(|value| {
            serde_json::to_vec(&serde_json::Value::Object(
                value
                    .fields
                    .iter()
                    .map(|(key, value)| (key.clone(), super::prost_json(value)))
                    .collect(),
            ))
            .ok()
        })
        .map_or(0, |value| value.len())
}

fn truncated_struct(original: usize, limit: usize) -> Option<prost_types::Struct> {
    Some(prost_types::Struct {
        fields: BTreeMap::from([
            ("_truncated".into(), prost_bool(true)),
            ("original_json_bytes".into(), prost_number(original as f64)),
            ("limit_bytes".into(), prost_number(limit as f64)),
        ]),
    })
}

fn prost_bool(value: bool) -> prost_types::Value {
    prost_types::Value {
        kind: Some(prost_types::value::Kind::BoolValue(value)),
    }
}

fn prost_number(value: f64) -> prost_types::Value {
    prost_types::Value {
        kind: Some(prost_types::value::Kind::NumberValue(value)),
    }
}

fn gate_mcp_resources(tool: &mut pb::ListMcpResourcesToolCall) {
    let Some(pb::list_mcp_resources_exec_result::Result::Success(success)) = tool
        .result
        .as_mut()
        .and_then(|result| result.result.as_mut())
    else {
        return;
    };
    if success
        .resources
        .iter()
        .any(|resource| resource.uri == "truncated:list-mcp-resources")
    {
        return;
    }
    let original = success.resources.len();
    success.resources.truncate(MCP_RESOURCE_LIMIT);
    for resource in &mut success.resources {
        if let Some(description) = resource.description.as_mut() {
            *description = truncate_text(
                "MCP resource description",
                description,
                MCP_RESOURCE_DESCRIPTION_LIMIT,
            );
        }
    }
    if success.resources.len() < original {
        success
            .resources
            .push(pb::list_mcp_resources_exec_result::McpResource {
                uri: "truncated:list-mcp-resources".into(),
                name: Some("truncated".into()),
                description: Some(format!(
                    "[truncated: ListMcpResources result exceeded {MCP_RESOURCE_LIMIT} resources; showing {} of {original} resources]",
                    success.resources.len()
                )),
                ..Default::default()
            });
    }
}

fn gate_mcp_resource(tool: &mut pb::ReadMcpResourceToolCall, context_window_tokens: Option<u64>) {
    let Some(pb::read_mcp_resource_exec_result::Result::Success(success)) = tool
        .result
        .as_mut()
        .and_then(|result| result.result.as_mut())
    else {
        return;
    };
    let text_limit = scale_bytes(MCP_TEXT_LIMIT, context_window_tokens);
    let binary_limit = scale_bytes(MCP_BINARY_LIMIT, context_window_tokens);
    match success.content.as_mut() {
        Some(pb::read_mcp_resource_success::Content::Text(text)) => {
            *text = truncate_text("FetchMcpResource", text, text_limit);
        }
        Some(pb::read_mcp_resource_success::Content::Blob(blob)) if blob.len() > binary_limit => {
            let notice = truncation_notice("FetchMcpResource blob", binary_limit, 0, blob.len());
            success.content = Some(pb::read_mcp_resource_success::Content::Text(notice));
        }
        _ => {}
    }
}

fn gate_mcp_tools(tool: &mut pb::GetMcpToolsToolCall, context_window_tokens: Option<u64>) {
    let Some(pb::get_mcp_tools_agent_result::Result::Success(success)) = tool
        .result
        .as_mut()
        .and_then(|result| result.result.as_mut())
    else {
        return;
    };
    let text_limit = scale_bytes(MCP_TEXT_LIMIT, context_window_tokens);
    success.content = truncate_text("GetMcpTools", &success.content, text_limit);
}

fn gate_web_fetch(tool: &mut pb::WebFetchToolCall, context_window_tokens: Option<u64>) {
    let Some(pb::web_fetch_result::Result::Success(success)) = tool
        .result
        .as_mut()
        .and_then(|result| result.result.as_mut())
    else {
        return;
    };
    let limit = scale_bytes(WEB_FETCH_LIMIT, context_window_tokens);
    success.markdown = truncate_text("WebFetch", &success.markdown, limit);
}

fn gate_web_search(tool: &mut pb::WebSearchToolCall, context_window_tokens: Option<u64>) {
    let Some(pb::web_search_result::Result::Success(success)) = tool
        .result
        .as_mut()
        .and_then(|result| result.result.as_mut())
    else {
        return;
    };
    let search_limit = scale_bytes(WEB_SEARCH_LIMIT, context_window_tokens);
    let snippet_limit = scale_bytes(WEB_SEARCH_SNIPPET_LIMIT, context_window_tokens);
    for reference in &mut success.references {
        reference.title =
            truncate_text("WebSearch title", &reference.title, WEB_SEARCH_TITLE_LIMIT);
        reference.chunk = truncate_text("WebSearch snippet", &reference.chunk, snippet_limit);
    }
    let original = web_search_bytes(&success.references);
    while success.references.len() > 1 && web_search_bytes(&success.references) > search_limit {
        success.references.pop();
    }
    if original > search_limit {
        let total = web_search_bytes(&success.references);
        if let Some(reference) = success.references.last_mut() {
            let other = total.saturating_sub(reference.chunk.len());
            let notice = truncation_notice(
                "WebSearch",
                search_limit,
                search_limit.saturating_sub(other),
                original,
            );
            let available = search_limit.saturating_sub(other + notice.len() + 2);
            reference.chunk = format!(
                "{}\n\n{notice}",
                utf8_prefix(&reference.chunk, available).trim_end_matches('\n')
            );
        }
    }
}

fn web_search_bytes(references: &[pb::WebSearchReference]) -> usize {
    references
        .iter()
        .map(|reference| reference.title.len() + reference.url.len() + reference.chunk.len())
        .sum()
}

fn gate_generate_image(tool: &mut pb::GenerateImageToolCall) {
    let Some(pb::generate_image_result::Result::Success(success)) = tool
        .result
        .as_mut()
        .and_then(|result| result.result.as_mut())
    else {
        return;
    };
    if !success.image_data.trim().is_empty()
        && !success
            .image_data
            .starts_with("[base64 image data omitted from replay; bytes=")
    {
        let original = success.image_data.trim().len();
        success.image_data = format!("[base64 image data omitted from replay; bytes={original}]");
    }
}

fn truncate_text(tool_name: &str, content: &str, limit: usize) -> String {
    if content.len() <= limit {
        return content.to_string();
    }
    let original = content.len();
    let mut shown = limit;
    let mut previous = None;
    loop {
        let notice = format!(
            "\n\n[truncated: {tool_name} result exceeded {limit} bytes; showing {shown} of {original} bytes]"
        );
        if notice.len() >= limit {
            // The notice alone would blow the budget; keep a plain prefix so the
            // result never costs more than `limit` bytes.
            return utf8_prefix(content, limit).to_string();
        }
        let kept = utf8_prefix(content, limit - notice.len());
        // `notice.len()` grows with the digit count of `shown`, so `kept.len()`
        // can alternate between two values across a power-of-ten boundary.
        if kept.len() == shown || previous == Some(kept.len()) {
            return truncated_prefix_with_notice(tool_name, content, limit, original, kept.len());
        }
        previous = Some(shown);
        shown = kept.len();
    }
}

fn truncated_prefix_with_notice(
    tool_name: &str,
    content: &str,
    limit: usize,
    original: usize,
    initial_cap: usize,
) -> String {
    let mut cap = initial_cap;
    loop {
        let kept = utf8_prefix(content, cap).trim_end_matches('\n');
        let notice = format!(
            "\n\n[truncated: {tool_name} result exceeded {limit} bytes; showing {} of {original} bytes]",
            kept.len()
        );
        if notice.len() >= limit {
            return utf8_prefix(content, limit).to_string();
        }
        let available = limit - notice.len();
        if kept.len() <= available {
            return format!("{kept}{notice}");
        }
        cap = available;
    }
}

pub(crate) fn truncate_edges(tool_name: &str, content: &str, limit: usize) -> String {
    if content.len() <= limit {
        return content.to_string();
    }
    let original = content.len();
    let mut shown = limit;
    loop {
        let notice = format!(
            "\n\n[truncated: {tool_name} result exceeded {limit} bytes; omitted middle; showing {shown} of {original} bytes]\n\n"
        );
        let available = limit.saturating_sub(notice.len());
        let head = utf8_prefix(content, available / 2);
        let tail = utf8_suffix(content, available.saturating_sub(head.len()));
        let next_shown = head.len().saturating_add(tail.len());
        if next_shown == shown {
            return format!("{head}{notice}{tail}");
        }
        shown = next_shown;
    }
}

fn truncation_notice(tool_name: &str, limit: usize, shown: usize, original: usize) -> String {
    format!(
        "[truncated: {tool_name} result exceeded {limit} bytes; showing {shown} of {original} bytes]"
    )
}

fn utf8_prefix(value: &str, limit: usize) -> &str {
    let mut end = limit.min(value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn utf8_suffix(value: &str, limit: usize) -> &str {
    let mut start = value.len().saturating_sub(limit);
    while start < value.len() && !value.is_char_boundary(start) {
        start += 1;
    }
    &value[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grep_tool(matches: Vec<String>) -> pb::tool_call::Tool {
        pb::tool_call::Tool::GrepToolCall(pb::GrepToolCall {
            args: None,
            result: Some(pb::GrepResult {
                result: Some(pb::grep_result::Result::Success(pb::GrepSuccess {
                    active_editor_result: Some(pb::GrepUnionResult {
                        result: Some(pb::grep_union_result::Result::Content(
                            pb::GrepContentResult {
                                matches: vec![pb::GrepFileMatch {
                                    file: "src/lib.rs".into(),
                                    matches: matches
                                        .into_iter()
                                        .enumerate()
                                        .map(|(index, content)| pb::GrepContentMatch {
                                            line_number: index as i32 + 1,
                                            content,
                                            ..Default::default()
                                        })
                                        .collect(),
                                }],
                                ..Default::default()
                            },
                        )),
                    }),
                    ..Default::default()
                })),
            }),
        })
    }

    fn mcp_tool(texts: Vec<String>) -> pb::McpToolCall {
        pb::McpToolCall {
            args: None,
            result: Some(pb::McpToolResult {
                result: Some(pb::mcp_tool_result::Result::Success(pb::McpSuccess {
                    content: texts
                        .into_iter()
                        .map(|text| pb::McpToolResultContentItem {
                            content: Some(pb::mcp_tool_result_content_item::Content::Text(
                                pb::McpTextContent {
                                    text,
                                    output_location: None,
                                },
                            )),
                        })
                        .collect(),
                    is_error: false,
                    structured_content: None,
                })),
            }),
            description: None,
        }
    }

    #[test]
    fn truncate_text_never_exceeds_its_limit() {
        let content = "b".repeat(200);
        for limit in 1..=250 {
            let output = truncate_text("Grep", &content, limit);
            assert!(
                output.len() <= limit,
                "limit {limit} produced {} bytes",
                output.len()
            );
        }
    }

    #[test]
    fn truncate_text_terminates_when_the_notice_length_oscillates() {
        // `limit` values where the notice grows and shrinks with the digit count
        // of the reported byte count, so the fixed point is never reached.
        assert!(truncate_text("Grep", &"b".repeat(200), 78).len() <= 78);
        assert!(truncate_text("Grep", &"b".repeat(200), 170).len() <= 170);
        assert!(truncate_text("MCP text", &"b".repeat(500), 82).len() <= 82);
    }

    #[test]
    fn truncate_text_reports_the_actual_utf8_prefix_size() {
        let content = "😀".repeat(1_000);
        let output = truncate_text("Grep", &content, 81);
        let (kept, notice) = output
            .split_once("\n\n[truncated:")
            .expect("the truncation notice fits");
        assert!(
            notice.contains(&format!("showing {} of", kept.len())),
            "notice must report the actual UTF-8 prefix size: {output}"
        );
        assert!(output.len() <= 81);
    }

    #[test]
    fn mcp_total_text_truncation_always_adds_a_notice() {
        let mut tool = mcp_tool(vec!["a".repeat(MCP_TEXT_LIMIT - 8), "b".repeat(100)]);
        gate_mcp(&mut tool, None);
        let success = match tool.result.unwrap().result.unwrap() {
            pb::mcp_tool_result::Result::Success(success) => success,
            _ => panic!("expected MCP success"),
        };
        assert_eq!(success.content.len(), 3);
        assert!(is_mcp_notice(success.content.last().unwrap()));
    }

    #[test]
    fn grep_content_gate_survives_a_nearly_exhausted_byte_budget() {
        // 16 matches leave 16 bytes of the 32 KiB content budget, which is less
        // than the truncation notice for the 17th match.
        let mut matches = vec!["a".repeat(2047); 16];
        matches.push("b".repeat(100));
        let mut tool = grep_tool(matches);
        let mut content = String::new();
        tool_completion("Grep", &mut tool, &mut content);
    }

    #[test]
    fn grep_content_gate_terminates_on_an_oscillating_remaining_budget() {
        // The same path, tuned so the remaining budget lands on a `limit` where
        // the truncation notice length oscillates.
        let mut matches = vec!["a".repeat(2043); 15];
        matches.push("a".repeat(2045));
        matches.push("b".repeat(200));
        let mut tool = grep_tool(matches);
        let mut content = String::new();
        tool_completion("Grep", &mut tool, &mut content);
    }

    #[test]
    fn list_mcp_resources_reports_the_cap_it_actually_applied() {
        let resources = (0..MCP_RESOURCE_LIMIT + 50)
            .map(|index| pb::list_mcp_resources_exec_result::McpResource {
                uri: format!("mcp://resource/{index}"),
                ..Default::default()
            })
            .collect();
        let mut tool = pb::ListMcpResourcesToolCall {
            args: None,
            result: Some(pb::ListMcpResourcesExecResult {
                result: Some(pb::list_mcp_resources_exec_result::Result::Success(
                    pb::ListMcpResourcesSuccess { resources },
                )),
            }),
        };

        gate_mcp_resources(&mut tool);

        let pb::list_mcp_resources_exec_result::Result::Success(success) =
            tool.result.unwrap().result.unwrap()
        else {
            panic!("expected a successful result");
        };
        let notice = success.resources.last().unwrap();
        assert_eq!(notice.uri, "truncated:list-mcp-resources");
        assert_eq!(
            notice.description.as_deref(),
            Some(
                "[truncated: ListMcpResources result exceeded 200 resources; \
                 showing 200 of 250 resources]"
            )
        );
    }

    /// 派发按归一化名判定,别名拼写会一路执行到体积闸门;闸门必须给出同一个上限,
    /// 否则模型可见文本不受裁剪——WebFetch 的正文最多 5 MiB,Semble 结果是整份 JSON。
    #[test]
    fn an_aliased_tool_name_still_gets_the_canonical_result_limit() {
        let markdown = "x".repeat(64 * KIB);
        for name in ["WebFetch", "webfetch", "web_fetch", "Web-Fetch"] {
            let mut tool = pb::tool_call::Tool::WebFetchToolCall(pb::WebFetchToolCall {
                args: None,
                result: Some(pb::WebFetchResult {
                    result: Some(pb::web_fetch_result::Result::Success(pb::WebFetchSuccess {
                        url: "https://example.com".into(),
                        markdown: markdown.clone(),
                        output_location: None,
                    })),
                }),
            });
            let mut content = format!("<system_reminder>downloaded</system_reminder>\n{markdown}");
            tool_completion(name, &mut tool, &mut content);

            assert!(
                content.len() <= WEB_FETCH_LIMIT,
                "{name} 的模型可见文本没有被裁剪: {} 字节",
                content.len()
            );
            assert!(
                content.contains("[truncated: WebFetch"),
                "{name}: {content}"
            );
        }
    }

    /// Semble 走 MCP 卡片;别名拼写下结果同样要落到 32 KiB。
    #[test]
    fn an_aliased_semble_name_is_bounded_like_the_canonical_one() {
        let payload = serde_json::json!({"chunks": ["y".repeat(64 * KIB)]});
        for name in ["SembleSearch", "semblesearch", "Semble_Search"] {
            let mut tool = pb::tool_call::Tool::McpToolCall(pb::McpToolCall::default());
            let mut content = serde_json::to_string_pretty(&payload).unwrap();
            tool_completion(name, &mut tool, &mut content);

            assert!(
                content.len() <= MCP_TEXT_LIMIT,
                "{name} 的结果没有被裁剪: {} 字节",
                content.len()
            );
        }
    }

    /// 补丁式编辑的 4 KiB 档位同样按归一化名判定,不能只改上限表那一半。
    #[test]
    fn an_aliased_patch_edit_keeps_the_patch_limit() {
        let diff = "+".to_string() + &"z".repeat(16 * KIB);
        for name in ["StrReplace", "strreplace", "str_replace"] {
            let mut tool = pb::EditToolCall {
                args: None,
                result: Some(pb::EditResult {
                    result: Some(pb::edit_result::Result::Success(pb::EditSuccess {
                        diff_string: Some(diff.clone()),
                        ..Default::default()
                    })),
                }),
            };
            gate_edit(name, &mut tool, None);
            let Some(pb::edit_result::Result::Success(success)) = tool
                .result
                .as_ref()
                .and_then(|result| result.result.as_ref())
            else {
                panic!("expected EditSuccess")
            };
            assert!(
                success.diff_string.as_deref().unwrap_or_default().len() <= PATCH_EDIT_RESULT_LIMIT,
                "{name} 的 diff 没有走 4 KiB 档"
            );
        }
    }

    /// 别名拼写必须和规范名走同一条溢出路径:闸门按变体解析出 WebFetch,截断提示和
    /// 落盘文件名都用这个规范名,而不是模型的原始拼写。旧实现的溢出判定用原始名查表,
    /// `web_fetch` 查到 None,于是截断后没有路径可回读。
    #[test]
    fn an_aliased_tool_name_spills_the_result_the_gate_truncated() {
        let directory = tempfile::tempdir().unwrap();
        let markdown = "x".repeat(64 * KIB);
        for name in ["WebFetch", "webfetch", "web_fetch", "Web-Fetch"] {
            let mut tool = pb::tool_call::Tool::WebFetchToolCall(pb::WebFetchToolCall {
                args: None,
                result: Some(pb::WebFetchResult {
                    result: Some(pb::web_fetch_result::Result::Success(pb::WebFetchSuccess {
                        url: "https://example.com".into(),
                        markdown: markdown.clone(),
                        output_location: None,
                    })),
                }),
            });
            let mut content = format!("<system_reminder>downloaded</system_reminder>\n{markdown}");
            tool_completion_with_spill_in(name, &mut tool, &mut content, directory.path());

            assert!(
                content.len() <= WEB_FETCH_LIMIT,
                "{name}: {} 字节",
                content.len()
            );
            assert!(
                content.contains("[truncated: WebFetch"),
                "{name}: {content}"
            );
            assert!(
                content.contains("full result stored at"),
                "{name} 的截断提示没有溢出路径: {content}"
            );
        }
        let files: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(files.len(), 1, "the spilled full result is on disk");
        let file_name = files[0].file_name().to_string_lossy().to_string();
        assert!(
            file_name.ends_with("-WebFetch.txt"),
            "文件名用规范名: {file_name}"
        );
    }

    /// GenerateImage 的 base64 正文没有 grep 价值:不落盘,提示里也不带路径。
    #[test]
    fn generate_image_base64_is_not_spilled() {
        let directory = tempfile::tempdir().unwrap();
        let mut tool =
            pb::tool_call::Tool::GenerateImageToolCall(pb::GenerateImageToolCall::default());
        let mut content = serde_json::json!({"image_data": "A".repeat(64 * KIB)}).to_string();

        tool_completion_with_spill_in("GenerateImage", &mut tool, &mut content, directory.path());

        assert!(content.contains("base64 image data omitted from replay"));
        assert!(!content.contains("full result stored at"), "{content}");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn replay_name_resolves_aliases_from_the_decoded_variant() {
        let fetch = pb::tool_call::Tool::WebFetchToolCall(pb::WebFetchToolCall::default());
        for name in ["WebFetch", "webfetch", "web_fetch", "Web-Fetch"] {
            assert_eq!(replay_name(name, &fetch), "WebFetch");
        }
        let patch = pb::tool_call::Tool::EditToolCall(pb::EditToolCall::default());
        assert_eq!(replay_name("str_replace", &patch), "StrReplace");
        let shell = pb::tool_call::Tool::ShellToolCall(pb::ShellToolCall::default());
        assert_eq!(replay_name("sh", &shell), "Shell");
    }

    #[test]
    fn dynamic_mcp_results_are_bounded_and_spilled_while_compat_placeholders_stay_intact() {
        let directory = tempfile::tempdir().unwrap();
        let mut dynamic_mcp = pb::tool_call::Tool::McpToolCall(pb::McpToolCall {
            args: Some(pb::McpArgs {
                name: "playwright-browser_snapshot".into(),
                provider_identifier: "playwright".into(),
                tool_name: "browser_snapshot".into(),
                server_identifier: "playwright".into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        let mut large = "snapshot ".repeat(8 * KIB);
        tool_completion_with_spill_in(
            "mcp_playwright_browser_snapshot",
            &mut dynamic_mcp,
            &mut large,
            directory.path(),
        );
        assert!(large.len() <= MCP_TEXT_LIMIT, "len={}", large.len());
        assert!(large.contains("[truncated: CallMcpTool"), "{large}");
        assert!(large.contains("full result stored at"), "{large}");

        let compat = pb::tool_call::Tool::McpToolCall(pb::McpToolCall {
            args: Some(pb::McpArgs {
                provider_identifier: "cursor-byok-compat".into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(replay_name("AwaitShell", &compat), "");
    }

    #[test]
    fn context_window_tiers_scale_tool_payload_and_replay_gates() {
        let directory = tempfile::tempdir().unwrap();

        // 1. Read: 40 KiB triggers 32 KiB compact limit at <=64K, passes at None (64K default) and >=400K.
        let read_body = "R".repeat(40 * KIB);
        let read_tool = || {
            pb::tool_call::Tool::ReadToolCall(pb::ReadToolCall {
                result: Some(pb::ReadToolResult {
                    result: Some(pb::read_tool_result::Result::Success(pb::ReadToolSuccess {
                        output: Some(pb::read_tool_success::Output::Content(read_body.clone())),
                        ..Default::default()
                    })),
                }),
                ..Default::default()
            })
        };
        let mut small_read = read_tool();
        let mut small_read_content = read_body.clone();
        tool_completion_with_spill_in_for_window(
            "Read",
            &mut small_read,
            &mut small_read_content,
            directory.path(),
            Some(64_000),
        );
        assert!(small_read_content.len() <= 32 * KIB);
        assert!(small_read_content.contains("full result stored at"));
        let pb::tool_call::Tool::ReadToolCall(small_read) = small_read else {
            unreachable!();
        };
        let Some(pb::read_tool_result::Result::Success(small_read_success)) =
            small_read.result.and_then(|r| r.result)
        else {
            unreachable!();
        };
        assert!(small_read_success.exceeded_limit);

        let mut default_read = read_tool();
        let mut default_read_content = read_body.clone();
        tool_completion_with_spill_in_for_window(
            "Read",
            &mut default_read,
            &mut default_read_content,
            directory.path(),
            None,
        );
        assert_eq!(default_read_content, read_body);

        // 2. WebFetch: 50 KiB truncates at None (32 KiB) and fits at >=400K (64 KiB).
        let fetch_body = "W".repeat(50 * KIB);
        let fetch_tool = || {
            pb::tool_call::Tool::WebFetchToolCall(pb::WebFetchToolCall {
                result: Some(pb::WebFetchResult {
                    result: Some(pb::web_fetch_result::Result::Success(pb::WebFetchSuccess {
                        markdown: fetch_body.clone(),
                        ..Default::default()
                    })),
                }),
                ..Default::default()
            })
        };
        let mut default_fetch = fetch_tool();
        let mut default_fetch_content = fetch_body.clone();
        tool_completion_with_spill_in_for_window(
            "WebFetch",
            &mut default_fetch,
            &mut default_fetch_content,
            directory.path(),
            None,
        );
        assert!(default_fetch_content.len() <= 32 * KIB);
        assert!(default_fetch_content.contains("[truncated: WebFetch"));

        let mut large_fetch = fetch_tool();
        let mut large_fetch_content = fetch_body.clone();
        tool_completion_with_spill_in_for_window(
            "WebFetch",
            &mut large_fetch,
            &mut large_fetch_content,
            directory.path(),
            Some(400_000),
        );
        assert_eq!(large_fetch_content, fetch_body);
        let pb::tool_call::Tool::WebFetchToolCall(large_fetch) = large_fetch else {
            unreachable!();
        };
        let Some(pb::web_fetch_result::Result::Success(large_fetch_success)) =
            large_fetch.result.and_then(|r| r.result)
        else {
            unreachable!();
        };
        assert_eq!(large_fetch_success.markdown, fetch_body);

        // 3. StrReplace: 6 KiB truncates at <=64K / None (4 KiB) and fits at >=400K (8 KiB).
        let patch_diff = "D".repeat(6 * KIB);
        let edit_tool = || {
            pb::tool_call::Tool::EditToolCall(pb::EditToolCall {
                result: Some(pb::EditResult {
                    result: Some(pb::edit_result::Result::Success(pb::EditSuccess {
                        diff_string: Some(patch_diff.clone()),
                        ..Default::default()
                    })),
                }),
                ..Default::default()
            })
        };
        let mut default_edit = edit_tool();
        let mut default_edit_content = patch_diff.clone();
        tool_completion_with_spill_in_for_window(
            "StrReplace",
            &mut default_edit,
            &mut default_edit_content,
            directory.path(),
            Some(64_000),
        );
        assert!(default_edit_content.len() <= 4 * KIB);
        assert!(default_edit_content.contains("[truncated: StrReplace"));

        let mut large_edit = edit_tool();
        let mut large_edit_content = patch_diff.clone();
        tool_completion_with_spill_in_for_window(
            "StrReplace",
            &mut large_edit,
            &mut large_edit_content,
            directory.path(),
            Some(400_000),
        );
        assert_eq!(large_edit_content, patch_diff);
        let pb::tool_call::Tool::EditToolCall(large_edit) = large_edit else {
            unreachable!();
        };
        let Some(pb::edit_result::Result::Success(large_edit_success)) =
            large_edit.result.and_then(|r| r.result)
        else {
            unreachable!();
        };
        assert_eq!(
            large_edit_success.diff_string.as_deref(),
            Some(patch_diff.as_str())
        );
    }
}
