use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use clap::ValueEnum;
use serde_json::{json, Value};

use conduit::catalog::scanner::{lint_skills, scan_skills};
use conduit::catalog::schema_cache::SchemaCache;
use conduit::catalog::search::HybridSearch;
use conduit::config::Config;
use conduit::project_link::ProjectLink;
use conduit::protocol::mcp::ToolContent;
use conduit::router::ToolFilter;
use conduit::supervisor::pool::{EffectiveServerConfig, McpPool};

use super::collect_skill_paths;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SearchKind {
    All,
    Skill,
    Mcp,
}

pub fn cmd_search(
    query: String,
    kind: SearchKind,
    limit: usize,
    json_output: bool,
) -> anyhow::Result<()> {
    let cfg = Config::load()?;
    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    let cache = SchemaCache::open(&cfg.general.cache_db)?;
    let skill_paths = collect_skill_paths(&cfg, project_link.as_ref());
    let skills = scan_skills(&skill_paths);

    let kind_filter = match kind {
        SearchKind::All => None,
        SearchKind::Skill => Some("skill"),
        SearchKind::Mcp => Some("mcp"),
    };

    let searcher = HybridSearch::new(
        Some(&cache),
        &skills,
        &cfg.mcp_servers,
        project_link.as_ref(),
    );
    let mut results = searcher.search(&query, kind_filter, limit.clamp(1, 200));

    results.retain(|res| {
        if res.kind != "mcp_tool" {
            return true;
        }
        let Some(server) = res.server.as_deref() else {
            return true;
        };
        let Some(server_cfg) = cfg.mcp_servers.get(server) else {
            return true;
        };
        let tool_name = res
            .id
            .strip_prefix(&format!("{server}:"))
            .unwrap_or(&res.id);
        ToolFilter::from_config(&server_cfg.allow_tools, &server_cfg.deny_tools)
            .map(|f| f.is_allowed(tool_name))
            .unwrap_or(true)
    });

    if json_output {
        println!("{}", serde_json::to_string_pretty(&results)?);
        return Ok(());
    }

    if results.is_empty() {
        println!("No matching results.");
        return Ok(());
    }

    println!(
        "{:<10} {:<32} {:>7} {:<6} SUMMARY",
        "KIND", "ID", "SCORE", "PINNED"
    );
    for r in results {
        let pinned = if r.pinned { "yes" } else { "no" };
        let summary = truncate_summary(&r.summary, 64);
        println!(
            "{:<10} {:<32} {:>7.1} {:<6} {}",
            r.kind, r.id, r.score, pinned, summary
        );
    }

    Ok(())
}

pub async fn cmd_call(
    server: String,
    tool: String,
    args_raw: Option<String>,
    json_output: bool,
) -> anyhow::Result<()> {
    let cfg = Config::load()?;
    let server_cfg = cfg
        .mcp_servers
        .get(&server)
        .with_context(|| format!("unknown MCP server '{server}'"))?;

    let filter = ToolFilter::from_config(&server_cfg.allow_tools, &server_cfg.deny_tools)
        .with_context(|| format!("invalid tool filter for MCP server '{server}'"))?;
    if !filter.is_allowed(&tool) {
        anyhow::bail!("tool '{tool}' on MCP server '{server}' is denied by tool filter");
    }

    let args: Value = match args_raw {
        Some(raw) if !raw.trim().is_empty() => {
            serde_json::from_str(&raw).context("failed to parse --args as JSON")?
        }
        _ => json!({}),
    };

    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    let binding = project_link.as_ref().and_then(|pl| pl.mcp_binding(&server));
    let override_hash = project_link
        .as_ref()
        .and_then(|pl| pl.mcp_override_hash(&server));

    let eff = EffectiveServerConfig::from_server_config(
        &server,
        server_cfg,
        cfg.general.default_idle_timeout_secs,
        binding.map(|b| &b.env),
        binding.and_then(|b| b.args.as_deref()),
        override_hash.as_deref(),
    );

    let pool = McpPool::new();
    let call_res = pool.call_tool(&eff, &tool, args).await;
    pool.shutdown_all().await;

    let result = call_res?;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        for item in &result.content {
            match item {
                ToolContent::Text { text } => println!("{text}"),
                other => println!("{}", serde_json::to_string_pretty(other)?),
            }
        }
    }

    if result.is_error == Some(true) {
        anyhow::bail!("MCP tool '{tool}' on '{server}' returned an error");
    }
    Ok(())
}

