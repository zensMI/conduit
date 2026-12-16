use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use super::jsonrpc::{JsonRpcError, INTERNAL_ERROR, INVALID_PARAMS, METHOD_NOT_FOUND};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Client capabilities advertised in `initialize`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientCapabilities {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roots: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sampling: Option<Value>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

/// Server or client implementation metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

pub type ClientInfo = ServerInfo;

/// Parameters for the MCP `initialize` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeParams {
    #[serde(rename = "protocolVersion")]
    pub protocol_version: String,
    #[serde(default)]
    pub capabilities: ClientCapabilities,
    #[serde(rename = "clientInfo")]
    pub client_info: ClientInfo,
}

/// Capabilities exposed by an MCP server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerCapabilities {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolsCapability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logging: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompts: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<Value>,
}

/// Tool capability flags.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsCapability {
    #[serde(rename = "listChanged", skip_serializing_if = "Option::is_none")]
    pub list_changed: Option<bool>,
}

/// Result returned by the MCP `initialize` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeResult {
    #[serde(rename = "protocolVersion")]
    pub protocol_version: String,
    pub capabilities: ServerCapabilities,
    #[serde(rename = "serverInfo")]
    pub server_info: ServerInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// Metadata describing an MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
}

/// Result returned by `tools/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolsListResult {
    pub tools: Vec<Tool>,
    #[serde(
        rename = "nextCursor",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub next_cursor: Option<String>,
}

/// Parameters for `tools/call`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallToolParams {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
}

/// Content item returned in `CallToolResult`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ToolContent {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    #[serde(rename = "resource")]
    Resource { resource: Value },
}

/// Result returned by `tools/call`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallToolResult {
    pub content: Vec<ToolContent>,
    #[serde(rename = "isError", default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

impl CallToolResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent::Text { text: text.into() }],
            is_error: None,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent::Text {
                text: message.into(),
            }],
            is_error: Some(true),
        }
    }
}

/// Errors produced at the MCP protocol layer.
#[derive(Debug, Error)]
pub enum McpError {
    #[error("unsupported protocol version: {0}")]
    InvalidProtocolVersion(String),
    #[error("method not found: {0}")]
    MethodNotFound(String),
    #[error("invalid params: {0}")]
    InvalidParams(String),
    #[error("tool not found: {0}")]
    ToolNotFound(String),
    #[error("server error ({code}): {message}")]
    ServerError { code: i64, message: String },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

impl From<McpError> for JsonRpcError {
    fn from(err: McpError) -> Self {
        match err {
            McpError::InvalidProtocolVersion(v) => {
                JsonRpcError::invalid_params(format!("unsupported protocol version: {v}"))
            }
            McpError::MethodNotFound(m) => {
                JsonRpcError::new(METHOD_NOT_FOUND, format!("method not found: {m}"))
            }
            McpError::InvalidParams(msg) => JsonRpcError::new(INVALID_PARAMS, msg),
            McpError::ToolNotFound(name) => {
                JsonRpcError::invalid_params(format!("unknown tool: {name}"))
            }
            McpError::ServerError { code, message } => JsonRpcError::new(code, message),
            McpError::Transport(msg) => JsonRpcError::new(INTERNAL_ERROR, msg),
            McpError::Serialization(e) => JsonRpcError::invalid_params(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn initialize_roundtrip() {
        let raw = json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "roots": { "listChanged": true }
            },
            "clientInfo": {
                "name": "claude-code",
                "version": "1.0.0"
            }
        });

        let params: InitializeParams = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(params.protocol_version, "2024-11-05");
        assert_eq!(params.client_info.name, "claude-code");
        assert!(params.capabilities.roots.is_some());

        let result = InitializeResult {
            protocol_version: MCP_PROTOCOL_VERSION.to_string(),
            capabilities: ServerCapabilities {
                tools: Some(ToolsCapability {
                    list_changed: Some(false),
                }),
                ..Default::default()
            },
            server_info: ServerInfo {
                name: "conduit".to_string(),
                version: "0.1.0".to_string(),
            },
            instructions: Some("Use search to discover tools".to_string()),
        };

        let val = serde_json::to_value(&result).unwrap();
        assert_eq!(val["protocolVersion"], "2024-11-05");
        assert_eq!(val["capabilities"]["tools"]["listChanged"], false);
        assert_eq!(val["serverInfo"]["name"], "conduit");
        let back: InitializeResult = serde_json::from_value(val).unwrap();
        assert_eq!(back, result);
    }

    #[test]
    fn tools_list_and_call_roundtrip() {
        let list = ToolsListResult {
            tools: vec![Tool {
                name: "search".to_string(),
                description: Some("Search catalog".to_string()),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" }
                    },
                    "required": ["query"]
                }),
                annotations: None,
            }],
            next_cursor: None,
        };

        let list_json = serde_json::to_value(&list).unwrap();
        assert!(list_json.get("nextCursor").is_none());
        let parsed_list: ToolsListResult = serde_json::from_value(list_json).unwrap();
        assert_eq!(parsed_list, list);

        let call_json = json!({
            "name": "search",
            "arguments": { "query": "github" }
        });
        let call_params: CallToolParams = serde_json::from_value(call_json).unwrap();
        assert_eq!(call_params.name, "search");
        assert_eq!(
            call_params.arguments.as_ref().unwrap()["query"],
            json!("github")
        );

        let res_ok = CallToolResult::text("ok");
        let res_err = CallToolResult::error("boom");
        assert_eq!(
            serde_json::to_value(&res_ok).unwrap(),
            json!({
                "content": [{ "type": "text", "text": "ok" }]
            })
        );
        assert_eq!(
            serde_json::to_value(&res_err).unwrap(),
            json!({
                "content": [{ "type": "text", "text": "boom" }],
                "isError": true
            })
        );

        let img = ToolContent::Image {
            data: "AAAA".to_string(),
            mime_type: "image/png".to_string(),
        };
        let img_val = serde_json::to_value(&img).unwrap();
        assert_eq!(img_val["type"], "image");
        assert_eq!(img_val["mimeType"], "image/png");
        assert_eq!(serde_json::from_value::<ToolContent>(img_val).unwrap(), img);
    }

    #[test]
    fn mcp_error_converts_to_jsonrpc_error() {
        let rpc: JsonRpcError = McpError::MethodNotFound("foo/bar".into()).into();
        assert_eq!(rpc.code, METHOD_NOT_FOUND);
        assert!(rpc.message.contains("foo/bar"));

        let rpc_tool: JsonRpcError = McpError::ToolNotFound("missing".into()).into();
        assert_eq!(rpc_tool.code, INVALID_PARAMS);
    }
}
