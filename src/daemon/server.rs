use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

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

struct SocketCleanupGuard {
    path: PathBuf,
}

impl Drop for SocketCleanupGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Multi-client Unix domain socket daemon serving Conduit MCP sessions over a shared
/// `RouterContext` (`Arc<McpPool>` + `Arc<SchemaCache>`).
pub struct DaemonServer {
    socket_path: PathBuf,
    ctx: Arc<RouterContext>,
    reaper_interval: Duration,
    idle_hibernate: Option<Duration>,
}

impl DaemonServer {
    /// Creates a `DaemonServer` bound to `socket_path` using the shared `ctx`.
    pub fn new(socket_path: PathBuf, ctx: Arc<RouterContext>) -> Self {
        let idle_hibernate = ctx
            .config
            .daemon
            .idle_hibernate_secs
            .filter(|&s| s > 0)
            .map(Duration::from_secs);
        Self {
            socket_path,
            ctx,
            reaper_interval: DEFAULT_REAPER_INTERVAL,
            idle_hibernate,
        }
    }

    /// Overrides how frequently the background idle/healthcheck reaper runs.
    pub fn with_reaper_interval(mut self, interval: Duration) -> Self {
        self.reaper_interval = interval;
        self
    }

    /// Overrides the optional idle hibernation duration when zero clients are connected.
    pub fn with_idle_hibernate(mut self, timeout: Option<Duration>) -> Self {
        self.idle_hibernate = timeout.filter(|d| !d.is_zero());
        self
    }

    /// Returns the configured Unix domain socket path.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Starts listening on the Unix domain socket, cleaning up any stale socket file first
    /// (while failing if an active daemon is already listening). Runs until `shutdown` receives
    /// `true` (or its sender is dropped), or until `idle_hibernate` expires with no clients.
    pub async fn serve(&self, mut shutdown: watch::Receiver<bool>) -> anyhow::Result<()> {
        if let Some(parent) = self.socket_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create socket parent directory {}",
                    parent.display()
                )
            })?;
        }

        prepare_socket_path(&self.socket_path).await?;

        let listener = UnixListener::bind(&self.socket_path).with_context(|| {
            format!(
                "failed to bind Conduit daemon Unix socket at {}",
                self.socket_path.display()
            )
        })?;
        let _socket_guard = SocketCleanupGuard {
            path: self.socket_path.clone(),
        };

        if let Err(err) =
            std::fs::set_permissions(&self.socket_path, std::fs::Permissions::from_mode(0o600))
        {
            tracing::warn!(
                path = %self.socket_path.display(),
                error = %err,
                "failed to set 0600 permissions on daemon socket"
            );
        }

        let (internal_shutdown_tx, internal_shutdown_rx) = watch::channel(false);
        let reaper_handle = spawn_reaper(
            Arc::clone(&self.ctx.pool),
            self.reaper_interval,
            internal_shutdown_rx.clone(),
        );

        let active_clients = Arc::new(AtomicUsize::new(0));
        let last_activity = Arc::new(StdMutex::new(Instant::now()));
        let mut client_tasks: JoinSet<()> = JoinSet::new();

        let hibernate_check_period = self
            .idle_hibernate
            .map(|d| d.min(Duration::from_secs(5)).max(Duration::from_millis(25)))
            .unwrap_or(Duration::from_secs(3600));
        let mut hibernate_tick = tokio::time::interval(hibernate_check_period);
        hibernate_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        hibernate_tick.tick().await;

        let loop_res: anyhow::Result<()> = loop {
            while let Some(res) = client_tasks.try_join_next() {
                if let Err(err) = res {
                    tracing::warn!(error = %err, "daemon client task panicked");
                }
            }

            if *shutdown.borrow() {
                break Ok(());
            }

            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break Ok(());
                    }
                }
                _ = hibernate_tick.tick(), if self.idle_hibernate.is_some() => {
                    if let Some(limit) = self.idle_hibernate {
                        let clients = active_clients.load(Ordering::Acquire);
                        let idle = last_activity
                            .lock()
                            .map(|t| t.elapsed())
                            .unwrap_or_default();
                        if clients == 0 && idle >= limit {
                            tracing::info!(
                                idle_secs = idle.as_secs_f64(),
                                "daemon idle hibernation timeout reached; shutting down"
                            );
                            break Ok(());
                        }
                    }
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _addr)) => {
                            if let Ok(mut t) = last_activity.lock() {
                                *t = Instant::now();
                            }
                            active_clients.fetch_add(1, Ordering::AcqRel);
                            let ctx = Arc::clone(&self.ctx);
                            let client_shutdown = internal_shutdown_rx.clone();
                            let clients_counter = Arc::clone(&active_clients);
                            let activity_ref = Arc::clone(&last_activity);
                            client_tasks.spawn(async move {
                                if let Err(err) = serve_client_stream(
                                    stream,
                                    ctx,
                                    client_shutdown,
                                    activity_ref.clone(),
                                )
                                .await
                                {
                                    tracing::warn!(error = %err, "daemon client session error");
                                }
                                clients_counter.fetch_sub(1, Ordering::AcqRel);
                                if let Ok(mut t) = activity_ref.lock() {
                                    *t = Instant::now();
                                }
                            });
                        }
                        Err(err) => {
                            break Err(err).context("failed accepting Unix socket client");
                        }
                    }
                }
            }
        };

        let _ = internal_shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while client_tasks.join_next().await.is_some() {}
        })
        .await;
        client_tasks.abort_all();

        let _ = reaper_handle.await;
        self.ctx.pool.shutdown_all().await;
        drop(_socket_guard);

        loop_res
    }
}

