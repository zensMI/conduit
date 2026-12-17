use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use dashmap::DashMap;
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use reqwest::{Client, StatusCode, Url};
use serde_json::{json, Value};
use tokio::sync::{oneshot, Mutex as AsyncMutex};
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
const MAX_TOOL_PAGES: usize = 100;
const MAX_ERROR_BODY_BYTES: usize = 2048;

/// HTTP-based MCP transport variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpTransport {
    /// Streamable HTTP transport (`transport = "http"`).
    StreamableHttp,
    /// Legacy HTTP+SSE transport (`transport = "sse"`).
    Sse,
}

impl HttpTransport {
    /// Returns the configuration string representation (`"http"` or `"sse"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::StreamableHttp => "http",
            Self::Sse => "sse",
        }
    }
}

/// Manages a remote MCP server over Streamable HTTP or HTTP+SSE using `reqwest::Client`.
pub struct HttpMcpClient {
    client: Client,
    transport: HttpTransport,
    base_url: Url,
    post_endpoint: AsyncMutex<Url>,
    headers: HeaderMap,
    session_id: AsyncMutex<Option<String>>,
    next_req_id: AtomicU64,
    pending: Arc<DashMap<u64, oneshot::Sender<JsonRpcResponse>>>,
    sse_task: StdMutex<Option<JoinHandle<()>>>,
    sse_stream_active: Arc<AtomicBool>,
    last_used: StdMutex<Instant>,
    started_at: Instant,
    alive: Arc<AtomicBool>,
    init_timeout: Duration,
    call_timeout: Duration,
    capabilities: StdMutex<Option<ServerCapabilities>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SseEvent {
    event: String,
    data: String,
}

#[derive(Default)]
struct SseParser {
    buffer: Vec<u8>,
    current_event: Option<String>,
    data_lines: Vec<String>,
}

impl SseParser {
    fn push_bytes(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();

        while let Some(pos) = self.buffer.iter().position(|&b| b == b'\n') {
            let mut line_bytes = self.buffer.drain(..=pos).collect::<Vec<u8>>();
            // Strip trailing '\n' and optional '\r'.
            if line_bytes.last() == Some(&b'\n') {
                line_bytes.pop();
            }
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            if let Some(ev) = self.process_line(&line) {
                events.push(ev);
            }
        }

        events
    }

    fn finish(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if !self.buffer.is_empty() {
            let mut line_bytes = std::mem::take(&mut self.buffer);
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            if let Some(ev) = self.process_line(&line) {
                events.push(ev);
            }
        }
        if let Some(ev) = self.flush_event() {
            events.push(ev);
        }
        events
    }

    fn process_line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            return self.flush_event();
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => {
                self.current_event = Some(value.to_string());
            }
            "data" => {
                self.data_lines.push(value.to_string());
            }
            _ => {}
        }
        None
    }

    fn flush_event(&mut self) -> Option<SseEvent> {
        if self.data_lines.is_empty() && self.current_event.is_none() {
            return None;
        }
        let event = self
            .current_event
            .take()
            .unwrap_or_else(|| "message".to_string());
        let data = std::mem::take(&mut self.data_lines).join("\n");
        Some(SseEvent { event, data })
    }
}

impl HttpMcpClient {
    /// Creates a new `HttpMcpClient` targeting `url` with default timeouts (30s init, 60s call).
    pub fn new(
        url: &str,
        transport: HttpTransport,
        headers: &BTreeMap<String, String>,
    ) -> anyhow::Result<Self> {
        Self::with_timeouts(
            url,
            transport,
            headers,
            DEFAULT_INIT_TIMEOUT,
            DEFAULT_CALL_TIMEOUT,
        )
    }