pub async fn cmd_logs(lines: usize, follow: bool, mcp: Option<String>) -> anyhow::Result<()> {
    let cfg = Config::load()?;
    let log_path = &cfg.general.log_file;

    if !log_path.exists() {
        if !follow {
            eprintln!("No log file found at {}", log_path.display());
            return Ok(());
        }
        eprintln!(
            "Waiting for log file at {} (Ctrl-C to stop)...",
            log_path.display()
        );
        while !log_path.exists() {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    }

    let content = std::fs::read_to_string(log_path)
        .with_context(|| format!("failed to read log file {}", log_path.display()))?;
    let matching: Vec<&str> = content
        .lines()
        .filter(|line| line_matches_mcp(line, mcp.as_deref()))
        .collect();
    let start = matching.len().saturating_sub(lines);
    for line in &matching[start..] {
        println!("{line}");
    }

    if !follow {
        return Ok(());
    }

    let mut offset = std::fs::metadata(log_path).map(|m| m.len()).unwrap_or(0);
    let mut partial = String::new();

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                let Ok(meta) = std::fs::metadata(log_path) else {
                    continue;
                };
                if meta.len() < offset {
                    // Log file was truncated/rotated.
                    offset = 0;
                    partial.clear();
                }
                if meta.len() == offset {
                    continue;
                }
                let Ok(mut file) = std::fs::File::open(log_path) else {
                    continue;
                };
                if file.seek(SeekFrom::Start(offset)).is_err() {
                    continue;
                }
                let mut chunk = String::new();
                if file.read_to_string(&mut chunk).is_ok() && !chunk.is_empty() {
                    offset += chunk.len() as u64;
                    partial.push_str(&chunk);
                    while let Some(pos) = partial.find('\n') {
                        let line = partial[..pos].trim_end_matches('\r').to_string();
                        partial.drain(..=pos);
                        if line_matches_mcp(&line, mcp.as_deref()) {
                            println!("{line}");
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

pub fn cmd_lint_skills(json_output: bool) -> anyhow::Result<()> {
    let cfg = Config::load()?;
    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    let skill_paths = collect_skill_paths(&cfg, project_link.as_ref());
    let issues = lint_skills(&skill_paths);

    let errors = issues.iter().filter(|i| i.severity == "error").count();
    let warnings = issues.iter().filter(|i| i.severity == "warning").count();

    if json_output {
        let payload = json!({
            "ok": errors == 0,
            "errors": errors,
            "warnings": warnings,
            "issues": issues,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else if issues.is_empty() {
        println!("[OK] No skill lint issues found.");
    } else {
        for issue in &issues {
            let level = if issue.severity == "error" {
                "ERROR"
            } else {
                "WARN"
            };
            let skill = issue.skill_name.as_deref().unwrap_or("<unknown>");
            println!(
                "[{level}] {} ({}): {}",
                skill,
                issue.path.display(),
                issue.message
            );
        }
        println!("Lint summary: {errors} error(s), {warnings} warning(s).");
    }

    if errors > 0 {
        anyhow::bail!("lint-skills found {errors} error(s)");
    }
    Ok(())
}

pub fn cmd_validate(json_output: bool) -> anyhow::Result<()> {
    let config_path = Config::default_path();
    let config_present = config_path.exists();
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    let cfg = if config_present {
        match Config::load_from_path(&config_path) {
            Ok(cfg) => cfg,
            Err(err) => {
                errors.push(format!("config.toml ({}): {err}", config_path.display()));
                Config::default()
            }
        }
    } else {
        warnings.push(format!(
            "global config not found at {} (defaults would be used)",
            config_path.display()
        ));
        Config::default()
    };

    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let mut project_link: Option<ProjectLink> = None;
    let mut project_link_path: Option<std::path::PathBuf> = None;

    if let Some(candidate) = find_project_link_file(&cwd) {
        project_link_path = Some(candidate.clone());
        match ProjectLink::from_file(&candidate) {
            Ok(pl) => {
                for binding in &pl.mcps {
                    if !cfg.mcp_servers.contains_key(&binding.name) {
                        warnings.push(format!(
                            "project link {} references unknown MCP server '{}'",
                            candidate.display(),
                            binding.name
                        ));
                    }
                }
                project_link = Some(pl);
            }
            Err(err) => {
                errors.push(format!("project link ({}): {err}", candidate.display()));
            }
        }
    }

    let mut server_names: Vec<&String> = cfg.mcp_servers.keys().collect();
    server_names.sort();

    for name in server_names {
        let srv = &cfg.mcp_servers[name];
        if let Err(err) = ToolFilter::from_config(&srv.allow_tools, &srv.deny_tools) {
            errors.push(format!("server '{name}': {err}"));
        }

        match srv.effective_transport() {
            "stdio" => {
                if srv.command.trim().is_empty() {
                    errors.push(format!(
                        "server '{name}': stdio transport requires non-empty 'command'"
                    ));
                }
            }
            "http" | "sse" => match srv.resolved_url() {
                Some(url) if !url.trim().is_empty() => {
                    if let Err(err) = reqwest::Url::parse(&url) {
                        errors.push(format!("server '{name}': invalid url '{url}': {err}"));
                    }
                }
                _ => {
                    errors.push(format!(
                        "server '{name}': {} transport requires 'url'",
                        srv.effective_transport()
                    ));
                }
            },
            other => {
                errors.push(format!("server '{name}': unsupported transport '{other}'"));
            }
        }
    }

    let ok = errors.is_empty();
    if json_output {
        let payload = json!({
            "ok": ok,
            "config_path": config_path,
            "config_present": config_present,
            "project_link": project_link.as_ref().map(|pl| json!({
                "path": pl.path,
                "project": pl.project,
            })).or_else(|| project_link_path.as_ref().map(|p| json!({
                "path": p,
                "project": Value::Null,
            }))),
            "mcp_servers_checked": cfg.mcp_servers.len(),
            "errors": errors,
            "warnings": warnings,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        if config_present && ok {
            println!("[OK] Config valid: {}", config_path.display());
        }
        if let Some(pl) = &project_link {
            println!(
                "[OK] Project link valid: {} (project: {})",
                pl.path.display(),
                pl.project.as_deref().unwrap_or("unnamed")
            );
        }
        for warn in &warnings {
            println!("[WARN] {warn}");
        }
        for err in &errors {
            println!("[FAIL] {err}");
        }
        if ok {
            println!(
                "Validation OK ({} MCP server(s) checked, {} warning(s)).",
                cfg.mcp_servers.len(),
                warnings.len()
            );
        } else {
            println!(
                "Validation failed: {} error(s), {} warning(s).",
                errors.len(),
                warnings.len()
            );
        }
    }

    if !ok {
        anyhow::bail!("validation failed with {} error(s)", errors.len());
    }
    Ok(())
}

fn find_project_link_file(start_dir: &Path) -> Option<std::path::PathBuf> {
    for dir in start_dir.ancestors() {
        for name in ["conduit.md", ".conduit.md"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn line_matches_mcp(line: &str, mcp: Option<&str>) -> bool {
    match mcp {
        Some(name) if !name.is_empty() => line.contains(name),
        _ => true,
    }
}

fn truncate_summary(input: &str, max_chars: usize) -> String {
    let single_line = input.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= max_chars {
        single_line
    } else {
        let truncated: String = single_line
            .chars()
            .take(max_chars.saturating_sub(3))
            .collect();
        format!("{truncated}...")
    }
}
