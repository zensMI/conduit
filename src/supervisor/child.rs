use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use dashmap::DashMap;
use nix::errno::Errno;
use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, watch, Mutex as AsyncMutex};
use tokio::task::JoinHandle;

use crate::protocol::jsonrpc::{
    JsonRpcId, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
};
use crate::protocol::mcp::{
    CallToolParams, CallToolResult, ClientCapabilities, ClientInfo, GetPromptParams,
    GetPromptResult, InitializeParams, InitializeResult, ListPromptsResult, ListResourcesResult,
    McpError, Prompt, ReadResourceParams, ReadResourceResult, Resource, ServerCapabilities, Tool,
    ToolsListResult, MCP_PROTOCOL_VERSION,
};

const DEFAULT_INIT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_PING_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(2);
const STDERR_RING_CAPACITY: usize = 100;
const STDERR_FLUSH_WAIT: Duration = Duration::from_millis(50);
const MAX_TOOL_PAGES: usize = 100;

/// Manages a single spawned downstream MCP server process over newline-delimited JSON-RPC 2.0 stdio.
pub struct ChildProcess {
    pgid: i32,
    stdin: AsyncMutex<Option<ChildStdin>>,
    child: AsyncMutex<Option<Child>>,
    next_req_id: AtomicU64,
    pending: Arc<DashMap<u64, oneshot::Sender<JsonRpcResponse>>>,
    stderr_buf: Arc<StdMutex<VecDeque<String>>>,
    stderr_done: watch::Receiver<bool>,
    last_used: Arc<StdMutex<Instant>>,
    started_at: Instant,
    init_timeout: Duration,
    call_timeout: Duration,
    capabilities: StdMutex<Option<ServerCapabilities>>,
    alive: Arc<AtomicBool>,
    stdout_task: StdMutex<Option<JoinHandle<()>>>,
    stderr_task: StdMutex<Option<JoinHandle<()>>>,
}

impl ChildProcess {
    /// Spawns a new MCP child process with default timeouts (30s init, 60s call) in its own
    /// process group and starts background stdout (JSON-RPC) and stderr (ring buffer + tracing)
    /// reader tasks.
    pub fn spawn(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
    ) -> anyhow::Result<Self> {
        Self::spawn_with_timeouts(
            command,
            args,
            env,
            DEFAULT_INIT_TIMEOUT,
            DEFAULT_CALL_TIMEOUT,
        )
    }

    /// Spawns a new MCP child process with explicit `init_timeout` and `call_timeout`.
    pub fn spawn_with_timeouts(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
        init_timeout: Duration,
        call_timeout: Duration,
    ) -> anyhow::Result<Self> {
        Self::spawn_with_options(command, args, env, init_timeout, call_timeout, None, false)
    }

