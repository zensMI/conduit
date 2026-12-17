use std::collections::{BTreeMap, HashMap};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

const DEFAULT_CONFIG_PATH: &str = "~/.config/conduit/config.toml";
const DEFAULT_CACHE_DB: &str = "~/.local/share/conduit/catalog.db";
const DEFAULT_LOG_FILE: &str = "~/.local/state/conduit/conduit.log";
const DEFAULT_SOCKET_PATH: &str = "~/.local/state/conduit/conduit.sock";
const DEFAULT_SKILLS_PATH: &str = "~/.config/conduit/skills";
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;
const DEFAULT_LOG_LEVEL: &str = "info";
const DEFAULT_MAX_OUTPUT_BYTES: usize = 65_536;
const DEFAULT_METRICS_RETENTION_DAYS: u32 = 30;
const DEFAULT_LOG_FORMAT: &str = "text";

/// Top-level Conduit configuration loaded from `~/.config/conduit/config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub skills: SkillsConfig,
    #[serde(default)]
    pub daemon: DaemonConfig,
    #[serde(default)]
    pub security: SecurityConfig,
    #[serde(default)]
    pub observability: ObservabilityConfig,
    #[serde(alias = "servers", alias = "mcp")]
    pub mcp_servers: HashMap<String, McpServerConfig>,
}

/// Background daemon IPC, HTTP server, and hibernation settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    pub socket_path: Option<String>,
    pub idle_hibernate_secs: Option<u64>,
    pub http_bind: Option<String>,
    pub http_token: Option<String>,
}

impl DaemonConfig {
    /// Returns the effective Unix domain socket path, defaulting to `~/.local/state/conduit/conduit.sock`.
    pub fn effective_socket_path(&self) -> PathBuf {
        match &self.socket_path {
            Some(path) => expand_tilde(path),
            None => expand_tilde(DEFAULT_SOCKET_PATH),
        }
    }

    /// Returns `http_token` with `${VAR}` placeholders expanded from the current process environment.
    pub fn effective_http_token(&self) -> Option<String> {
        self.http_token.as_deref().map(expand_env_vars)
    }
}

/// Observability, FinOps retention, structured logging, and session recording settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ObservabilityConfig {
    #[serde(default = "default_true")]
    pub metrics_enabled: bool,
    pub metrics_retention_days: Option<u32>,
    pub log_format: Option<String>,
    pub record_session_path: Option<String>,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            metrics_enabled: true,
            metrics_retention_days: None,
            log_format: None,
            record_session_path: None,
        }
    }
}

impl ObservabilityConfig {
    /// Returns the effective metrics retention window in days (defaults to 30).
    pub fn effective_retention_days(&self) -> u32 {
        self.metrics_retention_days
            .unwrap_or(DEFAULT_METRICS_RETENTION_DAYS)
    }

    /// Returns the effective log format (`"text"` or `"json"`), defaulting to `"text"`.
    pub fn effective_log_format(&self) -> &str {
        self.log_format.as_deref().unwrap_or(DEFAULT_LOG_FORMAT)
    }

    /// Returns the expanded session recording path, if configured.
    pub fn effective_record_path(&self) -> Option<PathBuf> {
        self.record_session_path.as_deref().map(expand_tilde)
    }
}

fn default_true() -> bool {
    true
}

/// Security policy, secret redaction, audit logging, and global rate-limit settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    pub read_only_mode: bool,
    #[serde(default = "default_true")]
    pub redact_secrets: bool,
    #[serde(default = "default_true")]
    pub detect_tool_poisoning: bool,
    pub audit_log_path: Option<String>,
    pub max_calls_per_minute: Option<u32>,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            read_only_mode: false,
            redact_secrets: true,
            detect_tool_poisoning: true,
            audit_log_path: None,
            max_calls_per_minute: None,
        }
    }
}

impl SecurityConfig {
    /// Returns the expanded audit log path, if configured.
    pub fn effective_audit_log_path(&self) -> Option<PathBuf> {
        self.audit_log_path.as_deref().map(expand_tilde)
    }
}

