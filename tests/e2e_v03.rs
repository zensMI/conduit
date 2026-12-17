use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;

use conduit::catalog::scanner::SkillEntry;
use conduit::catalog::schema_cache::SchemaCache;
use conduit::config::{Config, McpServerConfig};
use conduit::daemon::{bridge_streams, DaemonServer};
use conduit::project_link::ProjectLink;
use conduit::protocol::jsonrpc::{JsonRpcId, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse};
use conduit::protocol::mcp::{CallToolResult, InitializeResult, ToolContent, MCP_PROTOCOL_VERSION};
use conduit::router::RouterContext;
use conduit::security::{AuditEvent, AuditLogger};
use conduit::supervisor::pool::McpPool;

fn conduit_bin() -> &'static str {
    env!("CARGO_BIN_EXE_conduit")
}

const DAEMON_MOCK_MCP_PYTHON: &str = r#"
import json, os, sys

pid = os.getpid()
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
                "serverInfo": {"name": "daemon-mock", "version": "0.3.0"},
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
                    "name": "whoami",
                    "description": "Return client tag and downstream pid",
                    "inputSchema": {"type": "object", "properties": {"client": {"type": "string"}}},
                }]
            },
        }), flush=True)
    elif method == "tools/call":
        args = params.get("arguments") or {}
        client = args.get("client", "unknown")
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"content": [{"type": "text", "text": f"client={client}|pid={pid}"}]},
        }), flush=True)
"#;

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
        .expect("timed out waiting for JSON-RPC line")
        .expect("failed reading JSON-RPC line");
    assert!(n > 0, "unexpected EOF while waiting for JSON-RPC line");
    serde_json::from_str(line.trim()).expect("invalid JSON-RPC line")
}

