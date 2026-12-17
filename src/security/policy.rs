use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use dashmap::DashMap;

use crate::config::SecurityConfig;

const RATE_WINDOW: Duration = Duration::from_secs(60);

/// Enforces security guardrails: read-only mode and per-server/global RPM rate limits.
pub struct PolicyEngine {
    read_only_mode: bool,
    default_global_rpm: Option<u32>,
    global_window: Mutex<VecDeque<Instant>>,
    server_windows: DashMap<String, Mutex<VecDeque<Instant>>>,
}

impl PolicyEngine {
    /// Creates a [`PolicyEngine`] with explicit `read_only_mode` and no default global RPM cap.
    pub fn new(read_only_mode: bool) -> Self {
        Self {
            read_only_mode,
            default_global_rpm: None,
            global_window: Mutex::new(VecDeque::new()),
            server_windows: DashMap::new(),
        }
    }

    /// Creates a [`PolicyEngine`] from [`SecurityConfig`].
    pub fn from_config(cfg: &SecurityConfig) -> Self {
        Self {
            read_only_mode: cfg.read_only_mode,
            default_global_rpm: cfg.max_calls_per_minute,
            global_window: Mutex::new(VecDeque::new()),
            server_windows: DashMap::new(),
        }
    }

    /// Returns whether `read_only_mode` is enabled.
    pub fn is_read_only_mode(&self) -> bool {
        self.read_only_mode
    }

    /// Denies calls when `read_only_mode == true` and `is_read_only != Some(true)`.
    pub fn check_read_only(
        &self,
        server: &str,
        tool: &str,
        is_read_only: Option<bool>,
    ) -> Result<(), String> {
        if self.read_only_mode && is_read_only != Some(true) {
            return Err(format!(
                "blocked '{server}:{tool}': read_only_mode is enabled and tool is not annotated readOnlyHint=true"
            ));
        }
        Ok(())
    }

    /// Enforces per-server and global sliding-window RPM rate limits at the current instant.
    pub fn check_rate_limit(
        &self,
        server: &str,
        server_rpm: Option<u32>,
        global_rpm: Option<u32>,
    ) -> Result<(), String> {
        self.check_rate_limit_at(
            server,
            server_rpm,
            global_rpm.or(self.default_global_rpm),
            Instant::now(),
        )
    }

    /// Enforces both `check_read_only` and `check_rate_limit` for a downstream tool call.
    pub fn check_call(
        &self,
        server: &str,
        tool: &str,
        is_read_only: Option<bool>,
        server_rpm: Option<u32>,
        global_rpm: Option<u32>,
    ) -> Result<(), String> {
        self.check_read_only(server, tool, is_read_only)?;
        self.check_rate_limit(server, server_rpm, global_rpm)
    }

    /// Sliding-window rate-limit check at a caller-supplied [`Instant`].
    pub fn check_rate_limit_at(
        &self,
        server: &str,
        server_rpm: Option<u32>,
        global_rpm: Option<u32>,
        now: Instant,
    ) -> Result<(), String> {
        let mut global_guard = if global_rpm.is_some() {
            let mut guard = self
                .global_window
                .lock()
                .map_err(|_| "global rate-limit mutex poisoned".to_string())?;
            prune_window(&mut guard, now);
            if let Some(limit) = global_rpm {
                if guard.len() >= limit as usize {
                    return Err(format!("global rate limit exceeded ({limit} rpm)"));
                }
            }
            Some(guard)
        } else {
            None
        };

        if let Some(limit) = server_rpm {
            let server_entry = self
                .server_windows
                .entry(server.to_string())
                .or_insert_with(|| Mutex::new(VecDeque::new()));
            let mut server_guard = server_entry
                .lock()
                .map_err(|_| format!("rate-limit mutex poisoned for server '{server}'"))?;
            prune_window(&mut server_guard, now);
            if server_guard.len() >= limit as usize {
                return Err(format!(
                    "rate limit exceeded for server '{server}' ({limit} rpm)"
                ));
            }
            server_guard.push_back(now);
        }

        if let Some(ref mut global) = global_guard {
            global.push_back(now);
        }

        Ok(())
    }
}

fn prune_window(window: &mut VecDeque<Instant>, now: Instant) {
    while window
        .front()
        .is_some_and(|&ts| now.saturating_duration_since(ts) >= RATE_WINDOW)
    {
        window.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_mode_allows_only_explicit_read_only_tools() {
        let ro_policy = PolicyEngine::new(true);
        assert!(ro_policy
            .check_read_only("pg", "select", Some(true))
            .is_ok());
        assert!(ro_policy
            .check_read_only("pg", "mutate", Some(false))
            .is_err());
        assert!(ro_policy.check_read_only("pg", "unknown", None).is_err());

        let rw_policy = PolicyEngine::new(false);
        assert!(rw_policy
            .check_read_only("pg", "mutate", Some(false))
            .is_ok());
        assert!(rw_policy.check_read_only("pg", "unknown", None).is_ok());
    }

    #[test]
    fn sliding_window_enforces_per_server_and_global_rpm_and_recovers() {
        let policy = PolicyEngine::new(false);
        let t0 = Instant::now();

        // Server limit 2 rpm, global limit 3 rpm.
        assert!(policy
            .check_rate_limit_at("github", Some(2), Some(3), t0)
            .is_ok());
        assert!(policy
            .check_rate_limit_at("github", Some(2), Some(3), t0 + Duration::from_secs(10))
            .is_ok());

        // 3rd call to github within 60s hits server limit (and must NOT consume global slot).
        let err_server = policy
            .check_rate_limit_at("github", Some(2), Some(3), t0 + Duration::from_secs(20))
            .unwrap_err();
        assert!(err_server.contains("github"));

        // Different server "postgres" can still use the remaining 3rd global slot.
        assert!(policy
            .check_rate_limit_at("postgres", Some(5), Some(3), t0 + Duration::from_secs(25))
            .is_ok());

        // Next call on postgres hits global limit 3 rpm.
        let err_global = policy
            .check_rate_limit_at("postgres", Some(5), Some(3), t0 + Duration::from_secs(30))
            .unwrap_err();
        assert!(err_global.contains("global"));

        // After 60 seconds from t0, t0 expires so one slot frees up.
        assert!(policy
            .check_rate_limit_at("github", Some(2), Some(3), t0 + Duration::from_secs(60))
            .is_ok());
    }

    #[test]
    fn from_config_applies_default_global_rpm_and_read_only_mode() {
        let cfg = SecurityConfig {
            read_only_mode: true,
            redact_secrets: true,
            audit_log_path: None,
            max_calls_per_minute: Some(1),
            ..Default::default()
        };
        let policy = PolicyEngine::from_config(&cfg);

        // Non-read-only call is denied before consuming the 1-rpm budget.
        assert!(policy
            .check_call("github", "create_issue", Some(false), None, None)
            .is_err());

        // Read-only call succeeds once, then 2nd hits config's 1-rpm global cap.
        assert!(policy
            .check_call("github", "list_issues", Some(true), None, None)
            .is_ok());
        assert!(policy
            .check_call("github", "list_issues", Some(true), None, None)
            .is_err());
    }
}