/// General daemon and storage settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub default_idle_timeout_secs: u64,
    pub log_level: String,
    pub cache_db: PathBuf,
    pub log_file: PathBuf,
    pub max_output_bytes: Option<usize>,
    pub default_cache_ttl_secs: Option<u64>,
}

impl GeneralConfig {
    /// Returns the effective maximum tool output size in bytes (defaults to 65536).
    pub fn effective_max_output_bytes(&self) -> usize {
        self.max_output_bytes.unwrap_or(DEFAULT_MAX_OUTPUT_BYTES)
    }
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            default_idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
            log_level: DEFAULT_LOG_LEVEL.to_string(),
            cache_db: expand_tilde(DEFAULT_CACHE_DB),
            log_file: expand_tilde(DEFAULT_LOG_FILE),
            max_output_bytes: None,
            default_cache_ttl_secs: None,
        }
    }
}

/// Skill discovery paths configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillsConfig {
    pub paths: Vec<PathBuf>,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            paths: vec![expand_tilde(DEFAULT_SKILLS_PATH)],
        }
    }
}

/// Configuration for a managed downstream MCP server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub idle_timeout_secs: Option<u64>,
    pub description: String,
    pub tags: Vec<String>,
    pub transport: Option<String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub init_timeout_secs: Option<u64>,
    pub call_timeout_secs: Option<u64>,
    pub max_restarts: Option<u32>,
    pub circuit_breaker_threshold: Option<u32>,
    pub circuit_breaker_cooldown_secs: Option<u64>,
    pub healthcheck_interval_secs: Option<u64>,
    pub allow_tools: Vec<String>,
    pub deny_tools: Vec<String>,
    pub cache_ttl_secs: Option<u64>,
    pub rate_limit_rpm: Option<u32>,
    pub fallback_server: Option<String>,
    pub locked_args: BTreeMap<String, serde_json::Value>,
    pub default_args: BTreeMap<String, serde_json::Value>,
    pub max_inflight: Option<usize>,
    pub eager: bool,
    pub cwd: Option<String>,
    pub env_clear: bool,
    #[serde(default)]
    pub sandbox: Option<crate::security::sandbox::SandboxConfig>,
    #[serde(default)]
    pub runner: Option<crate::supervisor::runners::RunnerConfig>,
}

impl McpServerConfig {
    /// Returns the effective transport type (`"stdio"`, `"http"`, or `"sse"`), defaulting to `"stdio"`.
    pub fn effective_transport(&self) -> &str {
        self.transport.as_deref().unwrap_or("stdio")
    }

    /// Returns `url` with `${VAR}` placeholders expanded from the current process environment.
    pub fn resolved_url(&self) -> Option<String> {
        self.url.as_deref().map(expand_env_vars)
    }

    /// Returns `headers` with `${VAR}` placeholders expanded from the current process environment.
    pub fn resolved_headers(&self) -> BTreeMap<String, String> {
        self.headers
            .iter()
            .map(|(k, v)| (k.clone(), expand_env_vars(v)))
            .collect()
    }

    /// Returns `env` with `${VAR}` placeholders expanded from the current process environment.
    pub fn resolved_env(&self) -> HashMap<String, String> {
        self.env
            .iter()
            .map(|(k, v)| (k.clone(), expand_env_vars(v)))
            .collect()
    }
}

impl Config {
    /// Returns the default global configuration path (`~/.config/conduit/config.toml`).
    pub fn default_path() -> PathBuf {
        expand_tilde(DEFAULT_CONFIG_PATH)
    }

    /// Loads configuration from `~/.config/conduit/config.toml`, falling back to `Default`
    /// if the file does not exist.
    pub fn load() -> anyhow::Result<Self> {
        Self::load_from_path(&Self::default_path())
    }

