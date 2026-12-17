mod daemon;
mod import;
mod install;
mod observability;
mod ops;
mod security;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use serde::Serialize;
use serde_json::json;

use conduit::catalog::formats::{export_catalog_csv, export_catalog_json, export_catalog_markdown};
use conduit::catalog::scanner::{scan_skills, sync_skills_incremental};
use conduit::catalog::schema_cache::SchemaCache;
use conduit::catalog::watcher::SkillWatcher;
use conduit::config::{expand_env_vars, Config};
use conduit::daemon::web_ui::generate_html_report;
use conduit::daemon::{attach_stdio, HttpServer, MetricsProvider};
use conduit::observability::{compute_token_savings, MetricsStore, SessionRecorder};
use conduit::project_link::{detect_project_stack, DetectedStack, ProjectLink};
use conduit::registry::search_registry;
use conduit::router::{RouterContext, RouterServer};
use conduit::supervisor::pool::{EffectiveServerConfig, McpPool};
use conduit::telemetry;
use conduit::tui::{run_tui, FinOpsSummary, McpRow, SkillRow, TuiState};

use daemon::DaemonCommand;
use install::InstallTarget;
use ops::SearchKind;
use security::SecurityCommand;

#[derive(Debug, Parser)]
#[command(
    name = "conduit",
    version,
    about = "Lazy-loading MCP hub, skill router, and process supervisor"
)]
pub struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Powershell,
}

