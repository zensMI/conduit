use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::watch;

use conduit::catalog::search::SearchResult;
use conduit::config::{Config, McpServerConfig};
use conduit::protocol::jsonrpc::{JsonRpcId, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse};
use conduit::protocol::mcp::{
    CallToolResult, InitializeResult, ToolContent, ToolsListResult, MCP_PROTOCOL_VERSION,
};
use conduit::router::{RouterContext, RouterServer};
use conduit::supervisor::pool::McpPool;

fn conduit_bin() -> &'static str {
    env!("CARGO_BIN_EXE_conduit")
}

const STDIO_CALL_MOCK_PYTHON: &str = r#"
import json, sys

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method", "")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {"listChanged": False}},
                "serverInfo": {"name": "stdio-mock", "version": "0.1.0"},
            },
        }), flush=True)
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [{
                    "name": "greet",
                    "description": "Greet caller",
                    "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}}},
                }]
            },
        }), flush=True)
    elif method == "tools/call":
        args = params.get("arguments") or {}
        who = args.get("name", "world")
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"content": [{"type": "text", "text": f"hello {who}"}]},
        }), flush=True)
"#;

#[test]
fn e2e_v02_cli_search_lint_validate_completions_install_import_logs_call() {
    let tmp = tempfile::tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let config_dir = home_dir.join(".config/conduit");
    let skills_dir = config_dir.join("skills");
    let work_dir = tmp.path().join("workspace");
    std::fs::create_dir_all(&skills_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    std::fs::write(
        skills_dir.join("alpha-guide.md"),
        "---\nname: alpha-guide\ndescription: Alpha deployment workflow\ntags: [alpha, deploy]\n---\n# Alpha\n\nStep 1.\n",
    )
    .unwrap();
    std::fs::write(
        skills_dir.join("beta-guide.md"),
        "---\nname: beta-guide\ndescription: Beta testing workflow\ntags: [beta, test]\n---\n# Beta\n\nStep 2.\n",
    )
    .unwrap();

    let cache_db = tmp.path().join("state/catalog.db");
    let log_file = tmp.path().join("state/conduit.log");
    let valid_config = format!(
        r#"
[general]
default_idle_timeout_secs = 60
log_level = "info"
cache_db = "{}"
log_file = "{}"

[skills]
paths = ["{}"]

[mcp_servers.py_mock]
command = "python3"
args = ["-u", "-c", {}]
description = "Python mock MCP server"
allow_tools = ["greet"]
deny_tools = ["drop_*"]
"#,
        cache_db.display(),
        log_file.display(),
        skills_dir.display(),
        serde_json::to_string(STDIO_CALL_MOCK_PYTHON).unwrap(),
    );
    std::fs::write(config_dir.join("config.toml"), &valid_config).unwrap();

    std::fs::write(
        work_dir.join("conduit.md"),
        "---\nproject: v02-cli-demo\nskills:\n  - alpha-guide\nmcps:\n  - py_mock\n---\n# Demo\n",
    )
    .unwrap();

    // 1. `conduit index` uses sync_skills_incremental and reports added/updated vs unchanged
    let index1 = Command::new(conduit_bin())
        .arg("index")
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(
        index1.status.success(),
        "index1 failed: {}",
        String::from_utf8_lossy(&index1.stderr)
    );
    let index1_out = String::from_utf8_lossy(&index1.stdout);
    assert!(
        index1_out.contains("2 scanned, 2 added/updated, 0 unchanged, 0 pruned"),
        "unexpected first index output:\n{index1_out}"
    );
    assert!(
        index1_out.contains("[OK] py_mock: indexed 1 tool(s)"),
        "expected py_mock indexed:\n{index1_out}"
    );

    let index2 = Command::new(conduit_bin())
        .arg("index")
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(index2.status.success());
    let index2_out = String::from_utf8_lossy(&index2.stdout);
    assert!(
        index2_out.contains("2 scanned, 0 added/updated, 2 unchanged, 0 pruned"),
        "unexpected second incremental index output:\n{index2_out}"
    );

    // 2. `conduit search --json`
    let search_out = Command::new(conduit_bin())
        .args(["search", "alpha", "--kind", "all", "--limit", "5", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(
        search_out.status.success(),
        "search failed: {}",
        String::from_utf8_lossy(&search_out.stderr)
    );
    let search_results: Vec<SearchResult> = serde_json::from_slice(&search_out.stdout).unwrap();
    assert!(
        search_results
            .iter()
            .any(|r| r.id == "alpha-guide" && r.kind == "skill" && r.pinned),
        "expected pinned alpha-guide in search results: {search_results:?}"
    );

    // 3. `conduit lint-skills --json` (valid -> exit 0, broken -> exit non-zero)
    let lint_ok = Command::new(conduit_bin())
        .args(["lint-skills", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(lint_ok.status.success());
    let lint_ok_json: Value = serde_json::from_slice(&lint_ok.stdout).unwrap();
    assert_eq!(lint_ok_json["ok"], true);
    assert_eq!(lint_ok_json["errors"], 0);

    let broken_skill = skills_dir.join("broken.md");
    std::fs::write(&broken_skill, "---\nname: broken\nunclosed frontmatter").unwrap();
    let lint_err = Command::new(conduit_bin())
        .args(["lint-skills", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(!lint_err.status.success());
    let lint_err_json: Value = serde_json::from_slice(&lint_err.stdout).unwrap();
    assert_eq!(lint_err_json["ok"], false);
    assert!(lint_err_json["errors"].as_u64().unwrap() >= 1);
    std::fs::remove_file(&broken_skill).unwrap();

    // 4. `conduit validate --json` (valid -> exit 0, invalid ToolFilter glob -> exit non-zero)
    let validate_ok = Command::new(conduit_bin())
        .args(["validate", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(
        validate_ok.status.success(),
        "validate failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&validate_ok.stdout),
        String::from_utf8_lossy(&validate_ok.stderr)
    );
    let validate_ok_json: Value = serde_json::from_slice(&validate_ok.stdout).unwrap();
    assert_eq!(validate_ok_json["ok"], true);
    assert_eq!(validate_ok_json["errors"], json!([]));

    let bad_glob_config = format!(
        r#"{valid_config}
[mcp_servers.broken_filter]
command = "sh"
allow_tools = ["[unclosed"]
"#
    );
    std::fs::write(config_dir.join("config.toml"), &bad_glob_config).unwrap();
    let validate_bad = Command::new(conduit_bin())
        .args(["validate", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(!validate_bad.status.success());
    let validate_bad_json: Value = serde_json::from_slice(&validate_bad.stdout).unwrap();
    assert_eq!(validate_bad_json["ok"], false);
    assert!(
        validate_bad_json["errors"][0]
            .as_str()
            .unwrap()
            .contains("allow_tools"),
        "expected allow_tools error: {validate_bad_json}"
    );
    std::fs::write(config_dir.join("config.toml"), &valid_config).unwrap();

    // 5. `conduit completions bash`
    let completions_out = Command::new(conduit_bin())
        .args(["completions", "bash"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(completions_out.status.success());
    let comp_stdout = String::from_utf8_lossy(&completions_out.stdout);
    assert!(
        comp_stdout.contains("_conduit") && comp_stdout.contains("lint-skills"),
        "unexpected bash completions output:\n{comp_stdout}"
    );

    // 6. `conduit install claude --dry-run` and real install/uninstall with .bak
    let dry_run = Command::new(conduit_bin())
        .args([
            "install",
            "claude",
            "--dry-run",
            "--bin-path",
            "/usr/local/bin/conduit",
        ])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(dry_run.status.success());
    let dry_stdout = String::from_utf8_lossy(&dry_run.stdout);
    assert!(dry_stdout.contains("[DRY-RUN]"));
    assert!(dry_stdout.contains(".claude.json"));
    assert!(dry_stdout.contains("/usr/local/bin/conduit"));
    assert!(!home_dir.join(".claude.json").exists());

    std::fs::write(
        home_dir.join(".claude.json"),
        r#"{"mcpServers":{"existing":{"command":"node","args":["x.js"]}}}"#,
    )
    .unwrap();
    let install_claude = Command::new(conduit_bin())
        .args(["install", "claude", "--bin-path", "/opt/conduit"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(install_claude.status.success());
    assert!(home_dir.join(".claude.json.bak").is_file());
    let claude_json: Value =
        serde_json::from_str(&std::fs::read_to_string(home_dir.join(".claude.json")).unwrap())
            .unwrap();
    assert_eq!(claude_json["mcpServers"]["existing"]["command"], "node");
    assert_eq!(
        claude_json["mcpServers"]["conduit"]["command"],
        "/opt/conduit"
    );

    let uninstall_claude = Command::new(conduit_bin())
        .args(["uninstall", "claude"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(uninstall_claude.status.success());
    let claude_after: Value =
        serde_json::from_str(&std::fs::read_to_string(home_dir.join(".claude.json")).unwrap())
            .unwrap();
    assert!(claude_after["mcpServers"].get("conduit").is_none());
    assert_eq!(claude_after["mcpServers"]["existing"]["command"], "node");

    // 7. `conduit import --json` and `conduit import --apply --json`
    std::fs::create_dir_all(home_dir.join(".gemini")).unwrap();
    std::fs::write(
        home_dir.join(".gemini/settings.json"),
        r#"{"mcpServers":{"imported_srv":{"command":"echo","args":["hi"]}}}"#,
    )
    .unwrap();
    let import_preview = Command::new(conduit_bin())
        .args(["import", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(import_preview.status.success());
    let import_json: Value = serde_json::from_slice(&import_preview.stdout).unwrap();
    assert_eq!(import_json["applied"], false);
    let discovered_names: Vec<&str> = import_json["discovered"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert!(discovered_names.contains(&"imported_srv"));
    assert!(discovered_names.contains(&"existing"));

    let import_apply = Command::new(conduit_bin())
        .args(["import", "--apply", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(import_apply.status.success());
    let apply_json: Value = serde_json::from_slice(&import_apply.stdout).unwrap();
    assert_eq!(apply_json["applied"], true);
    let added_names: Vec<&str> = apply_json["added"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect();
    assert!(added_names.contains(&"imported_srv"));
    assert!(added_names.contains(&"existing"));
    assert!(config_dir.join("config.toml.bak").is_file());

    // Restore clean config.toml so `echo` doesn't fail doctor/later checks
    std::fs::write(config_dir.join("config.toml"), &valid_config).unwrap();

    // 8. `conduit status --json` and `conduit doctor --json`
    let status_json_out = Command::new(conduit_bin())
        .args(["status", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(status_json_out.status.success());
    let status_json: Value = serde_json::from_slice(&status_json_out.stdout).unwrap();
    assert_eq!(status_json["skills_found"], 2);
    assert_eq!(status_json["mcp_servers"], 1);

    let doctor_json_out = Command::new(conduit_bin())
        .args(["doctor", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(doctor_json_out.status.success());
    let doctor_json: Value = serde_json::from_slice(&doctor_json_out.stdout).unwrap();
    assert_eq!(doctor_json["ok"], true);
    assert_eq!(doctor_json["errors"], 0);

    // 9. `conduit call py_mock greet --args '{"name":"conduit"}' --json`
    let call_out = Command::new(conduit_bin())
        .args([
            "call",
            "py_mock",
            "greet",
            "--args",
            r#"{"name":"conduit"}"#,
            "--json",
        ])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(
        call_out.status.success(),
        "conduit call failed: {}",
        String::from_utf8_lossy(&call_out.stderr)
    );
    let call_res: CallToolResult = serde_json::from_slice(&call_out.stdout).unwrap();
    assert_eq!(
        call_res.content,
        vec![ToolContent::Text {
            text: "hello conduit".to_string()
        }]
    );

    // 10. `conduit logs --lines 2 --mcp py_mock`
    std::fs::write(
        &log_file,
        "2026-01-01 INFO other line\n2026-01-01 INFO server=py_mock started\n2026-01-01 INFO server=py_mock called greet\n",
    )
    .unwrap();
    let logs_out = Command::new(conduit_bin())
        .args(["logs", "--lines", "1", "--mcp", "py_mock"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(logs_out.status.success());
    let logs_stdout = String::from_utf8_lossy(&logs_out.stdout);
    assert_eq!(
        logs_stdout.trim(),
        "2026-01-01 INFO server=py_mock called greet"
    );
}

async fn send_request<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    id: i64,
    method: &str,
    params: Option<Value>,
) {
    let req = JsonRpcRequest::new(id, method, params);
    let encoded = serde_json::to_string(&req).unwrap();
    writer.write_all(encoded.as_bytes()).await.unwrap();
    writer.write_all(b"\n").await.unwrap();
    writer.flush().await.unwrap();
}

async fn send_notification<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    method: &str,
    params: Option<Value>,
) {
    let notif = JsonRpcNotification::new(method, params);
    let encoded = serde_json::to_string(&notif).unwrap();
    writer.write_all(encoded.as_bytes()).await.unwrap();
    writer.write_all(b"\n").await.unwrap();
    writer.flush().await.unwrap();
}

async fn read_line_json<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> Value {
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for server JSON-RPC line")
        .expect("failed reading from duplex stream");
    assert!(n > 0, "unexpected EOF waiting for JSON-RPC line");
    serde_json::from_str(line.trim()).expect("invalid JSON-RPC line from server")
}

async fn read_response_allow_error<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    expected_id: i64,
) -> JsonRpcResponse {
    let val = read_line_json(reader).await;
    let resp: JsonRpcResponse = serde_json::from_value(val).expect("expected JsonRpcResponse");
    assert_eq!(resp.id, Some(JsonRpcId::Number(expected_id)));
    resp
}

async fn read_ok_response<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    expected_id: i64,
) -> JsonRpcResponse {
    let resp = read_response_allow_error(reader, expected_id).await;
    assert!(
        resp.error.is_none(),
        "unexpected JSON-RPC error for id {expected_id}: {:?}",
        resp.error
    );
    resp
}

fn extract_first_text(result: &CallToolResult) -> &str {
    assert_ne!(
        result.is_error,
        Some(true),
        "unexpected tool error: {result:?}"
    );
    match result.content.first() {
        Some(ToolContent::Text { text }) => text.as_str(),
        other => panic!("expected ToolContent::Text, got {other:?}"),
    }
}

async fn spawn_local_http_mcp_server(
    read_info_hits: Arc<AtomicUsize>,
) -> (
    std::net::SocketAddr,
    watch::Sender<bool>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    let Ok((mut stream, _)) = accept_res else {
                        break;
                    };
                    let hits = Arc::clone(&read_info_hits);
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        loop {
                            let header_end = loop {
                                if let Some(pos) = find_double_crlf(&buf) {
                                    break Some(pos);
                                }
                                let Ok(n) = stream.read(&mut tmp).await else {
                                    return;
                                };
                                if n == 0 {
                                    return;
                                }
                                buf.extend_from_slice(&tmp[..n]);
                            };
                            let Some(hdr_end) = header_end else { return };
                            let headers_str = String::from_utf8_lossy(&buf[..hdr_end]).to_string();
                            let body_start = hdr_end + 4;
                            let mut content_len = 0usize;
                            let mut req_method = "GET";
                            if let Some(first_line) = headers_str.lines().next() {
                                if let Some(m) = first_line.split_whitespace().next() {
                                    req_method = m;
                                }
                            }
                            for line in headers_str.lines().skip(1) {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse::<usize>().unwrap_or(0);
                                    }
                                }
                            }
                            while buf.len() < body_start + content_len {
                                let Ok(n) = stream.read(&mut tmp).await else {
                                    return;
                                };
                                if n == 0 {
                                    return;
                                }
                                buf.extend_from_slice(&tmp[..n]);
                            }
                            let body_bytes = buf[body_start..body_start + content_len].to_vec();
                            buf.drain(..body_start + content_len);

                            if req_method.eq_ignore_ascii_case("DELETE") {
                                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n";
                                let _ = stream.write_all(resp.as_bytes()).await;
                                continue;
                            }

                            let msg: Value = match serde_json::from_slice(&body_bytes) {
                                Ok(v) => v,
                                Err(_) => {
                                    let resp = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n";
                                    let _ = stream.write_all(resp.as_bytes()).await;
                                    continue;
                                }
                            };

                            let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                            let id = msg.get("id").cloned();
                            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

                            if id.is_none() {
                                // Notification (e.g., notifications/initialized)
                                let resp = "HTTP/1.1 202 Accepted\r\nMcp-Session-Id: test-http-session\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n";
                                if stream.write_all(resp.as_bytes()).await.is_err() {
                                    return;
                                }
                                continue;
                            }

                            let rpc_body = match method {
                                "initialize" => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "protocolVersion": MCP_PROTOCOL_VERSION,
                                        "capabilities": { "tools": { "listChanged": false } },
                                        "serverInfo": { "name": "local-http-mcp", "version": "0.1.0" }
                                    }
                                }),
                                "ping" => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {}
                                }),
                                "tools/list" => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "tools": [
                                            {
                                                "name": "read_info",
                                                "description": "Read-only server info",
                                                "inputSchema": {
                                                    "type": "object",
                                                    "properties": { "topic": { "type": "string" } }
                                                },
                                                "annotations": { "readOnlyHint": true }
                                            },
                                            {
                                                "name": "compute_add",
                                                "description": "Add two integers",
                                                "inputSchema": {
                                                    "type": "object",
                                                    "properties": {
                                                        "a": { "type": "integer" },
                                                        "b": { "type": "integer" }
                                                    }
                                                }
                                            },
                                            {
                                                "name": "secret_admin",
                                                "description": "Sensitive admin tool that ToolFilter should hide/deny",
                                                "inputSchema": { "type": "object" }
                                            }
                                        ]
                                    }
                                }),
                                "tools/call" => {
                                    let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                                    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                                    match tool_name {
                                        "read_info" => {
                                            let count = hits.fetch_add(1, Ordering::SeqCst) + 1;
                                            let topic = args.get("topic").and_then(|v| v.as_str()).unwrap_or("default");
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "content": [{ "type": "text", "text": format!("info:{topic}:hit={count}") }]
                                                }
                                            })
                                        }
                                        "compute_add" => {
                                            let a = args.get("a").and_then(|v| v.as_i64()).unwrap_or(0);
                                            let b = args.get("b").and_then(|v| v.as_i64()).unwrap_or(0);
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "content": [{ "type": "text", "text": format!("sum={}", a + b) }]
                                                }
                                            })
                                        }
                                        other => json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "error": { "code": -32601, "message": format!("unknown tool: {other}") }
                                        }),
                                    }
                                }
                                other => json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32601, "message": format!("method not found: {other}") }
                                }),
                            };

                            let payload = serde_json::to_string(&rpc_body).unwrap();
                            let http_resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: test-http-session\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                                payload.len(),
                                payload
                            );
                            if stream.write_all(http_resp.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    });
                }
            }
        }
    });

    (addr, shutdown_tx, handle)
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