    /// Loads configuration from `path`, falling back to `Default` if the file does not exist.
    pub fn load_from_path(path: &Path) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(contents) => {
                let mut cfg: Self = toml::from_str(&contents)
                    .with_context(|| format!("failed to parse config file {}", path.display()))?;
                cfg.expand_paths();
                Ok(cfg)
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => {
                Err(err).with_context(|| format!("failed to read config file {}", path.display()))
            }
        }
    }

    fn expand_paths(&mut self) {
        if let Some(s) = self.general.cache_db.to_str() {
            self.general.cache_db = expand_tilde(s);
        }
        if let Some(s) = self.general.log_file.to_str() {
            self.general.log_file = expand_tilde(s);
        }
        for path in &mut self.skills.paths {
            if let Some(s) = path.to_str() {
                *path = expand_tilde(s);
            }
        }
    }
}

/// Expands a leading `~` or `~/` in `path` to the current user's home directory.
pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(path));
    }
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

/// Replaces `${VAR}` references in `input` using `std::env::var`, and resolves
/// secret-manager URIs (`op://`, `bw://`, `vault://`, `keyring://`) when present.
/// Unset variables, unclosed `${` sequences, or failing secret lookups are left unchanged.
pub fn expand_env_vars(input: &str) -> String {
    let expanded = expand_env_placeholders(input);
    maybe_resolve_secret_uri(&expanded)
}

