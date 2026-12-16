use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand};

use conduit::catalog::scanner::{scan_skills, SkillEntry};
use conduit::catalog::schema_cache::SchemaCache;
use conduit::config::{expand_env_vars, Config};
use conduit::project_link::ProjectLink;
use conduit::router::{RouterContext, RouterServer};
use conduit::supervisor::child::ChildProcess;
use conduit::supervisor::pool::{EffectiveServerConfig, McpPool};
use conduit::telemetry;

#[derive(Debug, Parser)]
#[command(
    name = "conduit",
    version,
    about = "Lazy-loading MCP hub, skill router, and process supervisor"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the MCP router over stdio JSON-RPC 2.0 (default)
    Serve,
    /// Spawn configured MCP servers once, index tool schemas into SQLite FTS5, and exit
    Index,
    /// Create a starter conduit.md project link in the current directory
    Init {
        /// Optional project name (defaults to current directory name)
        #[arg(long)]
        name: Option<String>,
        /// Overwrite an existing conduit.md file
        #[arg(long)]
        force: bool,
    },
    /// Validate configuration, MCP commands in PATH, and environment variables
    Doctor,
    /// Display config paths, project link, skill count, and SchemaCache stats
    Status,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => cmd_serve().await,
        Command::Index => cmd_index().await,
        Command::Init { name, force } => cmd_init(name, force),
        Command::Doctor => cmd_doctor(),
        Command::Status => cmd_status(),
    }
}

fn collect_skill_paths(cfg: &Config, project_link: Option<&ProjectLink>) -> Vec<PathBuf> {
    let mut paths = cfg.skills.paths.clone();
    if let Some(pl) = project_link {
        paths.extend(pl.extra_skills_paths.iter().cloned());
    }
    paths
}

fn load_and_cache_skills(
    cfg: &Config,
    project_link: Option<&ProjectLink>,
    cache: &SchemaCache,
) -> anyhow::Result<Vec<SkillEntry>> {
    let skill_paths = collect_skill_paths(cfg, project_link);
    let skills = scan_skills(&skill_paths);
    cache.upsert_skills(&skills)?;
    Ok(skills)
}

async fn cmd_serve() -> anyhow::Result<()> {
    let cfg = Config::load()?;
    telemetry::init_logging(&cfg.general.log_file, &cfg.general.log_level)?;

    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    let cache = Arc::new(SchemaCache::open(&cfg.general.cache_db)?);
    let skills = load_and_cache_skills(&cfg, project_link.as_ref(), &cache)?;

    tracing::info!(
        skills = skills.len(),
        mcps = cfg.mcp_servers.len(),
        project = ?project_link.as_ref().and_then(|p| p.project.as_deref()),
        "starting conduit MCP router on stdio"
    );

    let pool = Arc::new(McpPool::new());
    let ctx = Arc::new(RouterContext::new(
        cfg,
        project_link,
        Some(cache),
        skills,
        pool,
    ));
    let server = RouterServer::new(ctx);
    server.serve_stdio().await
}

async fn cmd_index() -> anyhow::Result<()> {
    let cfg = Config::load()?;
    telemetry::init_logging(&cfg.general.log_file, &cfg.general.log_level)?;

    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    let cache = SchemaCache::open(&cfg.general.cache_db)?;
    let skills = load_and_cache_skills(&cfg, project_link.as_ref(), &cache)?;

    let mut server_names: Vec<String> = cfg.mcp_servers.keys().cloned().collect();
    server_names.sort();

    let mut indexed_servers = 0usize;
    let mut indexed_tools = 0usize;
    let mut failed_servers = 0usize;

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

        let child = match ChildProcess::spawn(&eff.command, &eff.args, &eff.env) {
            Ok(c) => c,
            Err(err) => {
                failed_servers += 1;
                eprintln!("[WARN] {name}: failed to spawn '{}': {err}", eff.command);
                continue;
            }
        };

        let result = async {
            child.initialize().await?;
            let tools = child.list_tools().await?;
            cache.upsert_mcp_tools(name, &tools)?;
            Ok::<usize, anyhow::Error>(tools.len())
        }
        .await;

        child.shutdown().await;

        match result {
            Ok(count) => {
                indexed_servers += 1;
                indexed_tools += count;
                println!("[OK] {name}: indexed {count} tool(s)");
            }
            Err(err) => {
                failed_servers += 1;
                eprintln!("[WARN] {name}: failed to index tools: {err}");
            }
        }
    }

    println!(
        "Index complete: {} server(s) indexed ({} tool(s)), {} skill(s) cached, {} server failure(s).",
        indexed_servers,
        indexed_tools,
        skills.len(),
        failed_servers
    );
    Ok(())
}

