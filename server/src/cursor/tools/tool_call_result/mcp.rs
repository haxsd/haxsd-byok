//! Converts MCP completions into Tool results.
//! Canonical failures produced before an MCP request reaches the Cursor client.

use crate::{
    cursor::{protocol::proto::agent::v1 as pb, tools::codec},
    model::{ToolCall, ToolResult},
    Result,
};

use super::{now_ms, ToolCompletion};

pub(crate) fn failure(call: &ToolCall, error: String) -> Result<ToolCompletion> {
    let server = crate::cursor::tools::mcp_meta::server_identifier(call).unwrap_or_default();
    let tool_name = crate::cursor::tools::mcp_meta::tool_name(call).unwrap_or_default();
    let arguments = crate::cursor::tools::mcp_meta::arguments_object(call)
        .map(|object| codec::json_object_to_prost(&object))
        .unwrap_or_default();
    Ok(ToolCompletion::new(
        call,
        now_ms(),
        ToolResult {
            call_id: call.call_id.clone(),
            content: error.clone(),
            is_error: true,
            image: None,
        },
        pb::tool_call::Tool::McpToolCall(pb::McpToolCall {
            args: Some(pb::McpArgs {
                name: format!("{server}-{tool_name}"),
                args: arguments,
                tool_call_id: call.call_id.clone(),
                provider_identifier: server.into(),
                tool_name: tool_name.into(),
                server_identifier: server.into(),
                ..Default::default()
            }),
            result: Some(pb::McpToolResult {
                result: Some(pb::mcp_tool_result::Result::Error(pb::McpToolError {
                    error,
                    read_tool_def_reminder: String::new(),
                })),
            }),
            description: crate::cursor::tools::mcp_meta::description(call).map(str::to_string),
        }),
        None,
    ))
}
