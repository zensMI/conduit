use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::watch;

use crate::observability::SessionRecorder;
use crate::protocol::jsonrpc::{
    JsonRpcError, JsonRpcId, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
};
use crate::protocol::mcp::{
    CallToolParams, GetPromptParams, GetPromptResult, InitializeParams, InitializeResult,
    ListPromptsResult, ListResourcesResult, McpError, Prompt, ReadResourceParams,
    ReadResourceResult, ServerCapabilities, ServerInfo, ToolsCapability, ToolsListResult,
    MCP_PROTOCOL_VERSION,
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
    recorder: Option<Arc<SessionRecorder>>,
}

impl RouterServer {
    pub fn new(ctx: Arc<RouterContext>) -> Self {
        Self {
            ctx,
            reaper_interval: DEFAULT_REAPER_INTERVAL,
            recorder: None,
        }
    }

    pub fn with_reaper_interval(mut self, interval: Duration) -> Self {
        self.reaper_interval = interval;
        self
    }

    /// Attaches a [`SessionRecorder`] to capture inbound and outbound JSON-RPC messages.
    pub fn with_recorder(mut self, recorder: Arc<SessionRecorder>) -> Self {
        self.recorder = Some(recorder);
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
                        Ok(msg) => {
                            if let Some(rec) = &self.recorder {
                                if let Ok(val) = serde_json::to_value(&msg) {
                                    if let Err(err) = rec.record_in(&val) {
                                        tracing::warn!(error = %err, "failed to record inbound JSON-RPC message");
                                    }
                                }
                            }
                            msg
                        }
                        Err(err) => {
                            let resp = JsonRpcResponse::error(
                                None,
                                JsonRpcError::parse_error(format!(
                                    "invalid JSON-RPC message: {err}"
                                )),
                            );
                            if let Err(write_err) =
                                write_json_line(&mut writer, &resp, self.recorder.as_deref()).await
                            {
                                break Err(write_err);
                            }
                            continue;
                        }
                    };