async fn prepare_socket_path(socket_path: &Path) -> anyhow::Result<()> {
    if std::fs::symlink_metadata(socket_path).is_err() {
        return Ok(());
    }

    // Probe whether an active daemon is already listening on the socket.
    match tokio::time::timeout(Duration::from_millis(250), UnixStream::connect(socket_path)).await {
        Ok(Ok(_stream)) => {
            anyhow::bail!(
                "Conduit daemon is already running on socket {}",
                socket_path.display()
            );
        }
        Ok(Err(_)) | Err(_) => {
            tracing::info!(
                path = %socket_path.display(),
                "removing stale Conduit daemon socket file"
            );
            std::fs::remove_file(socket_path).with_context(|| {
                format!(
                    "failed to remove stale socket file {}",
                    socket_path.display()
                )
            })?;
        }
    }

    Ok(())
}

async fn serve_client_stream(
    stream: UnixStream,
    ctx: Arc<RouterContext>,
    mut shutdown: watch::Receiver<bool>,
    last_activity: Arc<StdMutex<Instant>>,
) -> anyhow::Result<()> {
    let (read_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    loop {
        line.clear();
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            read_res = reader.read_line(&mut line) => {
                match read_res {
                    Ok(0) => break,
                    Ok(_) => {
                        if let Ok(mut t) = last_activity.lock() {
                            *t = Instant::now();
                        }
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
                                write_json_line(&mut writer, &resp).await?;
                                continue;
                            }
                        };

                        match msg {
                            JsonRpcMessage::Request(req) => {
                                let (resp, list_changed) = handle_request(&ctx, req).await;
                                write_json_line(&mut writer, &resp).await?;
                                if list_changed {
                                    let notif = JsonRpcNotification::new(
                                        "notifications/tools/list_changed",
                                        None,
                                    );
                                    write_json_line(&mut writer, &notif).await?;
                                }
                            }
                            JsonRpcMessage::Notification(notif) => {
                                tracing::debug!(
                                    method = %notif.method,
                                    "received JSON-RPC notification over daemon socket"
                                );
                            }
                            JsonRpcMessage::Response(resp) => {
                                tracing::debug!(
                                    id = ?resp.id,
                                    "ignoring unexpected JSON-RPC response over daemon socket"
                                );
                            }
                        }
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }
    }

    let _ = writer.flush().await;
    Ok(())
}

async fn handle_request(ctx: &RouterContext, req: JsonRpcRequest) -> (JsonRpcResponse, bool) {
    let id = req.id.clone();
    match req.method.as_str() {
        "initialize" => match handle_initialize(ctx, req.params) {
            Ok(res) => (ok_response(id, res), false),
            Err(err) => (JsonRpcResponse::error(Some(id), err.into()), false),
        },
        "ping" => (JsonRpcResponse::success(id, json!({})), false),
        "tools/list" => {
            let mut tools = meta_tool_definitions();
            tools.extend(ctx.activated_prefixed_tools());
            (
                ok_response(
                    id,
                    ToolsListResult {
                        tools,
                        next_cursor: None,
                    },
                ),
                false,
            )
        }
        "tools/call" => handle_tools_call(ctx, id, req.params).await,
        other => (
            JsonRpcResponse::error(Some(id), JsonRpcError::method_not_found(other)),
            false,
        ),
    }
}

fn handle_initialize(
    ctx: &RouterContext,
    params: Option<serde_json::Value>,
) -> Result<InitializeResult, McpError> {
    if let Some(val) = params {
        if !val.is_null() {
            let _parsed: InitializeParams = serde_json::from_value(val)?;
        }
    }

    let project_hint = ctx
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

async fn handle_tools_call(
    ctx: &RouterContext,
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
        match execute_meta_tool(ctx, &call_params).await {
            Ok(outcome) => (ok_response(id, outcome.result), outcome.tools_list_changed),
            Err(err) => (JsonRpcResponse::error(Some(id), err.into()), false),
        }
    } else if let Some((server, tool)) = call_params.name.split_once("__") {
        if let Err(err) = ctx.check_tool_allowed(server, tool) {
            return (JsonRpcResponse::error(Some(id), err.into()), false);
        }
        match call_downstream_tool(ctx, server, tool, call_params.arguments).await {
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

    use crate::catalog::schema_cache::SchemaCache;
    use crate::config::{Config, McpServerConfig};
    use crate::daemon::client::bridge_streams;
    use crate::supervisor::pool::McpPool;

    const MOCK_DAEMON_CHILD: &str = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"daemon-mock","version":"0.3.0"}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo","inputSchema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"shared-daemon-ok"}]}}\n' "$id"
      ;;
  esac
