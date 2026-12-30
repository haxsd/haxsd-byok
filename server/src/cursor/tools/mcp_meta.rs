//! Shared argument extraction for legacy MCP meta-tools and dynamic-namespace tools.
use serde_json::{Map, Value};

use crate::{cursor::protocol::proto::agent::v1 as pb, model::ToolCall, Error, Result};

pub(crate) fn is_call_tool(name: &str) -> bool {
    matches!(normalized(name).as_str(), "callmcptool" | "calldynamictool")
}

pub(crate) fn is_get_tools(name: &str) -> bool {
    matches!(normalized(name).as_str(), "getmcptools" | "getdynamictools")
}

pub(crate) fn is_dynamic_name(name: &str) -> bool {
    matches!(
        normalized(name).as_str(),
        "calldynamictool" | "getdynamictools"
    )
}

pub(crate) fn is_mcp_auth(call: &ToolCall) -> bool {
    is_call_tool(&call.name) && tool_name(call).is_some_and(|tool| normalized(tool) == "mcpauth")
}

/// Matches official Grok Build `isCursorDynamicToolsNamespace`: `cursor` and
/// `cursor.<segment>` are reserved; hyphenated MCP servers such as
/// `cursor-ide-browser` / `cursor-browser-extension` remain routable.
pub(crate) fn is_reserved_cursor_namespace(server: &str) -> bool {
    let lower = server.trim().to_ascii_lowercase();
    lower == "cursor" || lower.starts_with("cursor.")
}

pub(crate) fn server_identifier(call: &ToolCall) -> Option<&str> {
    let keys: [&str; 2] = if is_dynamic_name(&call.name) {
        ["namespace", "server"]
    } else {
        ["server", "namespace"]
    };
    keys.into_iter().find_map(|key| argument_string(call, key))
}

pub(crate) fn required_server(call: &ToolCall) -> Result<&str> {
    server_identifier(call).ok_or_else(|| {
        let field = if is_dynamic_name(&call.name) {
            "namespace"
        } else {
            "server"
        };
        Error::Protocol(format!("{} is missing {field}", call.name))
    })
}

pub(crate) fn tool_name(call: &ToolCall) -> Option<&str> {
    argument_string(call, "toolName")
}

pub(crate) fn required_tool_name(call: &ToolCall) -> Result<&str> {
    tool_name(call).ok_or_else(|| Error::Protocol(format!("{} is missing toolName", call.name)))
}

pub(crate) fn description(call: &ToolCall) -> Option<&str> {
    call.arguments
        .get("description")
        .and_then(Value::as_str)
        .or_else(|| {
            mcp_details(call)
                .and_then(|details| details.get("description"))
                .and_then(Value::as_str)
        })
}

pub(crate) fn arguments_object(call: &ToolCall) -> Option<Map<String, Value>> {
    match call.arguments.get("arguments") {
        Some(Value::Object(map)) => Some(map.clone()),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Some(Map::new());
            }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(Value::Object(map)) => Some(map),
                _ => None,
            }
        }
        _ => None,
    }
}

pub(crate) fn smart_mode_approval(call: &ToolCall) -> Result<Option<pb::SmartModeApproval>> {
    let details = mcp_details(call);
    let requested = call
        .arguments
        .get("requestSmartModeApproval")
        .and_then(Value::as_bool)
        .or_else(|| {
            details
                .and_then(|map| map.get("requestSmartModeApproval"))
                .and_then(Value::as_bool)
        });
    let reason = call
        .arguments
        .get("smartModeBlockReason")
        .and_then(Value::as_str)
        .or_else(|| {
            details
                .and_then(|map| map.get("smartModeBlockReason"))
                .and_then(Value::as_str)
        });
    smart_mode_approval_from_parts(call, requested, reason)
}

pub(crate) fn smart_mode_approval_from_parts(
    call: &ToolCall,
    requested: Option<bool>,
    reason: Option<&str>,
) -> Result<Option<pb::SmartModeApproval>> {
    if !requested.unwrap_or(false) {
        return Ok(None);
    }
    let reason = reason
        .ok_or_else(|| Error::Protocol(format!("{} requires smartModeBlockReason", call.name)))?;
    Ok(Some(pb::SmartModeApproval {
        request_id: call.call_id.clone(),
        reason: reason.to_string(),
    }))
}

pub(crate) fn reserved_cursor_namespace_error(
    call: &ToolCall,
    namespace: &str,
    tool_name: Option<&str>,
) -> String {
    if is_dynamic_name(&call.name) {
        if is_get_tools(&call.name) {
            return format!(
                "Namespace \"{namespace}\" is reserved for Cursor built-in tools, which are already advertised directly in the current tool list rather than under the dynamic namespace. Call built-in tools directly instead of using GetDynamicTools; to inspect MCP servers, pass a concrete MCP server identifier (for example \"cursor-ide-browser\") or omit \"namespace\"."
            );
        }
        let target = tool_name.unwrap_or("the requested tool");
        format!(
            "Tool \"{target}\" under reserved namespace \"{namespace}\" is not routed through dynamic tools because Cursor built-in tools are advertised directly in the current tool list. Call the matching built-in tool directly (for example Shell, Read, Write, or Grep) instead of CallDynamicTool."
        )
    } else {
        format!(
            "MCP descriptor not found for {namespace}/{}. Built-in tools are advertised directly in the current tool list; call the matching built-in tool directly.",
            tool_name.unwrap_or("")
        )
    }
}

fn mcp_details(call: &ToolCall) -> Option<&Map<String, Value>> {
    call.arguments.get("mcpDetails").and_then(Value::as_object)
}

fn argument_string<'a>(call: &'a ToolCall, key: &str) -> Option<&'a str> {
    call.arguments
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn normalized(name: &str) -> String {
    name.chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}
