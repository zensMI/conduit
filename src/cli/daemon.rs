use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use clap::Subcommand;
use serde_json::json;
use tokio::net::UnixStream;

use conduit::config::Config;
use conduit::daemon::{install_systemd_service, DaemonServer};

use super::{
    init_logging_from_config, prepare_runtime, spawn_skill_watcher, wait_for_shutdown_signal,
};

#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Start the background Unix socket daemon
    Start {
        /// Run in the foreground (used by systemd user units)
        #[arg(long)]
        foreground: bool,
        /// Enforce read-only tool execution across all MCP servers
        #[arg(long)]
        read_only: bool,
    },
    /// Stop a running daemon or clean up a stale socket file
    Stop,
    /// Check whether the Conduit daemon is currently running
    Status {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Install a systemd user unit (~/.config/systemd/user/conduit.service)
    InstallService {
        /// Explicit path to the conduit binary
        #[arg(long)]
        bin_path: Option<PathBuf>,
    },
}

pub async fn cmd_daemon(action: DaemonCommand) -> anyhow::Result<()> {
    match action {
        DaemonCommand::Start {
            foreground: _,
            read_only,
        } => cmd_daemon_start(read_only).await,
        DaemonCommand::Stop => cmd_daemon_stop().await,
        DaemonCommand::Status { json } => cmd_daemon_status(json).await,
        DaemonCommand::InstallService { bin_path } => cmd_daemon_install_service(bin_path),
    }
}

async fn cmd_daemon_start(read_only: bool) -> anyhow::Result<()> {
    let mut cfg = Config::load()?;
    if read_only {
        cfg.security.read_only_mode = true;
    }
    init_logging_from_config(&cfg)?;

    let socket_path = cfg.daemon.effective_socket_path();
    let runtime = prepare_runtime(cfg).await?;

    tracing::info!(
        socket = %socket_path.display(),
        read_only = runtime.ctx.config.security.read_only_mode,
        "starting conduit daemon"
    );

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let watcher_handle = spawn_skill_watcher(
        runtime.skill_paths,
        runtime.cache,
        runtime.ctx.clone(),
        shutdown_rx.clone(),
    );

    let signal_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = signal_tx.send(true);
    });

    let server = DaemonServer::new(socket_path, runtime.ctx);
    let serve_res = server.serve(shutdown_rx).await;

    let _ = shutdown_tx.send(true);
    watcher_handle.shutdown().await;

    serve_res
}

async fn cmd_daemon_status(json_output: bool) -> anyhow::Result<()> {
    let cfg = Config::load()?;
    let socket_path = cfg.daemon.effective_socket_path();
    let socket_exists = std::fs::symlink_metadata(&socket_path).is_ok();
    let running = is_socket_alive(&socket_path).await;

    if json_output {
        let payload = json!({
            "running": running,
            "socket_exists": socket_exists,
            "socket_path": socket_path,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else if running {
        println!("Conduit daemon: running ({})", socket_path.display());
    } else if socket_exists {
        println!(
            "Conduit daemon: stopped (stale socket present at {})",
            socket_path.display()
        );
    } else {
        println!("Conduit daemon: stopped ({})", socket_path.display());
    }

    Ok(())
}

async fn cmd_daemon_stop() -> anyhow::Result<()> {
    let cfg = Config::load()?;
    let socket_path = cfg.daemon.effective_socket_path();

    if std::fs::symlink_metadata(&socket_path).is_err() {
        println!(
            "Conduit daemon is not running (no socket at {}).",
            socket_path.display()
        );
        return Ok(());
    }

    if !is_socket_alive(&socket_path).await {
        std::fs::remove_file(&socket_path)
            .with_context(|| format!("failed to remove stale socket {}", socket_path.display()))?;
        println!(
            "Removed stale Conduit daemon socket at {}.",
            socket_path.display()
        );
        return Ok(());
    }

    if let Some(pid) = find_daemon_pid() {
        #[cfg(unix)]
        {
            use nix::sys::signal::{kill, Signal};
            use nix::unistd::Pid;

            kill(Pid::from_raw(pid), Signal::SIGTERM)
                .with_context(|| format!("failed to send SIGTERM to daemon pid {pid}"))?;
            for _ in 0..20 {
                if !is_socket_alive(&socket_path).await {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            println!(
                "Sent SIGTERM to Conduit daemon (pid {pid}, socket {}).",
                socket_path.display()
            );
            return Ok(());
        }
    }

    println!(
        "Conduit daemon is running at {} (stop it via SIGTERM or `systemctl --user stop conduit`).",
        socket_path.display()
    );
    Ok(())
}

fn cmd_daemon_install_service(bin_path: Option<PathBuf>) -> anyhow::Result<()> {
    let resolved_bin = match bin_path {
        Some(p) => p,
        None => std::env::current_exe().context("failed to determine conduit executable path")?,
    };
    let unit_path = install_systemd_service(&resolved_bin)?;
    println!(
        "[OK] Installed systemd user unit at {}",
        unit_path.display()
    );
    Ok(())
}

pub(crate) async fn is_socket_alive(socket_path: &Path) -> bool {
    if std::fs::symlink_metadata(socket_path).is_err() {
        return false;
    }
    matches!(
        tokio::time::timeout(Duration::from_millis(250), UnixStream::connect(socket_path)).await,
        Ok(Ok(_))
    )
}

fn find_daemon_pid() -> Option<i32> {
    #[cfg(target_os = "linux")]
    {
        let self_pid = std::process::id();
        let entries = std::fs::read_dir("/proc").ok()?;
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(pid_str) = file_name.to_str() else {
                continue;
            };
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };
            if pid == self_pid {
                continue;
            }
            let cmdline_path = entry.path().join("cmdline");
            let Ok(raw) = std::fs::read(cmdline_path) else {
                continue;
            };
            let args: Vec<String> = raw
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).to_string())
                .collect();
            if args.is_empty() {
                continue;
            }
            let exe_name = Path::new(&args[0])
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if exe_name == "conduit" && args.windows(2).any(|w| w[0] == "daemon" && w[1] == "start")
            {
                return i32::try_from(pid).ok();
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}