fn cmd_init(name: Option<String>, force: bool) -> anyhow::Result<()> {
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

    std::fs::write(&target, ProjectLink::template(&project_name))
        .with_context(|| format!("failed to write {}", target.display()))?;
    println!("Created {} for project '{project_name}'.", target.display());
    Ok(())
}

fn cmd_doctor() -> anyhow::Result<()> {
    let config_path = Config::default_path();
    let mut warnings = 0usize;
    let mut errors = 0usize;

    let cfg = if config_path.exists() {
        match Config::load_from_path(&config_path) {
            Ok(cfg) => {
                println!("[OK] Config loaded: {}", config_path.display());
                cfg
            }
            Err(err) => {
                println!(
                    "[FAIL] Config parse error ({}): {err}",
                    config_path.display()
                );
                return Err(err);
            }
        }
    } else {
        warnings += 1;
        println!(
            "[WARN] Global config not found at {} (using defaults)",
            config_path.display()
        );
        Config::default()
    };

    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    match &project_link {
        Some(pl) => println!(
            "[OK] Project link detected: {} (project: {})",
            pl.path.display(),
            pl.project.as_deref().unwrap_or("unnamed")
        ),
        None => println!(
            "[INFO] No conduit.md found in {} or ancestors",
            cwd.display()
        ),
    }

    match SchemaCache::open(&cfg.general.cache_db) {
        Ok(cache) => match cache.stats() {
            Ok(stats) => println!(
                "[OK] SchemaCache {}: {} tool(s), {} skill(s)",
                cfg.general.cache_db.display(),
                stats.mcp_tools_count,
                stats.skills_count
            ),
            Err(err) => {
                errors += 1;
                println!("[FAIL] SchemaCache stats error: {err}");
            }
        },
        Err(err) => {
            errors += 1;
            println!(
                "[FAIL] Cannot open SchemaCache {}: {err}",
                cfg.general.cache_db.display()
            );
        }
    }

    let mut server_names: Vec<String> = cfg.mcp_servers.keys().cloned().collect();
    server_names.sort();

    for name in &server_names {
        let server_cfg = &cfg.mcp_servers[name];
        if command_in_path(&server_cfg.command) {
            println!("[OK] MCP '{name}' command found: {}", server_cfg.command);
        } else {
            errors += 1;
            println!(
                "[FAIL] MCP '{name}' command not found in PATH: {}",
                server_cfg.command
            );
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
            println!(
                "[WARN] MCP '{name}' has unset env var(s): {}",
                list.join(", ")
            );
        }
    }

    if let Some(pl) = &project_link {
        for binding in &pl.mcps {
            if !cfg.mcp_servers.contains_key(&binding.name) {
                warnings += 1;
                println!(
                    "[WARN] Project link references unknown MCP server '{}'",
                    binding.name
                );
            }
        }
    }

    println!("Doctor summary: {errors} error(s), {warnings} warning(s).");
    if errors > 0 {
        anyhow::bail!("doctor found {errors} error(s)");
    }
    Ok(())
}

fn cmd_status() -> anyhow::Result<()> {
    let config_path = Config::default_path();
    let cfg = Config::load()?;
    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let project_link = ProjectLink::discover(&cwd);
    let skill_paths = collect_skill_paths(&cfg, project_link.as_ref());
    let skills = scan_skills(&skill_paths);

    println!(
        "Global config: {} ({})",
        config_path.display(),
        if config_path.exists() {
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

    let cache = SchemaCache::open(&cfg.general.cache_db)?;
    let stats = cache.stats()?;
    println!("Cache DB:      {}", cfg.general.cache_db.display());
    println!(
        "Cache stats:   {} mcp_tool(s) across {} server(s), {} skill(s), {} FTS row(s)",
        stats.mcp_tools_count, stats.mcp_servers_count, stats.skills_count, stats.fts_rows_count
    );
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