    /// Spawns a new MCP child process with explicit timeouts, optional working directory (`cwd`),
    /// and optional environment clearing (`env_clear`).
    pub fn spawn_with_options(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
        init_timeout: Duration,
        call_timeout: Duration,
        cwd: Option<&Path>,
        env_clear: bool,
    ) -> anyhow::Result<Self> {
        let mut cmd = Command::new(command);
        if env_clear {
            cmd.env_clear();
        }
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        // Ensure child receives SIGTERM if the Conduit parent process dies unexpectedly on Linux.
        #[cfg(target_os = "linux")]
        unsafe {
            cmd.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn MCP server command '{command}'"))?;

        let pid = child
            .id()
            .context("spawned MCP child process did not report a PID")?;
        let pgid = i32::try_from(pid).context("spawned MCP child PID exceeds i32::MAX")?;

        let stdin = child
            .stdin
            .take()
            .context("failed to capture MCP child stdin")?;
        let stdout = child
            .stdout
            .take()
            .context("failed to capture MCP child stdout")?;
        let stderr = child
            .stderr
            .take()
            .context("failed to capture MCP child stderr")?;

        let pending: Arc<DashMap<u64, oneshot::Sender<JsonRpcResponse>>> = Arc::new(DashMap::new());
        let stderr_buf = Arc::new(StdMutex::new(VecDeque::with_capacity(STDERR_RING_CAPACITY)));
        let (stderr_done_tx, stderr_done_rx) = watch::channel(false);
        let alive = Arc::new(AtomicBool::new(true));
        let now = Instant::now();
        let last_used = Arc::new(StdMutex::new(now));

        let stdout_task = tokio::spawn(Self::stdout_reader_loop(
            pgid,
            stdout,
            Arc::clone(&pending),
            Arc::clone(&alive),
        ));
        let stderr_task = tokio::spawn(Self::stderr_reader_loop(
            pgid,
            stderr,
            Arc::clone(&stderr_buf),
            stderr_done_tx,
        ));

        Ok(Self {
            pgid,
            stdin: AsyncMutex::new(Some(stdin)),
            child: AsyncMutex::new(Some(child)),
            next_req_id: AtomicU64::new(1),
            pending,
            stderr_buf,
            stderr_done: stderr_done_rx,
            last_used,
            started_at: now,
            init_timeout,
            call_timeout,
            capabilities: StdMutex::new(None),
            alive,
            stdout_task: StdMutex::new(Some(stdout_task)),
            stderr_task: StdMutex::new(Some(stderr_task)),
        })
    }

    async fn stdout_reader_loop(
        pgid: i32,
        stdout: tokio::process::ChildStdout,
        pending: Arc<DashMap<u64, oneshot::Sender<JsonRpcResponse>>>,
        alive: Arc<AtomicBool>,
    ) {
        let mut lines = BufReader::new(stdout).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<JsonRpcMessage>(&line) {
                        Ok(JsonRpcMessage::Response(resp)) => {
                            Self::dispatch_response(pgid, &pending, resp);
                        }
                        Ok(JsonRpcMessage::Notification(notif)) => {
                            tracing::debug!(
                                pgid,
                                method = %notif.method,
                                "ignoring MCP server notification"
                            );
                        }
                        Ok(JsonRpcMessage::Request(req)) => {
                            tracing::warn!(
                                pgid,
                                method = %req.method,
                                id = %req.id,
                                "ignoring unsupported server-to-client MCP request"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                pgid,
                                error = %err,
                                line = %line,
                                "failed to parse JSON-RPC message from MCP child stdout"
                            );
                        }
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    tracing::warn!(pgid, error = %err, "error reading MCP child stdout");
                    break;
                }
            }
        }

