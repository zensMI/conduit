use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use conduit::catalog::scanner::scan_skills;
use conduit::catalog::schema_cache::SchemaCache;
use conduit::catalog::search::SearchResult;
use conduit::config::{Config, McpServerConfig};
use conduit::project_link::ProjectLink;
use conduit::protocol::jsonrpc::{JsonRpcId, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse};
use conduit::protocol::mcp::{
    CallToolResult, InitializeResult, ToolContent, ToolsListResult, MCP_PROTOCOL_VERSION,
};
use conduit::router::{RouterContext, RouterServer};
use conduit::supervisor::pool::McpPool;

const MOCK_MCP_PYTHON: &str = r#"
import json, os, sys

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method", "")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {"listChanged": False}},
                "serverInfo": {"name": "mock-python-mcp", "version": "0.1.0"},
            },
        }
        print(json.dumps(resp), flush=True)
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [
                    {
                        "name": "echo",
                        "description": "Echo message with environment markers",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"message": {"type": "string"}},
                            "required": ["message"],
                        },
                    },
                    {
                        "name": "env_check",
                        "description": "Inspect environment variables passed to mock MCP",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"tag": {"type": "string"}},
                        },
                    },
                ]
            },
        }
        print(json.dumps(resp), flush=True)
    elif method == "tools/call":
        name = params.get("name")
        args = params.get("arguments") or {}
        mock_override = os.environ.get("MOCK_OVERRIDE", "unset")
        global_only = os.environ.get("GLOBAL_ONLY", "unset")
        arg_tag = os.environ.get("ARG_MODE", "default")
        if name == "echo":
            text = (
                f"echo:{args.get('message', '')}"
                f"|MOCK_OVERRIDE={mock_override}"
                f"|GLOBAL_ONLY={global_only}"
                f"|ARG_MODE={arg_tag}"
            )
        elif name == "env_check":
            text = (
                f"tag={args.get('tag', '')}"
                f"|MOCK_OVERRIDE={mock_override}"
                f"|GLOBAL_ONLY={global_only}"
                f"|ARG_MODE={arg_tag}"
            )
        else:
            resp = {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32601, "message": f"unknown tool: {name}"},
            }
            print(json.dumps(resp), flush=True)
            continue

        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"content": [{"type": "text", "text": text}]},
        }
        print(json.dumps(resp), flush=True)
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
        .expect("timed out waiting for server JSON-RPC line")
        .expect("failed reading from duplex stream");
    assert!(
        n > 0,
        "unexpected EOF while waiting for server JSON-RPC line"
    );
    serde_json::from_str(line.trim()).expect("invalid JSON-RPC line from server")
}