    /// Creates a new `HttpMcpClient` targeting `url` with explicit init and call timeouts.
    pub fn with_timeouts(
        url: &str,
        transport: HttpTransport,
        headers: &BTreeMap<String, String>,
        init_timeout: Duration,
        call_timeout: Duration,
    ) -> anyhow::Result<Self> {
        let base_url =
            Url::parse(url).with_context(|| format!("invalid MCP server URL '{url}'"))?;
        let header_map = build_header_map(headers)?;
        let client = Client::builder()
            .build()
            .context("failed to build reqwest HTTP client")?;
        let now = Instant::now();

        Ok(Self {
            client,
            transport,
            base_url: base_url.clone(),
            post_endpoint: AsyncMutex::new(base_url),
            headers: header_map,
            session_id: AsyncMutex::new(None),
            next_req_id: AtomicU64::new(1),
            pending: Arc::new(DashMap::new()),
            sse_task: StdMutex::new(None),
            sse_stream_active: Arc::new(AtomicBool::new(false)),
            last_used: StdMutex::new(now),
            started_at: now,
            alive: Arc::new(AtomicBool::new(true)),
            init_timeout,
            call_timeout,
            capabilities: StdMutex::new(None),
        })
    }

    /// Returns the transport variant used by this client.
    pub fn transport(&self) -> HttpTransport {
        self.transport
    }

    /// Returns `true` if the client has not been shut down or disconnected.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Updates `last_used` to the current monotonic timestamp.
    pub fn touch(&self) {
        if let Ok(mut guard) = self.last_used.lock() {
            *guard = Instant::now();
        }
    }

    /// Returns the `Instant` when this client was created.
    pub fn started_at(&self) -> Instant {
        self.started_at
    }

    /// Returns how long this client has been idle since its last use.
    pub fn idle_duration(&self) -> Duration {
        self.last_used
            .lock()
            .map(|g| g.elapsed())
            .unwrap_or_else(|p| p.into_inner().elapsed())
    }