        alive.store(false, Ordering::Release);
        Self::drain_pending_map(&pending);
        tracing::debug!(pgid, "MCP child stdout reader exited");
    }

    async fn stderr_reader_loop(
        pgid: i32,
        stderr: tokio::process::ChildStderr,
        stderr_buf: Arc<StdMutex<VecDeque<String>>>,
        stderr_done: watch::Sender<bool>,
    ) {
        let mut lines = BufReader::new(stderr).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    if !line.is_empty() {
                        if let Ok(mut buf) = stderr_buf.lock() {
                            if buf.len() >= STDERR_RING_CAPACITY {
                                buf.pop_front();
                            }
                            buf.push_back(line.clone());
                        }
                        tracing::warn!(pgid, stderr = %line, "MCP child stderr");
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    tracing::warn!(pgid, error = %err, "error reading MCP child stderr");
                    break;
                }
            }
        }
        let _ = stderr_done.send(true);
    }

    /// Returns a snapshot of up to the last 100 stderr lines captured from the child process.
    pub fn recent_stderr(&self) -> Vec<String> {
        self.stderr_buf
            .lock()
            .map(|buf| buf.iter().cloned().collect())
            .unwrap_or_else(|poisoned| poisoned.into_inner().iter().cloned().collect())
    }

    async fn stderr_suffix(&self) -> String {
        if !self.is_alive() {
            let mut rx = self.stderr_done.clone();
            let _ = tokio::time::timeout(STDERR_FLUSH_WAIT, rx.wait_for(|&done| done)).await;
        } else {
            tokio::task::yield_now().await;
        }
        let lines = self.recent_stderr();
        if lines.is_empty() {
            String::new()
        } else {
            format!("; recent stderr: {}", lines.join(" | "))
        }
    }

    /// Returns the `Instant` when this child process was spawned.
    pub fn started_at(&self) -> Instant {
        self.started_at
    }

    fn dispatch_response(
        pgid: i32,
        pending: &DashMap<u64, oneshot::Sender<JsonRpcResponse>>,
        resp: JsonRpcResponse,
    ) {
        match &resp.id {
            Some(JsonRpcId::Number(id)) if *id >= 0 => {
                let req_id = *id as u64;
                if let Some((_, tx)) = pending.remove(&req_id) {
                    let _ = tx.send(resp);
                } else {
                    tracing::warn!(
                        pgid,
                        req_id,
                        "received JSON-RPC response for unknown or timed-out request id"
                    );
                }
            }
            other => {
                tracing::warn!(
                    pgid,
                    id = ?other,
                    "received JSON-RPC response without matching numeric id"
                );
            }
        }
    }

    fn drain_pending_map(pending: &DashMap<u64, oneshot::Sender<JsonRpcResponse>>) {
        let keys: Vec<u64> = pending.iter().map(|entry| *entry.key()).collect();
        for key in keys {
            pending.remove(&key);
        }
    }

    /// Returns the process group ID (`pgid`) of the child process.
    pub fn pgid(&self) -> i32 {
        self.pgid
    }

    /// Returns `true` if the child process has not been shut down and stdout has not closed.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Updates `last_used` to the current monotonic timestamp.
    pub fn touch(&self) {
        if let Ok(mut guard) = self.last_used.lock() {
            *guard = Instant::now();
        }
    }

    /// Returns the `Instant` when this child process was last used.
    pub fn last_used(&self) -> Instant {
        self.last_used
            .lock()
            .map(|guard| *guard)
            .unwrap_or_else(|poisoned| *poisoned.into_inner())
    }

    /// Returns how long this child process has been idle since its last use.
    pub fn idle_duration(&self) -> Duration {
        self.last_used().elapsed()
    }

    async fn write_json_line(&self, line: &str) -> anyhow::Result<()> {
        let mut stdin_guard = self.stdin.lock().await;
        let stdin = stdin_guard.as_mut().context("MCP child stdin is closed")?;
        stdin
            .write_all(line.as_bytes())
            .await
            .context("failed to write JSON-RPC message to MCP child stdin")?;
        stdin
            .write_all(b"\n")
            .await
            .context("failed to write newline delimiter to MCP child stdin")?;
        stdin
            .flush()
            .await
            .context("failed to flush MCP child stdin")?;
        Ok(())
    }

    /// Sends a JSON-RPC 2.0 request with a sequentially assigned `u64` ID and awaits the response.
    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        self.request_inner(method, params, timeout, true).await
    }

    pub(crate) async fn request_inner(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        update_last_used: bool,
    ) -> anyhow::Result<Value> {
        if !self.is_alive() {
            let stderr = self.stderr_suffix().await;
            anyhow::bail!(
                "MCP child process (pgid {}) is no longer alive{stderr}",
                self.pgid
            );
        }

        if update_last_used {
            self.touch();
        }

        let id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let id_i64 = i64::try_from(id).context("JSON-RPC request ID overflowed i64")?;
        let req = JsonRpcRequest::new(id_i64, method, params);
        let payload = serde_json::to_string(&req)
            .with_context(|| format!("failed to serialize JSON-RPC request '{method}'"))?;

        let (tx, rx) = oneshot::channel();
        self.pending.insert(id, tx);

        if let Err(err) = self.write_json_line(&payload).await {
            self.pending.remove(&id);
            let stderr = self.stderr_suffix().await;
            return Err(anyhow::anyhow!("{err:#}{stderr}"));
        }

        let resp = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(_)) => {
                let stderr = self.stderr_suffix().await;
                anyhow::bail!(
                    "MCP child process closed connection while awaiting '{method}' (pgid {}){stderr}",
                    self.pgid
                );
            }
            Err(_) => {
                self.pending.remove(&id);
                let stderr = self.stderr_suffix().await;
                anyhow::bail!(
                    "MCP request '{method}' timed out after {:?} (pgid {}){stderr}",
                    timeout,
                    self.pgid
                );
            }
        };

        if update_last_used {
            self.touch();
        }

        if let Some(err) = resp.error {
            let msg = match err.data {
                Some(data) => format!("{} (data: {})", err.message, data),
                None => err.message,
            };
            return Err(McpError::ServerError {
                code: err.code,
                message: msg,
            }
            .into());
        }

        Ok(resp.result.unwrap_or(Value::Null))
    }

    /// Sends a JSON-RPC 2.0 notification (no response expected).
    pub async fn notify(&self, method: &str, params: Option<Value>) -> anyhow::Result<()> {
        if !self.is_alive() {
            let stderr = self.stderr_suffix().await;
            anyhow::bail!(
                "MCP child process (pgid {}) is no longer alive{stderr}",
                self.pgid
            );
        }

        self.touch();
        let notif = JsonRpcNotification::new(method, params);
        let payload = serde_json::to_string(&notif)
            .with_context(|| format!("failed to serialize JSON-RPC notification '{method}'"))?;
        if let Err(err) = self.write_json_line(&payload).await {
            let stderr = self.stderr_suffix().await;
            return Err(anyhow::anyhow!("{err:#}{stderr}"));
        }
        Ok(())
    }

    /// Performs the MCP `initialize` request and sends `notifications/initialized`.
    pub async fn initialize(&self) -> anyhow::Result<InitializeResult> {
        let params = InitializeParams {
            protocol_version: MCP_PROTOCOL_VERSION.to_string(),
            capabilities: ClientCapabilities::default(),
            client_info: ClientInfo {
                name: "conduit".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
        };

        let result = self
            .request(
                "initialize",
                Some(serde_json::to_value(params)?),
                self.init_timeout,
            )
            .await
            .context("MCP initialize handshake failed")?;

        let init: InitializeResult =
            serde_json::from_value(result).context("failed to deserialize MCP InitializeResult")?;

        if let Ok(mut caps) = self.capabilities.lock() {
            *caps = Some(init.capabilities.clone());
        }

        self.notify("notifications/initialized", None)
            .await
            .context("failed to send notifications/initialized")?;

        Ok(init)
    }

    /// Returns the `ServerCapabilities` received during `initialize`, if initialized.
    pub fn server_capabilities(&self) -> Option<ServerCapabilities> {
        self.capabilities
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|p| p.into_inner().clone())
    }

    /// Returns `true` if the server advertised `resources` capability during `initialize`.
    pub fn supports_resources(&self) -> bool {
        self.server_capabilities()
            .map(|c| c.resources.is_some())
            .unwrap_or(false)
    }

    /// Returns `true` if the server advertised `prompts` capability during `initialize`.
    pub fn supports_prompts(&self) -> bool {
        self.server_capabilities()
            .map(|c| c.prompts.is_some())
            .unwrap_or(false)
    }

    /// Lists resources exposed by the MCP server via `resources/list`.
    pub async fn list_resources(&self) -> anyhow::Result<Vec<Resource>> {
        let raw = self
            .request("resources/list", None, self.call_timeout)
            .await
            .context("MCP resources/list request failed")?;
        let res: ListResourcesResult =
            serde_json::from_value(raw).context("failed to deserialize MCP ListResourcesResult")?;
        Ok(res.resources)
    }

    /// Reads an MCP resource by URI via `resources/read`.
    pub async fn read_resource(&self, uri: &str) -> anyhow::Result<ReadResourceResult> {
        let params = ReadResourceParams {
            uri: uri.to_string(),
        };
        let raw = self
            .request(
                "resources/read",
                Some(serde_json::to_value(params)?),
                self.call_timeout,
            )
            .await
            .with_context(|| format!("MCP resources/read '{uri}' failed"))?;
        serde_json::from_value(raw).context("failed to deserialize MCP ReadResourceResult")
    }

    /// Lists prompts exposed by the MCP server via `prompts/list`.
    pub async fn list_prompts(&self) -> anyhow::Result<Vec<Prompt>> {
        let raw = self
            .request("prompts/list", None, self.call_timeout)
            .await
            .context("MCP prompts/list request failed")?;
        let res: ListPromptsResult =
            serde_json::from_value(raw).context("failed to deserialize MCP ListPromptsResult")?;
        Ok(res.prompts)
    }

    /// Fetches a rendered prompt via `prompts/get`.
    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<BTreeMap<String, String>>,
    ) -> anyhow::Result<GetPromptResult> {
        let params = GetPromptParams {
            name: name.to_string(),
            arguments,
        };
        let raw = self
            .request(
                "prompts/get",
                Some(serde_json::to_value(params)?),
                self.call_timeout,
            )
            .await
            .with_context(|| format!("MCP prompts/get '{name}' failed"))?;
        serde_json::from_value(raw).context("failed to deserialize MCP GetPromptResult")
    }

    /// Fetches all tools exposed by the MCP server, following `nextCursor` pagination if present.
    pub async fn list_tools(&self) -> anyhow::Result<Vec<Tool>> {
        let mut all_tools = Vec::new();
        let mut cursor: Option<String> = None;

        for _ in 0..MAX_TOOL_PAGES {
            let params = cursor.as_ref().map(|c| json!({ "cursor": c }));
            let raw = self
                .request("tools/list", params, self.call_timeout)
                .await
                .context("MCP tools/list request failed")?;
            let page: ToolsListResult =
                serde_json::from_value(raw).context("failed to deserialize MCP ToolsListResult")?;

            all_tools.extend(page.tools);

            match page.next_cursor {
                Some(next) if !next.is_empty() && Some(&next) != cursor.as_ref() => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }

        Ok(all_tools)
    }

    /// Invokes an MCP tool via `tools/call` using the configured `call_timeout`.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> anyhow::Result<CallToolResult> {
        self.call_tool_with_timeout(name, arguments, self.call_timeout)
            .await
    }

    /// Sends a JSON-RPC `ping` request to check child responsiveness.
    pub async fn ping(&self) -> anyhow::Result<()> {
        let timeout = self.call_timeout.min(DEFAULT_PING_TIMEOUT);
        self.request("ping", None, timeout).await?;
        Ok(())
    }

    /// Sends a healthcheck `ping` without updating `last_used`.
    pub(crate) async fn ping_healthcheck(&self, timeout: Duration) -> anyhow::Result<()> {
        self.request_inner("ping", None, timeout, false).await?;
        Ok(())
    }

    /// Invokes an MCP tool via `tools/call` with an explicit timeout.
    pub async fn call_tool_with_timeout(
        &self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> anyhow::Result<CallToolResult> {
        let params = CallToolParams {
            name: name.to_string(),
            arguments: if arguments.is_null() {
                None
            } else {
                Some(arguments)
            },
        };
        let raw = self
            .request("tools/call", Some(serde_json::to_value(params)?), timeout)
            .await
            .with_context(|| format!("MCP tools/call '{name}' failed"))?;

        serde_json::from_value(raw).context("failed to deserialize MCP CallToolResult")
    }

    /// Gracefully shuts down the child process group with `SIGTERM`, falling back to
    /// `SIGKILL` if it remains alive after 2 seconds.
    pub async fn shutdown(&self) {
        let mut child_guard = self.child.lock().await;
        let Some(mut child) = child_guard.take() else {
            return;
        };
        drop(child_guard);

        self.alive.store(false, Ordering::Release);

        if let Ok(Some(_)) = child.try_wait() {
            let mut stdin_guard = self.stdin.lock().await;
            stdin_guard.take();
            drop(stdin_guard);
            self.abort_io_tasks();
            Self::drain_pending_map(&self.pending);
            return;
        }

        let pgid = Pid::from_raw(self.pgid);
        if let Err(err) = killpg(pgid, Signal::SIGTERM) {
            if err != Errno::ESRCH {
                tracing::warn!(
                    pgid = self.pgid,
                    error = %err,
                    "failed to send SIGTERM to MCP child process group"
                );
            }
        }

        match tokio::time::timeout(SHUTDOWN_GRACE_PERIOD, child.wait()).await {
            Ok(Ok(status)) => {
                tracing::debug!(pgid = self.pgid, ?status, "MCP child exited after SIGTERM");
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    pgid = self.pgid,
                    error = %err,
                    "error waiting for MCP child after SIGTERM"
                );
            }
            Err(_) => {
                tracing::warn!(
                    pgid = self.pgid,
                    "MCP child did not exit within 2s after SIGTERM; sending SIGKILL"
                );
                if let Err(err) = killpg(pgid, Signal::SIGKILL) {
                    if err != Errno::ESRCH {
                        tracing::warn!(
                            pgid = self.pgid,
                            error = %err,
                            "failed to send SIGKILL to MCP child process group"
                        );
                    }
                }
                if let Err(err) = child.wait().await {
                    tracing::warn!(
                        pgid = self.pgid,
                        error = %err,
                        "error reaping MCP child after SIGKILL"
                    );
                }
            }
        }

        {
            let mut stdin_guard = self.stdin.lock().await;
            stdin_guard.take();
        }
        self.abort_io_tasks();
        Self::drain_pending_map(&self.pending);
    }

    fn abort_io_tasks(&self) {
        if let Ok(mut guard) = self.stdout_task.lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
        if let Ok(mut guard) = self.stderr_task.lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        if self.alive.swap(false, Ordering::AcqRel) && self.pgid > 0 {
            let _ = killpg(Pid::from_raw(self.pgid), Signal::SIGKILL);
        }
        self.abort_io_tasks();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::mcp::ToolContent;

    const MOCK_MCP_SCRIPT: &str = r#"
echo "mock mcp starting on stderr" >&2
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"mock-sh","version":"0.1.0"}}}\n' "$id"
      ;;
    *'"method":"notifications/initialized"'*)
      printf '{"jsonrpc":"2.0","method":"notifications/ready"}\n'
      ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo input","inputSchema":{"type":"object","properties":{"msg":{"type":"string"}}}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"pong"}]}}\n' "$id"
      ;;
    *'"method":"slow"'*)
      sleep 2
      ;;
    *'"method":"fail"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"method not found"}}\n' "$id"
      ;;
  esac