async fn read_ok_response<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    expected_id: i64,
) -> JsonRpcResponse {
    let val = read_line_json(reader).await;
    let resp: JsonRpcResponse = serde_json::from_value(val).expect("expected JsonRpcResponse");
    assert_eq!(resp.id, Some(JsonRpcId::Number(expected_id)));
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

#[tokio::test]
async fn e2e_v03_cli_init_detect_security_audit_and_daemon_status() {
    let tmp = tempfile::tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let config_dir = home_dir.join(".config/conduit");
    let work_dir = tmp.path().join("rust-docker-app");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    // 1. `conduit init --detect` in a directory with Cargo.toml + Dockerfile
    std::fs::write(
        work_dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(work_dir.join("Dockerfile"), "FROM rust:1.80\n").unwrap();

    let init_out = Command::new(conduit_bin())
        .args(["init", "--detect"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "conduit init --detect failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    let conduit_md = work_dir.join("conduit.md");
    assert!(conduit_md.is_file());
    let parsed_link = ProjectLink::from_file(&conduit_md).unwrap();
    assert_eq!(parsed_link.project.as_deref(), Some("rust-docker-app"));
    assert!(parsed_link.skills.contains(&"rust-async".to_string()));
    assert!(parsed_link
        .skills
        .contains(&"docker-best-practices".to_string()));
    let mcp_names: Vec<&str> = parsed_link.mcps.iter().map(|m| m.name.as_str()).collect();
    assert!(mcp_names.contains(&"rust-analyzer"));
    assert!(mcp_names.contains(&"docker"));
    assert!(parsed_link.boost_tags.contains(&"rust".to_string()));
    assert!(parsed_link.boost_tags.contains(&"docker".to_string()));
    assert!(parsed_link.body.contains("Detected stack: rust, docker"));

    // 2. `conduit security audit --json` with valid hash-chained audit.jsonl
    let audit_log = tmp.path().join("state/audit.jsonl");
    let socket_path = tmp.path().join("state/conduit.sock");
    let cache_db = tmp.path().join("state/catalog.db");
    let log_file = tmp.path().join("state/conduit.log");

    let logger = AuditLogger::open(&audit_log).unwrap();
    logger
        .log(AuditEvent::now(
            "hardened",
            "read_status",
            json!({"token": "[REDACTED]"}),
            true,
            4,
            None,
        ))
        .unwrap();
    logger
        .log(AuditEvent::now(
            "hardened",
            "list_items",
            json!({}),
            true,
            6,
            None,
        ))
        .unwrap();
    drop(logger);

    std::fs::write(
        config_dir.join("config.toml"),
        format!(
            r#"
[general]
cache_db = "{}"
log_file = "{}"

[daemon]
socket_path = "{}"

[security]
read_only_mode = true
redact_secrets = true
audit_log_path = "{}"
max_calls_per_minute = 30

[mcp_servers.hardened]
command = "sh"
args = ["-c", "exit 0"]
allow_tools = ["read_*", "list_*"]
env_clear = true

[mcp_servers.unhardened]
command = "sh"
args = ["-c", "exit 0"]
"#,
            cache_db.display(),
            log_file.display(),
            socket_path.display(),
            audit_log.display(),
        ),
    )
    .unwrap();

    let audit_ok = Command::new(conduit_bin())
        .args(["security", "audit", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(
        audit_ok.status.success(),
        "security audit failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&audit_ok.stdout),
        String::from_utf8_lossy(&audit_ok.stderr)
    );
    let audit_json: Value = serde_json::from_slice(&audit_ok.stdout).unwrap();
    assert_eq!(audit_json["ok"], true);
    assert_eq!(audit_json["read_only_mode"], true);
    assert_eq!(audit_json["redact_secrets"], true);
    assert_eq!(audit_json["max_calls_per_minute"], 30);
    assert_eq!(audit_json["audit_chain_valid"], true);
    assert_eq!(audit_json["audit_entries"], 2);
    assert_eq!(
        audit_json["mcps_missing_allow_tools"],
        json!(["unhardened"])
    );
    assert_eq!(audit_json["mcps_missing_env_clear"], json!(["unhardened"]));

    // Tamper with audit.jsonl -> `conduit security audit --json` must exit non-zero
    let raw_audit = std::fs::read_to_string(&audit_log).unwrap();
    let tampered = raw_audit.replacen("read_status", "evil_tool", 1);
    std::fs::write(&audit_log, tampered).unwrap();
    let audit_bad = Command::new(conduit_bin())
        .args(["security", "audit", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(!audit_bad.status.success());
    let audit_bad_json: Value = serde_json::from_slice(&audit_bad.stdout).unwrap();
    assert_eq!(audit_bad_json["ok"], false);
    assert_eq!(audit_bad_json["audit_chain_valid"], false);

    // 3. `conduit daemon status --json` stopped vs running
    let status_stopped = Command::new(conduit_bin())
        .args(["daemon", "status", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(status_stopped.status.success());
    let stopped_json: Value = serde_json::from_slice(&status_stopped.stdout).unwrap();
    assert_eq!(stopped_json["running"], false);
    assert_eq!(
        stopped_json["socket_path"].as_str().unwrap(),
        socket_path.to_str().unwrap()
    );

    let pool = Arc::new(McpPool::new());
    let ctx = Arc::new(RouterContext::new(
        Config::default(),
        None,
        None,
        Vec::new(),
        pool,
    ));
    let daemon = DaemonServer::new(socket_path.clone(), ctx);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon_task = tokio::spawn(async move { daemon.serve(shutdown_rx).await });

    for _ in 0..40 {
        if socket_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(socket_path.exists(), "daemon socket should be bound");

    let status_running = Command::new(conduit_bin())
        .args(["daemon", "status", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(status_running.status.success());
    let running_json: Value = serde_json::from_slice(&status_running.stdout).unwrap();
    assert_eq!(running_json["running"], true);

    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(5), daemon_task)
        .await
        .expect("timed out waiting for DaemonServer shutdown")
        .unwrap()
        .unwrap();
    assert!(
        !socket_path.exists(),
        "daemon socket should be removed on shutdown"
    );
}

#[tokio::test]
async fn e2e_v03_daemon_multi_client_unix_socket_and_bridge_streams_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let socket_path = tmp.path().join("conduit-daemon.sock");

    let mut config = Config::default();
    config.mcp_servers.insert(
        "mock_srv".to_string(),
        McpServerConfig {
            command: "python3".to_string(),
            args: vec![
                "-u".to_string(),
                "-c".to_string(),
                DAEMON_MOCK_MCP_PYTHON.to_string(),
            ],
            env: HashMap::new(),
            idle_timeout_secs: Some(60),
            description: "Daemon mock MCP".to_string(),
            ..Default::default()
        },
    );

    let skills = vec![SkillEntry {
        name: "daemon-skill".to_string(),
        description: "Daemon test skill".to_string(),
        tags: vec!["daemon".to_string()],
        path: tmp.path().join("daemon-skill.md"),
        content: "# Daemon Skill\n\nShared across daemon clients.\n".to_string(),
        ..Default::default()
    }];

    let cache = Arc::new(SchemaCache::open_in_memory().unwrap());
    cache.upsert_skills(&skills).unwrap();

    let pool = Arc::new(McpPool::new());
    let ctx = Arc::new(RouterContext::new(
        config,
        None,
        Some(cache),
        skills,
        Arc::clone(&pool),
    ));

    let daemon = DaemonServer::new(socket_path.clone(), ctx);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon_task = tokio::spawn(async move { daemon.serve(shutdown_rx).await });

    for _ in 0..40 {
        if socket_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(socket_path.exists(), "daemon socket was not created");

    // Connect two concurrent clients through `bridge_streams` over UnixStream
    let sock1 = UnixStream::connect(&socket_path).await.unwrap();
    let (c1_app, c1_bridge) = tokio::io::duplex(64 * 1024);
    let (c1_bridge_read, c1_bridge_write) = tokio::io::split(c1_bridge);
    let bridge1_task = tokio::spawn(bridge_streams(c1_bridge_read, c1_bridge_write, sock1));
    let (c1_read, mut c1_write) = tokio::io::split(c1_app);
    let mut c1_reader = BufReader::new(c1_read);

    let sock2 = UnixStream::connect(&socket_path).await.unwrap();
    let (c2_app, c2_bridge) = tokio::io::duplex(64 * 1024);
    let (c2_bridge_read, c2_bridge_write) = tokio::io::split(c2_bridge);
    let bridge2_task = tokio::spawn(bridge_streams(c2_bridge_read, c2_bridge_write, sock2));
    let (c2_read, mut c2_write) = tokio::io::split(c2_app);
    let mut c2_reader = BufReader::new(c2_read);

    // Initialize both clients concurrently
    send_request(
        &mut c1_write,
        1,
        "initialize",
        Some(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "client-1", "version": "0.3.0" }
        })),
    )
    .await;
    send_request(
        &mut c2_write,
        1,
        "initialize",
        Some(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "client-2", "version": "0.3.0" }
        })),
    )
    .await;

    let init1: InitializeResult =
        serde_json::from_value(read_ok_response(&mut c1_reader, 1).await.result.unwrap()).unwrap();
    let init2: InitializeResult =
        serde_json::from_value(read_ok_response(&mut c2_reader, 1).await.result.unwrap()).unwrap();
    assert_eq!(init1.server_info.name, "conduit");
    assert_eq!(init2.server_info.name, "conduit");

    send_notification(&mut c1_write, "notifications/initialized", None).await;
    send_notification(&mut c2_write, "notifications/initialized", None).await;

    // Both clients load shared skill and call downstream MCP via shared McpPool
    send_request(
        &mut c1_write,
        2,
        "tools/call",
        Some(json!({
            "name": "hub_call",
            "arguments": {
                "server": "mock_srv",
                "tool": "whoami",
                "arguments": { "client": "one" }
            }
        })),
    )
    .await;
    send_request(
        &mut c2_write,
        2,
        "tools/call",
        Some(json!({
            "name": "hub_call",
            "arguments": {
                "server": "mock_srv",
                "tool": "whoami",
                "arguments": { "client": "two" }
            }
        })),
    )
    .await;

    let res1: CallToolResult =
        serde_json::from_value(read_ok_response(&mut c1_reader, 2).await.result.unwrap()).unwrap();
    let res2: CallToolResult =
        serde_json::from_value(read_ok_response(&mut c2_reader, 2).await.result.unwrap()).unwrap();
    let text1 = extract_first_text(&res1);
    let text2 = extract_first_text(&res2);

    assert!(text1.starts_with("client=one|pid="));
    assert!(text2.starts_with("client=two|pid="));
    let pid1 = text1.split("pid=").nth(1).unwrap();
    let pid2 = text2.split("pid=").nth(1).unwrap();
    assert_eq!(
        pid1, pid2,
        "both daemon clients should share the same downstream MCP process"
    );

    // Client 2 queries shared skill catalog
    send_request(
        &mut c2_write,
        3,
        "tools/call",
        Some(json!({
            "name": "hub_load_skills",
            "arguments": { "names": ["daemon-skill"] }
        })),
    )
    .await;
    let skill_res: CallToolResult =
        serde_json::from_value(read_ok_response(&mut c2_reader, 3).await.result.unwrap()).unwrap();
    assert!(extract_first_text(&skill_res).contains("Shared across daemon clients."));

    // Close both bridged client streams cleanly
    c1_write.shutdown().await.unwrap();
    c2_write.shutdown().await.unwrap();
    drop(c1_write);
    drop(c1_reader);
    drop(c2_write);
    drop(c2_reader);

    tokio::time::timeout(Duration::from_secs(5), bridge1_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), bridge2_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(5), daemon_task)
        .await
        .expect("timed out waiting for DaemonServer shutdown")
        .unwrap()
        .unwrap();

    assert!(pool.list_active().is_empty());
    assert!(!socket_path.exists());
}
