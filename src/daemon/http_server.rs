use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::Context;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::protocol::jsonrpc::{
    JsonRpcError, JsonRpcId, JsonRpcMessage, JsonRpcRequest, JsonRpcResponse,
};
use crate::protocol::mcp::{
    CallToolParams, InitializeParams, InitializeResult, McpError, ServerCapabilities, ServerInfo,
    ToolsCapability, ToolsListResult, MCP_PROTOCOL_VERSION,
};
use crate::router::meta_tools::{
    call_downstream_tool, execute_meta_tool, is_meta_tool, meta_tool_definitions, RouterContext,
};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

pub type MetricsProvider = Arc<dyn Fn() -> String + Send + Sync>;

/// Streamable HTTP server exposing Conduit MCP over `/mcp`, Prometheus `/metrics`,
/// and Kubernetes-style `/healthz` + `/readyz` probes using `tokio::net::TcpListener`.
pub struct HttpServer {
    bind_addr: String,
    auth_token: Option<String>,
    ctx: Arc<RouterContext>,
    metrics_provider: MetricsProvider,
    bound_addr: StdMutex<Option<SocketAddr>>,
}

impl HttpServer {
    /// Creates a new `HttpServer` configured to bind `bind_addr`.
    pub fn new(
        bind_addr: impl Into<String>,
        auth_token: Option<String>,
        ctx: Arc<RouterContext>,
        metrics_provider: MetricsProvider,
    ) -> Self {
        Self {
            bind_addr: bind_addr.into(),
            auth_token: auth_token.filter(|t| !t.is_empty()),
            ctx,
            metrics_provider,
            bound_addr: StdMutex::new(None),
        }
    }

    /// Returns the actual bound `SocketAddr` once `serve` or `serve_with_listener` has started.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.bound_addr
            .lock()
            .map(|g| *g)
            .unwrap_or_else(|p| *p.into_inner())
    }

    /// Binds `self.bind_addr` and serves HTTP requests until `shutdown` receives `true`
    /// (or its sender is dropped).
    pub async fn serve(&self, shutdown: watch::Receiver<bool>) -> anyhow::Result<()> {
        let listener = TcpListener::bind(&self.bind_addr).await.with_context(|| {
            format!("failed to bind Conduit HTTP server to '{}'", self.bind_addr)
        })?;
        self.serve_with_listener(listener, shutdown).await
    }

    /// Serves HTTP requests on an already-bound `TcpListener` until `shutdown` receives `true`
    /// (or its sender is dropped).
    pub async fn serve_with_listener(
        &self,
        listener: TcpListener,
        mut shutdown: watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        if let Ok(addr) = listener.local_addr() {
            if let Ok(mut guard) = self.bound_addr.lock() {
                *guard = Some(addr);
            }
        }

        let (conn_shutdown_tx, conn_shutdown_rx) = watch::channel(false);
        let mut conn_tasks: JoinSet<()> = JoinSet::new();

        let loop_res: anyhow::Result<()> = loop {
            while let Some(res) = conn_tasks.try_join_next() {
                if let Err(err) = res {
                    tracing::warn!(error = %err, "HTTP server connection task panicked");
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
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _peer)) => {
                            let ctx = Arc::clone(&self.ctx);
                            let auth_token = self.auth_token.clone();
                            let metrics_provider = Arc::clone(&self.metrics_provider);
                            let conn_shutdown = conn_shutdown_rx.clone();
                            conn_tasks.spawn(async move {
                                if let Err(err) = serve_http_connection(
                                    stream,
                                    ctx,
                                    auth_token.as_deref(),
                                    metrics_provider,
                                    conn_shutdown,
                                )
                                .await
                                {
                                    tracing::debug!(error = %err, "HTTP connection closed with error");
                                }
                            });
                        }
                        Err(err) => {
                            break Err(err).context("failed accepting HTTP connection");
                        }
                    }
                }
            }
        };

        let _ = conn_shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while conn_tasks.join_next().await.is_some() {}
        })
        .await;
        conn_tasks.abort_all();

        loop_res
    }
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    close_after: bool,
}