                    match msg {
                        JsonRpcMessage::Request(req) => {
                            let (resp, list_changed) = self.handle_request(req).await;
                            if let Err(write_err) =
                                write_json_line(&mut writer, &resp, self.recorder.as_deref()).await
                            {
                                break Err(write_err);
                            }
                            if list_changed {
                                let notif = JsonRpcNotification::new(
                                    "notifications/tools/list_changed",
                                    None,
                                );
                                if let Err(write_err) =
                                    write_json_line(&mut writer, &notif, self.recorder.as_deref())
                                        .await
                                {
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
            "resources/list" => {
                let res = self.handle_resources_list().await;
                (ok_response(id, res), false)
            }
            "resources/read" => match self.handle_resources_read(req.params).await {
                Ok(res) => (ok_response(id, res), false),
                Err(err) => (JsonRpcResponse::error(Some(id), err.into()), false),
            },
            "prompts/list" => {
                let res = self.handle_prompts_list().await;
                (ok_response(id, res), false)
            }
            "prompts/get" => match self.handle_prompts_get(req.params).await {
                Ok(res) => (ok_response(id, res), false),
                Err(err) => (JsonRpcResponse::error(Some(id), err.into()), false),
            },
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
                prompts: Some(json!({})),
                resources: Some(json!({})),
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

    async fn handle_resources_list(&self) -> ListResourcesResult {
        let mut resources = Vec::new();
        for (_server, server_resources) in self.ctx.pool.list_active_resources().await {
            resources.extend(server_resources);
        }
        resources.sort_by(|a, b| a.uri.cmp(&b.uri).then_with(|| a.name.cmp(&b.name)));
        ListResourcesResult { resources }
    }

    async fn handle_resources_read(
        &self,
        params: Option<serde_json::Value>,
    ) -> Result<ReadResourceResult, McpError> {
        let val = match params {
            Some(v) if !v.is_null() => v,
            _ => {
                return Err(McpError::InvalidParams(
                    "resources/read requires params".to_string(),
                ))
            }
        };
        let read_params: ReadResourceParams = serde_json::from_value(val)?;
        if read_params.uri.trim().is_empty() {
            return Err(McpError::InvalidParams(
                "resources/read requires non-empty uri".to_string(),
            ));
        }
        match self.ctx.pool.read_resource("", &read_params.uri).await {
            Ok(res) => Ok(res),
            Err(err) => match err.downcast::<McpError>() {
                Ok(mcp_err) => Err(mcp_err),
                Err(other) => Err(McpError::Transport(other.to_string())),
            },
        }
    }

    async fn handle_prompts_list(&self) -> ListPromptsResult {
        let mut prompts = Vec::new();
        for (server_key, server_prompts) in self.ctx.pool.list_active_prompts().await {
            let server_prefix = server_key.split('@').next().unwrap_or(&server_key);
            for prompt in server_prompts {
                prompts.push(Prompt {
                    name: format!("{server_prefix}__{}", prompt.name),
                    description: prompt.description,
                    arguments: prompt.arguments,
                });
            }
        }
        prompts.sort_by(|a, b| a.name.cmp(&b.name));
        ListPromptsResult { prompts }
    }

    async fn handle_prompts_get(
        &self,
        params: Option<serde_json::Value>,
    ) -> Result<GetPromptResult, McpError> {
        let val = match params {
            Some(v) if !v.is_null() => v,
            _ => {
                return Err(McpError::InvalidParams(
                    "prompts/get requires params".to_string(),
                ))
            }
        };
        let get_params: GetPromptParams = serde_json::from_value(val)?;
        let Some((server, prompt)) = get_params.name.split_once("__") else {
            return Err(McpError::InvalidParams(format!(
                "prompt name '{}' must be prefixed as '<server>__<prompt>'",
                get_params.name
            )));
        };
        match self
            .ctx
            .pool
            .get_prompt(server, prompt, get_params.arguments)
            .await
        {
            Ok(res) => Ok(res),
            Err(err) => match err.downcast::<McpError>() {
                Ok(mcp_err) => Err(mcp_err),
                Err(other) => Err(McpError::Transport(other.to_string())),
            },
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
            if let Err(err) = self.ctx.check_tool_allowed(server, tool) {
                return (JsonRpcResponse::error(Some(id), err.into()), false);
            }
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

async fn write_json_line<W, T>(
    writer: &mut W,
    msg: &T,
    recorder: Option<&SessionRecorder>,
) -> anyhow::Result<()>
where
    W: AsyncWrite + Unpin,
    T: serde::Serialize,
{
    if let Some(rec) = recorder {
        if let Ok(val) = serde_json::to_value(msg) {
            if let Err(err) = rec.record_out(&val) {
                tracing::warn!(error = %err, "failed to record outbound JSON-RPC message");
            }
        }
    }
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
                ..Default::default()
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
        assert_eq!(list_before.tools.len(), 8);
        assert!(list_before.tools.iter().any(|t| t.name == "hub_batch_call"));
        assert!(list_before
            .tools
            .iter()
            .any(|t| t.name == "hub_deactivate_mcp"));
        assert!(list_before.tools.iter().any(|t| t.name == "hub_status"));
        assert!(list_before
            .tools
            .iter()
            .any(|t| t.name == "hub_list_categories"));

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
        assert_eq!(list_after.tools.len(), 9);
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

    #[tokio::test]
    async fn router_server_enforces_tool_filter_on_list_and_direct_calls() {
        let multi_tool_script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mock-multi","version":"0.1.0"}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"add","description":"Add","inputSchema":{"type":"object"}},{"name":"drop_db","description":"Drop","inputSchema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"ok"}]}}\n' "$id"
      ;;
  esac
done
"#;

        let mut config = Config::default();
        config.mcp_servers.insert(
            "calc".to_string(),
            McpServerConfig {
                command: "sh".to_string(),
                args: vec!["-c".to_string(), multi_tool_script.to_string()],
                allow_tools: vec!["add".to_string(), "drop_*".to_string()],
                deny_tools: vec!["drop_*".to_string()],
                ..Default::default()
            },
        );

        let pool = Arc::new(McpPool::new());
        let ctx = Arc::new(RouterContext::new(
            config,
            None,
            None,
            Vec::new(),
            Arc::clone(&pool),
        ));
        let server = RouterServer::new(ctx);

        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"hub_activate_mcp","arguments":{"servers":["calc"]}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"calc__drop_db","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"calc__add","arguments":{}}}"#,
        ]
        .join("\n")
            + "\n";

        let reader = BufReader::new(Cursor::new(input.into_bytes()));
        let mut out_buf = Vec::new();
        server.serve(reader, &mut out_buf).await.unwrap();

        let output = String::from_utf8(out_buf).unwrap();
        let lines: Vec<&str> = output.lines().collect();
        // Expect 5 lines: resp(1), notif(list_changed), resp(2), resp(3), resp(4)
        assert_eq!(lines.len(), 5, "unexpected output:\n{output}");

        let list_after: ToolsListResult = serde_json::from_value(
            serde_json::from_str::<JsonRpcResponse>(lines[2])
                .unwrap()
                .result
                .unwrap(),
        )
        .unwrap();
        assert!(list_after.tools.iter().any(|t| t.name == "calc__add"));
        assert!(!list_after.tools.iter().any(|t| t.name == "calc__drop_db"));

        let denied_resp: JsonRpcResponse = serde_json::from_str(lines[3]).unwrap();
        let denied_err = denied_resp.error.expect("expected error for denied tool");
        assert!(denied_err.message.contains("denied"));

        let ok_resp: JsonRpcResponse = serde_json::from_str(lines[4]).unwrap();
        assert_eq!(ok_resp.result.unwrap()["content"][0]["text"], "ok");
    }

    #[tokio::test]
    async fn router_server_hub_deactivate_mcp_emits_list_changed_and_removes_tools() {
        let mut config = Config::default();
        config.mcp_servers.insert(
            "calc".to_string(),
            McpServerConfig {
                command: "sh".to_string(),
                args: vec!["-c".to_string(), MOCK_CHILD_SCRIPT.to_string()],
                ..Default::default()
            },
        );

        let pool = Arc::new(McpPool::new());
        let ctx = Arc::new(RouterContext::new(
            config,
            None,
            None,
            Vec::new(),
            Arc::clone(&pool),
        ));
        let server = RouterServer::new(ctx);

        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"hub_activate_mcp","arguments":{"servers":["calc"]}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"hub_deactivate_mcp","arguments":{"servers":["calc"]}}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
        ]
        .join("\n")
            + "\n";

        let reader = BufReader::new(Cursor::new(input.into_bytes()));
        let mut out_buf = Vec::new();
        server.serve(reader, &mut out_buf).await.unwrap();

        let output = String::from_utf8(out_buf).unwrap();
        let lines: Vec<&str> = output.lines().collect();
        // Expect 5 lines: resp(1), notif(list_changed), resp(2), notif(list_changed), resp(3)
        assert_eq!(lines.len(), 5, "unexpected output:\n{output}");

        let deact_notif: JsonRpcNotification = serde_json::from_str(lines[3]).unwrap();
        assert_eq!(deact_notif.method, "notifications/tools/list_changed");

        let list_after: ToolsListResult = serde_json::from_value(
            serde_json::from_str::<JsonRpcResponse>(lines[4])
                .unwrap()
                .result
                .unwrap(),
        )
        .unwrap();
        assert!(!list_after.tools.iter().any(|t| t.name == "calc__add"));
        assert_eq!(list_after.tools.len(), 8);
    }

