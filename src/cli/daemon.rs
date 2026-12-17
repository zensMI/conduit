use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use clap::Subcommand;
use serde_json::json;
use tokio::net::UnixStream;

use conduit::config::Config;
use conduit::daemon::platform_services::{
    generate_launchd_plist, generate_windows_service_script, launchd_plist_path,
};
use conduit::daemon::service::install_systemd_service_to;
use conduit::daemon::{generate_systemd_unit, install_systemd_service, DaemonServer};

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
    /// Install a background daemon service (`systemd`, `launchd`, or `windows`)
    InstallService {
        /// Explicit path to the conduit binary
        #[arg(long)]
        bin_path: Option<PathBuf>,
        /// Target service platform (`auto`, `systemd`, `launchd`, or `windows`)
        #[arg(long, default_value = "auto")]
        platform: String,
        /// Optional output file path (use `-` to print to stdout)
        #[arg(short, long)]
        output: Option<PathBuf>,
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
        DaemonCommand::InstallService {
            bin_path,
            platform,
            output,
        } => cmd_daemon_install_service(bin_path, &platform, output),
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

const DEFAULT_LAUNCHD_LABEL: &str = "io.conduit.daemon";
const DEFAULT_WINDOWS_SERVICE_NAME: &str = "ConduitDaemon";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServicePlatform {
    Systemd,
    Launchd,
    Windows,
}

fn resolve_service_platform(platform: &str) -> anyhow::Result<ServicePlatform> {
    match platform.trim().to_ascii_lowercase().as_str() {
        "auto" => {
            if cfg!(target_os = "macos") {
                Ok(ServicePlatform::Launchd)
            } else if cfg!(target_os = "windows") {
                Ok(ServicePlatform::Windows)
            } else {
                Ok(ServicePlatform::Systemd)
            }
        }
        "systemd" => Ok(ServicePlatform::Systemd),
        "launchd" => Ok(ServicePlatform::Launchd),
        "windows" => Ok(ServicePlatform::Windows),
        other => anyhow::bail!(
            "unsupported service platform '{other}' (expected: auto, systemd, launchd, windows)"
        ),
    }
}

fn write_service_file(path: &Path, contents: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create service directory {}", parent.display()))?;
    }
    std::fs::write(path, contents)
        .with_context(|| format!("failed to write service file to {}", path.display()))
}