async fn read_http_request<R: AsyncBufReadExt + AsyncReadExt + Unpin>(
    reader: &mut R,
) -> anyhow::Result<Option<ParsedHttpRequest>> {
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).await?;
    if n == 0 {
        return Ok(None);
    }

    // Tolerate stray CRLF before request line.
    while request_line.trim().is_empty() {
        request_line.clear();
        let n = reader.read_line(&mut request_line).await?;
        if n == 0 {
            return Ok(None);
        }
    }

    let mut total_header_bytes = request_line.len();
    let mut parts = request_line
        .trim_end_matches(&['\r', '\n'][..])
        .split_whitespace();
    let method = parts
        .next()
        .context("missing HTTP method")?
        .to_ascii_uppercase();
    let raw_target = parts.next().context("missing HTTP request target")?;
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_string();

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut close_after = false;

    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        total_header_bytes += n;
        if total_header_bytes > MAX_HEADER_BYTES {
            anyhow::bail!("HTTP request headers exceed {MAX_HEADER_BYTES} bytes");
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            let name_trim = name.trim().to_string();
            let val_trim = val.trim().to_string();
            if name_trim.eq_ignore_ascii_case("content-length") {
                content_length = Some(
                    val_trim
                        .parse::<usize>()
                        .context("invalid Content-Length header")?,
                );
            } else if name_trim.eq_ignore_ascii_case("transfer-encoding")
                && val_trim.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            } else if name_trim.eq_ignore_ascii_case("connection")
                && val_trim.eq_ignore_ascii_case("close")
            {
                close_after = true;
            }
            headers.push((name_trim, val_trim));
        }
    }

    let body = if chunked {
        read_chunked_body(reader).await?
    } else if let Some(len) = content_length {
        if len > MAX_BODY_BYTES {
            anyhow::bail!("HTTP request body ({len} bytes) exceeds limit {MAX_BODY_BYTES}");
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).await?;
        buf
    } else {
        Vec::new()
    };

    Ok(Some(ParsedHttpRequest {
        method,
        path,
        headers,
        body,
        close_after,
    }))
}

async fn read_chunked_body<R: AsyncBufReadExt + AsyncReadExt + Unpin>(
    reader: &mut R,
) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut size_line = String::new();
    loop {
        size_line.clear();
        let n = reader.read_line(&mut size_line).await?;
        if n == 0 {
            anyhow::bail!("unexpected EOF while reading chunked HTTP body");
        }
        let size_hex = size_line.trim().split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .with_context(|| format!("invalid chunked encoding size '{size_hex}'"))?;
        if chunk_len == 0 {
            // Drain trailer headers until empty line.
            loop {
                size_line.clear();
                let m = reader.read_line(&mut size_line).await?;
                if m == 0 || size_line.trim().is_empty() {
                    break;
                }
            }
            break;
        }
        if out.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
            anyhow::bail!("chunked HTTP body exceeds limit {MAX_BODY_BYTES}");
        }
        let mut chunk = vec![0u8; chunk_len];
        reader.read_exact(&mut chunk).await?;
        out.extend_from_slice(&chunk);

        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).await?;
    }
    Ok(out)
}

async fn serve_http_connection(
    stream: TcpStream,
    ctx: Arc<RouterContext>,
    auth_token: Option<&str>,
    metrics_provider: MetricsProvider,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let (read_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    loop {
        let req_opt = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
            res = read_http_request(&mut reader) => res?,
        };

        let Some(req) = req_opt else {
            break;
        };

        let close_after = req.close_after;
        let resp = route_http_request(&ctx, auth_token, &metrics_provider, req).await;
        writer.write_all(&resp).await?;
        writer.flush().await?;

        if close_after {
            break;
        }
    }

    Ok(())
}