    async fn start_sse_listener_if_needed(&self) -> anyhow::Result<()> {
        if self.transport != HttpTransport::Sse || self.sse_stream_active.load(Ordering::Acquire) {
            return Ok(());
        }

        let req = self
            .client
            .get(self.base_url.clone())
            .headers(self.headers.clone())
            .header(ACCEPT, "text/event-stream");

        let resp = match tokio::time::timeout(self.init_timeout, req.send()).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(err)) => {
                return Err(err).with_context(|| {
                    format!("failed to connect SSE stream at '{}'", self.base_url)
                });
            }
            Err(_) => {
                anyhow::bail!(
                    "SSE connection to '{}' timed out after {:?}",
                    self.base_url,
                    self.init_timeout
                );
            }
        };

        let status = resp.status();
        // Some servers configured as SSE only implement POST and return 404/405 to GET.
        if status == StatusCode::METHOD_NOT_ALLOWED || status == StatusCode::NOT_IMPLEMENTED {
            tracing::debug!(
                url = %self.base_url,
                %status,
                "SSE GET endpoint returned {}; falling back to direct HTTP POST",
                status
            );
            return Ok(());
        }

        if !status.is_success() {
            let body = read_error_body(resp).await;
            anyhow::bail!(
                "SSE GET '{}' failed with HTTP {}: {}",
                self.base_url,
                status,
                body
            );
        }

        let is_event_stream = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|ct| ct.to_ascii_lowercase().contains("text/event-stream"))
            .unwrap_or(false);

        if !is_event_stream {
            return Ok(());
        }

        if let Some(sid) = extract_session_id(resp.headers()) {
            *self.session_id.lock().await = Some(sid);
        }

        let (endpoint_tx, endpoint_rx) = oneshot::channel::<Url>();
        let base_url = self.base_url.clone();
        let pending = Arc::clone(&self.pending);
        let alive = Arc::clone(&self.alive);
        let sse_active = Arc::clone(&self.sse_stream_active);
        sse_active.store(true, Ordering::Release);

        let handle = tokio::spawn(Self::sse_reader_loop(
            resp,
            base_url,
            pending,
            alive,
            sse_active,
            endpoint_tx,
        ));
        if let Ok(mut guard) = self.sse_task.lock() {
            if let Some(prev) = guard.take() {
                prev.abort();
            }
            *guard = Some(handle);
        }

        let endpoint_wait = self.init_timeout.min(Duration::from_secs(5));
        if let Ok(Ok(resolved_endpoint)) = tokio::time::timeout(endpoint_wait, endpoint_rx).await {
            *self.post_endpoint.lock().await = resolved_endpoint;
        }

        Ok(())
    }

    async fn sse_reader_loop(
        resp: reqwest::Response,
        base_url: Url,
        pending: Arc<DashMap<u64, oneshot::Sender<JsonRpcResponse>>>,
        alive: Arc<AtomicBool>,
        sse_active: Arc<AtomicBool>,
        endpoint_tx: oneshot::Sender<Url>,
    ) {
        let mut endpoint_tx = Some(endpoint_tx);
        let mut parser = SseParser::default();
        let mut stream = resp.bytes_stream();

        while let Some(chunk_res) = stream.next().await {
            match chunk_res {
                Ok(bytes) => {
                    for ev in parser.push_bytes(&bytes) {
                        Self::handle_sse_event(&ev, &base_url, &pending, &mut endpoint_tx);
                    }
                }
                Err(err) => {
                    tracing::warn!(url = %base_url, error = %err, "SSE stream read error");
                    break;
                }
            }
        }

        for ev in parser.finish() {
            Self::handle_sse_event(&ev, &base_url, &pending, &mut endpoint_tx);
        }

        sse_active.store(false, Ordering::Release);
        alive.store(false, Ordering::Release);
        drain_pending(&pending);
    }

    fn handle_sse_event(
        ev: &SseEvent,
        base_url: &Url,
        pending: &DashMap<u64, oneshot::Sender<JsonRpcResponse>>,
        endpoint_tx: &mut Option<oneshot::Sender<Url>>,
    ) {
        if ev.event == "endpoint" {
            let trimmed = ev.data.trim();
            if !trimmed.is_empty() {
                match base_url.join(trimmed) {
                    Ok(resolved) => {
                        if let Some(tx) = endpoint_tx.take() {
                            let _ = tx.send(resolved);
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            url = %base_url,
                            endpoint = %trimmed,
                            error = %err,
                            "failed to resolve SSE endpoint URL"
                        );
                    }
                }
            }
            return;
        }

        if ev.data.trim().is_empty() {
            return;
        }

        match parse_jsonrpc_response_from_str(&ev.data) {
            Some(resp) => dispatch_response(pending, resp),
            None => {
                tracing::debug!(
                    event = %ev.event,
                    data = %ev.data,
                    "ignoring non-response SSE event"
                );
            }
        }
    }

    /// Sends a JSON-RPC 2.0 request over HTTP POST (handling both `application/json` and
    /// `text/event-stream` responses) and awaits the response within `timeout`.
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
            anyhow::bail!("HTTP MCP client ({}) is no longer alive", self.base_url);
        }

        if update_last_used {
            self.touch();
        }

        let id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let id_i64 = i64::try_from(id).context("JSON-RPC request ID overflowed i64")?;
        let req_payload = JsonRpcRequest::new(id_i64, method, params);

        let endpoint = self.post_endpoint.lock().await.clone();
        let session_id = self.session_id.lock().await.clone();

        let sse_active = self.sse_stream_active.load(Ordering::Acquire);
        let rx = if sse_active {
            let (tx, rx) = oneshot::channel();
            self.pending.insert(id, tx);
            Some(rx)
        } else {
            None
        };

        let mut builder = self
            .client
            .post(endpoint.clone())
            .headers(self.headers.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .json(&req_payload);

        if let Some(sid) = session_id {
            builder = builder.header("Mcp-Session-Id", sid);
        }

        let started = Instant::now();
        let resp = match tokio::time::timeout(timeout, builder.send()).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(err)) => {
                self.pending.remove(&id);
                return Err(err)
                    .with_context(|| format!("HTTP POST '{method}' to '{endpoint}' failed"));
            }
            Err(_) => {
                self.pending.remove(&id);
                anyhow::bail!(
                    "HTTP MCP request '{method}' to '{endpoint}' timed out after {:?}",
                    timeout
                );
            }
        };

        if let Some(sid) = extract_session_id(resp.headers()) {
            *self.session_id.lock().await = Some(sid);
        }

        let status = resp.status();
        if !status.is_success() {
            self.pending.remove(&id);
            let body = read_error_body(resp).await;
            anyhow::bail!(
                "HTTP MCP request '{method}' to '{endpoint}' failed with status {status}: {body}"
            );
        }

        let remaining = timeout.saturating_sub(started.elapsed());
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        let rpc_resp = if status == StatusCode::ACCEPTED {
            if let Some(rx) = rx {
                await_pending_response(rx, remaining, id, method, &self.pending).await?
            } else {
                anyhow::bail!(
                    "HTTP MCP request '{method}' received 202 Accepted without an active SSE stream"
                );
            }
        } else if content_type.contains("text/event-stream") {
            let parsed = read_sse_response_for_id(resp, id, remaining).await?;
            self.pending.remove(&id);
            match parsed {
                Some(r) => r,
                None => {
                    if let Some(rx) = rx {
                        let rem2 = timeout.saturating_sub(started.elapsed());
                        await_pending_response(rx, rem2, id, method, &self.pending).await?
                    } else {
                        anyhow::bail!(
                            "HTTP MCP SSE response for '{method}' ended without a matching JSON-RPC response"
                        );
                    }
                }
            }
        } else {
            let body_bytes = match tokio::time::timeout(remaining, resp.bytes()).await {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(err)) => {
                    self.pending.remove(&id);
                    return Err(err).with_context(|| {
                        format!("failed reading HTTP MCP response body for '{method}'")
                    });
                }
                Err(_) => {
                    self.pending.remove(&id);
                    anyhow::bail!(
                        "HTTP MCP response body for '{method}' timed out after {:?}",
                        timeout
                    );
                }
            };

            if body_bytes.is_empty() {
                if let Some(rx) = rx {
                    let rem2 = timeout.saturating_sub(started.elapsed());
                    await_pending_response(rx, rem2, id, method, &self.pending).await?
                } else {
                    anyhow::bail!(
                        "HTTP MCP request '{method}' returned empty response body (status {status})"
                    );
                }
            } else {
                self.pending.remove(&id);
                let body_str = String::from_utf8_lossy(&body_bytes);
                parse_jsonrpc_response_from_str(body_str.trim()).with_context(|| {
                    format!("failed to parse JSON-RPC response for '{method}': {body_str}")
                })?
            }
        };

        if update_last_used {
            self.touch();
        }

        if let Some(err) = rpc_resp.error {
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

        Ok(rpc_resp.result.unwrap_or(Value::Null))
    }

    /// Sends a JSON-RPC 2.0 notification over HTTP POST.
    pub async fn notify(&self, method: &str, params: Option<Value>) -> anyhow::Result<()> {
        if !self.is_alive() {
            anyhow::bail!("HTTP MCP client ({}) is no longer alive", self.base_url);
        }

        self.touch();

        let notif = JsonRpcNotification::new(method, params);
        let endpoint = self.post_endpoint.lock().await.clone();
        let session_id = self.session_id.lock().await.clone();

        let mut builder = self
            .client
            .post(endpoint.clone())
            .headers(self.headers.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .json(&notif);

        if let Some(sid) = session_id {
            builder = builder.header("Mcp-Session-Id", sid);
        }

        let resp = tokio::time::timeout(self.init_timeout, builder.send())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "HTTP MCP notification '{method}' to '{endpoint}' timed out after {:?}",
                    self.init_timeout
                )
            })?
            .with_context(|| format!("HTTP MCP notification '{method}' to '{endpoint}' failed"))?;

        if let Some(sid) = extract_session_id(resp.headers()) {
            *self.session_id.lock().await = Some(sid);
        }

        let status = resp.status();
        if !status.is_success() {
            let body = read_error_body(resp).await;
            anyhow::bail!(
                "HTTP MCP notification '{method}' to '{endpoint}' failed with status {status}: {body}"
            );
        }

        Ok(())
    }

    /// Connects (establishing the SSE stream if `transport = "sse"`) and performs the MCP
    /// `initialize` + `notifications/initialized` handshake.
    pub async fn initialize(&self) -> anyhow::Result<InitializeResult> {
        self.start_sse_listener_if_needed().await?;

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
            .context("HTTP MCP initialize handshake failed")?;

        let init: InitializeResult =
            serde_json::from_value(result).context("failed to deserialize MCP InitializeResult")?;

        if let Ok(mut caps) = self.capabilities.lock() {
            *caps = Some(init.capabilities.clone());
        }

        self.notify("notifications/initialized", None)
            .await
            .context("failed to send notifications/initialized over HTTP")?;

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

    /// Lists resources exposed by the remote MCP server via `resources/list`.
    pub async fn list_resources(&self) -> anyhow::Result<Vec<Resource>> {
        let raw = self
            .request("resources/list", None, self.call_timeout)
            .await
            .context("HTTP MCP resources/list request failed")?;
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
            .with_context(|| format!("HTTP MCP resources/read '{uri}' failed"))?;
        serde_json::from_value(raw).context("failed to deserialize MCP ReadResourceResult")
    }

    /// Lists prompts exposed by the remote MCP server via `prompts/list`.
    pub async fn list_prompts(&self) -> anyhow::Result<Vec<Prompt>> {
        let raw = self
            .request("prompts/list", None, self.call_timeout)
            .await
            .context("HTTP MCP prompts/list request failed")?;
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
            .with_context(|| format!("HTTP MCP prompts/get '{name}' failed"))?;
        serde_json::from_value(raw).context("failed to deserialize MCP GetPromptResult")
    }

    /// Fetches all tools exposed by the remote MCP server, following `nextCursor` pagination.
    pub async fn list_tools(&self) -> anyhow::Result<Vec<Tool>> {
        let mut all_tools = Vec::new();
        let mut cursor: Option<String> = None;

        for _ in 0..MAX_TOOL_PAGES {
            let params = cursor.as_ref().map(|c| json!({ "cursor": c }));
            let raw = self
                .request("tools/list", params, self.call_timeout)
                .await
                .context("HTTP MCP tools/list request failed")?;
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

    /// Invokes a remote MCP tool via `tools/call` using the configured `call_timeout`.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> anyhow::Result<CallToolResult> {
        self.call_tool_with_timeout(name, arguments, self.call_timeout)
            .await
    }

    /// Invokes a remote MCP tool via `tools/call` with an explicit timeout.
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
            .with_context(|| format!("HTTP MCP tools/call '{name}' failed"))?;

        serde_json::from_value(raw).context("failed to deserialize MCP CallToolResult")
    }

    /// Sends a JSON-RPC `ping` request to check server responsiveness.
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

    /// Gracefully closes the HTTP/SSE session, aborting any SSE listener task.
    pub async fn shutdown(&self) {
        if !self.alive.swap(false, Ordering::AcqRel) {
            return;
        }
        self.sse_stream_active.store(false, Ordering::Release);

        if let Ok(mut guard) = self.sse_task.lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
        drain_pending(&self.pending);

        if let Some(sid) = self.session_id.lock().await.take() {
            let endpoint = self.post_endpoint.lock().await.clone();
            let req = self
                .client
                .delete(endpoint)
                .headers(self.headers.clone())
                .header("Mcp-Session-Id", sid);
            let _ = tokio::time::timeout(Duration::from_secs(2), req.send()).await;
        }
    }
}