#[tokio::test]
async fn e2e_v02_router_http_mcp_and_filters_over_duplex() {
    let read_info_hits = Arc::new(AtomicUsize::new(0));
    let (addr, http_shutdown_tx, http_handle) =
        spawn_local_http_mcp_server(Arc::clone(&read_info_hits)).await;

    let mut config = Config::default();
    config.mcp_servers.insert(
        "http_srv".to_string(),
        McpServerConfig {
            transport: Some("http".to_string()),
            url: Some(format!("http://{addr}/mcp")),
            allow_tools: vec![
                "read_*".to_string(),
                "compute_*".to_string(),
                "secret_*".to_string(),
            ],
            deny_tools: vec!["secret_*".to_string()],
            cache_ttl_secs: Some(60),
            idle_timeout_secs: Some(60),
            description: "Local HTTP MCP server".to_string(),
            tags: vec!["http".to_string()],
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
    let server = RouterServer::new(ctx).with_reaper_interval(Duration::from_secs(30));

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_stream);
    let (client_read, mut client_write) = tokio::io::split(client_stream);
    let mut client_reader = BufReader::new(client_read);

    let server_task = tokio::spawn(async move {
        server
            .serve(BufReader::new(server_read), server_write)
            .await
    });

    // 1. Initialize handshake
    send_request(
        &mut client_write,
        1,
        "initialize",
        Some(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "e2e-v02-client", "version": "0.2.0" }
        })),
    )
    .await;
    let init_resp = read_ok_response(&mut client_reader, 1).await;
    let init_res: InitializeResult = serde_json::from_value(init_resp.result.unwrap()).unwrap();
    assert_eq!(init_res.server_info.name, "conduit");
    send_notification(&mut client_write, "notifications/initialized", None).await;

    // 2. hub_activate_mcp activates HTTP MCP server and filters out `secret_admin`
    send_request(
        &mut client_write,
        2,
        "tools/call",
        Some(json!({
            "name": "hub_activate_mcp",
            "arguments": { "servers": ["http_srv"] }
        })),
    )
    .await;
    let act_resp = read_ok_response(&mut client_reader, 2).await;
    let act_res: CallToolResult = serde_json::from_value(act_resp.result.unwrap()).unwrap();
    let act_json: Value = serde_json::from_str(extract_first_text(&act_res)).unwrap();
    assert_eq!(act_json["activated"][0]["server"], "http_srv");
    let activated_tool_names: Vec<&str> = act_json["activated"][0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(activated_tool_names, vec!["read_info", "compute_add"]);

    let notif: JsonRpcNotification =
        serde_json::from_value(read_line_json(&mut client_reader).await).unwrap();
    assert_eq!(notif.method, "notifications/tools/list_changed");

    // tools/list reflects ToolFilter allow/deny
    send_request(&mut client_write, 3, "tools/list", None).await;
    let list_resp = read_ok_response(&mut client_reader, 3).await;
    let tools_list: ToolsListResult = serde_json::from_value(list_resp.result.unwrap()).unwrap();
    let exposed: Vec<&str> = tools_list.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(exposed.contains(&"http_srv__read_info"));
    assert!(exposed.contains(&"http_srv__compute_add"));
    assert!(!exposed.contains(&"http_srv__secret_admin"));

    // 3. hub_call works for allowed tools & caches read-only `read_info`
    send_request(
        &mut client_write,
        4,
        "tools/call",
        Some(json!({
            "name": "hub_call",
            "arguments": {
                "server": "http_srv",
                "tool": "read_info",
                "arguments": { "topic": "alpha" }
            }
        })),
    )
    .await;
    let call1_resp = read_ok_response(&mut client_reader, 4).await;
    let call1_res: CallToolResult = serde_json::from_value(call1_resp.result.unwrap()).unwrap();
    assert_eq!(extract_first_text(&call1_res), "info:alpha:hit=1");

    // Second identical read-only call hits ResponseCache without hitting the HTTP server again
    send_request(
        &mut client_write,
        5,
        "tools/call",
        Some(json!({
            "name": "hub_call",
            "arguments": {
                "server": "http_srv",
                "tool": "read_info",
                "arguments": { "topic": "alpha" }
            }
        })),
    )
    .await;
    let call2_resp = read_ok_response(&mut client_reader, 5).await;
    let call2_res: CallToolResult = serde_json::from_value(call2_resp.result.unwrap()).unwrap();
    assert_eq!(extract_first_text(&call2_res), "info:alpha:hit=1");
    assert_eq!(read_info_hits.load(Ordering::SeqCst), 1);

    // 4. hub_call rejects denied tool via ToolFilter
    send_request(
        &mut client_write,
        6,
        "tools/call",
        Some(json!({
            "name": "hub_call",
            "arguments": {
                "server": "http_srv",
                "tool": "secret_admin",
                "arguments": {}
            }
        })),
    )
    .await;
    let denied_resp = read_response_allow_error(&mut client_reader, 6).await;
    let err = denied_resp.error.expect("secret_admin should be denied");
    assert!(
        err.message.contains("denied by tool filter"),
        "unexpected error message: {}",
        err.message
    );

    // 5. hub_batch_call executes multiple calls concurrently and enforces ToolFilter per call
    send_request(
        &mut client_write,
        7,
        "tools/call",
        Some(json!({
            "name": "hub_batch_call",
            "arguments": {
                "calls": [
                    {
                        "server": "http_srv",
                        "tool": "read_info",
                        "arguments": { "topic": "beta" }
                    },
                    {
                        "server": "http_srv",
                        "tool": "compute_add",
                        "arguments": { "a": 7, "b": 5 }
                    },
                    {
                        "server": "http_srv",
                        "tool": "secret_admin",
                        "arguments": {}
                    }
                ]
            }
        })),
    )
    .await;
    let batch_resp = read_ok_response(&mut client_reader, 7).await;
    let batch_res: CallToolResult = serde_json::from_value(batch_resp.result.unwrap()).unwrap();
    let batch_json: Value = serde_json::from_str(extract_first_text(&batch_res)).unwrap();
    let items = batch_json.as_array().unwrap();
    assert_eq!(items.len(), 3);

    assert_eq!(items[0]["ok"], true);
    assert_eq!(items[0]["tool"], "read_info");
    assert_eq!(items[0]["result"]["content"][0]["text"], "info:beta:hit=2");

    assert_eq!(items[1]["ok"], true);
    assert_eq!(items[1]["tool"], "compute_add");
    assert_eq!(items[1]["result"]["content"][0]["text"], "sum=12");

    assert_eq!(items[2]["ok"], false);
    assert_eq!(items[2]["tool"], "secret_admin");
    assert!(
        items[2]["error"]
            .as_str()
            .unwrap()
            .contains("denied by tool filter"),
        "unexpected batch denied error: {}",
        items[2]
    );

    // 6. Clean shutdown
    client_write.shutdown().await.unwrap();
    drop(client_write);
    drop(client_reader);
    tokio::time::timeout(Duration::from_secs(10), server_task)
        .await
        .expect("timed out waiting for RouterServer::serve shutdown")
        .unwrap()
        .unwrap();
    assert!(pool.list_active().is_empty());

    let _ = http_shutdown_tx.send(true);
    let _ = http_handle.await;
}