fn expand_env_placeholders(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after_prefix = &rest[start + 2..];
        if let Some(end) = after_prefix.find('}') {
            let var_name = &after_prefix[..end];
            if !var_name.is_empty() {
                if let Ok(val) = std::env::var(var_name) {
                    out.push_str(&val);
                } else {
                    out.push_str(&rest[start..start + 2 + end + 1]);
                }
            } else {
                out.push_str("${}");
            }
            rest = &after_prefix[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }

    out.push_str(rest);
    out
}

/// Resolves `value` via `crate::security::secrets::resolve_secret_uri` if it starts with a
/// supported secret URI scheme (`op://`, `bw://`, `vault://`, `keyring://`).
/// On lookup failure, logs a warning and returns `value` unchanged.
pub fn maybe_resolve_secret_uri(value: &str) -> String {
    if value.starts_with("op://")
        || value.starts_with("bw://")
        || value.starts_with("vault://")
        || value.starts_with("keyring://")
    {
        match crate::security::secrets::resolve_secret_uri(value) {
            Ok(secret) => secret,
            Err(err) => {
                tracing::warn!(error = %err, "failed to resolve secret URI; keeping original value");
                value.to_string()
            }
        }
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn default_values_match_spec() {
        let cfg = Config::default();
        assert_eq!(cfg.general.default_idle_timeout_secs, 300);
        assert_eq!(cfg.general.log_level, "info");
        assert_eq!(
            cfg.general.cache_db,
            expand_tilde("~/.local/share/conduit/catalog.db")
        );
        assert_eq!(
            cfg.general.log_file,
            expand_tilde("~/.local/state/conduit/conduit.log")
        );
        assert_eq!(
            cfg.skills.paths,
            vec![expand_tilde("~/.config/conduit/skills")]
        );
        assert!(cfg.mcp_servers.is_empty());
        assert_eq!(cfg.general.max_output_bytes, None);
        assert_eq!(cfg.general.effective_max_output_bytes(), 65_536);
        assert_eq!(cfg.general.default_cache_ttl_secs, None);
        assert_eq!(
            cfg.daemon.effective_socket_path(),
            expand_tilde("~/.local/state/conduit/conduit.sock")
        );
        assert_eq!(cfg.daemon.idle_hibernate_secs, None);
        assert_eq!(cfg.daemon.http_bind, None);
        assert_eq!(cfg.daemon.http_token, None);
        assert_eq!(cfg.daemon.effective_http_token(), None);
        assert!(!cfg.security.read_only_mode);
        assert!(cfg.security.redact_secrets);
        assert!(cfg.security.detect_tool_poisoning);
        assert_eq!(cfg.security.audit_log_path, None);
        assert_eq!(cfg.security.max_calls_per_minute, None);
        assert!(cfg.observability.metrics_enabled);
        assert_eq!(cfg.observability.metrics_retention_days, None);
        assert_eq!(cfg.observability.effective_retention_days(), 30);
        assert_eq!(cfg.observability.log_format, None);
        assert_eq!(cfg.observability.effective_log_format(), "text");
        assert_eq!(cfg.observability.record_session_path, None);
        assert_eq!(cfg.observability.effective_record_path(), None);
        assert_eq!(McpServerConfig::default().effective_transport(), "stdio");
    }

    #[test]
    fn v0_4_0_fields_parse_and_preserve_defaults() {
        std::env::set_var("CONDUIT_V4_HTTP_TOKEN", "bearer-v4-secret");

        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"
[daemon]
http_bind = "127.0.0.1:8787"
http_token = "${{CONDUIT_V4_HTTP_TOKEN}}"

[observability]
metrics_retention_days = 90
log_format = "json"
record_session_path = "~/logs/session.jsonl"
"#
        )
        .unwrap();

        let cfg = Config::load_from_path(file.path()).unwrap();
        assert_eq!(cfg.daemon.http_bind.as_deref(), Some("127.0.0.1:8787"));
        assert_eq!(
            cfg.daemon.effective_http_token().as_deref(),
            Some("bearer-v4-secret")
        );

        assert!(cfg.observability.metrics_enabled);
        assert_eq!(cfg.observability.metrics_retention_days, Some(90));
        assert_eq!(cfg.observability.effective_retention_days(), 90);
        assert_eq!(cfg.observability.effective_log_format(), "json");
        assert_eq!(
            cfg.observability.effective_record_path(),
            Some(expand_tilde("~/logs/session.jsonl"))
        );

        // Explicit metrics_enabled = false overrides default true
        let mut file_off = NamedTempFile::new().unwrap();
        writeln!(
            file_off,
            r#"
[observability]
metrics_enabled = false
"#
        )
        .unwrap();
        let cfg_off = Config::load_from_path(file_off.path()).unwrap();
        assert!(!cfg_off.observability.metrics_enabled);
        assert_eq!(cfg_off.observability.effective_retention_days(), 30);
        assert_eq!(cfg_off.observability.effective_log_format(), "text");
        assert_eq!(cfg_off.observability.effective_record_path(), None);

        std::env::remove_var("CONDUIT_V4_HTTP_TOKEN");
    }

    #[test]
    fn v0_5_0_detect_tool_poisoning_defaults_true_and_overrides() {
        let mut file_default = NamedTempFile::new().unwrap();
        writeln!(
            file_default,
            r#"
[security]
read_only_mode = true
"#
        )
        .unwrap();
        let cfg_default = Config::load_from_path(file_default.path()).unwrap();
        assert!(cfg_default.security.read_only_mode);
        assert!(cfg_default.security.detect_tool_poisoning);

        let mut file_off = NamedTempFile::new().unwrap();
        writeln!(
            file_off,
            r#"
[security]
detect_tool_poisoning = false
"#
        )
        .unwrap();
        let cfg_off = Config::load_from_path(file_off.path()).unwrap();
        assert!(!cfg_off.security.detect_tool_poisoning);
    }

    #[test]
    fn v0_3_0_fields_parse_and_preserve_defaults() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"
[daemon]
socket_path = "~/run/conduit-custom.sock"
idle_hibernate_secs = 900

[security]
read_only_mode = true
audit_log_path = "~/logs/audit.jsonl"
max_calls_per_minute = 120

[mcp_servers.postgres]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-postgres"]
rate_limit_rpm = 30
fallback_server = "postgres_ro"
max_inflight = 4
eager = true
cwd = "/srv/db"
env_clear = true

[mcp_servers.postgres.locked_args]
schema = "public"
read_only = true

[mcp_servers.postgres.default_args]
limit = 50
"#
        )
        .unwrap();

        let cfg = Config::load_from_path(file.path()).unwrap();
        assert_eq!(
            cfg.daemon.socket_path.as_deref(),
            Some("~/run/conduit-custom.sock")
        );
        assert_eq!(
            cfg.daemon.effective_socket_path(),
            expand_tilde("~/run/conduit-custom.sock")
        );
        assert_eq!(cfg.daemon.idle_hibernate_secs, Some(900));

        assert!(cfg.security.read_only_mode);
        assert!(cfg.security.redact_secrets);
        assert_eq!(
            cfg.security.effective_audit_log_path(),
            Some(expand_tilde("~/logs/audit.jsonl"))
        );
        assert_eq!(cfg.security.max_calls_per_minute, Some(120));

        let pg = cfg.mcp_servers.get("postgres").unwrap();
        assert_eq!(pg.rate_limit_rpm, Some(30));
        assert_eq!(pg.fallback_server.as_deref(), Some("postgres_ro"));
        assert_eq!(
            pg.locked_args.get("schema"),
            Some(&serde_json::json!("public"))
        );
        assert_eq!(
            pg.locked_args.get("read_only"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(pg.default_args.get("limit"), Some(&serde_json::json!(50)));
        assert_eq!(pg.max_inflight, Some(4));
        assert!(pg.eager);
        assert_eq!(pg.cwd.as_deref(), Some("/srv/db"));
        assert!(pg.env_clear);

        // Explicit redact_secrets = false overrides default true
        let mut file_off = NamedTempFile::new().unwrap();
        writeln!(
            file_off,
            r#"
[security]
redact_secrets = false
"#
        )
        .unwrap();
        let cfg_off = Config::load_from_path(file_off.path()).unwrap();
        assert!(!cfg_off.security.redact_secrets);
        assert!(!cfg_off.security.read_only_mode);
    }

    #[test]
    fn v0_1_0_toml_backwards_compatibility() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"
[general]
default_idle_timeout_secs = 180
log_level = "warn"
cache_db = "/tmp/old-catalog.db"
log_file = "/tmp/old-conduit.log"

[skills]
paths = ["/tmp/skills"]

[mcp_servers.legacy]
command = "node"
args = ["server.js"]
idle_timeout_secs = 90
description = "Legacy v0.1.0 stdio server"
tags = ["legacy"]

[mcp_servers.legacy.env]
API_KEY = "plain"
"#
        )
        .unwrap();

        let cfg = Config::load_from_path(file.path()).unwrap();
        assert_eq!(cfg.general.default_idle_timeout_secs, 180);
        assert_eq!(cfg.general.effective_max_output_bytes(), 65_536);
        assert_eq!(cfg.general.default_cache_ttl_secs, None);

        let srv = cfg.mcp_servers.get("legacy").unwrap();
        assert_eq!(srv.command, "node");
        assert_eq!(srv.args, vec!["server.js"]);
        assert_eq!(srv.effective_transport(), "stdio");
        assert_eq!(srv.url, None);
        assert!(srv.headers.is_empty());
        assert_eq!(srv.init_timeout_secs, None);
        assert_eq!(srv.call_timeout_secs, None);
        assert_eq!(srv.max_restarts, None);
        assert_eq!(srv.circuit_breaker_threshold, None);
        assert_eq!(srv.circuit_breaker_cooldown_secs, None);
        assert_eq!(srv.healthcheck_interval_secs, None);
        assert!(srv.allow_tools.is_empty());
        assert!(srv.deny_tools.is_empty());
        assert_eq!(srv.cache_ttl_secs, None);
    }

    #[test]
    fn v0_2_0_fields_parse_and_expand_env_vars() {
        std::env::set_var("CONDUIT_V2_HOST", "mcp.example.internal");
        std::env::set_var("CONDUIT_V2_BEARER", "tok-12345");

        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"
[general]
max_output_bytes = 131072
default_cache_ttl_secs = 45

[mcp_servers.remote_http]
transport = "http"
url = "https://${{CONDUIT_V2_HOST}}/mcp"
init_timeout_secs = 15
call_timeout_secs = 30
max_restarts = 4
circuit_breaker_threshold = 5
circuit_breaker_cooldown_secs = 60
healthcheck_interval_secs = 20
allow_tools = ["read_*", "list_*"]
deny_tools = ["*_danger"]
cache_ttl_secs = 120
description = "Remote HTTP MCP"
tags = ["remote", "http"]

[mcp_servers.remote_http.headers]
Authorization = "Bearer ${{CONDUIT_V2_BEARER}}"
X-Custom = "static"

[mcp_servers.remote_sse]
transport = "sse"
url = "https://${{CONDUIT_V2_HOST}}/sse"
"#
        )
        .unwrap();

        let cfg = Config::load_from_path(file.path()).unwrap();
        assert_eq!(cfg.general.max_output_bytes, Some(131_072));
        assert_eq!(cfg.general.effective_max_output_bytes(), 131_072);
        assert_eq!(cfg.general.default_cache_ttl_secs, Some(45));

        let http = cfg.mcp_servers.get("remote_http").unwrap();
        assert_eq!(http.command, "");
        assert_eq!(http.effective_transport(), "http");
        assert_eq!(
            http.resolved_url().as_deref(),
            Some("https://mcp.example.internal/mcp")
        );
        let headers = http.resolved_headers();
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some("Bearer tok-12345")
        );
        assert_eq!(headers.get("X-Custom").map(String::as_str), Some("static"));
        assert_eq!(http.init_timeout_secs, Some(15));
        assert_eq!(http.call_timeout_secs, Some(30));
        assert_eq!(http.max_restarts, Some(4));
        assert_eq!(http.circuit_breaker_threshold, Some(5));
        assert_eq!(http.circuit_breaker_cooldown_secs, Some(60));
        assert_eq!(http.healthcheck_interval_secs, Some(20));
        assert_eq!(http.allow_tools, vec!["read_*", "list_*"]);
        assert_eq!(http.deny_tools, vec!["*_danger"]);
        assert_eq!(http.cache_ttl_secs, Some(120));

        let sse = cfg.mcp_servers.get("remote_sse").unwrap();
        assert_eq!(sse.effective_transport(), "sse");
        assert_eq!(
            sse.resolved_url().as_deref(),
            Some("https://mcp.example.internal/sse")
        );

        std::env::remove_var("CONDUIT_V2_HOST");
        std::env::remove_var("CONDUIT_V2_BEARER");
    }

    #[test]
    fn load_missing_file_falls_back_to_default() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nonexistent.toml");
        let cfg = Config::load_from_path(&missing).unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn load_full_and_partial_toml() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"