impl From<CompletionShell> for Shell {
    fn from(value: CompletionShell) -> Self {
        match value {
            CompletionShell::Bash => Shell::Bash,
            CompletionShell::Zsh => Shell::Zsh,
            CompletionShell::Fish => Shell::Fish,
            CompletionShell::Powershell => Shell::PowerShell,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the MCP router over stdio JSON-RPC 2.0 (default) or Streamable HTTP
    Serve {
        /// Attach stdin/stdout to a running `conduit daemon` Unix socket
        #[arg(long)]
        attach: bool,
        /// Enforce read-only tool execution across all MCP servers
        #[arg(long)]
        read_only: bool,
        /// Serve MCP over Streamable HTTP + /healthz + /metrics at <bind_addr>
        #[arg(long, value_name = "ADDR")]
        http: Option<String>,
        /// Optional Bearer token required for /mcp and /metrics when serving over HTTP
        #[arg(long, value_name = "TOKEN")]
        http_token: Option<String>,
        /// Record inbound/outbound JSON-RPC messages to a JSONL file
        #[arg(long, value_name = "PATH")]
        record: Option<PathBuf>,
    },
    /// Incrementally index skills and MCP tool schemas into SQLite FTS5
    Index,
    /// Create a starter conduit.md project link in the current directory
    Init {
        /// Optional project name (defaults to current directory name)
        #[arg(long)]
        name: Option<String>,
        /// Overwrite an existing conduit.md file
        #[arg(long)]
        force: bool,
        /// Auto-detect languages and pre-populate suggested skills/MCPs
        #[arg(long)]
        detect: bool,
    },
    /// Manage the background Conduit Unix socket daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonCommand,
    },
    /// Security diagnostics and audit log verification
    Security {
        #[command(subcommand)]
        action: SecurityCommand,
    },
    /// Validate configuration, MCP commands in PATH, and environment variables
    Doctor {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Display config paths, project link, skill count, and SchemaCache stats
    Status {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Register `conduit serve` in an MCP client configuration
    Install {
        /// Target client (`claude`, `gemini`, `opencode`, `codex`, `cursor`, or `all`)
        target: InstallTarget,
        /// Print intended edits without modifying files
        #[arg(long)]
        dry_run: bool,
        /// Explicit path to the conduit binary
        #[arg(long)]
        bin_path: Option<PathBuf>,
    },
    /// Remove `conduit` from an MCP client configuration
    Uninstall {
        /// Target client (`claude`, `gemini`, `opencode`, `codex`, `cursor`, or `all`)
        target: InstallTarget,
        /// Print intended edits without modifying files
        #[arg(long)]
        dry_run: bool,
    },
    /// Discover existing MCP servers from client configs and optionally merge into config.toml
    Import {
        /// Merge discovered MCP servers into ~/.config/conduit/config.toml (creating a .bak backup)
        #[arg(long)]
        apply: bool,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Search skills, MCP servers, and cached tools via HybridSearch
    Search {
        /// Search query
        query: String,
        /// Result kind filter
        #[arg(long, value_enum, default_value_t = SearchKind::All)]
        kind: SearchKind,
        /// Maximum number of results to return
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Invoke a tool on a configured MCP server via McpPool
    Call {
        /// Configured MCP server name
        server: String,
        /// Tool name on the MCP server
        tool: String,
        /// JSON object arguments for the tool
        #[arg(long)]
        args: Option<String>,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// View or follow Conduit runtime logs
    Logs {
        /// Number of trailing matching lines to display
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
        /// Follow newly appended log lines
        #[arg(short = 'f', long)]
        follow: bool,
        /// Filter log lines containing this MCP server name
        #[arg(long)]
        mcp: Option<String>,
    },
    /// Lint Markdown skills for frontmatter, body, and duplicate-name issues
    LintSkills {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Validate config.toml, conduit.md, and ToolFilter globs
    Validate {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Generate shell completion script
    Completions {
        /// Target shell (`bash`, `zsh`, `fish`, or `powershell`)
        shell: CompletionShell,
    },
    /// Show tool call latency, errors, cache hit stats, and optional FinOps token savings
    Stats {
        /// Include estimated prompt-token and USD cost savings
        #[arg(long)]
        tokens: bool,
        /// Number of top tools to include (default 10)
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Replay inbound JSON-RPC requests from a recorded session JSONL file
    Replay {
        /// Path to recorded session JSONL file
        session: PathBuf,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Benchmark HybridSearch query latency
    Bench {
        /// Number of search iterations to run (default 50)
        #[arg(long, default_value_t = 50)]
        iterations: usize,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Inspect cached tool schemas and estimated token footprint for an MCP server
    Inspect {
        /// Configured or cached MCP server name
        mcp: String,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Display Conduit version, resolved paths, and active settings
    Info {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Launch interactive terminal UI dashboard
    Tui,
    /// Generate a static HTML FinOps & tool usage dashboard report
    Report {
        /// Optional output HTML file path (writes to stdout if omitted)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Search the built-in MCP server registry
    Registry {
        /// Optional search query (lists all built-in servers if empty)
        #[arg(default_value = "")]
        query: String,
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Export discovered skills catalog in JSON, Markdown, or CSV format
    CatalogExport {
        /// Output format (`json`, `markdown`, or `csv`)
        #[arg(long, default_value = "json")]
        format: String,
    },
}

pub async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Serve {
        attach: false,
        read_only: false,
        http: None,
        http_token: None,
        record: None,
    }) {
        Command::Serve {
            attach,
            read_only,
            http,
            http_token,
            record,
        } => cmd_serve(attach, read_only, http, http_token, record).await,
        Command::Index => cmd_index().await,
        Command::Init {
            name,
            force,
            detect,
        } => cmd_init(name, force, detect),
        Command::Daemon { action } => daemon::cmd_daemon(action).await,
        Command::Security { action } => security::cmd_security(action),
        Command::Doctor { json } => cmd_doctor(json),
        Command::Status { json } => cmd_status(json),
        Command::Install {
            target,
            dry_run,
            bin_path,
        } => install::cmd_install(target, dry_run, bin_path),
        Command::Uninstall { target, dry_run } => install::cmd_uninstall(target, dry_run),
        Command::Import { apply, json } => import::cmd_import(apply, json),
        Command::Search {
            query,
            kind,
            limit,
            json,
        } => ops::cmd_search(query, kind, limit, json),
        Command::Call {
            server,
            tool,
            args,
            json,
        } => ops::cmd_call(server, tool, args, json).await,
        Command::Logs { lines, follow, mcp } => ops::cmd_logs(lines, follow, mcp).await,
        Command::LintSkills { json } => ops::cmd_lint_skills(json),
        Command::Validate { json } => ops::cmd_validate(json),
        Command::Completions { shell } => cmd_completions(shell),
        Command::Stats { tokens, top, json } => observability::cmd_stats(tokens, top, json),
        Command::Replay { session, json } => observability::cmd_replay(session, json).await,
        Command::Bench { iterations, json } => observability::cmd_bench(iterations, json),
        Command::Inspect { mcp, json } => observability::cmd_inspect(mcp, json),
        Command::Info { json } => observability::cmd_info(json),
        Command::Tui => cmd_tui(),
        Command::Report { output } => cmd_report(output),
        Command::Registry { query, json } => cmd_registry(query, json),
        Command::CatalogExport { format } => cmd_catalog_export(format),
    }
}

pub(crate) fn init_logging_from_config(cfg: &Config) -> anyhow::Result<()> {
    telemetry::init_logging_with_format(
        &cfg.general.log_file,
        &cfg.general.log_level,
        cfg.observability.effective_log_format(),
    )
}

pub(crate) async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut stream) = sigterm {
                    stream.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub(crate) fn collect_skill_paths(
    cfg: &Config,
    project_link: Option<&ProjectLink>,
) -> Vec<PathBuf> {
    let mut paths = cfg.skills.paths.clone();
    if let Some(pl) = project_link {
        paths.extend(pl.extra_skills_paths.iter().cloned());
    }
    paths
}

pub(crate) struct PreparedRuntime {
    pub ctx: Arc<RouterContext>,
    pub cache: Arc<SchemaCache>,
    pub skill_paths: Vec<PathBuf>,
}

pub(crate) struct SkillWatcherHandle {
    watcher: Option<SkillWatcher>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl SkillWatcherHandle {
    pub async fn shutdown(self) {
        drop(self.watcher);
        if let Some(handle) = self.task {
            let _ = handle.await;
        }
    }
}

pub(crate) async fn prepare_runtime(cfg: Config) -> anyhow::Result<PreparedRuntime> {
    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    let cache = Arc::new(SchemaCache::open(&cfg.general.cache_db)?);
    let skill_paths = collect_skill_paths(&cfg, project_link.as_ref());
    if let Err(err) = sync_skills_incremental(&skill_paths, &cache) {
        tracing::warn!(error = %err, "initial incremental skill sync failed");
    }
    let skills = scan_skills(&skill_paths);

    let pool = Arc::new(McpPool::new());
    let warm_results = pool.warm_eager_servers(&cfg, project_link.as_ref()).await;
    for (name, res) in warm_results {
        match res {
            Ok(()) => tracing::info!(server = %name, "pre-warmed eager MCP server"),
            Err(err) => {
                tracing::warn!(server = %name, error = %err, "failed to pre-warm eager MCP server");
            }
        }
    }

    let ctx = Arc::new(RouterContext::new(
        cfg,
        project_link,
        Some(Arc::clone(&cache)),
        skills,
        pool,
    ));

    Ok(PreparedRuntime {
        ctx,
        cache,
        skill_paths,
    })
}

pub(crate) fn spawn_skill_watcher(
    skill_paths: Vec<PathBuf>,
    cache: Arc<SchemaCache>,
    ctx: Arc<RouterContext>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> SkillWatcherHandle {
    let (watch_tx, mut watch_rx) = tokio::sync::mpsc::channel::<()>(4);
    let watcher = match SkillWatcher::watch_default(&skill_paths, watch_tx) {
        Ok(w) => {
            tracing::info!(watched = ?w.watched_paths(), "skill directory watcher started");
            Some(w)
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "failed to start skill directory watcher; hot-reload disabled"
            );
            None
        }
    };

    let task = if watcher.is_some() {
        Some(tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    maybe = watch_rx.recv() => {
                        let Some(()) = maybe else { break; };
                        let paths_for_sync = skill_paths.clone();
                        let cache_for_sync = Arc::clone(&cache);
                        let reload_res = tokio::task::spawn_blocking(move || {
                            let stats = sync_skills_incremental(&paths_for_sync, &cache_for_sync)?;
                            let fresh_skills = scan_skills(&paths_for_sync);
                            Ok::<_, anyhow::Error>((stats, fresh_skills))
                        })
                        .await;
                        match reload_res {
                            Ok(Ok((stats, fresh_skills))) => {
                                let total = fresh_skills.len();
                                ctx.replace_skills(fresh_skills);
                                tracing::info!(
                                    scanned = stats.scanned_files,
                                    updated = stats.parsed_updated,
                                    unchanged = stats.skipped_unchanged,
                                    pruned = stats.pruned_deleted,
                                    total,
                                    "reloaded skills after filesystem change"
                                );
                            }
                            Ok(Err(err)) => {
                                tracing::warn!(
                                    error = %err,
                                    "failed to reload skills after filesystem change"
                                );
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "skill reload task failed");
                            }
                        }
                    }
                }
            }
        }))
    } else {
        None
    };

    SkillWatcherHandle { watcher, task }
}

async fn cmd_serve(
    attach: bool,
    read_only: bool,
    http: Option<String>,
    http_token: Option<String>,
    record: Option<PathBuf>,
) -> anyhow::Result<()> {
    let mut cfg = Config::load()?;
    if attach {
        let socket_path = cfg.daemon.effective_socket_path();
        return attach_stdio(&socket_path).await;
    }

    if read_only {
        cfg.security.read_only_mode = true;
    }
    init_logging_from_config(&cfg)?;

    let runtime = prepare_runtime(cfg).await?;
    tracing::info!(
        skills = runtime
            .ctx
            .skills
            .read()
            .map(|s| s.len())
            .unwrap_or(0),
        mcps = runtime.ctx.config.mcp_servers.len(),
        project = ?runtime
            .ctx
            .project_link
            .as_ref()
            .and_then(|p| p.project.as_deref()),
        read_only = runtime.ctx.config.security.read_only_mode,
        "starting conduit MCP router"
    );

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let watcher_handle = spawn_skill_watcher(
        runtime.skill_paths,
        runtime.cache,
        Arc::clone(&runtime.ctx),
        shutdown_rx.clone(),
    );

    let serve_res = if let Some(bind_addr) = http {
        let token = http_token.or_else(|| runtime.ctx.config.daemon.effective_http_token());
        let metrics_store = match runtime.ctx.metrics.clone() {
            Some(store) => Some(store),
            None => MetricsStore::open(&runtime.ctx.config.general.cache_db)
                .ok()
                .map(Arc::new),
        };
        let metrics_provider: MetricsProvider = match metrics_store {
            Some(store) => Arc::new(move || store.render_prometheus()),
            None => Arc::new(String::new),
        };

        let signal_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            let _ = signal_tx.send(true);
        });

        let http_server =
            HttpServer::new(bind_addr, token, Arc::clone(&runtime.ctx), metrics_provider);
        let res = http_server.serve(shutdown_rx).await;
        runtime.ctx.pool.shutdown_all().await;
        res
    } else {
        let record_path =
            record.or_else(|| runtime.ctx.config.observability.effective_record_path());
        let mut server = RouterServer::new(runtime.ctx);
        if let Some(rec_path) = record_path {
            let recorder = Arc::new(SessionRecorder::open(&rec_path)?);
            server = server.with_recorder(recorder);
        }
        server.serve_stdio().await
    };

    let _ = shutdown_tx.send(true);
    watcher_handle.shutdown().await;

    serve_res
}

async fn cmd_index() -> anyhow::Result<()> {
    let cfg = Config::load()?;
    init_logging_from_config(&cfg)?;

    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    let cache = SchemaCache::open(&cfg.general.cache_db)?;
    let skill_paths = collect_skill_paths(&cfg, project_link.as_ref());
    let skill_stats = sync_skills_incremental(&skill_paths, &cache)?;
    let total_skills = cache.stats()?.skills_count;

    println!(
        "Skills indexed: {} scanned, {} added/updated, {} unchanged, {} pruned ({} total cached)",
        skill_stats.scanned_files,
        skill_stats.parsed_updated,
        skill_stats.skipped_unchanged,
        skill_stats.pruned_deleted,
        total_skills
    );

    let mut server_names: Vec<String> = cfg.mcp_servers.keys().cloned().collect();
    server_names.sort();

    let mut indexed_servers = 0usize;
    let mut indexed_tools = 0usize;
    let mut failed_servers = 0usize;

    let pool = McpPool::new();
    for name in &server_names {
        let server_cfg = &cfg.mcp_servers[name];
        let eff = EffectiveServerConfig::from_server_config(
            name,
            server_cfg,
            cfg.general.default_idle_timeout_secs,
            None,
            None,
            None,
        );

        match pool.get_or_fetch_tools(&eff).await {
            Ok(tools) => {
                if let Err(err) = cache.upsert_mcp_tools(name, &tools) {
                    failed_servers += 1;
                    eprintln!("[WARN] {name}: failed to cache tools: {err}");
                } else {
                    indexed_servers += 1;
                    indexed_tools += tools.len();
                    println!("[OK] {name}: indexed {} tool(s)", tools.len());
                }
            }
            Err(err) => {
                failed_servers += 1;
                eprintln!("[WARN] {name}: failed to index tools: {err}");
            }
        }
    }
    pool.shutdown_all().await;

    println!(
        "Index complete: {} server(s) indexed ({} tool(s)), {} skill(s) cached (added/updated: {}, unchanged: {}, pruned: {}), {} server failure(s).",
        indexed_servers,
        indexed_tools,
        total_skills,
        skill_stats.parsed_updated,
        skill_stats.skipped_unchanged,
        skill_stats.pruned_deleted,
        failed_servers
    );
    Ok(())
}

fn cmd_init(name: Option<String>, force: bool, detect: bool) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let target = cwd.join("conduit.md");
    if target.exists() && !force {
        anyhow::bail!(
            "{} already exists (pass --force to overwrite)",
            target.display()
        );
    }

    let project_name = name.unwrap_or_else(|| {
        cwd.file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("my-project")
            .to_string()
    });

    let content = if detect {
        let stack = detect_project_stack(&cwd);
        render_detected_project_link(&project_name, &stack)
    } else {
        ProjectLink::template(&project_name)
    };

    std::fs::write(&target, content)
        .with_context(|| format!("failed to write {}", target.display()))?;
    println!("Created {} for project '{project_name}'.", target.display());
    Ok(())
}

fn render_detected_project_link(project_name: &str, stack: &DetectedStack) -> String {
    let skills_yaml = format_yaml_list("skills", &stack.suggested_skills);
    let mcps_yaml = format_yaml_list("mcps", &stack.suggested_mcps);
    let tags_yaml = format_yaml_list("boost_tags", &stack.languages);
    let detected_line = if stack.languages.is_empty() {
        "none detected".to_string()
    } else {
        stack.languages.join(", ")
    };

    format!(
        r#"---
project: {project_name}
{skills_yaml}
{mcps_yaml}
{tags_yaml}
extra_skills_paths: []
---

# {project_name}

Detected stack: {detected_line}.

Project-specific architecture notes, conventions, and tool guidance for Conduit.
"#
    )
}

fn format_yaml_list(key: &str, items: &[String]) -> String {
    if items.is_empty() {
        format!("{key}: []")
    } else {
        let mut out = format!("{key}:");
        for item in items {
            out.push_str(&format!("\n  - {item}"));
        }
        out
    }
}

#[derive(Debug, Serialize)]
struct DoctorCheck {
    level: &'static str,
    component: String,
    message: String,
}

fn cmd_doctor(json_output: bool) -> anyhow::Result<()> {
    let config_path = Config::default_path();
    let config_present = config_path.exists();
    let mut warnings = 0usize;
    let mut errors = 0usize;
    let mut checks: Vec<DoctorCheck> = Vec::new();

    let cfg = if config_present {
        match Config::load_from_path(&config_path) {
            Ok(cfg) => {
                let msg = format!("Config loaded: {}", config_path.display());
                if !json_output {
                    println!("[OK] {msg}");
                }
                checks.push(DoctorCheck {
                    level: "ok",
                    component: "config".to_string(),
                    message: msg,
                });
                cfg
            }
            Err(err) => {
                let msg = format!("Config parse error ({}): {err}", config_path.display());
                if json_output {
                    checks.push(DoctorCheck {
                        level: "fail",
                        component: "config".to_string(),
                        message: msg,
                    });
                    let payload = json!({
                        "ok": false,
                        "errors": 1,
                        "warnings": 0,
                        "config_path": config_path,
                        "config_present": config_present,
                        "checks": checks,
                    });
                    println!("{}", serde_json::to_string_pretty(&payload)?);
                } else {
                    println!("[FAIL] {msg}");
                }
                return Err(err);
            }
        }
    } else {
        warnings += 1;
        let msg = format!(
            "Global config not found at {} (using defaults)",
            config_path.display()
        );
        if !json_output {
            println!("[WARN] {msg}");
        }
        checks.push(DoctorCheck {
            level: "warn",
            component: "config".to_string(),
            message: msg,
        });
        Config::default()
    };

    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    match &project_link {
        Some(pl) => {
            let msg = format!(
                "Project link detected: {} (project: {})",
                pl.path.display(),
                pl.project.as_deref().unwrap_or("unnamed")
            );
            if !json_output {
                println!("[OK] {msg}");
            }
            checks.push(DoctorCheck {
                level: "ok",
                component: "project_link".to_string(),
                message: msg,
            });
        }
        None => {
            let msg = format!("No conduit.md found in {} or ancestors", cwd.display());
            if !json_output {
                println!("[INFO] {msg}");
            }
            checks.push(DoctorCheck {
                level: "info",
                component: "project_link".to_string(),
                message: msg,
            });
        }
    }

    match SchemaCache::open(&cfg.general.cache_db) {
        Ok(cache) => match cache.stats() {
            Ok(stats) => {
                let msg = format!(
                    "SchemaCache {}: {} tool(s), {} skill(s)",
                    cfg.general.cache_db.display(),
                    stats.mcp_tools_count,
                    stats.skills_count
                );
                if !json_output {
                    println!("[OK] {msg}");
                }
                checks.push(DoctorCheck {
                    level: "ok",
                    component: "schema_cache".to_string(),
                    message: msg,
                });
            }
            Err(err) => {
                errors += 1;
                let msg = format!("SchemaCache stats error: {err}");
                if !json_output {
                    println!("[FAIL] {msg}");
                }
                checks.push(DoctorCheck {
                    level: "fail",
                    component: "schema_cache".to_string(),
                    message: msg,
                });
            }
        },
        Err(err) => {
            errors += 1;
            let msg = format!(
                "Cannot open SchemaCache {}: {err}",
                cfg.general.cache_db.display()
            );
            if !json_output {
                println!("[FAIL] {msg}");
            }
            checks.push(DoctorCheck {
                level: "fail",
                component: "schema_cache".to_string(),
                message: msg,
            });
        }
    }

    let mut server_names: Vec<String> = cfg.mcp_servers.keys().cloned().collect();
    server_names.sort();

    for name in &server_names {
        let server_cfg = &cfg.mcp_servers[name];
        let transport = server_cfg.effective_transport();
        if transport == "stdio" {
            if command_in_path(&server_cfg.command) {
                let msg = format!("MCP '{name}' command found: {}", server_cfg.command);
                if !json_output {
                    println!("[OK] {msg}");
                }
                checks.push(DoctorCheck {
                    level: "ok",
                    component: format!("mcp:{name}"),
                    message: msg,
                });
            } else {
                errors += 1;
                let msg = format!(
                    "MCP '{name}' command not found in PATH: {}",
                    server_cfg.command
                );
                if !json_output {
                    println!("[FAIL] {msg}");
                }
                checks.push(DoctorCheck {
                    level: "fail",
                    component: format!("mcp:{name}"),
                    message: msg,
                });
            }
        } else if let Some(url) = server_cfg.resolved_url() {
            let msg = format!("MCP '{name}' ({transport}) URL configured: {url}");
            if !json_output {
                println!("[OK] {msg}");
            }
            checks.push(DoctorCheck {
                level: "ok",
                component: format!("mcp:{name}"),
                message: msg,
            });
        } else {
            errors += 1;
            let msg = format!("MCP '{name}' ({transport}) missing required 'url'");
            if !json_output {
                println!("[FAIL] {msg}");
            }
            checks.push(DoctorCheck {
                level: "fail",
                component: format!("mcp:{name}"),
                message: msg,
            });
        }

        let mut env_entries = server_cfg.env.clone();
        if let Some(pl) = &project_link {
            if let Some(binding) = pl.mcp_binding(name) {
                for (k, v) in &binding.env {
                    env_entries.insert(k.clone(), v.clone());
                }
            }
        }

        let mut unresolved = HashSet::new();
        for val in env_entries.values() {
            let expanded = expand_env_vars(val);
            for var in find_env_placeholders(&expanded) {
                unresolved.insert(var);
            }
        }
        if !unresolved.is_empty() {
            warnings += 1;
            let mut list: Vec<String> = unresolved.into_iter().collect();
            list.sort();
            let msg = format!("MCP '{name}' has unset env var(s): {}", list.join(", "));
            if !json_output {
                println!("[WARN] {msg}");
            }
            checks.push(DoctorCheck {
                level: "warn",
                component: format!("mcp:{name}:env"),
                message: msg,
            });
        }
    }

    if let Some(pl) = &project_link {
        for binding in &pl.mcps {
            if !cfg.mcp_servers.contains_key(&binding.name) {
                warnings += 1;
                let msg = format!(
                    "Project link references unknown MCP server '{}'",
                    binding.name
                );
                if !json_output {
                    println!("[WARN] {msg}");
                }
                checks.push(DoctorCheck {
                    level: "warn",
                    component: "project_link".to_string(),
                    message: msg,
                });
            }
        }
    }

    if json_output {
        let payload = json!({
            "ok": errors == 0,
            "errors": errors,
            "warnings": warnings,
            "config_path": config_path,
            "config_present": config_present,
            "project_link": project_link.as_ref().map(|pl| json!({
                "path": pl.path,
                "project": pl.project,
            })),
            "cache_db": cfg.general.cache_db,
            "checks": checks,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("Doctor summary: {errors} error(s), {warnings} warning(s).");
    }

    if errors > 0 {
        anyhow::bail!("doctor found {errors} error(s)");
    }
    Ok(())
}

fn cmd_status(json_output: bool) -> anyhow::Result<()> {
    let config_path = Config::default_path();
    let config_present = config_path.exists();
    let cfg = Config::load()?;
    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    let skill_paths = collect_skill_paths(&cfg, project_link.as_ref());
    let skills = scan_skills(&skill_paths);

    let cache = SchemaCache::open(&cfg.general.cache_db)?;
    let stats = cache.stats()?;

    if json_output {
        let payload = json!({
            "config_path": config_path,
            "config_present": config_present,
            "project_link": project_link.as_ref().map(|pl| json!({
                "path": pl.path,
                "project": pl.project,
                "skills": pl.skills,
                "mcps": pl.mcps.iter().map(|m| &m.name).collect::<Vec<_>>(),
            })),
            "skills_found": skills.len(),
            "mcp_servers": cfg.mcp_servers.len(),
            "cache_db": cfg.general.cache_db,
            "cache_stats": stats,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    println!(
        "Global config: {} ({})",
        config_path.display(),
        if config_present {
            "present"
        } else {
            "missing, using defaults"
        }
    );

    match &project_link {
        Some(pl) => println!(
            "Project link:  {} (project: {})",
            pl.path.display(),
            pl.project.as_deref().unwrap_or("unnamed")
        ),
        None => println!("Project link:  none"),
    }

    println!("Skills found:  {}", skills.len());
    println!("MCP servers:   {}", cfg.mcp_servers.len());
    println!("Cache DB:      {}", cfg.general.cache_db.display());
    println!(
        "Cache stats:   {} mcp_tool(s) across {} server(s), {} skill(s), {} FTS row(s)",
        stats.mcp_tools_count, stats.mcp_servers_count, stats.skills_count, stats.fts_rows_count
    );
    Ok(())
}

fn cmd_completions(shell: CompletionShell) -> anyhow::Result<()> {
    let mut cmd = Cli::command();
    let target_shell: Shell = shell.into();
    clap_complete::generate(target_shell, &mut cmd, "conduit", &mut std::io::stdout());
    Ok(())
}

fn command_in_path(command: &str) -> bool {
    let cmd_path = Path::new(command);
    if command.contains('/') {
        return is_executable_file(cmd_path);
    }

    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };

    std::env::split_paths(&path_var).any(|dir| is_executable_file(&dir.join(command)))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_env_placeholders(input: &str) -> Vec<String> {
    let mut vars = Vec::new();
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            let name = &after[..end];
            if !name.is_empty() {
                vars.push(name.to_string());
            }
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    vars
}

fn build_finops_metrics(
    summary: &conduit::observability::MetricsSummary,
    cache_tools_count: usize,
) -> (
    conduit::observability::TokenSavingsReport,
    f64,
    Vec<(String, u64, f64)>,
) {
    let meta_count = conduit::router::meta_tool_definitions().len().max(1);
    let savings = compute_token_savings(cache_tools_count, meta_count, summary.total_calls);
    let usd_saved = (savings.total_tokens_saved as f64 / 1_000_000.0) * 3.0;
    let top_tools = summary
        .top_tools
        .iter()
        .map(|t| {
            let tool_usd =
                (savings.saved_tokens_per_turn as f64 * t.calls as f64 / 1_000_000.0) * 3.0;
            (format!("{}__{}", t.server, t.tool), t.calls, tool_usd)
        })
        .collect();
    (savings, usd_saved, top_tools)
}

fn cmd_tui() -> anyhow::Result<()> {
    let cfg = Config::load()?;
    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    let skill_paths = collect_skill_paths(&cfg, project_link.as_ref());
    let scanned_skills = scan_skills(&skill_paths);

    let cache = SchemaCache::open(&cfg.general.cache_db).ok();
    let cache_tools_count = cache
        .as_ref()
        .and_then(|c| c.stats().ok())
        .map(|s| s.mcp_tools_count)
        .unwrap_or(0);

    let summary = MetricsStore::open(&cfg.general.cache_db)
        .and_then(|store| store.summary(20))
        .unwrap_or_default();

    let (savings, usd_saved, top_tools) = build_finops_metrics(&summary, cache_tools_count);

    let mut calls_by_server: std::collections::HashMap<String, u64> =
        std::collections::HashMap::new();
    for stat in &summary.top_tools {
        *calls_by_server.entry(stat.server.clone()).or_insert(0) += stat.calls;
    }

    let mut server_names: Vec<String> = cfg.mcp_servers.keys().cloned().collect();
    server_names.sort();
    let mcps: Vec<McpRow> = server_names
        .into_iter()
        .map(|name| {
            let server_cfg = &cfg.mcp_servers[&name];
            let tools_count = cache
                .as_ref()
                .and_then(|c| c.get_mcp_tools(&name).ok())
                .map(|t| t.len())
                .unwrap_or(0);
            let calls = calls_by_server.get(&name).copied().unwrap_or(0);
            McpRow {
                name,
                status: "configured".to_string(),
                transport: server_cfg.effective_transport().to_string(),
                tools_count,
                calls,
                uptime_secs: 0,
            }
        })
        .collect();

    let skills: Vec<SkillRow> = scanned_skills
        .into_iter()
        .map(|skill| {
            let loaded = project_link
                .as_ref()
                .is_some_and(|pl| pl.skills.iter().any(|n| n == &skill.name));
            SkillRow {
                name: skill.name,
                category: skill
                    .tags
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "general".to_string()),
                source: skill.path.display().to_string(),
                loaded,
                description: skill.description,
            }
        })
        .collect();

    let avg_latency_ms = if summary.top_tools.is_empty() || summary.total_calls == 0 {
        0.0
    } else {
        let weighted: f64 = summary
            .top_tools
            .iter()
            .map(|t| t.avg_ms * t.calls as f64)
            .sum();
        let total: u64 = summary.top_tools.iter().map(|t| t.calls).sum();
        if total == 0 {
            0.0
        } else {
            weighted / total as f64
        }
    };
    let error_rate_percent = if summary.total_calls == 0 {
        0.0
    } else {
        (summary.error_count as f64 / summary.total_calls as f64) * 100.0
    };

    let daemon_status = if cfg.daemon.effective_socket_path().exists() {
        "running".to_string()
    } else {
        "standalone".to_string()
    };

    let state = TuiState {
        mcps,
        skills,
        finops: FinOpsSummary {
            total_calls: summary.total_calls,
            tokens_saved: savings.total_tokens_saved,
            usd_saved,
            reduction_percent: savings.reduction_percent,
            avg_latency_ms,
            error_rate_percent,
            top_tools,
        },
        daemon_status,
        ..TuiState::default()
    };

    run_tui(state)
}

fn cmd_report(output: Option<PathBuf>) -> anyhow::Result<()> {
    let cfg = Config::load()?;
    let store = MetricsStore::open(&cfg.general.cache_db)?;
    let summary = store.summary(10)?;
    let cache = SchemaCache::open(&cfg.general.cache_db)?;
    let stats = cache.stats()?;

    let (savings, usd_saved, top_tools) = build_finops_metrics(&summary, stats.mcp_tools_count);

    let html = generate_html_report(
        "Conduit FinOps Report",
        summary.total_calls,
        savings.total_tokens_saved,
        usd_saved,
        &top_tools,
    );

    if let Some(path) = output {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create output directory {}", parent.display())
                })?;
            }
        }
        std::fs::write(&path, html)
            .with_context(|| format!("failed to write report to {}", path.display()))?;
        println!("Report written to {}", path.display());
    } else {
        print!("{html}");
    }

    Ok(())
}

fn cmd_registry(query: String, json_output: bool) -> anyhow::Result<()> {
    let results = search_registry(&query);
    if json_output {
        println!("{}", serde_json::to_string_pretty(&results)?);
        return Ok(());
    }

    if results.is_empty() {
        println!("No matching MCP servers found in built-in registry.");
        return Ok(());
    }

    println!(
        "{:<16} {:<10} {:<24} DESCRIPTION",
        "NAME", "COMMAND", "TAGS"
    );
    for entry in results {
        let tags = entry.tags.join(",");
        println!(
            "{:<16} {:<10} {:<24} {}",
            entry.name, entry.command, tags, entry.description
        );
    }

    Ok(())
}

fn cmd_catalog_export(format: String) -> anyhow::Result<()> {
    let cfg = Config::load()?;
    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    let skill_paths = collect_skill_paths(&cfg, project_link.as_ref());
    let skills = scan_skills(&skill_paths);

    match format.trim().to_ascii_lowercase().as_str() {
        "json" => println!("{}", export_catalog_json(&skills)?),
        "markdown" | "md" => print!("{}", export_catalog_markdown(&skills)),
        "csv" => print!("{}", export_catalog_csv(&skills)),
        other => anyhow::bail!(
            "unsupported catalog export format '{other}' (expected json, markdown, or csv)"
        ),
    }

    Ok(())
}
