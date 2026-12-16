use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

const DEFAULT_CONFIG_PATH: &str = "~/.config/conduit/config.toml";
const DEFAULT_CACHE_DB: &str = "~/.local/share/conduit/catalog.db";
const DEFAULT_LOG_FILE: &str = "~/.local/state/conduit/conduit.log";
const DEFAULT_SKILLS_PATH: &str = "~/.config/conduit/skills";
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;
const DEFAULT_LOG_LEVEL: &str = "info";

/// Top-level Conduit configuration loaded from `~/.config/conduit/config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub skills: SkillsConfig,
    #[serde(alias = "servers", alias = "mcp")]
    pub mcp_servers: HashMap<String, McpServerConfig>,
}

/// General daemon and storage settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub default_idle_timeout_secs: u64,
    pub log_level: String,
    pub cache_db: PathBuf,
    pub log_file: PathBuf,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            default_idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
            log_level: DEFAULT_LOG_LEVEL.to_string(),
            cache_db: expand_tilde(DEFAULT_CACHE_DB),
            log_file: expand_tilde(DEFAULT_LOG_FILE),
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

impl McpServerConfig {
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

/// Replaces `${VAR}` references in `input` using `std::env::var`.
/// Unset variables or unclosed `${` sequences are left unchanged.
pub fn expand_env_vars(input: &str) -> String {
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
}