async fn route_http_request(
    ctx: &RouterContext,
    auth_token: Option<&str>,
    metrics_provider: &MetricsProvider,
    req: ParsedHttpRequest,
) -> Vec<u8> {
    if req.method == "OPTIONS" {
        return build_http_response("204 No Content", "text/plain; charset=utf-8", &[], false);
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => build_http_response(
            "200 OK",
            "text/html; charset=utf-8",
            crate::daemon::web_ui::DASHBOARD_HTML.as_bytes(),
            false,
        ),
        ("GET", "/healthz") | ("GET", "/readyz") => {
            let body = json!({ "status": "ok", "service": "conduit" }).to_string();
            build_http_response("200 OK", "application/json", body.as_bytes(), false)
        }
        ("GET", "/api/status") => {
            if !is_authorized(&req.headers, auth_token) {
                let body = json!({ "error": "unauthorized" }).to_string();
                return build_http_response(
                    "401 Unauthorized",
                    "application/json",
                    body.as_bytes(),
                    true,
                );
            }
            let active_mcps: std::collections::HashSet<String> = ctx
                .pool
                .list_active()
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            let mut server_names: Vec<&String> = ctx.config.mcp_servers.keys().collect();
            server_names.sort();
            let mcps: Vec<serde_json::Value> = server_names
                .into_iter()
                .map(|name| {
                    let tools_count = ctx
                        .cache
                        .as_ref()
                        .and_then(|c| c.get_mcp_tools(name).ok())
                        .map(|t| t.len())
                        .unwrap_or(0);
                    json!({
                        "name": name,
                        "status": if active_mcps.contains(name) { "active" } else { "idle" },
                        "tools_count": tools_count,
                        "calls": 0,
                    })
                })
                .collect();
            let body = json!({
                "status": "ok",
                "version": env!("CARGO_PKG_VERSION"),
                "mcps": mcps,
            })
            .to_string();
            build_http_response("200 OK", "application/json", body.as_bytes(), false)
        }
        ("GET", "/api/skills") => {
            if !is_authorized(&req.headers, auth_token) {
                let body = json!({ "error": "unauthorized" }).to_string();
                return build_http_response(
                    "401 Unauthorized",
                    "application/json",
                    body.as_bytes(),
                    true,
                );
            }
            let skills: Vec<String> = ctx
                .skills
                .read()
                .map(|guard| guard.iter().map(|s| s.name.clone()).collect())
                .unwrap_or_default();
            let body = serde_json::to_string(&skills).unwrap_or_else(|_| "[]".to_string());
            build_http_response("200 OK", "application/json", body.as_bytes(), false)
        }
        ("GET", "/metrics") | ("GET", "/api/metrics") => {
            if !is_authorized(&req.headers, auth_token) {
                let body = json!({ "error": "unauthorized" }).to_string();
                return build_http_response(
                    "401 Unauthorized",
                    "application/json",
                    body.as_bytes(),
                    true,
                );
            }
            let metrics = (metrics_provider)();
            build_http_response(
                "200 OK",
                "text/plain; version=0.0.4; charset=utf-8",
                metrics.as_bytes(),
                false,
            )
        }
        ("POST", "/mcp") => {
            if !is_authorized(&req.headers, auth_token) {
                let body = json!({ "error": "unauthorized" }).to_string();
                return build_http_response(
                    "401 Unauthorized",
                    "application/json",
                    body.as_bytes(),
                    true,
                );
            }
            let body_str = String::from_utf8_lossy(&req.body);
            let trimmed = body_str.trim();
            match handle_jsonrpc_message(ctx, trimmed).await {
                Some(resp) => {
                    let encoded = serde_json::to_vec(&resp).unwrap_or_else(|e| {
                        serde_json::to_vec(&JsonRpcResponse::error(
                            None,
                            JsonRpcError::internal_error(e.to_string()),
                        ))
                        .unwrap_or_default()
                    });
                    build_http_response("200 OK", "application/json", &encoded, false)
                }
                None => build_http_response("202 Accepted", "application/json", &[], false),
            }
        }
        _ => {
            let body = json!({ "error": "not found" }).to_string();
            build_http_response("404 Not Found", "application/json", body.as_bytes(), false)
        }
    }
}