done
"#;

    #[tokio::test]
    async fn initialize_list_call_and_shutdown() {
        let mut env = HashMap::new();
        env.insert("CONDUIT_CHILD_TEST".to_string(), "1".to_string());
        let args = vec!["-c".to_string(), MOCK_MCP_SCRIPT.to_string()];

        let child = ChildProcess::spawn("sh", &args, &env).unwrap();
        assert!(child.pgid() > 0);
        assert!(child.is_alive());

        let init = child.initialize().await.unwrap();
        assert_eq!(init.server_info.name, "mock-sh");

        let tools = child.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");

        let call_res = child
            .call_tool("echo", json!({ "msg": "hello" }))
            .await
            .unwrap();
        assert_eq!(
            call_res.content,
            vec![ToolContent::Text {
                text: "pong".to_string()
            }]
        );

        let err = child
            .request("fail", None, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("method not found"));

        child.shutdown().await;
        assert!(!child.is_alive());
        // Idempotent second shutdown
        child.shutdown().await;
    }

    #[tokio::test]
    async fn request_timeout_cleans_up_pending() {
        let args = vec!["-c".to_string(), MOCK_MCP_SCRIPT.to_string()];
        let child = ChildProcess::spawn("sh", &args, &HashMap::new()).unwrap();

        let err = child
            .request("slow", None, Duration::from_millis(80))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert!(child.pending.is_empty());

        child.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_kills_stubborn_process_group() {
        // Ignore SIGTERM and spawn a background sleeper in the same process group.
        // Complete an initialize handshake first so `trap '' TERM` is definitely active.
        let script = r#"
trap '' TERM
sleep 30 &
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"stubborn","version":"0.1.0"}}}\n' "$id"
      ;;
  esac