done
"#;

    fn test_ctx() -> Arc<RouterContext> {
        let mut config = Config::default();
        config.mcp_servers.insert(
            "echo_srv".to_string(),
            McpServerConfig {
                command: "sh".to_string(),
                args: vec!["-c".to_string(), MOCK_DAEMON_CHILD.to_string()],
                env: HashMap::new(),
                description: "Daemon test server".to_string(),
                ..Default::default()
            },
        );
        let cache = Arc::new(SchemaCache::open_in_memory().unwrap());
        let pool = Arc::new(McpPool::new());
        Arc::new(RouterContext::new(
            config,
            None,
            Some(cache),
            Vec::new(),
            pool,
        ))
    }

    async fn wait_for_socket(path: &Path) {
        for _ in 0..50 {
            if UnixStream::connect(path).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("daemon socket {} did not become ready", path.display());
    }

    #[tokio::test]
    async fn daemon_cleans_stale_socket_serves_multiple_clients_and_removes_socket_on_exit() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("conduit.sock");

        // Create a stale file at sock_path before starting DaemonServer.
        std::fs::write(&sock_path, b"stale").unwrap();

        let ctx = test_ctx();
        let pool_ref = Arc::clone(&ctx.pool);
        let daemon = DaemonServer::new(sock_path.clone(), Arc::clone(&ctx))
            .with_reaper_interval(Duration::from_secs(60));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let server_handle = tokio::spawn(async move { daemon.serve(shutdown_rx).await });
        wait_for_socket(&sock_path).await;

        // Starting a second daemon on the same active socket must fail.
        let second = DaemonServer::new(sock_path.clone(), Arc::clone(&ctx));
        let (_tx2, rx2) = watch::channel(false);
        let err = second.serve(rx2).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("already running"),
            "unexpected duplicate daemon error: {err:#}"
        );

        // Client 1 connects via bridge_streams, calls hub_call, and disconnects.
        {
            let stream1 = UnixStream::connect(&sock_path).await.unwrap();
            let (in_tx, in_rx) = tokio::io::duplex(4096);
            let (out_tx, out_rx) = tokio::io::duplex(4096);
            let bridge = tokio::spawn(async move { bridge_streams(in_rx, out_tx, stream1).await });

            let mut w = in_tx;
            w.write_all(
                br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"c1","version":"1.0"}}}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"hub_call","arguments":{"server":"echo_srv","tool":"echo","arguments":{}}}}
"#,
            )
            .await
            .unwrap();
            w.shutdown().await.unwrap();

            let mut lines = BufReader::new(out_rx).lines();
            let r1: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r1["id"], 1);
            let r2: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(r2["result"]["content"][0]["text"], "shared-daemon-ok");

            bridge.await.unwrap().unwrap();
        }

        // Disconnecting Client 1 must NOT shut down the shared McpPool.
        assert_eq!(pool_ref.list_active().len(), 1);

        // Client 2 and Client 3 connect concurrently and share the warm pool.
        let c2_fut = async {
            let stream = UnixStream::connect(&sock_path).await.unwrap();
            let (r, mut w) = stream.into_split();
            w.write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"tools/call\",\"params\":{\"name\":\"hub_status\",\"arguments\":{}}}\n",
            )
            .await
            .unwrap();
            w.shutdown().await.unwrap();
            let mut lines = BufReader::new(r).lines();
            let resp: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            resp
        };
        let c3_fut = async {
            let stream = UnixStream::connect(&sock_path).await.unwrap();
            let (r, mut w) = stream.into_split();
            w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"ping\"}\n")
                .await
                .unwrap();
            w.shutdown().await.unwrap();
            let mut lines = BufReader::new(r).lines();
            let resp: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            resp
        };

        let (resp2, resp3) = tokio::join!(c2_fut, c3_fut);
        let status_text = resp2["result"]["content"][0]["text"].as_str().unwrap();
        assert!(status_text.contains("echo_srv"));
        assert_eq!(resp3["id"], 11);
        assert!(resp3["result"].is_object());

        // Shutdown daemon cleanly -> pool shuts down and socket file is removed.
        shutdown_tx.send(true).unwrap();
        server_handle.await.unwrap().unwrap();
        assert!(!sock_path.exists());
        assert!(pool_ref.list_active().is_empty());
    }
}