fn is_authorized(headers: &[(String, String)], expected_token: Option<&str>) -> bool {
    let Some(expected) = expected_token.filter(|t| !t.is_empty()) else {
        return true;
    };
    headers.iter().any(|(k, v)| {
        if !k.eq_ignore_ascii_case("authorization") {
            return false;
        }
        let Some((scheme, token)) = v.trim().split_once(' ') else {
            return false;
        };
        scheme.eq_ignore_ascii_case("bearer") && token.trim() == expected
    })
}

fn build_http_response(
    status: &str,
    content_type: &str,
    body: &[u8],
    include_www_authenticate: bool,
) -> Vec<u8> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type, Authorization\r\n",
        body.len()
    );
    if include_www_authenticate {
        head.push_str("WWW-Authenticate: Bearer\r\n");
    }
    head.push_str("\r\n");

    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

/// Parses and dispatches a single JSON-RPC 2.0 payload against `ctx`.
/// Returns `None` for notifications/responses (which map to `202 Accepted`).
pub async fn handle_jsonrpc_message(ctx: &RouterContext, raw: &str) -> Option<JsonRpcResponse> {
    let msg: JsonRpcMessage = match serde_json::from_str(raw) {
        Ok(m) => m,
        Err(err) => {
            return Some(JsonRpcResponse::error(
                None,
                JsonRpcError::parse_error(format!("invalid JSON-RPC message: {err}")),
            ));
        }
    };

    match msg {
        JsonRpcMessage::Request(req) => Some(handle_jsonrpc_request(ctx, req).await),
        JsonRpcMessage::Notification(notif) => {
            tracing::debug!(method = %notif.method, "received JSON-RPC notification over HTTP");
            None
        }
        JsonRpcMessage::Response(resp) => {
            tracing::debug!(id = ?resp.id, "ignoring unexpected JSON-RPC response over HTTP");
            None
        }
    }
}