    #[tokio::test]
    async fn router_server_with_recorder_writes_in_and_out_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let rec_path = dir.path().join("session.jsonl");
        let recorder = Arc::new(SessionRecorder::open(&rec_path).unwrap());

        let mut config = Config::default();
        config.observability.metrics_enabled = false;
        let pool = Arc::new(McpPool::new());
        let ctx = Arc::new(RouterContext::new(config, None, None, Vec::new(), pool));
        let server = RouterServer::new(ctx).with_recorder(recorder);

        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        ]
        .join("\n")
            + "\n";

        let reader = BufReader::new(Cursor::new(input.into_bytes()));
        let mut out_buf = Vec::new();
        server.serve(reader, &mut out_buf).await.unwrap();

        let recorded = crate::observability::load_recorded_session(&rec_path).unwrap();
        assert_eq!(recorded.len(), 5);
        assert_eq!(recorded[0].direction, "in");
        assert_eq!(recorded[0].payload["method"], "ping");
        assert_eq!(recorded[1].direction, "out");
        assert_eq!(recorded[1].payload["id"], 1);
        assert_eq!(recorded[2].direction, "in");
        assert_eq!(recorded[2].payload["method"], "notifications/initialized");
        assert_eq!(recorded[3].direction, "in");
        assert_eq!(recorded[3].payload["method"], "tools/list");
        assert_eq!(recorded[4].direction, "out");
        assert_eq!(recorded[4].payload["id"], 2);
    }

    #[tokio::test]
    async fn router_server_routes_resources_and_prompts_to_active_servers() {
        let res_prompt_script = r##"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{},"resources":{},"prompts":{}},"serverInfo":{"name":"mock-rp","version":"0.1.0"}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"ping","description":"Ping","inputSchema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"resources/list"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"resources":[{"uri":"file:///README.md","name":"README","mimeType":"text/markdown"}]}}\n' "$id"
      ;;
    *'"method":"resources/read"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"contents":[{"uri":"file:///README.md","mimeType":"text/markdown","text":"# Hello Conduit"}]}}\n' "$id"
      ;;
    *'"method":"prompts/list"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"prompts":[{"name":"summarize","description":"Summarize text","arguments":[{"name":"topic","required":true}]}]}}\n' "$id"
      ;;
    *'"method":"prompts/get"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"description":"Summary prompt","messages":[{"role":"user","content":{"type":"text","text":"Summarize: rust"}}]}}\n' "$id"
      ;;
  esac
done
"##;

        let mut config = Config::default();
        config.observability.metrics_enabled = false;
        config.mcp_servers.insert(
            "docs".to_string(),
            McpServerConfig {
                command: "sh".to_string(),
                args: vec!["-c".to_string(), res_prompt_script.to_string()],
                ..Default::default()
            },
        );

        let pool = Arc::new(McpPool::new());
        let ctx = Arc::new(RouterContext::new(config, None, None, Vec::new(), pool));
        let server = RouterServer::new(ctx);

        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"0.1"}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"hub_activate_mcp","arguments":{"servers":["docs"]}}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"resources/list"}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"file:///README.md"}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"prompts/list"}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"prompts/get","params":{"name":"docs__summarize","arguments":{"topic":"rust"}}}"#,
        ]
        .join("\n")
            + "\n";

        let reader = BufReader::new(Cursor::new(input.into_bytes()));
        let mut out_buf = Vec::new();
        server.serve(reader, &mut out_buf).await.unwrap();

        let output = String::from_utf8(out_buf).unwrap();
        let lines: Vec<&str> = output.lines().collect();
        // 7 lines: resp(1), resp(2), notif(list_changed), resp(3), resp(4), resp(5), resp(6)
        assert_eq!(lines.len(), 7, "unexpected output:\n{output}");

        let init_res: InitializeResult = serde_json::from_value(
            serde_json::from_str::<JsonRpcResponse>(lines[0])
                .unwrap()
                .result
                .unwrap(),
        )
        .unwrap();
        assert!(init_res.capabilities.resources.is_some());
        assert!(init_res.capabilities.prompts.is_some());

        let res_list: ListResourcesResult = serde_json::from_value(
            serde_json::from_str::<JsonRpcResponse>(lines[3])
                .unwrap()
                .result
                .unwrap(),
        )
        .unwrap();
        assert_eq!(res_list.resources.len(), 1);
        assert_eq!(res_list.resources[0].uri, "file:///README.md");

        let res_read: ReadResourceResult = serde_json::from_value(
            serde_json::from_str::<JsonRpcResponse>(lines[4])
                .unwrap()
                .result
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            res_read.contents[0].text.as_deref(),
            Some("# Hello Conduit")
        );

        let prompt_list: ListPromptsResult = serde_json::from_value(
            serde_json::from_str::<JsonRpcResponse>(lines[5])
                .unwrap()
                .result
                .unwrap(),
        )
        .unwrap();
        assert_eq!(prompt_list.prompts.len(), 1);
        assert_eq!(prompt_list.prompts[0].name, "docs__summarize");

        let prompt_get: GetPromptResult = serde_json::from_value(
            serde_json::from_str::<JsonRpcResponse>(lines[6])
                .unwrap()
                .result
                .unwrap(),
        )
        .unwrap();
        assert_eq!(prompt_get.messages.len(), 1);
        assert_eq!(
            prompt_get.messages[0].content,
            crate::protocol::mcp::ContentItem::Text {
                text: "Summarize: rust".to_string()
            }
        );
    }
}