done
"#;
        let args = vec!["-c".to_string(), script.to_string()];
        let child = ChildProcess::spawn("sh", &args, &HashMap::new()).unwrap();
        let pgid = child.pgid();
        child.initialize().await.unwrap();

        child.shutdown().await;
        assert!(!child.is_alive());

        // Verify the entire process group is gone (grandchild reaping after SIGKILL
        // can lag by a few milliseconds behind the direct child's wait()).
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        loop {
            let res = nix::sys::signal::killpg(Pid::from_raw(pgid), None);
            if res == Err(Errno::ESRCH) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "process group {pgid} still alive after 500ms: {res:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn stderr_ring_buffer_caps_at_100_lines_and_surfaces_in_errors() {
        let script = r#"
i=1
while [ "$i" -le 125 ]; do
  echo "stderr-line-$i" >&2
  i=$((i + 1))
done
exit 1
"#;
        let args = vec!["-c".to_string(), script.to_string()];
        let child = ChildProcess::spawn("sh", &args, &HashMap::new()).unwrap();

        let err = child.initialize().await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("stderr-line-125"),
            "expected recent stderr in handshake error: {msg}"
        );
        assert!(
            !msg.contains("stderr-line-1 |"),
            "expected evicted early stderr line not to appear: {msg}"
        );

        let lines = child.recent_stderr();
        assert_eq!(lines.len(), 100);
        assert_eq!(lines.first().map(String::as_str), Some("stderr-line-26"));
        assert_eq!(lines.last().map(String::as_str), Some("stderr-line-125"));
    }

    #[tokio::test]
    async fn configurable_init_and_call_timeouts_apply() {
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"slow-call","version":"0.1.0"}}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      echo "hanging in tools/call" >&2
      sleep 2
      ;;
  esac