impl Drop for HttpMcpClient {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.sse_stream_active.store(false, Ordering::Release);
        if let Ok(mut guard) = self.sse_task.lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
    }
}

fn build_header_map(headers: &BTreeMap<String, String>) -> anyhow::Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("invalid HTTP header name '{name}'"))?;
        let header_value = HeaderValue::from_str(value)
            .with_context(|| format!("invalid HTTP header value for '{name}'"))?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}

fn extract_session_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

async fn read_error_body(resp: reqwest::Response) -> String {
    match tokio::time::timeout(Duration::from_secs(2), resp.bytes()).await {
        Ok(Ok(bytes)) => {
            let slice = if bytes.len() > MAX_ERROR_BODY_BYTES {
                &bytes[..MAX_ERROR_BODY_BYTES]
            } else {
                &bytes[..]
            };
            String::from_utf8_lossy(slice).trim().to_string()
        }
        _ => String::new(),
    }
}

fn parse_jsonrpc_response_from_str(raw: &str) -> Option<JsonRpcResponse> {
    if let Ok(JsonRpcMessage::Response(resp)) = serde_json::from_str::<JsonRpcMessage>(raw) {
        return Some(resp);
    }
    if let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(raw) {
        if resp.result.is_some() || resp.error.is_some() {
            return Some(resp);
        }
    }
    None
}

