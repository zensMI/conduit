//! Cross-platform service definitions (macOS launchd plist, Windows service
//! installer script) and idle-client hibernation tracking.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Context;

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_powershell_single_quoted(input: &str) -> String {
    input.replace('\'', "''")
}

/// Returns the default macOS LaunchAgent plist path (`~/Library/LaunchAgents/<label>.plist`).
pub fn launchd_plist_path(label: &str) -> anyhow::Result<PathBuf> {
    let home = dirs::home_dir().context("could not resolve home directory for LaunchAgents")?;
    let safe_label = label.replace(['/', '\\'], "_");
    Ok(home
        .join("Library/LaunchAgents")
        .join(format!("{safe_label}.plist")))
}

/// Generates a macOS `launchd` user agent plist (`~/Library/LaunchAgents/<label>.plist`).
pub fn generate_launchd_plist(binary_path: &str, label: &str) -> String {
    let safe_binary = escape_xml(binary_path);
    let safe_label = escape_xml(label);
    let log_slug: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe_log_slug = escape_xml(&log_slug);

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{safe_label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{safe_binary}</string>
    <string>daemon</string>
    <string>start</string>
    <string>--foreground</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>StandardOutPath</key>
  <string>/tmp/{safe_log_slug}.out.log</string>
  <key>StandardErrorPath</key>
  <string>/tmp/{safe_log_slug}.err.log</string>
</dict>
</plist>
"#
    )
}

