use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use conduit::catalog::scanner::scan_skills;
use conduit::catalog::schema_cache::SchemaCache;
use conduit::catalog::search::HybridSearch;
use conduit::config::Config;
use conduit::observability::{compute_token_savings, load_recorded_session, MetricsStore};
use conduit::project_link::ProjectLink;
use conduit::protocol::jsonrpc::JsonRpcResponse;
use conduit::router::{RouterContext, RouterServer};
use conduit::supervisor::pool::McpPool;

use super::collect_skill_paths;

const META_TOOL_COUNT_FALLBACK: usize = 8;

pub fn cmd_stats(tokens: bool, top: usize, json_output: bool) -> anyhow::Result<()> {
    let cfg = Config::load()?;
    let store = MetricsStore::open(&cfg.general.cache_db)?;
    let summary = store.summary(top.max(1))?;

    let token_savings = if tokens {
        let cache = SchemaCache::open(&cfg.general.cache_db)?;
        let stats = cache.stats()?;
        let meta_count = conduit::router::meta_tool_definitions().len();
        let active_meta = if meta_count == 0 {
            META_TOOL_COUNT_FALLBACK
        } else {
            meta_count
        };
        Some(compute_token_savings(
            stats.mcp_tools_count,
            active_meta,
            summary.total_calls,
        ))
    } else {
        None
    };

    if json_output {
        let payload = json!({
            "summary": summary,
            "token_savings": token_savings,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    println!(
        "Tool calls: {} total, {} error(s), {} cache hit(s), {} cold start(s)",
        summary.total_calls, summary.error_count, summary.cache_hits, summary.cold_starts
    );
    println!(
        "Latency:    P50={}ms, P95={}ms, P99={}ms",
        summary.p50_ms, summary.p95_ms, summary.p99_ms
    );

    if !summary.top_tools.is_empty() {
        println!(
            "\n{:<18} {:<24} {:>6} {:>6} {:>7} {:>7} {:>7}",
            "SERVER", "TOOL", "CALLS", "ERRS", "P50ms", "P95ms", "AVGms"
        );
        for t in &summary.top_tools {
            println!(
                "{:<18} {:<24} {:>6} {:>6} {:>7} {:>7} {:>7.1}",
                t.server, t.tool, t.calls, t.errors, t.p50_ms, t.p95_ms, t.avg_ms
            );
        }
    }

    if let Some(sav) = &token_savings {
        println!(
            "\nFinOps Token Savings ({} catalog tool(s) -> {} meta-tool(s)):",
            sav.total_catalog_tools, sav.active_meta_tools
        );
        println!(
            "  Tokens/turn: {} baseline -> {} conduit (saved {} / {:.1}%)",
            sav.baseline_tokens_per_turn,
            sav.conduit_tokens_per_turn,
            sav.saved_tokens_per_turn,
            sav.reduction_percent
        );
        println!(
            "  Est. USD saved / 1k turns: Claude=${:.4}, Gemini=${:.4}, GPT=${:.4}",
            sav.usd_saved_per_1k_turns_claude,
            sav.usd_saved_per_1k_turns_gemini,
            sav.usd_saved_per_1k_turns_gpt
        );
    }

    Ok(())
}

pub async fn cmd_replay(session_path: PathBuf, json_output: bool) -> anyhow::Result<()> {
    let messages = load_recorded_session(&session_path)?;
    let inbound: Vec<Value> = messages
        .into_iter()
        .filter(|m| m.direction == "in")
        .map(|m| m.payload)
        .collect();

    let cfg = Config::load()?;
    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    let cache = Arc::new(SchemaCache::open(&cfg.general.cache_db)?);
    let skill_paths = collect_skill_paths(&cfg, project_link.as_ref());
    let skills = scan_skills(&skill_paths);
    let pool = Arc::new(McpPool::new());
    let ctx = Arc::new(RouterContext::new(
        cfg,
        project_link,
        Some(cache),
        skills,
        pool,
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

    let mut total = 0usize;
    let mut requests = 0usize;
    let mut notifications = 0usize;
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut errors: Vec<String> = Vec::new();

    for payload in &inbound {
        total += 1;
        let line = serde_json::to_string(payload)?;
        client_write.write_all(line.as_bytes()).await?;
        client_write.write_all(b"\n").await?;
        client_write.flush().await?;

        let is_request = payload.get("id").is_some_and(|v| !v.is_null());
        if !is_request {
            notifications += 1;
            succeeded += 1;
            continue;
        }

        requests += 1;
        match read_next_rpc_response(&mut client_reader).await {
            Ok(resp) => {
                if let Some(err) = resp.error {
                    failed += 1;
                    errors.push(format!("code {}: {}", err.code, err.message));
                } else {
                    succeeded += 1;
                }
            }
            Err(err) => {
                failed += 1;
                errors.push(err.to_string());
                break;
            }
        }
    }

    client_write.shutdown().await?;
    drop(client_write);
    drop(client_reader);
    tokio::time::timeout(Duration::from_secs(10), server_task)
        .await
        .context("timed out waiting for replay RouterServer shutdown")??
        .context("replay RouterServer error")?;

    if json_output {
        let payload = json!({
            "session_path": session_path,
            "total": total,
            "requests": requests,
            "notifications": notifications,
            "succeeded": succeeded,
            "failed": failed,
            "errors": errors,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "Replayed {} message(s) from {} ({} request(s), {} notification(s)): {} succeeded, {} failed.",
            total,
            session_path.display(),
            requests,
            notifications,
            succeeded,
            failed
        );
        for err in &errors {
            println!("  [ERR] {err}");
        }
    }

    Ok(())
}

async fn read_next_rpc_response<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> anyhow::Result<JsonRpcResponse> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
            .await
            .context("timed out waiting for replay JSON-RPC response")?
            .context("failed reading replay JSON-RPC response")?;
        if n == 0 {
            anyhow::bail!("unexpected EOF waiting for replay JSON-RPC response");
        }
        let val: Value =
            serde_json::from_str(line.trim()).context("invalid JSON-RPC response line")?;
        if val.get("id").is_some() {
            let resp: JsonRpcResponse = serde_json::from_value(val)?;
            return Ok(resp);
        }
    }
}

pub fn cmd_bench(iterations: usize, json_output: bool) -> anyhow::Result<()> {
    let iters = iterations.max(1);
    let cfg = Config::load()?;
    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    let cache = SchemaCache::open(&cfg.general.cache_db)?;
    let skill_paths = collect_skill_paths(&cfg, project_link.as_ref());
    let skills = scan_skills(&skill_paths);

    let searcher = HybridSearch::new(
        Some(&cache),
        &skills,
        &cfg.mcp_servers,
        project_link.as_ref(),
    );

    let mut samples_us = Vec::with_capacity(iters);
    let mut last_count = 0usize;
    for _ in 0..iters {
        let start = Instant::now();
        let results = searcher.search("mcp tool skill", None, 10);
        let elapsed_us = start.elapsed().as_micros() as u64;
        last_count = results.len();
        samples_us.push(elapsed_us);
    }

    samples_us.sort_unstable();
    let min_us = *samples_us.first().unwrap_or(&0);
    let max_us = *samples_us.last().unwrap_or(&0);
    let sum_us: u128 = samples_us.iter().map(|&v| u128::from(v)).sum();
    let avg_us = sum_us as f64 / samples_us.len() as f64;
    let p95_idx = ((samples_us.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(samples_us.len().saturating_sub(1));
    let p95_us = samples_us[p95_idx];

    if json_output {
        let payload = json!({
            "iterations": iters,
            "skills_count": skills.len(),
            "mcp_servers_count": cfg.mcp_servers.len(),
            "results_per_query": last_count,
            "min_us": min_us,
            "avg_us": avg_us,
            "p95_us": p95_us,
            "max_us": max_us,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "HybridSearch benchmark ({iters} iteration(s), {} skill(s), {} MCP(s)):",
            skills.len(),
            cfg.mcp_servers.len()
        );
        println!("  min={min_us}µs  avg={avg_us:.1}µs  p95={p95_us}µs  max={max_us}µs");
    }

    Ok(())
}

pub fn cmd_inspect(mcp: String, json_output: bool) -> anyhow::Result<()> {
    let cfg = Config::load()?;
    let cache = SchemaCache::open(&cfg.general.cache_db)?;
    let server_cfg = cfg.mcp_servers.get(&mcp);
    let tools = cache.get_mcp_tools(&mcp)?;

    if server_cfg.is_none() && tools.is_empty() {
        anyhow::bail!("unknown MCP server '{mcp}' (not configured and no cached tools)");
    }

    let mut total_bytes = 0usize;
    let mut total_estimated_tokens = 0usize;
    let mut tool_rows = Vec::with_capacity(tools.len());

    for tool in &tools {
        let serialized_bytes = serde_json::to_vec(tool).map(|v| v.len()).unwrap_or(0);
        let estimated_tokens = serialized_bytes.div_ceil(4);
        total_bytes += serialized_bytes;
        total_estimated_tokens += estimated_tokens;

        let ann = tool.annotations.as_ref();
        tool_rows.push(json!({
            "name": tool.name,
            "description": tool.description,
            "serialized_bytes": serialized_bytes,
            "estimated_tokens": estimated_tokens,
            "read_only_hint": ann.and_then(|a| a.read_only_hint),
            "destructive_hint": ann.and_then(|a| a.destructive_hint),
            "idempotent_hint": ann.and_then(|a| a.idempotent_hint),
            "open_world_hint": ann.and_then(|a| a.open_world_hint),
        }));
    }

    let transport = server_cfg
        .map(|s| s.effective_transport().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    if json_output {
        let payload = json!({
            "server": mcp,
            "configured": server_cfg.is_some(),
            "transport": transport,
            "cached_tool_count": tools.len(),
            "total_serialized_bytes": total_bytes,
            "total_estimated_tokens": total_estimated_tokens,
            "tools": tool_rows,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    println!(
        "MCP '{mcp}' (configured={}, transport={}): {} cached tool(s), ~{} token(s) ({} byte(s))",
        server_cfg.is_some(),
        transport,
        tools.len(),
        total_estimated_tokens,
        total_bytes
    );

    if tools.is_empty() {
        println!("  No cached tools found (run `conduit index` first).");
        return Ok(());
    }

    println!(
        "\n{:<32} {:>8} {:>9} {:<24}",
        "TOOL", "BYTES", "~TOKENS", "ANNOTATIONS"
    );
    for row in &tool_rows {
        let mut flags = Vec::new();
        if row["read_only_hint"] == json!(true) {
            flags.push("readOnly");
        }
        if row["destructive_hint"] == json!(true) {
            flags.push("destructive");
        }
        if row["idempotent_hint"] == json!(true) {
            flags.push("idempotent");
        }
        if row["open_world_hint"] == json!(true) {
            flags.push("openWorld");
        }
        let ann_str = if flags.is_empty() {
            "-".to_string()
        } else {
            flags.join(",")
        };
        println!(
            "{:<32} {:>8} {:>9} {:<24}",
            row["name"].as_str().unwrap_or(""),
            row["serialized_bytes"].as_u64().unwrap_or(0),
            row["estimated_tokens"].as_u64().unwrap_or(0),
            ann_str
        );
    }

    Ok(())
}

pub fn cmd_info(json_output: bool) -> anyhow::Result<()> {
    let config_path = Config::default_path();
    let config_present = config_path.exists();
    let cfg = Config::load()?;
    let socket_path = cfg.daemon.effective_socket_path();
    let audit_log_path = cfg.security.effective_audit_log_path();
    let record_session_path = cfg.observability.effective_record_path();
    let version = env!("CARGO_PKG_VERSION");

    if json_output {
        let payload = json!({
            "version": version,
            "config_path": config_path,
            "config_present": config_present,
            "cache_db": cfg.general.cache_db,
            "log_file": cfg.general.log_file,
            "log_level": cfg.general.log_level,
            "log_format": cfg.observability.effective_log_format(),
            "socket_path": socket_path,
            "http_bind": cfg.daemon.http_bind,
            "audit_log_path": audit_log_path,
            "record_session_path": record_session_path,
            "metrics_enabled": cfg.observability.metrics_enabled,
            "metrics_retention_days": cfg.observability.effective_retention_days(),
            "read_only_mode": cfg.security.read_only_mode,
            "redact_secrets": cfg.security.redact_secrets,
            "skills_paths": cfg.skills.paths,
            "mcp_servers_count": cfg.mcp_servers.len(),
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    println!("Conduit v{version}");
    println!(
        "Config path:     {} ({})",
        config_path.display(),
        if config_present { "present" } else { "default" }
    );
    println!("Cache DB:        {}", cfg.general.cache_db.display());
    println!(
        "Log file:        {} (level={}, format={})",
        cfg.general.log_file.display(),
        cfg.general.log_level,
        cfg.observability.effective_log_format()
    );
    println!("Socket path:     {}", socket_path.display());
    println!(
        "HTTP bind:       {}",
        cfg.daemon.http_bind.as_deref().unwrap_or("disabled")
    );
    println!(
        "Audit log:       {}",
        audit_log_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "disabled".to_string())
    );
    println!(
        "Metrics:         enabled={}, retention={}d",
        cfg.observability.metrics_enabled,
        cfg.observability.effective_retention_days()
    );
    println!(
        "Security:        read_only_mode={}, redact_secrets={}",
        cfg.security.read_only_mode, cfg.security.redact_secrets
    );
    println!("MCP servers:     {}", cfg.mcp_servers.len());

    Ok(())
}
