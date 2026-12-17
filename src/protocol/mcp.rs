use std::collections::{BTreeMap, HashMap};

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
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

/// Behavioral hints describing an MCP tool's side-effect profile.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolAnnotations {
    #[serde(
        rename = "readOnlyHint",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub read_only_hint: Option<bool>,
    #[serde(
        rename = "destructiveHint",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub destructive_hint: Option<bool>,
    #[serde(
        rename = "idempotentHint",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub idempotent_hint: Option<bool>,
    #[serde(
        rename = "openWorldHint",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub open_world_hint: Option<bool>,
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
    pub annotations: Option<ToolAnnotations>,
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

pub type ContentItem = ToolContent;

/// Metadata describing an MCP resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub uri: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// Result returned by `resources/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListResourcesResult {
    pub resources: Vec<Resource>,
}

/// Parameters for `resources/read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResourceParams {
    pub uri: String,
}

/// Contents of an MCP resource returned by `resources/read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceContents {
    pub uri: String,
    #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<String>,
}

/// Result returned by `resources/read`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResourceResult {
    pub contents: Vec<ResourceContents>,
}

/// Argument definition for an MCP prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptArgument {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
}

/// Metadata describing an MCP prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompt {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Vec<PromptArgument>>,
}

/// Result returned by `prompts/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListPromptsResult {
    pub prompts: Vec<Prompt>,
}

/// Parameters for `prompts/get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetPromptParams {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<BTreeMap<String, String>>,
}

/// Message returned inside `GetPromptResult`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptMessage {
    pub role: String,
    pub content: ContentItem,
}

/// Result returned by `prompts/get`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetPromptResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub messages: Vec<PromptMessage>,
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

        let annotated_json = json!({
            "name": "delete_file",
            "inputSchema": { "type": "object" },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false
            }
        });
        let annotated: Tool = serde_json::from_value(annotated_json).unwrap();
        assert_eq!(
            annotated.annotations,
            Some(ToolAnnotations {
                read_only_hint: Some(false),
                destructive_hint: Some(true),
                idempotent_hint: Some(false),
                open_world_hint: Some(false),
            })
        );
        let serialized_annotated = serde_json::to_value(&annotated).unwrap();
        assert_eq!(serialized_annotated["annotations"]["destructiveHint"], true);
        assert_eq!(serialized_annotated["annotations"]["readOnlyHint"], false);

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

    #[test]
    fn resources_and_prompts_roundtrip() {
        let caps_json = json!({
            "tools": { "listChanged": true },
            "resources": { "subscribe": false },
            "prompts": { "listChanged": true }
        });
        let caps: ServerCapabilities = serde_json::from_value(caps_json).unwrap();
        assert!(caps.resources.is_some());
        assert!(caps.prompts.is_some());

        let list_res = ListResourcesResult {
            resources: vec![Resource {
                uri: "file:///README.md".to_string(),
                name: "README".to_string(),
                description: Some("Project readme".to_string()),
                mime_type: Some("text/markdown".to_string()),
            }],
        };
        let list_res_val = serde_json::to_value(&list_res).unwrap();
        assert_eq!(list_res_val["resources"][0]["mimeType"], "text/markdown");
        assert_eq!(
            serde_json::from_value::<ListResourcesResult>(list_res_val).unwrap(),
            list_res
        );

        let read_params: ReadResourceParams =
            serde_json::from_value(json!({ "uri": "file:///README.md" })).unwrap();
        assert_eq!(read_params.uri, "file:///README.md");

        let read_res = ReadResourceResult {
            contents: vec![ResourceContents {
                uri: "file:///README.md".to_string(),
                mime_type: Some("text/markdown".to_string()),
                text: Some("# Conduit".to_string()),
                blob: None,
            }],
        };
        let read_res_val = serde_json::to_value(&read_res).unwrap();
        assert!(read_res_val["contents"][0].get("blob").is_none());
        assert_eq!(
            serde_json::from_value::<ReadResourceResult>(read_res_val).unwrap(),
            read_res
        );

        let list_prompts = ListPromptsResult {
            prompts: vec![Prompt {
                name: "summarize".to_string(),
                description: Some("Summarize text".to_string()),
                arguments: Some(vec![PromptArgument {
                    name: "topic".to_string(),
                    description: None,
                    required: Some(true),
                }]),
            }],
        };
        let list_prompts_val = serde_json::to_value(&list_prompts).unwrap();
        assert!(list_prompts_val["prompts"][0]["arguments"][0]
            .get("description")
            .is_none());
        assert_eq!(
            serde_json::from_value::<ListPromptsResult>(list_prompts_val).unwrap(),
            list_prompts
        );

        let get_params = GetPromptParams {
            name: "summarize".to_string(),
            arguments: Some(BTreeMap::from([("topic".to_string(), "rust".to_string())])),
        };
        let get_params_val = serde_json::to_value(&get_params).unwrap();
        assert_eq!(
            serde_json::from_value::<GetPromptParams>(get_params_val).unwrap(),
            get_params
        );

        let get_res = GetPromptResult {
            description: Some("Prompt output".to_string()),
            messages: vec![PromptMessage {
                role: "user".to_string(),
                content: ContentItem::Text {
                    text: "Summarize rust".to_string(),
                },
            }],
        };
        let get_res_val = serde_json::to_value(&get_res).unwrap();
        assert_eq!(get_res_val["messages"][0]["content"]["type"], "text");
        assert_eq!(
            serde_json::from_value::<GetPromptResult>(get_res_val).unwrap(),
            get_res
        );
    }
}