async fn read_response<R: tokio::io::AsyncBufRead + Unpin>(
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
async fn e2e_router_full_flow_over_duplex() {
    let tmp = tempfile::tempdir().unwrap();
    let global_skills_dir = tmp.path().join("global_skills");
    let project_dir = tmp.path().join("project");
    let extra_skills_dir = project_dir.join("extra-skills");
    std::fs::create_dir_all(global_skills_dir.join("pinned-guide")).unwrap();
    std::fs::create_dir_all(global_skills_dir.join("unpinned-guide")).unwrap();
    std::fs::create_dir_all(&extra_skills_dir).unwrap();

    std::fs::write(
        global_skills_dir.join("pinned-guide/SKILL.md"),
        r#"---
name: pinned-guide
description: Rust architecture guidelines
tags: [rust, architecture]
---
# Pinned Guide

Always write idiomatic Rust.
"#,
    )
    .unwrap();

    std::fs::write(
        global_skills_dir.join("unpinned-guide/SKILL.md"),
        r#"---
name: unpinned-guide
description: Rust architecture guidelines
tags: [misc]
---
# Unpinned Guide

General reference notes.
"#,
    )
    .unwrap();

    std::fs::write(
        extra_skills_dir.join("local-helper.md"),
        r#"---
name: local-helper
description: Project-local helper conventions
tags: [local]
---
# Local Helper

Project-only helper instructions.
"#,
    )
    .unwrap();

    std::fs::write(
        project_dir.join("conduit.md"),
        r#"---
project: conduit-e2e
skills:
  - pinned-guide
mcps:
  - name: mock_srv
    env:
      MOCK_OVERRIDE: from-conduit-md
boost_tags:
  - boosted
extra_skills_paths:
  - ./extra-skills
---
# Conduit E2E Project

Project instructions for the e2e test.
"#,
    )
    .unwrap();

    let project_link =
        ProjectLink::discover(&project_dir).expect("conduit.md should be discovered");

    let mut skill_paths = vec![global_skills_dir];
    skill_paths.extend(project_link.extra_skills_paths.iter().cloned());
    let skills = scan_skills(&skill_paths);
    assert_eq!(skills.len(), 3);

    let db_path = tmp.path().join("catalog.db");
    let cache = Arc::new(SchemaCache::open(&db_path).unwrap());
    cache.upsert_skills(&skills).unwrap();

    let mut config = Config::default();
    let mut mock_env = HashMap::new();
    mock_env.insert("MOCK_OVERRIDE".to_string(), "global-default".to_string());
    mock_env.insert("GLOBAL_ONLY".to_string(), "global-value".to_string());

    config.mcp_servers.insert(
        "mock_srv".to_string(),
        McpServerConfig {
            command: "python3".to_string(),
            args: vec![
                "-u".to_string(),
                "-c".to_string(),
                MOCK_MCP_PYTHON.to_string(),
            ],
            env: mock_env,
            idle_timeout_secs: Some(60),
            description: "Workspace helper service".to_string(),
            tags: vec!["helper".to_string()],
            ..Default::default()
        },
    );

    config.mcp_servers.insert(
        "other_srv".to_string(),
        McpServerConfig {
            command: "python3".to_string(),
            args: vec![
                "-u".to_string(),
                "-c".to_string(),
                MOCK_MCP_PYTHON.to_string(),
            ],
            env: HashMap::new(),
            idle_timeout_secs: Some(60),
            description: "Workspace helper service".to_string(),
            tags: vec!["misc".to_string()],
            ..Default::default()
        },
    );

    let pool = Arc::new(McpPool::new());
    let ctx = Arc::new(RouterContext::new(
        config,
        Some(project_link),
        Some(Arc::clone(&cache)),
        skills,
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

    // 1. initialize -> notifications/initialized -> ping -> tools/list
    send_request(
        &mut client_write,
        1,
        "initialize",
        Some(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "e2e-client", "version": "0.1.0" }
        })),
    )
    .await;
    let init_resp = read_response(&mut client_reader, 1).await;
    let init_res: InitializeResult = serde_json::from_value(init_resp.result.unwrap()).unwrap();
    assert_eq!(init_res.protocol_version, MCP_PROTOCOL_VERSION);
    assert_eq!(init_res.server_info.name, "conduit");
    assert_eq!(
        init_res.capabilities.tools.and_then(|t| t.list_changed),
        Some(true)
    );
    assert!(init_res
        .instructions
        .as_deref()
        .unwrap_or("")
        .contains("conduit-e2e"));

    send_notification(&mut client_write, "notifications/initialized", None).await;

    send_request(&mut client_write, 2, "ping", None).await;
    let ping_resp = read_response(&mut client_reader, 2).await;
    assert_eq!(ping_resp.result.unwrap(), json!({}));

    send_request(&mut client_write, 3, "tools/list", None).await;
    let list_resp = read_response(&mut client_reader, 3).await;
    let tools_list: ToolsListResult = serde_json::from_value(list_resp.result.unwrap()).unwrap();
    let tool_names: Vec<&str> = tools_list.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        tool_names,
        vec![
            "hub_search",
            "hub_load_skills",
            "hub_activate_mcp",
            "hub_call",
            "hub_batch_call",
            "hub_deactivate_mcp",
            "hub_status",
            "hub_list_categories"
        ]
    );

    // 2. Global skills + conduit.md project link: hub_search & hub_load_skills
    send_request(
        &mut client_write,
        4,
        "tools/call",
        Some(json!({
            "name": "hub_search",
            "arguments": { "query": "conduit-e2e", "kind": "skill", "limit": 10 }
        })),
    )
    .await;
    let search_proj_resp = read_response(&mut client_reader, 4).await;
    let search_proj_res: CallToolResult =
        serde_json::from_value(search_proj_resp.result.unwrap()).unwrap();
    let proj_results: Vec<SearchResult> =
        serde_json::from_str(extract_first_text(&search_proj_res)).unwrap();
    let virtual_proj = proj_results
        .iter()
        .find(|r| r.id == "project")
        .expect("hub_search should find virtual 'project' skill");
    assert_eq!(virtual_proj.kind, "skill");
    assert!(virtual_proj.pinned);

    send_request(
        &mut client_write,
        5,
        "tools/call",
        Some(json!({
            "name": "hub_search",
            "arguments": { "query": "guidelines", "kind": "skill", "limit": 10 }
        })),
    )
    .await;
    let search_skill_resp = read_response(&mut client_reader, 5).await;
    let search_skill_res: CallToolResult =
        serde_json::from_value(search_skill_resp.result.unwrap()).unwrap();
    let skill_results: Vec<SearchResult> =
        serde_json::from_str(extract_first_text(&search_skill_res)).unwrap();
    let pinned_pos = skill_results
        .iter()
        .position(|r| r.id == "pinned-guide")
        .expect("pinned-guide should be in search results");
    let unpinned_pos = skill_results
        .iter()
        .position(|r| r.id == "unpinned-guide")
        .expect("unpinned-guide should be in search results");
    assert!(skill_results[pinned_pos].pinned);
    assert!(!skill_results[unpinned_pos].pinned);
    assert!(
        pinned_pos < unpinned_pos,
        "pinned skill should rank above unpinned skill: {skill_results:?}"
    );

    send_request(
        &mut client_write,
        6,
        "tools/call",
        Some(json!({
            "name": "hub_search",
            "arguments": { "query": "helper", "kind": "mcp", "limit": 10 }
        })),
    )
    .await;
    let search_mcp_resp = read_response(&mut client_reader, 6).await;
    let search_mcp_res: CallToolResult =
        serde_json::from_value(search_mcp_resp.result.unwrap()).unwrap();
    let mcp_results: Vec<SearchResult> =
        serde_json::from_str(extract_first_text(&search_mcp_res)).unwrap();
    let pinned_mcp_pos = mcp_results
        .iter()
        .position(|r| r.id == "mock_srv")
        .expect("mock_srv should be in mcp search results");
    let unpinned_mcp_pos = mcp_results
        .iter()
        .position(|r| r.id == "other_srv")
        .expect("other_srv should be in mcp search results");
    assert!(mcp_results[pinned_mcp_pos].pinned);
    assert!(!mcp_results[unpinned_mcp_pos].pinned);
    assert!(
        pinned_mcp_pos < unpinned_mcp_pos,
        "pinned MCP should rank above unpinned MCP: {mcp_results:?}"
    );

    send_request(
        &mut client_write,
        7,
        "tools/call",
        Some(json!({
            "name": "hub_load_skills",
            "arguments": { "names": ["project", "pinned-guide", "local-helper"] }
        })),
    )
    .await;
    let load_resp = read_response(&mut client_reader, 7).await;
    let load_res: CallToolResult = serde_json::from_value(load_resp.result.unwrap()).unwrap();
    let load_text = extract_first_text(&load_res);
    assert!(load_text.contains("Project instructions for the e2e test."));
    assert!(load_text.contains("Always write idiomatic Rust."));
    assert!(load_text.contains("Project-only helper instructions."));

    // 3. Real mock MCP server activation, SQLite caching, notifications/tools/list_changed,
    //    updated tools/list, hub_call, direct <server>__<tool> call, and env override
    send_request(
        &mut client_write,
        8,
        "tools/call",
        Some(json!({
            "name": "hub_activate_mcp",
            "arguments": { "servers": ["mock_srv"] }
        })),
    )
    .await;
    let act_resp = read_response(&mut client_reader, 8).await;
    let act_res: CallToolResult = serde_json::from_value(act_resp.result.unwrap()).unwrap();
    let act_json: Value = serde_json::from_str(extract_first_text(&act_res)).unwrap();
    assert_eq!(act_json["activated"][0]["server"], "mock_srv");
    assert!(act_json["activated"][0]["pool_key"]
        .as_str()
        .unwrap()
        .starts_with("mock_srv@"));
    assert_eq!(act_json["activated"][0]["tools"][0]["name"], "echo");
    assert_eq!(act_json["activated"][0]["tools"][1]["name"], "env_check");
    assert_eq!(act_json["errors"], json!({}));

    let notif_val = read_line_json(&mut client_reader).await;
    let notif: JsonRpcNotification =
        serde_json::from_value(notif_val).expect("expected tools/list_changed notification");
    assert_eq!(notif.method, "notifications/tools/list_changed");

    let cached_tools = cache.get_mcp_tools("mock_srv").unwrap();
    let cached_names: Vec<&str> = cached_tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(cached_names, vec!["echo", "env_check"]);

    // Verify cached MCP tool is searchable via SQLite FTS5
    send_request(
        &mut client_write,
        9,
        "tools/call",
        Some(json!({
            "name": "hub_search",
            "arguments": { "query": "env_check", "kind": "mcp", "limit": 5 }
        })),
    )
    .await;
    let tool_search_resp = read_response(&mut client_reader, 9).await;
    let tool_search_res: CallToolResult =
        serde_json::from_value(tool_search_resp.result.unwrap()).unwrap();
    let tool_search_results: Vec<SearchResult> =
        serde_json::from_str(extract_first_text(&tool_search_res)).unwrap();
    assert!(
        tool_search_results
            .iter()
            .any(|r| r.id == "mock_srv:env_check" && r.kind == "mcp_tool" && r.pinned),
        "cached MCP tool should be searchable: {tool_search_results:?}"
    );

    // Subsequent tools/list includes <server>__<tool>
    send_request(&mut client_write, 10, "tools/list", None).await;
    let list_after_resp = read_response(&mut client_reader, 10).await;
    let list_after: ToolsListResult =
        serde_json::from_value(list_after_resp.result.unwrap()).unwrap();
    let after_names: Vec<&str> = list_after.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(after_names.len(), 10);
    assert!(after_names.contains(&"mock_srv__echo"));
    assert!(after_names.contains(&"mock_srv__env_check"));

    // hub_call executes tool and receives project conduit.md env override
    send_request(
        &mut client_write,
        11,
        "tools/call",
        Some(json!({
            "name": "hub_call",
            "arguments": {
                "server": "mock_srv",
                "tool": "echo",
                "arguments": { "message": "via-hub-call" }
            }
        })),
    )
    .await;
    let hub_call_resp = read_response(&mut client_reader, 11).await;
    let hub_call_res: CallToolResult =
        serde_json::from_value(hub_call_resp.result.unwrap()).unwrap();
    let hub_call_text = extract_first_text(&hub_call_res);
    assert_eq!(
        hub_call_text,
        "echo:via-hub-call|MOCK_OVERRIDE=from-conduit-md|GLOBAL_ONLY=global-value|ARG_MODE=default"
    );

    // Direct <server>__<tool> call executes tool and receives project conduit.md env override
    send_request(
        &mut client_write,
        12,
        "tools/call",
        Some(json!({
            "name": "mock_srv__env_check",
            "arguments": { "tag": "direct-call" }
        })),
    )
    .await;
    let direct_resp = read_response(&mut client_reader, 12).await;
    let direct_res: CallToolResult = serde_json::from_value(direct_resp.result.unwrap()).unwrap();
    let direct_text = extract_first_text(&direct_res);
    assert_eq!(
        direct_text,
        "tag=direct-call|MOCK_OVERRIDE=from-conduit-md|GLOBAL_ONLY=global-value|ARG_MODE=default"
    );

    // Shut down client write half -> EOF triggers clean reaper & pool shutdown
    client_write.shutdown().await.unwrap();
    drop(client_write);
    drop(client_reader);
    tokio::time::timeout(Duration::from_secs(10), server_task)
        .await
        .expect("timed out waiting for RouterServer::serve to shut down")
        .expect("server task panicked")
        .expect("RouterServer::serve returned error");
    assert!(pool.list_active().is_empty());
}