async fn handle_jsonrpc_request(ctx: &RouterContext, req: JsonRpcRequest) -> JsonRpcResponse {
    let id = req.id.clone();
    match req.method.as_str() {
        "initialize" => match handle_initialize(ctx, req.params) {
            Ok(res) => ok_response(id, res),
            Err(err) => JsonRpcResponse::error(Some(id), err.into()),
        },
        "ping" => JsonRpcResponse::success(id, json!({})),
        "tools/list" => {
            let mut tools = meta_tool_definitions();
            tools.extend(ctx.activated_prefixed_tools());
            ok_response(
                id,
                ToolsListResult {
                    tools,
                    next_cursor: None,
                },
            )
        }
        "tools/call" => handle_tools_call(ctx, id, req.params).await,
        other => JsonRpcResponse::error(Some(id), JsonRpcError::method_not_found(other)),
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
) -> JsonRpcResponse {
    let val = match params {
        Some(v) if !v.is_null() => v,
        _ => {
            return JsonRpcResponse::error(
                Some(id),
                JsonRpcError::invalid_params("tools/call requires params"),
            );
        }
    };

    let call_params: CallToolParams = match serde_json::from_value(val) {
        Ok(p) => p,
        Err(err) => {
            return JsonRpcResponse::error(Some(id), JsonRpcError::invalid_params(err.to_string()));
        }
    };

    if is_meta_tool(&call_params.name) {
        match execute_meta_tool(ctx, &call_params).await {
            Ok(outcome) => ok_response(id, outcome.result),
            Err(err) => JsonRpcResponse::error(Some(id), err.into()),
        }
    } else if let Some((server, tool)) = call_params.name.split_once("__") {
        if let Err(err) = ctx.check_tool_allowed(server, tool) {
            return JsonRpcResponse::error(Some(id), err.into());
        }
        match call_downstream_tool(ctx, server, tool, call_params.arguments).await {
            Ok(res) => ok_response(id, res),
            Err(err) => JsonRpcResponse::error(Some(id), err.into()),
        }
    } else {
        JsonRpcResponse::error(Some(id), McpError::ToolNotFound(call_params.name).into())
    }
}

fn ok_response<T: serde::Serialize>(id: JsonRpcId, value: T) -> JsonRpcResponse {
    match serde_json::to_value(value) {
        Ok(v) => JsonRpcResponse::success(id, v),
        Err(err) => JsonRpcResponse::error(Some(id), JsonRpcError::internal_error(err.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use crate::catalog::schema_cache::SchemaCache;
    use crate::config::{Config, McpServerConfig};
    use crate::supervisor::pool::McpPool;

    const MOCK_HTTP_BACKEND_SCRIPT: &str = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"http-srv-mock","version":"0.4.0"}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo","inputSchema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"via-http-server"}]}}\n' "$id"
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
                args: vec!["-c".to_string(), MOCK_HTTP_BACKEND_SCRIPT.to_string()],
                env: HashMap::new(),
                description: "HTTP server test backend".to_string(),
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

    #[tokio::test]
    async fn http_server_serves_health_metrics_auth_cors_and_mcp_endpoints() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ctx = test_ctx();
        let pool = Arc::clone(&ctx.pool);

        let metrics_provider: MetricsProvider =
            Arc::new(|| "conduit_tool_calls_total 42\n".to_string());
        let server = Arc::new(HttpServer::new(
            addr.to_string(),
            Some("secret-token-123".to_string()),
            ctx,
            metrics_provider,
        ));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server_clone = Arc::clone(&server);
        let server_task = tokio::spawn(async move {
            server_clone
                .serve_with_listener(listener, shutdown_rx)
                .await
        });

        // Give serve_with_listener a moment to record local_addr.
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(server.local_addr(), Some(addr));

        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // 1. /healthz and /readyz stay open without auth.
        let hz = client.get(format!("{base}/healthz")).send().await.unwrap();
        assert_eq!(hz.status(), reqwest::StatusCode::OK);
        let hz_json: serde_json::Value = hz.json().await.unwrap();
        assert_eq!(hz_json["status"], "ok");
        assert_eq!(hz_json["service"], "conduit");

        let rz = client.get(format!("{base}/readyz")).send().await.unwrap();
        assert_eq!(rz.status(), reqwest::StatusCode::OK);

        // 2. OPTIONS /mcp returns 204 with CORS headers.
        let opt = client
            .request(reqwest::Method::OPTIONS, format!("{base}/mcp"))
            .send()
            .await
            .unwrap();
        assert_eq!(opt.status(), reqwest::StatusCode::NO_CONTENT);
        assert_eq!(
            opt.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
        assert_eq!(
            opt.headers()
                .get("access-control-allow-methods")
                .and_then(|v| v.to_str().ok()),
            Some("GET, POST, OPTIONS")
        );

        // 3. /metrics returns 401 without token and 200 with Bearer token.
        let metrics_unauth = client.get(format!("{base}/metrics")).send().await.unwrap();
        assert_eq!(metrics_unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        let metrics_ok = client
            .get(format!("{base}/metrics"))
            .bearer_auth("secret-token-123")
            .send()
            .await
            .unwrap();
        assert_eq!(metrics_ok.status(), reqwest::StatusCode::OK);
        assert_eq!(
            metrics_ok.text().await.unwrap(),
            "conduit_tool_calls_total 42\n"
        );

        // 4. POST /mcp rejects missing auth, then executes initialize, notifications, tools/list, tools/call.
        let mcp_unauth = client
            .post(format!("{base}/mcp"))
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
            .send()
            .await
            .unwrap();
        assert_eq!(mcp_unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        let init_resp = client
            .post(format!("{base}/mcp"))
            .bearer_auth("secret-token-123")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "test-http-client", "version": "1.0" }
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(init_resp.status(), reqwest::StatusCode::OK);
        let init_json: serde_json::Value = init_resp.json().await.unwrap();
        assert_eq!(init_json["id"], 1);
        assert_eq!(init_json["result"]["serverInfo"]["name"], "conduit");

        let notif_resp = client
            .post(format!("{base}/mcp"))
            .bearer_auth("secret-token-123")
            .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .send()
            .await
            .unwrap();
        assert_eq!(notif_resp.status(), reqwest::StatusCode::ACCEPTED);

        let list_resp = client
            .post(format!("{base}/mcp"))
            .bearer_auth("secret-token-123")
            .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
            .send()
            .await
            .unwrap();
        assert_eq!(list_resp.status(), reqwest::StatusCode::OK);
        let list_json: serde_json::Value = list_resp.json().await.unwrap();
        let tools = list_json["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "hub_search"));
        assert!(tools.iter().any(|t| t["name"] == "hub_call"));

        let call_resp = client
            .post(format!("{base}/mcp"))
            .bearer_auth("secret-token-123")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "hub_call",
                    "arguments": { "server": "echo_srv", "tool": "echo", "arguments": {} }
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(call_resp.status(), reqwest::StatusCode::OK);
        let call_json: serde_json::Value = call_resp.json().await.unwrap();
        assert_eq!(call_json["result"]["content"][0]["text"], "via-http-server");

        // 5. Unknown route -> 404 Not Found.
        let not_found = client.get(format!("{base}/unknown")).send().await.unwrap();
        assert_eq!(not_found.status(), reqwest::StatusCode::NOT_FOUND);

        // 6. Embedded Web UI on GET / and REST endpoints /api/status + /api/skills.
        let ui_resp = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(ui_resp.status(), reqwest::StatusCode::OK);
        assert_eq!(
            ui_resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        let ui_html = ui_resp.text().await.unwrap();
        assert!(ui_html.contains("<!DOCTYPE html>"));
        assert!(ui_html.contains("Conduit Meta-MCP Hub"));

        let status_unauth = client
            .get(format!("{base}/api/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(status_unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        let status_resp = client
            .get(format!("{base}/api/status"))
            .bearer_auth("secret-token-123")
            .send()
            .await
            .unwrap();
        assert_eq!(status_resp.status(), reqwest::StatusCode::OK);
        let status_json: serde_json::Value = status_resp.json().await.unwrap();
        assert_eq!(status_json["status"], "ok");
        assert_eq!(status_json["version"], env!("CARGO_PKG_VERSION"));
        assert!(status_json["mcps"].is_array());

        let skills_resp = client
            .get(format!("{base}/api/skills"))
            .bearer_auth("secret-token-123")
            .send()
            .await
            .unwrap();
        assert_eq!(skills_resp.status(), reqwest::StatusCode::OK);
        let skills_json: Vec<String> = skills_resp.json().await.unwrap();
        assert!(skills_json.is_empty());

        shutdown_tx.send(true).unwrap();
        server_task.await.unwrap().unwrap();
        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn http_server_api_skills_returns_loaded_skill_names_and_open_status() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ctx = test_ctx();
        ctx.replace_skills(vec![
            crate::catalog::scanner::SkillEntry {
                name: "rust-async".to_string(),
                description: "Async patterns".to_string(),
                ..Default::default()
            },
            crate::catalog::scanner::SkillEntry {
                name: "postgres-queries".to_string(),
                description: "SQL tuning".to_string(),
                ..Default::default()
            },
        ]);
        let pool = Arc::clone(&ctx.pool);

        let metrics_provider: MetricsProvider = Arc::new(String::new);
        let server = Arc::new(HttpServer::new(
            addr.to_string(),
            None,
            ctx,
            metrics_provider,
        ));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server_clone = Arc::clone(&server);
        let server_task = tokio::spawn(async move {
            server_clone
                .serve_with_listener(listener, shutdown_rx)
                .await
        });

        tokio::time::sleep(Duration::from_millis(10)).await;
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        let skills_resp = client
            .get(format!("{base}/api/skills"))
            .send()
            .await
            .unwrap();
        assert_eq!(skills_resp.status(), reqwest::StatusCode::OK);
        let skills: Vec<String> = skills_resp.json().await.unwrap();
        assert_eq!(skills, vec!["rust-async", "postgres-queries"]);

        shutdown_tx.send(true).unwrap();
        server_task.await.unwrap().unwrap();
        pool.shutdown_all().await;
    }
}