[general]
default_idle_timeout_secs = 120
log_level = "debug"
cache_db = "~/tmp/catalog.db"

[skills]
paths = ["~/skills-a", "/opt/skills-b"]

[mcp_servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
idle_timeout_secs = 600
description = "GitHub MCP"
tags = ["git", "code"]

[mcp_servers.github.env]
GITHUB_TOKEN = "${{CONDUIT_TEST_TOKEN}}"
"#
        )
        .unwrap();

        let cfg = Config::load_from_path(file.path()).unwrap();
        assert_eq!(cfg.general.default_idle_timeout_secs, 120);
        assert_eq!(cfg.general.log_level, "debug");
        assert_eq!(cfg.general.cache_db, expand_tilde("~/tmp/catalog.db"));
        assert_eq!(cfg.general.log_file, expand_tilde(DEFAULT_LOG_FILE));
        assert_eq!(
            cfg.skills.paths,
            vec![expand_tilde("~/skills-a"), PathBuf::from("/opt/skills-b")]
        );

        let gh = cfg.mcp_servers.get("github").unwrap();
        assert_eq!(gh.command, "npx");
        assert_eq!(gh.args, vec!["-y", "@modelcontextprotocol/server-github"]);
        assert_eq!(gh.idle_timeout_secs, Some(600));
        assert_eq!(gh.description, "GitHub MCP");
        assert_eq!(gh.tags, vec!["git", "code"]);
        assert_eq!(
            gh.env.get("GITHUB_TOKEN").map(String::as_str),
            Some("${CONDUIT_TEST_TOKEN}")
        );
    }

    #[test]
    fn load_invalid_toml_returns_error() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "not valid = [toml").unwrap();
        assert!(Config::load_from_path(file.path()).is_err());
    }

    #[test]
    fn tilde_expansion_cases() {
        let home = dirs::home_dir().expect("home_dir should exist on linux");
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(expand_tilde("~/foo/bar"), home.join("foo/bar"));
        assert_eq!(expand_tilde("/abs/path"), PathBuf::from("/abs/path"));
        assert_eq!(
            expand_tilde("relative/path"),
            PathBuf::from("relative/path")
        );
        assert_eq!(expand_tilde("~other/path"), PathBuf::from("~other/path"));
    }

    #[test]
    fn env_var_expansion_cases() {
        std::env::set_var("CONDUIT_TEST_ENV_A", "alpha");
        std::env::set_var("CONDUIT_TEST_ENV_B", "beta");

        assert_eq!(
            expand_env_vars("prefix-${CONDUIT_TEST_ENV_A}-${CONDUIT_TEST_ENV_B}-suffix"),
            "prefix-alpha-beta-suffix"
        );
        assert_eq!(
            expand_env_vars("keep-${CONDUIT_DEFINITELY_UNSET_VAR_XYZ}"),
            "keep-${CONDUIT_DEFINITELY_UNSET_VAR_XYZ}"
        );
        assert_eq!(expand_env_vars("plain text"), "plain text");
        assert_eq!(expand_env_vars("unclosed ${VAR"), "unclosed ${VAR");
        assert_eq!(expand_env_vars("empty ${}"), "empty ${}");

        std::env::remove_var("CONDUIT_TEST_ENV_A");
        std::env::remove_var("CONDUIT_TEST_ENV_B");
    }

    #[test]
    fn sandbox_and_runner_fields_parse_and_default_to_none() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"