#[tokio::test]
async fn e2e_router_lazy_hub_call_and_idempotent_activate() {
    let project_link = ProjectLink::parse(
        std::path::PathBuf::from("/tmp/args-override/conduit.md"),
        r#"---
project: args-test
mcps:
  - name: mock_srv
    env:
      MOCK_OVERRIDE: lazy-override
      ARG_MODE: overridden-flag
---
"#,
    )
    .unwrap();

    let mut config = Config::default();
    config.mcp_servers.insert(
        "mock_srv".to_string(),
        McpServerConfig {
            command: "python3".to_string(),
            args: vec![
                "-u".to_string(),
                "-c".to_string(),
                MOCK_MCP_PYTHON.to_string(),
            ],
            env: HashMap::from([("GLOBAL_ONLY".to_string(), "base".to_string())]),
            idle_timeout_secs: Some(60),
            description: "Lazy mock".to_string(),
            tags: vec![],
            ..Default::default()
        },
    );

    let cache = Arc::new(SchemaCache::open_in_memory().unwrap());
    let pool = Arc::new(McpPool::new());
    let ctx = Arc::new(RouterContext::new(
        config,
        Some(project_link),
        Some(cache),
        Vec::new(),
        Arc::clone(&pool),
    ));
    let server = RouterServer::new(ctx);

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_stream);
    let (client_read, mut client_write) = tokio::io::split(client_stream);
    let mut client_reader = BufReader::new(client_read);

    let server_task = tokio::spawn(async move {
        server
            .serve(BufReader::new(server_read), server_write)
            .await
    });

    // hub_call auto-spawns without prior hub_activate_mcp
    send_request(
        &mut client_write,
        1,
        "tools/call",
        Some(json!({
            "name": "hub_call",
            "arguments": {
                "server": "mock_srv",
                "tool": "echo",
                "arguments": { "message": "lazy" }
            }
        })),
    )
    .await;
    let call_resp = read_response(&mut client_reader, 1).await;
    let call_res: CallToolResult = serde_json::from_value(call_resp.result.unwrap()).unwrap();
    assert_eq!(
        extract_first_text(&call_res),
        "echo:lazy|MOCK_OVERRIDE=lazy-override|GLOBAL_ONLY=base|ARG_MODE=overridden-flag"
    );

    // First hub_activate_mcp emits notifications/tools/list_changed
    send_request(
        &mut client_write,
        2,
        "tools/call",
        Some(json!({
            "name": "hub_activate_mcp",
            "arguments": { "servers": ["mock_srv"] }
        })),
    )
    .await;
    let _ = read_response(&mut client_reader, 2).await;
    let notif: JsonRpcNotification =
        serde_json::from_value(read_line_json(&mut client_reader).await).unwrap();
    assert_eq!(notif.method, "notifications/tools/list_changed");

    // Second hub_activate_mcp with identical tools should not emit another notification
    send_request(
        &mut client_write,
        3,
        "tools/call",
        Some(json!({
            "name": "hub_activate_mcp",
            "arguments": { "servers": ["mock_srv"] }
        })),
    )
    .await;
    let _ = read_response(&mut client_reader, 3).await;

    send_request(&mut client_write, 4, "ping", None).await;
    let ping_resp = read_response(&mut client_reader, 4).await;
    assert_eq!(ping_resp.result.unwrap(), json!({}));

    client_write.shutdown().await.unwrap();
    drop(client_write);
    drop(client_reader);
    tokio::time::timeout(Duration::from_secs(10), server_task)
        .await
        .expect("timed out waiting for RouterServer::serve to shut down")
        .unwrap()
        .unwrap();
    assert!(pool.list_active().is_empty());
}