/// Generates a PowerShell script using `sc.exe` to register, configure recovery on,
/// and start a Windows service for the Conduit daemon.
pub fn generate_windows_service_script(binary_path: &str, service_name: &str) -> String {
    let ps_bin = escape_powershell_single_quoted(binary_path);
    let ps_svc = escape_powershell_single_quoted(service_name);

    format!(
        r#"#Requires -RunAsAdministrator
$ErrorActionPreference = 'Stop'

$ServiceName = '{ps_svc}'
$BinaryPath = '{ps_bin}'
$BinArgs = "`"$BinaryPath`" daemon start --foreground"

$existing = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if ($null -ne $existing) {{
    if ($existing.Status -ne 'Stopped') {{
        & sc.exe stop $ServiceName | Out-Null
        $existing.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(15))
    }}
    & sc.exe delete $ServiceName | Out-Null
    Start-Sleep -Seconds 1
}}

& sc.exe create $ServiceName binPath= $BinArgs start= auto DisplayName= "Conduit Meta-MCP Daemon"
if ($LASTEXITCODE -ne 0) {{
    throw "sc.exe create failed with exit code $LASTEXITCODE"
}}

& sc.exe description $ServiceName "Global Meta-MCP Router background daemon for Conduit" | Out-Null
& sc.exe failure $ServiceName reset= 86400 actions= restart/5000/restart/10000/restart/30000 | Out-Null
& sc.exe start $ServiceName
if ($LASTEXITCODE -ne 0) {{
    throw "sc.exe start failed with exit code $LASTEXITCODE"
}}
"#
    )
}

#[derive(Debug, Default)]
struct TrackerState {
    active_clients: usize,
    last_disconnect: Option<Instant>,
}

/// Tracks active connected daemon clients and the timestamp of the last disconnect
/// to decide when the daemon may safely hibernate after an idle timeout.
#[derive(Debug, Default)]
pub struct HibernationTracker {
    state: Mutex<TrackerState>,
}

impl HibernationTracker {
    /// Creates a new [`HibernationTracker`] with zero active clients.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a newly connected client, cancelling any pending idle-hibernation window.
    pub fn client_connected(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.active_clients = guard.active_clients.saturating_add(1);
        guard.last_disconnect = None;
    }

    /// Records a disconnected client and starts the idle countdown when count reaches zero.
    pub fn client_disconnected(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.active_clients = guard.active_clients.saturating_sub(1);
        if guard.active_clients == 0 {
            guard.last_disconnect = Some(Instant::now());
        }
    }

    /// Returns the number of currently connected clients.
    pub fn active_clients(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active_clients
    }

    /// Returns the instant when the last client disconnected (if currently at zero clients).
    pub fn last_disconnect(&self) -> Option<Instant> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last_disconnect
    }

    /// Returns `true` when zero clients are active and at least `idle_timeout` has elapsed
    /// since the last client disconnected.
    pub fn should_hibernate(&self, idle_timeout: Duration) -> bool {
        self.should_hibernate_at(Instant::now(), idle_timeout)
    }

    /// Deterministic variant of [`Self::should_hibernate`] evaluated at `now`.
    pub fn should_hibernate_at(&self, now: Instant, idle_timeout: Duration) -> bool {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.active_clients > 0 {
            return false;
        }
        guard
            .last_disconnect
            .is_some_and(|ts| now.saturating_duration_since(ts) >= idle_timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchd_plist_contains_required_keys_and_escapes_xml() {
        let plist = generate_launchd_plist("/usr/local/bin/conduit & tools", "io.conduit.daemon");

        assert!(plist.contains("<!DOCTYPE plist"));
        assert!(plist.contains("<key>Label</key>"));
        assert!(plist.contains("<string>io.conduit.daemon</string>"));
        assert!(plist.contains("<key>ProgramArguments</key>"));
        assert!(plist.contains("<string>/usr/local/bin/conduit &amp; tools</string>"));
        assert!(plist.contains("<string>daemon</string>"));
        assert!(plist.contains("<string>start</string>"));
        assert!(plist.contains("<string>--foreground</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(plist.contains("<key>KeepAlive</key>"));
    }

    #[test]
    fn windows_service_script_generates_sc_commands_and_escapes_quotes() {
        let script = generate_windows_service_script(
            r"C:\Program Files\Conduit's Bin\conduit.exe",
            "ConduitDaemon",
        );

        assert!(script.contains("#Requires -RunAsAdministrator"));
        assert!(script.contains("$ServiceName = 'ConduitDaemon'"));
        assert!(script.contains(r"$BinaryPath = 'C:\Program Files\Conduit''s Bin\conduit.exe'"));
        assert!(script.contains("sc.exe create $ServiceName"));
        assert!(script.contains("daemon start --foreground"));
        assert!(script.contains("sc.exe failure $ServiceName"));
        assert!(script.contains("sc.exe start $ServiceName"));
    }

    #[test]
    fn hibernation_tracker_tracks_clients_and_idle_timeout() {
        let tracker = HibernationTracker::new();
        assert_eq!(tracker.active_clients(), 0);
        assert!(tracker.last_disconnect().is_none());
        assert!(!tracker.should_hibernate(Duration::ZERO));

        tracker.client_connected();
        tracker.client_connected();
        assert_eq!(tracker.active_clients(), 2);
        assert!(!tracker.should_hibernate(Duration::ZERO));

        tracker.client_disconnected();
        assert_eq!(tracker.active_clients(), 1);
        assert!(tracker.last_disconnect().is_none());
        assert!(!tracker.should_hibernate(Duration::ZERO));

        tracker.client_disconnected();
        assert_eq!(tracker.active_clients(), 0);
        let disconnected_at = tracker.last_disconnect().expect("disconnect recorded");

        assert!(!tracker.should_hibernate_at(
            disconnected_at + Duration::from_secs(29),
            Duration::from_secs(30)
        ));
        assert!(tracker.should_hibernate_at(
            disconnected_at + Duration::from_secs(30),
            Duration::from_secs(30)
        ));

        // Reconnecting clears the idle window.
        tracker.client_connected();
        assert_eq!(tracker.active_clients(), 1);
        assert!(tracker.last_disconnect().is_none());
        assert!(!tracker.should_hibernate(Duration::ZERO));
    }
}
