use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::watch;

use conduit::catalog::scanner::SkillEntry;
use conduit::catalog::schema_cache::SchemaCache;
use conduit::config::{Config, McpServerConfig};
use conduit::daemon::{HttpServer, MetricsProvider};
use conduit::observability::{MetricsStore, SessionRecorder, ToolMetricRecord};
use conduit::protocol::mcp::{
    CallToolResult, InitializeResult, ToolsListResult, MCP_PROTOCOL_VERSION,
};
use conduit::router::RouterContext;
use conduit::supervisor::pool::McpPool;

fn conduit_bin() -> &'static str {
    env!("CARGO_BIN_EXE_conduit")
}

const HTTP_MOCK_MCP_PYTHON: &str = r#"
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
                "serverInfo": {"name": "v04-mock", "version": "0.4.0"},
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
                    "description": "Greet a caller by name",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"name": {"type": "string"}},
                        "required": ["name"]
                    },
                    "annotations": {"readOnlyHint": True}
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
fn e2e_v04_cli_stats_bench_info_inspect_and_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let config_dir = home_dir.join(".config/conduit");
    let skills_dir = config_dir.join("skills");
    let work_dir = tmp.path().join("workspace");
    std::fs::create_dir_all(&skills_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    std::fs::write(
        skills_dir.join("rust-observability.md"),
        "---\nname: rust-observability\ndescription: Structured telemetry guide\ntags: [rust, metrics]\n---\n# Telemetry\n",
    )
    .unwrap();

    let cache_db = tmp.path().join("state/catalog.db");
    let log_file = tmp.path().join("state/conduit.log");
    let socket_path = tmp.path().join("state/conduit.sock");

    std::fs::write(
        config_dir.join("config.toml"),
        format!(
            r#"
[general]
default_idle_timeout_secs = 60
log_level = "info"
cache_db = "{}"
log_file = "{}"

[skills]
paths = ["{}"]

[daemon]
socket_path = "{}"
http_bind = "127.0.0.1:8787"

[observability]
metrics_enabled = true
metrics_retention_days = 14
log_format = "json"

[mcp_servers.py_mock]
command = "python3"
args = ["-u", "-c", {}]
description = "Mock greeter MCP"
tags = ["greeter", "rust"]
"#,
            cache_db.display(),
            log_file.display(),
            skills_dir.display(),
            socket_path.display(),
            serde_json::to_string(HTTP_MOCK_MCP_PYTHON).unwrap(),
        ),
    )
    .unwrap();

    // 1. Index skills and MCP tool schemas
    let index_out = Command::new(conduit_bin())
        .arg("index")
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(
        index_out.status.success(),
        "conduit index failed: {}",
        String::from_utf8_lossy(&index_out.stderr)
    );

    // 2. Seed MetricsStore samples and test `conduit stats --tokens --top 5 --json`
    let store = MetricsStore::open(&cache_db).unwrap();
    store
        .record_call(&ToolMetricRecord::now(
            "py_mock", "greet", 12, true, true, false, 24, 48,
        ))
        .unwrap();
    store
        .record_call(&ToolMetricRecord::now(
            "py_mock", "greet", 2, true, false, true, 24, 48,
        ))
        .unwrap();
    store
        .record_call(&ToolMetricRecord::now(
            "py_mock", "fail_op", 40, false, false, false, 16, 0,
        ))
        .unwrap();
    drop(store);

    let stats_out = Command::new(conduit_bin())
        .args(["stats", "--tokens", "--top", "5", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(
        stats_out.status.success(),
        "conduit stats failed: {}",
        String::from_utf8_lossy(&stats_out.stderr)
    );
    let stats_json: Value = serde_json::from_slice(&stats_out.stdout).unwrap();
    assert_eq!(stats_json["summary"]["total_calls"], 3);
    assert_eq!(stats_json["summary"]["error_count"], 1);
    assert_eq!(stats_json["summary"]["cache_hits"], 1);
    assert_eq!(stats_json["summary"]["cold_starts"], 1);
    assert_eq!(stats_json["summary"]["top_tools"][0]["tool"], "greet");
    assert_eq!(stats_json["token_savings"]["total_catalog_tools"], 1);
    assert!(stats_json["token_savings"]["usd_saved_per_1k_turns_claude"]
        .as_f64()
        .is_some());

    // 3. `conduit bench --iterations 5 --json`
    let bench_out = Command::new(conduit_bin())
        .args(["bench", "--iterations", "5", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(
        bench_out.status.success(),
        "conduit bench failed: {}",
        String::from_utf8_lossy(&bench_out.stderr)
    );
    let bench_json: Value = serde_json::from_slice(&bench_out.stdout).unwrap();
    assert_eq!(bench_json["iterations"], 5);
    assert!(bench_json["min_us"].as_u64().is_some());
    assert!(bench_json["p95_us"].as_u64().is_some());
    assert!(bench_json["max_us"].as_u64().is_some());

    // 4. `conduit info --json`
    let info_out = Command::new(conduit_bin())
        .args(["info", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(info_out.status.success());
    let info_json: Value = serde_json::from_slice(&info_out.stdout).unwrap();
    assert_eq!(info_json["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(info_json["log_format"], "json");
    assert_eq!(info_json["metrics_enabled"], true);
    assert_eq!(info_json["metrics_retention_days"], 14);
    assert_eq!(info_json["mcp_servers_count"], 1);
    assert_eq!(info_json["http_bind"], "127.0.0.1:8787");

    // 5. `conduit inspect py_mock --json`
    let inspect_out = Command::new(conduit_bin())
        .args(["inspect", "py_mock", "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(
        inspect_out.status.success(),
        "conduit inspect failed: {}",
        String::from_utf8_lossy(&inspect_out.stderr)
    );
    let inspect_json: Value = serde_json::from_slice(&inspect_out.stdout).unwrap();
    assert_eq!(inspect_json["server"], "py_mock");
    assert_eq!(inspect_json["configured"], true);
    assert_eq!(inspect_json["cached_tool_count"], 1);
    assert!(inspect_json["total_estimated_tokens"].as_u64().unwrap() > 0);
    assert_eq!(inspect_json["tools"][0]["name"], "greet");
    assert_eq!(
        inspect_json["tools"][0]["description"],
        "Greet a caller by name"
    );
    assert!(
        inspect_json["tools"][0]["serialized_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(
        inspect_json["tools"][0]["estimated_tokens"]
            .as_u64()
            .unwrap()
            > 0
    );

    // 6. `conduit replay <session.jsonl> --json`
    let session_path = tmp.path().join("session.jsonl");
    let recorder = SessionRecorder::open(&session_path).unwrap();
    recorder
        .record_in(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "replay-test", "version": "0.4.0" }
            }
        }))
        .unwrap();
    recorder
        .record_in(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .unwrap();
    recorder
        .record_in(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }))
        .unwrap();
    recorder
        .record_in(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "hub_list_categories",
                "arguments": { "limit": 10 }
            }
        }))
        .unwrap();
    recorder
        .record_out(&json!({"jsonrpc":"2.0","id":1,"result":{}}))
        .unwrap();
    drop(recorder);

    let replay_out = Command::new(conduit_bin())
        .args(["replay", session_path.to_str().unwrap(), "--json"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(
        replay_out.status.success(),
        "conduit replay failed: {}",
        String::from_utf8_lossy(&replay_out.stderr)
    );
    let replay_json: Value = serde_json::from_slice(&replay_out.stdout).unwrap();
    assert_eq!(replay_json["total"], 4);
    assert_eq!(replay_json["requests"], 3);
    assert_eq!(replay_json["notifications"], 1);
    assert_eq!(replay_json["succeeded"], 4);
    assert_eq!(replay_json["failed"], 0);
}

#[tokio::test]
async fn e2e_v04_http_server_healthz_metrics_and_mcp_over_tcp() {
    let mut config = Config::default();
    config.observability.metrics_enabled = true;
    config.mcp_servers.insert(
        "py_mock".to_string(),
        McpServerConfig {
            command: "python3".to_string(),
            args: vec![
                "-u".to_string(),
                "-c".to_string(),
                HTTP_MOCK_MCP_PYTHON.to_string(),
            ],
            env: HashMap::new(),
            idle_timeout_secs: Some(60),
            description: "HTTP e2e mock MCP".to_string(),
            tags: vec!["http-test".to_string()],
            ..Default::default()
        },
    );

    let skills = vec![SkillEntry {
        name: "http-skill".to_string(),
        description: "HTTP test skill".to_string(),
        tags: vec!["http-test".to_string()],
        path: std::path::PathBuf::from("/tmp/http-skill.md"),
        content: "# HTTP Skill\n".to_string(),
        ..Default::default()
    }];

    let cache = Arc::new(SchemaCache::open_in_memory().unwrap());
    let metrics_store = Arc::new(MetricsStore::open_in_memory().unwrap());
    let pool = Arc::new(McpPool::new());
    let mut ctx = RouterContext::new(config, None, Some(cache), skills, Arc::clone(&pool));
    ctx.set_metrics(Some(Arc::clone(&metrics_store)));
    let ctx = Arc::new(ctx);

    let metrics_provider: MetricsProvider = {
        let store = Arc::clone(&metrics_store);
        Arc::new(move || store.render_prometheus())
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    let server = HttpServer::new(
        addr.to_string(),
        Some("secret-token-v04".to_string()),
        Arc::clone(&ctx),
        metrics_provider,
    );
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let server_task =
        tokio::spawn(async move { server.serve_with_listener(listener, shutdown_rx).await });

    let client = reqwest::Client::new();

    // 1. /healthz and /readyz succeed without auth
    let health = client
        .get(format!("{base_url}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), reqwest::StatusCode::OK);
    let health_json: Value = health.json().await.unwrap();
    assert_eq!(health_json, json!({"status": "ok", "service": "conduit"}));

    let ready = client
        .get(format!("{base_url}/readyz"))
        .send()
        .await
        .unwrap();
    assert_eq!(ready.status(), reqwest::StatusCode::OK);

    // 2. /metrics and /mcp enforce Bearer auth
    let unauth_metrics = client
        .get(format!("{base_url}/metrics"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_metrics.status(), reqwest::StatusCode::UNAUTHORIZED);

    let unauth_mcp = client
        .post(format!("{base_url}/mcp"))
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_mcp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 3. POST /mcp initialize, notifications/initialized, tools/list, and hub_call
    let init_resp = client
        .post(format!("{base_url}/mcp"))
        .bearer_auth("secret-token-v04")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "v04-http-client", "version": "0.4.0" }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(init_resp.status(), reqwest::StatusCode::OK);
    let init_rpc: conduit::protocol::jsonrpc::JsonRpcResponse = init_resp.json().await.unwrap();
    let init_res: InitializeResult = serde_json::from_value(init_rpc.result.unwrap()).unwrap();
    assert_eq!(init_res.server_info.name, "conduit");

    let notif_resp = client
        .post(format!("{base_url}/mcp"))
        .bearer_auth("secret-token-v04")
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(notif_resp.status(), reqwest::StatusCode::ACCEPTED);

    let list_resp = client
        .post(format!("{base_url}/mcp"))
        .bearer_auth("secret-token-v04")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(list_resp.status(), reqwest::StatusCode::OK);
    let list_rpc: conduit::protocol::jsonrpc::JsonRpcResponse = list_resp.json().await.unwrap();
    let tools_list: ToolsListResult = serde_json::from_value(list_rpc.result.unwrap()).unwrap();
    assert_eq!(tools_list.tools.len(), 8);
    assert!(tools_list
        .tools
        .iter()
        .any(|t| t.name == "hub_list_categories"));

    let call_resp = client
        .post(format!("{base_url}/mcp"))
        .bearer_auth("secret-token-v04")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "hub_call",
                "arguments": {
                    "server": "py_mock",
                    "tool": "greet",
                    "arguments": { "name": "http" }
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(call_resp.status(), reqwest::StatusCode::OK);
    let call_rpc: conduit::protocol::jsonrpc::JsonRpcResponse = call_resp.json().await.unwrap();
    let call_res: CallToolResult = serde_json::from_value(call_rpc.result.unwrap()).unwrap();
    let text = match call_res.content.first() {
        Some(conduit::protocol::mcp::ToolContent::Text { text }) => text.as_str(),
        other => panic!("expected Text content, got {other:?}"),
    };
    assert_eq!(text, "hello http");

    // 4. /metrics renders Prometheus metrics reflecting the tool call
    let metrics_resp = client
        .get(format!("{base_url}/metrics"))
        .bearer_auth("secret-token-v04")
        .send()
        .await
        .unwrap();
    assert_eq!(metrics_resp.status(), reqwest::StatusCode::OK);
    let prom_text = metrics_resp.text().await.unwrap();
    assert!(
        prom_text.contains("conduit_tool_calls_total") && prom_text.contains("py_mock"),
        "expected Prometheus tool metrics:\n{prom_text}"
    );

    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("timed out waiting for HttpServer shutdown")
        .unwrap()
        .unwrap();
    pool.shutdown_all().await;
    assert!(pool.list_active().is_empty());
}