fn response_matches_id(resp: &JsonRpcResponse, expected_id: u64) -> bool {
    match &resp.id {
        Some(JsonRpcId::Number(n)) if *n >= 0 => *n as u64 == expected_id,
        None => resp.error.is_some(),
        _ => false,
    }
}

fn dispatch_response(
    pending: &DashMap<u64, oneshot::Sender<JsonRpcResponse>>,
    resp: JsonRpcResponse,
) {
    if let Some(JsonRpcId::Number(n)) = &resp.id {
        if *n >= 0 {
            let req_id = *n as u64;
            if let Some((_, tx)) = pending.remove(&req_id) {
                let _ = tx.send(resp);
            }
        }
    }
}

fn drain_pending(pending: &DashMap<u64, oneshot::Sender<JsonRpcResponse>>) {
    let keys: Vec<u64> = pending.iter().map(|e| *e.key()).collect();
    for key in keys {
        pending.remove(&key);
    }
}

async fn await_pending_response(
    rx: oneshot::Receiver<JsonRpcResponse>,
    timeout: Duration,
    id: u64,
    method: &str,
    pending: &DashMap<u64, oneshot::Sender<JsonRpcResponse>>,
) -> anyhow::Result<JsonRpcResponse> {
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(_)) => {
            anyhow::bail!("SSE stream closed while awaiting response for '{method}'");
        }
        Err(_) => {
            pending.remove(&id);
            anyhow::bail!(
                "HTTP MCP request '{method}' timed out waiting on SSE stream after {:?}",
                timeout
            );
        }
    }
}

