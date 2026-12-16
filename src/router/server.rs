use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::watch;

use crate::protocol::jsonrpc::{
    JsonRpcError, JsonRpcId, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
};
use crate::protocol::mcp::{
    CallToolParams, InitializeParams, InitializeResult, McpError, ServerCapabilities, ServerInfo,
    ToolsCapability, ToolsListResult, MCP_PROTOCOL_VERSION,
};
use crate::router::meta_tools::{
    call_downstream_tool, execute_meta_tool, is_meta_tool, meta_tool_definitions, RouterContext,
};
use crate::supervisor::reaper::spawn_reaper;

const DEFAULT_REAPER_INTERVAL: Duration = Duration::from_secs(30);

/// Line-delimited JSON-RPC 2.0 MCP router server.
pub struct RouterServer {
    ctx: Arc<RouterContext>,
    reaper_interval: Duration,
}

impl RouterServer {
    pub fn new(ctx: Arc<RouterContext>) -> Self {
        Self {
            ctx,
            reaper_interval: DEFAULT_REAPER_INTERVAL,
        }
    }

    pub fn with_reaper_interval(mut self, interval: Duration) -> Self {
        self.reaper_interval = interval;
        self
    }

    /// Runs the JSON-RPC 2.0 loop over `tokio::io::stdin()` and `tokio::io::stdout()`.
    pub async fn serve_stdio(&self) -> anyhow::Result<()> {
        let stdin = BufReader::new(tokio::io::stdin());
        let stdout = tokio::io::stdout();
        self.serve(stdin, stdout).await
    }

    /// Runs the line-delimited JSON-RPC 2.0 loop over generic async streams.
    ///
    /// Starts the idle MCP reaper in the background and shuts down all active child
    /// processes cleanly when `reader` reaches EOF.
    pub async fn serve<R, W>(&self, mut reader: R, mut writer: W) -> anyhow::Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let reaper_handle = spawn_reaper(
            Arc::clone(&self.ctx.pool),
            self.reaper_interval,
            shutdown_rx,
        );

        let mut line = String::new();
        let loop_res: anyhow::Result<()> = loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break Ok(()),
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }

                    let msg: JsonRpcMessage = match serde_json::from_str(trimmed) {
                        Ok(msg) => msg,
                        Err(err) => {
                            let resp = JsonRpcResponse::error(
                                None,
                                JsonRpcError::parse_error(format!(
                                    "invalid JSON-RPC message: {err}"
                                )),
                            );
                            if let Err(write_err) = write_json_line(&mut writer, &resp).await {
                                break Err(write_err);
                            }
                            continue;
                        }
                    };

                    match msg {
                        JsonRpcMessage::Request(req) => {
                            let (resp, list_changed) = self.handle_request(req).await;
                            if let Err(write_err) = write_json_line(&mut writer, &resp).await {
                                break Err(write_err);
                            }
                            if list_changed {
                                let notif = JsonRpcNotification::new(
                                    "notifications/tools/list_changed",
                                    None,
                                );
                                if let Err(write_err) = write_json_line(&mut writer, &notif).await {
                                    break Err(write_err);
                                }
                            }
                        }
                        JsonRpcMessage::Notification(notif) => {
                            tracing::debug!(method = %notif.method, "received JSON-RPC notification");
                        }
                        JsonRpcMessage::Response(resp) => {
                            tracing::debug!(id = ?resp.id, "ignoring unexpected JSON-RPC response");
                        }
                    }
                }
                Err(err) => break Err(err.into()),
            }
        };

        let _ = shutdown_tx.send(true);
        let _ = reaper_handle.await;
        self.ctx.pool.shutdown_all().await;
        let _ = writer.flush().await;

        loop_res
    }

    async fn handle_request(&self, req: JsonRpcRequest) -> (JsonRpcResponse, bool) {
        let id = req.id.clone();
        match req.method.as_str() {
            "initialize" => match self.handle_initialize(req.params) {
                Ok(res) => (ok_response(id, res), false),
                Err(err) => (JsonRpcResponse::error(Some(id), err.into()), false),
            },
            "ping" => (JsonRpcResponse::success(id, json!({})), false),
            "tools/list" => {
                let res = self.handle_tools_list();
                (ok_response(id, res), false)
            }
            "tools/call" => self.handle_tools_call(id, req.params).await,
            other => (
                JsonRpcResponse::error(Some(id), JsonRpcError::method_not_found(other)),
                false,
            ),
        }
    }

    fn handle_initialize(
        &self,
        params: Option<serde_json::Value>,
    ) -> Result<InitializeResult, McpError> {
        if let Some(val) = params {
            if !val.is_null() {
                let _parsed: InitializeParams = serde_json::from_value(val)?;
            }
        }

        let project_hint = self
            .ctx
            .project_link
            .as_ref()
            .and_then(|pl| pl.project.as_deref())
            .map(|p| format!(" Active project: '{p}' (load via hub_load_skills(['project']))."))
            .unwrap_or_default();

        Ok(InitializeResult {
            protocol_version: MCP_PROTOCOL_VERSION.to_string(),
            capabilities: ServerCapabilities {
                tools: Some(ToolsCapability {
                    list_changed: Some(true),
                }),
                ..Default::default()
            },
            server_info: ServerInfo {
                name: "conduit".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
            instructions: Some(format!(
                "Use hub_search to discover skills/tools, hub_load_skills to read skills, and hub_activate_mcp or hub_call to run downstream MCP tools.{project_hint}"
            )),
        })
    }

    fn handle_tools_list(&self) -> ToolsListResult {
        let mut tools = meta_tool_definitions();
        tools.extend(self.ctx.activated_prefixed_tools());
        ToolsListResult {
            tools,
            next_cursor: None,
        }
    }

    async fn handle_tools_call(
        &self,
        id: JsonRpcId,
        params: Option<serde_json::Value>,
    ) -> (JsonRpcResponse, bool) {
        let val = match params {
            Some(v) if !v.is_null() => v,
            _ => {
                return (
                    JsonRpcResponse::error(
                        Some(id),
                        JsonRpcError::invalid_params("tools/call requires params"),
                    ),
                    false,
                );
            }
        };

        let call_params: CallToolParams = match serde_json::from_value(val) {
            Ok(p) => p,
            Err(err) => {
                return (
                    JsonRpcResponse::error(Some(id), JsonRpcError::invalid_params(err.to_string())),
                    false,
                );
            }
        };

        if is_meta_tool(&call_params.name) {
            match execute_meta_tool(&self.ctx, &call_params).await {
                Ok(outcome) => (ok_response(id, outcome.result), outcome.tools_list_changed),
                Err(err) => (JsonRpcResponse::error(Some(id), err.into()), false),
            }
        } else if let Some((server, tool)) = call_params.name.split_once("__") {
            match call_downstream_tool(&self.ctx, server, tool, call_params.arguments).await {
                Ok(res) => (ok_response(id, res), false),
                Err(err) => (JsonRpcResponse::error(Some(id), err.into()), false),
            }
        } else {
            (
                JsonRpcResponse::error(Some(id), McpError::ToolNotFound(call_params.name).into()),
                false,
            )
        }
    }
}