done
"#;
        let args = vec!["-c".to_string(), script.to_string()];
        let child = ChildProcess::spawn_with_timeouts(
            "sh",
            &args,
            &HashMap::new(),
            Duration::from_secs(5),
            Duration::from_millis(80),
        )
        .unwrap();

        child.initialize().await.unwrap();
        let err = child.call_tool("hang", json!({})).await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("timed out"), "expected timeout error: {msg}");
        assert!(
            msg.contains("hanging in tools/call"),
            "expected stderr in timeout error: {msg}"
        );

        child.shutdown().await;
    }

    #[tokio::test]
    async fn spawn_with_options_respects_cwd_and_env_clear() {
        let dir = tempfile::tempdir().unwrap();
        let canonical_dir = std::fs::canonicalize(dir.path()).unwrap();

        std::env::set_var("CONDUIT_PARENT_LEAK_TEST", "should-not-leak");
        let mut child_env = HashMap::new();
        child_env.insert("CONDUIT_ALLOWED_VAR".to_string(), "allowed-val".to_string());
        if let Ok(path) = std::env::var("PATH") {
            child_env.insert("PATH".to_string(), path);
        }

        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"env-cwd","version":"0.1.0"}}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      wd=$(pwd -P)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"cwd=%s;leak=%s;allowed=%s"}]}}\n' "$id" "$wd" "${CONDUIT_PARENT_LEAK_TEST:-unset}" "${CONDUIT_ALLOWED_VAR:-unset}"
      ;;
  esac
done
"#;
        let args = vec!["-c".to_string(), script.to_string()];
        let child = ChildProcess::spawn_with_options(
            "/bin/sh",
            &args,
            &child_env,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Some(&canonical_dir),
            true,
        )
        .unwrap();

        std::env::remove_var("CONDUIT_PARENT_LEAK_TEST");

        child.initialize().await.unwrap();
        let res = child.call_tool("probe", json!({})).await.unwrap();
        assert_eq!(
            res.content,
            vec![ToolContent::Text {
                text: format!(
                    "cwd={};leak=unset;allowed=allowed-val",
                    canonical_dir.display()
                )
            }]
        );

        child.shutdown().await;
    }
}