async fn read_sse_response_for_id(
    resp: reqwest::Response,
    expected_id: u64,
    timeout: Duration,
) -> anyhow::Result<Option<JsonRpcResponse>> {
    let mut parser = SseParser::default();
    let mut stream = resp.bytes_stream();

    let read_fut = async {
        while let Some(chunk_res) = stream.next().await {
            let bytes = chunk_res.context("error reading SSE HTTP response stream")?;
            for ev in parser.push_bytes(&bytes) {
                if ev.data.trim().is_empty() {
                    continue;
                }
                if let Some(rpc_resp) = parse_jsonrpc_response_from_str(&ev.data) {
                    if response_matches_id(&rpc_resp, expected_id) {
                        return Ok(Some(rpc_resp));
                    }
                }
            }
        }

        for ev in parser.finish() {
            if ev.data.trim().is_empty() {
                continue;
            }
            if let Some(rpc_resp) = parse_jsonrpc_response_from_str(&ev.data) {
                if response_matches_id(&rpc_resp, expected_id) {
                    return Ok(Some(rpc_resp));
                }
            }
        }

        Ok::<Option<JsonRpcResponse>, anyhow::Error>(None)
    };

    tokio::time::timeout(timeout, read_fut).await.map_err(|_| {
        anyhow::anyhow!(
            "timed out after {:?} reading SSE response for request id {expected_id}",
            timeout
        )
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::mcp::ToolContent;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    async fn read_http_request(
        socket: &mut tokio::net::TcpStream,
    ) -> Option<(String, String, Vec<(String, String)>, String)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end;
        loop {
            let n = socket.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }

        let head = String::from_utf8_lossy(&buf[..header_end - 4]).to_string();
        let mut lines = head.split("\r\n");
        let req_line = lines.next()?.to_string();
        let mut parts = req_line.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();

        let mut headers = Vec::new();
        let mut content_length = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let k_trim = k.trim().to_string();
                let v_trim = v.trim().to_string();
                if k_trim.eq_ignore_ascii_case("content-length") {
                    content_length = v_trim.parse().unwrap_or(0);
                }
                headers.push((k_trim, v_trim));
            }
        }

        while buf.len() < header_end + content_length {
            let n = socket.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }

        let body =
            String::from_utf8_lossy(&buf[header_end..(header_end + content_length).min(buf.len())])
                .to_string();
        Some((method, path, headers, body))
    }

    fn dispatch_mock_rpc(body: &str) -> (bool, Option<String>) {
        let msg: Value = serde_json::from_str(body).unwrap();
        let method = msg["method"].as_str().unwrap_or("");
        let id = msg.get("id").cloned();

        match method {
            "initialize" => (
                false,
                Some(
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "tools": { "listChanged": false } },
                            "serverInfo": { "name": "mock-http", "version": "0.2.0" }
                        }
                    })
                    .to_string(),
                ),
            ),
            "notifications/initialized" => (true, None),
            "tools/list" => (
                false,
                Some(
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "echo_http",
                                "description": "Echo via HTTP",
                                "inputSchema": { "type": "object" }
                            }]
                        }
                    })
                    .to_string(),
                ),
            ),
            "tools/call" => {
                let text = msg["params"]["arguments"]["msg"]
                    .as_str()
                    .unwrap_or("empty");
                (
                    false,
                    Some(
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": format!("http:{text}") }]
                            }
                        })
                        .to_string(),
                    ),
                )
            }
            "ping" => (
                false,
                Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} }).to_string()),
            ),
            _ => (
                false,
                Some(
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": "method not found" }
                    })
                    .to_string(),
                ),
            ),
        }
    }

    #[tokio::test]
    async fn streamable_http_json_and_sse_post_responses() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    while let Some((method, path, headers, body)) =
                        read_http_request(&mut socket).await
                    {
                        if method == "DELETE" {
                            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                            let _ = socket.write_all(resp.as_bytes()).await;
                            continue;
                        }

                        // Verify custom header is attached on every request.
                        assert!(
                            headers.iter().any(|(k, v)| {
                                k.eq_ignore_ascii_case("authorization") && v == "Bearer secret-tok"
                            }),
                            "missing Authorization header: {headers:?}"
                        );

                        let (is_notif, reply) = dispatch_mock_rpc(&body);
                        if is_notif {
                            let resp = "HTTP/1.1 202 Accepted\r\nMcp-Session-Id: sess-1\r\nContent-Length: 0\r\n\r\n";
                            let _ = socket.write_all(resp.as_bytes()).await;
                            continue;
                        }

                        let json_reply = reply.unwrap();
                        if path == "/sse-post" {
                            let sse_body = format!("event: message\ndata: {json_reply}\n\n");
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: sess-1\r\nContent-Length: {}\r\n\r\n{}",
                                sse_body.len(),
                                sse_body
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        } else {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-1\r\nContent-Length: {}\r\n\r\n{}",
                                json_reply.len(),
                                json_reply
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        }
                    }
                });
            }
        });

        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), "Bearer secret-tok".to_string());

        // 1) Direct application/json Streamable HTTP
        let client = HttpMcpClient::new(
            &format!("http://{addr}/mcp"),
            HttpTransport::StreamableHttp,
            &headers,
        )
        .unwrap();
        let init = client.initialize().await.unwrap();
        assert_eq!(init.server_info.name, "mock-http");

        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo_http");

        let call_res = client
            .call_tool("echo_http", json!({ "msg": "world" }))
            .await
            .unwrap();
        assert_eq!(
            call_res.content,
            vec![ToolContent::Text {
                text: "http:world".to_string()
            }]
        );
        client.ping().await.unwrap();
        client.shutdown().await;
        assert!(!client.is_alive());

        // 2) text/event-stream response on POST
        let sse_post_client = HttpMcpClient::new(
            &format!("http://{addr}/sse-post"),
            HttpTransport::StreamableHttp,
            &headers,
        )
        .unwrap();
        sse_post_client.initialize().await.unwrap();
        let res2 = sse_post_client
            .call_tool("echo_http", json!({ "msg": "stream" }))
            .await
            .unwrap();
        assert_eq!(
            res2.content,
            vec![ToolContent::Text {
                text: "http:stream".to_string()
            }]
        );
        sse_post_client.shutdown().await;

        server_task.abort();
    }

    #[tokio::test]
    async fn classic_sse_transport_with_endpoint_event_and_async_messages() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (sse_tx, sse_rx) = mpsc::unbounded_channel::<String>();
        let sse_rx = Arc::new(AsyncMutex::new(Some(sse_rx)));

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let sse_tx = sse_tx.clone();
                let sse_rx = Arc::clone(&sse_rx);

                tokio::spawn(async move {
                    while let Some((method, path, _headers, body)) =
                        read_http_request(&mut socket).await
                    {
                        if method == "GET" && path == "/sse" {
                            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\nevent: endpoint\ndata: /messages?session=abc\n\n";
                            if socket.write_all(head.as_bytes()).await.is_err() {
                                return;
                            }
                            if let Some(mut rx) = sse_rx.lock().await.take() {
                                while let Some(msg) = rx.recv().await {
                                    let frame = format!("event: message\ndata: {msg}\n\n");
                                    if socket.write_all(frame.as_bytes()).await.is_err() {
                                        break;
                                    }
                                }
                            }
                            return;
                        } else if method == "POST" && path == "/messages?session=abc" {
                            let (is_notif, reply) = dispatch_mock_rpc(&body);
                            if !is_notif {
                                if let Some(r) = reply {
                                    let _ = sse_tx.send(r);
                                }
                            }
                            let resp = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n";
                            if socket.write_all(resp.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });

        let client = HttpMcpClient::new(
            &format!("http://{addr}/sse"),
            HttpTransport::Sse,
            &BTreeMap::new(),
        )
        .unwrap();

        let init = client.initialize().await.unwrap();
        assert_eq!(init.server_info.name, "mock-http");

        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo_http");

        let res = client
            .call_tool("echo_http", json!({ "msg": "legacy-sse" }))
            .await
            .unwrap();
        assert_eq!(
            res.content,
            vec![ToolContent::Text {
                text: "http:legacy-sse".to_string()
            }]
        );

        client.shutdown().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn http_error_status_and_invalid_config_surface_errors() {
        let mut bad_headers = BTreeMap::new();
        bad_headers.insert("Invalid Header Name".to_string(), "val".to_string());
        assert!(HttpMcpClient::new(
            "http://127.0.0.1:1/mcp",
            HttpTransport::StreamableHttp,
            &bad_headers
        )
        .is_err());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let _ = read_http_request(&mut socket).await;
                let body = "internal backend failure";
                let resp = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let client = HttpMcpClient::new(
            &format!("http://{addr}/mcp"),
            HttpTransport::StreamableHttp,
            &BTreeMap::new(),
        )
        .unwrap();
        let err = client.initialize().await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("500") && msg.contains("internal backend failure"));

        server_task.abort();
    }
}