fn cmd_daemon_install_service(
    bin_path: Option<PathBuf>,
    platform: &str,
    output: Option<PathBuf>,
) -> anyhow::Result<()> {
    let target_platform = resolve_service_platform(platform)?;
    let resolved_bin = match bin_path {
        Some(p) => p,
        None => std::env::current_exe().context("failed to determine conduit executable path")?,
    };
    let to_stdout = output.as_deref() == Some(Path::new("-"));

    match target_platform {
        ServicePlatform::Systemd => {
            if to_stdout {
                print!("{}", generate_systemd_unit(&resolved_bin));
            } else if let Some(out_path) = output {
                let unit_path = install_systemd_service_to(&out_path, &resolved_bin)?;
                println!(
                    "[OK] Installed systemd user unit at {}",
                    unit_path.display()
                );
            } else {
                let unit_path = install_systemd_service(&resolved_bin)?;
                println!(
                    "[OK] Installed systemd user unit at {}",
                    unit_path.display()
                );
            }
        }
        ServicePlatform::Launchd => {
            let plist =
                generate_launchd_plist(&resolved_bin.to_string_lossy(), DEFAULT_LAUNCHD_LABEL);
            if to_stdout {
                print!("{plist}");
            } else if let Some(out_path) = output {
                write_service_file(&out_path, &plist)?;
                println!("[OK] Wrote launchd agent plist to {}", out_path.display());
            } else if cfg!(target_os = "macos") {
                let plist_path = launchd_plist_path(DEFAULT_LAUNCHD_LABEL)?;
                write_service_file(&plist_path, &plist)?;
                println!(
                    "[OK] Installed launchd agent plist at {}",
                    plist_path.display()
                );
            } else {
                print!("{plist}");
            }
        }
        ServicePlatform::Windows => {
            let script = generate_windows_service_script(
                &resolved_bin.to_string_lossy(),
                DEFAULT_WINDOWS_SERVICE_NAME,
            );
            if to_stdout || output.is_none() {
                print!("{script}");
            } else if let Some(out_path) = output {
                write_service_file(&out_path, &script)?;
                println!(
                    "[OK] Wrote Windows service script to {}",
                    out_path.display()
                );
            }
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct TestDaemonCli {
        #[command(subcommand)]
        action: DaemonCommand,
    }

    #[test]
    fn parse_install_service_defaults_and_platform_flags() {
        let default_cli = TestDaemonCli::try_parse_from(["daemon", "install-service"])
            .expect("default install-service parses");
        match default_cli.action {
            DaemonCommand::InstallService {
                bin_path,
                platform,
                output,
            } => {
                assert!(bin_path.is_none());
                assert_eq!(platform, "auto");
                assert!(output.is_none());
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let launchd_cli = TestDaemonCli::try_parse_from([
            "daemon",
            "install-service",
            "--platform",
            "launchd",
            "--bin-path",
            "/usr/local/bin/conduit",
            "--output",
            "/tmp/io.conduit.daemon.plist",
        ])
        .expect("launchd install-service parses");
        match launchd_cli.action {
            DaemonCommand::InstallService {
                bin_path,
                platform,
                output,
            } => {
                assert_eq!(bin_path, Some(PathBuf::from("/usr/local/bin/conduit")));
                assert_eq!(platform, "launchd");
                assert_eq!(output, Some(PathBuf::from("/tmp/io.conduit.daemon.plist")));
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn resolve_service_platform_handles_auto_explicit_and_invalid() {
        let expected_auto = if cfg!(target_os = "macos") {
            ServicePlatform::Launchd
        } else if cfg!(target_os = "windows") {
            ServicePlatform::Windows
        } else {
            ServicePlatform::Systemd
        };
        assert_eq!(resolve_service_platform("auto").unwrap(), expected_auto);
        assert_eq!(
            resolve_service_platform("SYSTEMD").unwrap(),
            ServicePlatform::Systemd
        );
        assert_eq!(
            resolve_service_platform("launchd").unwrap(),
            ServicePlatform::Launchd
        );
        assert_eq!(
            resolve_service_platform("Windows").unwrap(),
            ServicePlatform::Windows
        );
        assert!(resolve_service_platform("upstart").is_err());
    }

    #[test]
    fn cmd_daemon_install_service_writes_systemd_launchd_and_windows_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let bin = PathBuf::from("/usr/local/bin/conduit");

        let systemd_out = dir.path().join("systemd/conduit.service");
        cmd_daemon_install_service(Some(bin.clone()), "systemd", Some(systemd_out.clone()))
            .unwrap();
        let systemd_content = std::fs::read_to_string(&systemd_out).unwrap();
        assert!(
            systemd_content.contains("ExecStart=/usr/local/bin/conduit daemon start --foreground")
        );

        let launchd_out = dir.path().join("launchd/io.conduit.daemon.plist");
        cmd_daemon_install_service(Some(bin.clone()), "launchd", Some(launchd_out.clone()))
            .unwrap();
        let launchd_content = std::fs::read_to_string(&launchd_out).unwrap();
        assert!(launchd_content.contains("<string>io.conduit.daemon</string>"));
        assert!(launchd_content.contains("<string>/usr/local/bin/conduit</string>"));

        let windows_out = dir.path().join("windows/install-conduit.ps1");
        cmd_daemon_install_service(Some(bin), "windows", Some(windows_out.clone())).unwrap();
        let windows_content = std::fs::read_to_string(&windows_out).unwrap();
        assert!(windows_content.contains("$ServiceName = 'ConduitDaemon'"));
        assert!(windows_content.contains("sc.exe create $ServiceName"));
    }
}