[mcp_servers.plain]
command = "node"
args = ["srv.js"]

[mcp_servers.isolated]
command = "bunx"
args = ["@modelcontextprotocol/server-everything"]

[mcp_servers.isolated.sandbox]
mode = "bubblewrap"
network_none = true
read_only_paths = ["/usr"]
read_write_paths = ["/tmp/work"]

[mcp_servers.isolated.runner]
kind = "native"
fallback_commands = ["npx"]
"#
        )
        .unwrap();

        let cfg = Config::load_from_path(file.path()).unwrap();
        let plain = cfg.mcp_servers.get("plain").unwrap();
        assert_eq!(plain.sandbox, None);
        assert_eq!(plain.runner, None);

        let isolated = cfg.mcp_servers.get("isolated").unwrap();
        let sandbox = isolated.sandbox.as_ref().expect("sandbox should parse");
        assert_eq!(
            sandbox.mode,
            crate::security::sandbox::SandboxMode::Bubblewrap
        );
        assert!(sandbox.network_none);
        assert_eq!(sandbox.read_only_paths, vec!["/usr"]);
        assert_eq!(sandbox.read_write_paths, vec!["/tmp/work"]);

        let runner = isolated.runner.as_ref().expect("runner should parse");
        assert_eq!(runner.kind, crate::supervisor::runners::RunnerKind::Native);
        assert_eq!(runner.fallback_commands, vec!["npx"]);
    }

    #[test]
    fn secret_uri_expansion_preserves_value_on_error_and_expands_vars_first() {
        std::env::set_var("CONDUIT_SECRET_URI_TEST", "op://Private/MissingItem/token");

        // Invalid or unavailable CLI secret URIs never panic/fail; original value is preserved.
        assert_eq!(expand_env_vars("op://"), "op://");
        assert_eq!(expand_env_vars("bw://"), "bw://");
        assert_eq!(expand_env_vars("vault://"), "vault://");
        assert_eq!(expand_env_vars("keyring://bad"), "keyring://bad");
        assert_eq!(
            expand_env_vars("${CONDUIT_SECRET_URI_TEST}"),
            "op://Private/MissingItem/token"
        );

        std::env::remove_var("CONDUIT_SECRET_URI_TEST");
    }
}