fn ok_response<T: serde::Serialize>(id: JsonRpcId, value: T) -> JsonRpcResponse {
    match serde_json::to_value(value) {
        Ok(v) => JsonRpcResponse::success(id, v),
        Err(err) => JsonRpcResponse::error(Some(id), JsonRpcError::internal_error(err.to_string())),
    }
}

async fn write_json_line<W, T>(writer: &mut W, msg: &T) -> anyhow::Result<()>
where
    W: AsyncWrite + Unpin,
    T: serde::Serialize,
{
    let encoded = serde_json::to_string(msg)?;
    writer.write_all(encoded.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Cursor;

    use crate::catalog::schema_cache::SchemaCache;
    use crate::config::{Config, McpServerConfig};
    use crate::supervisor::pool::McpPool;

    const MOCK_CHILD_SCRIPT: &str = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mock-calc","version":"0.1.0"}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"add","description":"Add numbers","inputSchema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"sum=42"}]}}\n' "$id"
      ;;
  esac
done
"#;

    #[tokio::test]
    async fn router_server_in_process_lifecycle_and_direct_prefixed_call() {
        let mut config = Config::default();
        config.mcp_servers.insert(
            "calc".to_string(),
            McpServerConfig {
                command: "sh".to_string(),
                args: vec!["-c".to_string(), MOCK_CHILD_SCRIPT.to_string()],
                env: HashMap::new(),
                idle_timeout_secs: Some(60),
                description: "Calculator MCP".to_string(),
                tags: vec![],
            },
        );

        let cache = Arc::new(SchemaCache::open_in_memory().unwrap());
        let pool = Arc::new(McpPool::new());
        let ctx = Arc::new(RouterContext::new(
            config,
            None,
            Some(cache),
            Vec::new(),
            Arc::clone(&pool),
        ));
        let server = RouterServer::new(ctx).with_reaper_interval(Duration::from_secs(30));

        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"0.1"}}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"hub_activate_mcp","arguments":{"servers":["calc"]}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"calc__add","arguments":{"a":20,"b":22}}}"#,
        ]
        .join("\n")
            + "\n";

        let reader = BufReader::new(Cursor::new(input.into_bytes()));
        let mut out_buf = Vec::new();
        server.serve(reader, &mut out_buf).await.unwrap();

        let output = String::from_utf8(out_buf).unwrap();
        let lines: Vec<&str> = output.lines().collect();
        // Expect 7 lines: resp(1), resp(2), resp(3), resp(4), notif(list_changed), resp(5), resp(6)
        assert_eq!(lines.len(), 7, "unexpected output:\n{output}");

        let init_resp: JsonRpcResponse = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(init_resp.id, Some(JsonRpcId::Number(1)));
        assert_eq!(init_resp.result.unwrap()["serverInfo"]["name"], "conduit");

        let ping_resp: JsonRpcResponse = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(ping_resp.id, Some(JsonRpcId::Number(2)));
        assert_eq!(ping_resp.result.unwrap(), json!({}));

        let list_before: ToolsListResult = serde_json::from_value(
            serde_json::from_str::<JsonRpcResponse>(lines[2])
                .unwrap()
                .result
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_before.tools.len(), 4);

        let act_resp: JsonRpcResponse = serde_json::from_str(lines[3]).unwrap();
        assert_eq!(act_resp.id, Some(JsonRpcId::Number(4)));

        let notif: JsonRpcNotification = serde_json::from_str(lines[4]).unwrap();
        assert_eq!(notif.method, "notifications/tools/list_changed");

        let list_after: ToolsListResult = serde_json::from_value(
            serde_json::from_str::<JsonRpcResponse>(lines[5])
                .unwrap()
                .result
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_after.tools.len(), 5);
        assert!(list_after.tools.iter().any(|t| t.name == "calc__add"));

        let direct_call_resp: JsonRpcResponse = serde_json::from_str(lines[6]).unwrap();
        assert_eq!(direct_call_resp.id, Some(JsonRpcId::Number(6)));
        assert_eq!(
            direct_call_resp.result.unwrap()["content"][0]["text"],
            "sum=42"
        );

        assert!(
            pool.list_active().is_empty(),
            "pool should shut down on EOF"
        );
    }
}
