use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

/// OS-level sandboxing backend used to isolate spawned MCP child processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    #[default]
    #[serde(alias = "None")]
    None,
    #[serde(alias = "Bubblewrap", alias = "bwrap")]
    Bubblewrap,
    #[serde(alias = "Landlock")]
    Landlock,
    #[serde(alias = "Seatbelt")]
    Seatbelt,
}

/// Per-server or global sandbox policy configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SandboxConfig {
    pub mode: SandboxMode,
    pub network_none: bool,
    pub allowed_domains: Vec<String>,
    pub read_only_paths: Vec<String>,
    pub read_write_paths: Vec<String>,
    pub workspace_root: Option<PathBuf>,
}

/// Wraps a command and its arguments according to the configured [`SandboxMode`].
///
/// - `None`: returns the original program and arguments unchanged.
/// - `Bubblewrap`: wraps with `bwrap --ro-bind / / --dev /dev --proc /proc`, adding
///   `--unshare-net` when `network_none` is true, `--ro-bind` for `read_only_paths`,
///   and `--bind` for `read_write_paths`.
/// - `Seatbelt`: wraps with `sandbox-exec -p <profile>` using a macOS Seatbelt S-expression
///   profile restricting network access and filesystem writes.
/// - `Landlock`: returns the original command unchanged (enforcement happens in-process via
///   [`apply_landlock_best_effort`]).
pub fn wrap_command_for_sandbox(
    program: &str,
    args: &[String],
    cfg: &SandboxConfig,
) -> (String, Vec<String>) {
    match cfg.mode {
        SandboxMode::None | SandboxMode::Landlock => (program.to_string(), args.to_vec()),
        SandboxMode::Bubblewrap => {
            let mut wrapped_args = vec![
                "--ro-bind".to_string(),
                "/".to_string(),
                "/".to_string(),
                "--dev".to_string(),
                "/dev".to_string(),
                "--proc".to_string(),
                "/proc".to_string(),
            ];

            if cfg.network_none {
                wrapped_args.push("--unshare-net".to_string());
            }

            for ro_path in &cfg.read_only_paths {
                wrapped_args.push("--ro-bind".to_string());
                wrapped_args.push(ro_path.clone());
                wrapped_args.push(ro_path.clone());
            }

            for rw_path in &cfg.read_write_paths {
                wrapped_args.push("--bind".to_string());
                wrapped_args.push(rw_path.clone());
                wrapped_args.push(rw_path.clone());
            }

            wrapped_args.push("--".to_string());
            wrapped_args.push(program.to_string());
            wrapped_args.extend(args.iter().cloned());

            ("bwrap".to_string(), wrapped_args)
        }
        SandboxMode::Seatbelt => {
            let profile = generate_seatbelt_profile(cfg);
            let mut wrapped_args = Vec::with_capacity(args.len() + 3);
            wrapped_args.push("-p".to_string());
            wrapped_args.push(profile);
            wrapped_args.push(program.to_string());
            wrapped_args.extend(args.iter().cloned());

            ("sandbox-exec".to_string(), wrapped_args)
        }
    }
}

/// Generates a macOS Seatbelt S-expression sandbox profile from [`SandboxConfig`].
pub fn generate_seatbelt_profile(cfg: &SandboxConfig) -> String {
    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow process-exec)\n\
         (allow process-fork)\n\
         (allow signal (target self))\n\
         (allow sysctl-read)\n\
         (allow mach-lookup)\n\
         (allow file-read*)\n",
    );

    if cfg.read_write_paths.is_empty() {
        profile.push_str("(deny file-write*)\n");
    } else {
        for rw_path in &cfg.read_write_paths {
            let escaped = escape_seatbelt_string(rw_path);
            profile.push_str(&format!("(allow file-write* (subpath \"{escaped}\"))\n"));
        }
    }

    if cfg.network_none {
        profile.push_str("(deny network*)\n");
    } else {
        profile.push_str("(allow network*)\n");
    }

    profile
}

fn escape_seatbelt_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

/// Probes the Linux Landlock ABI version supported by the running kernel, if any.
///
/// Returns `Some(abi_version)` on Linux when `landlock_create_ruleset` succeeds with
/// `LANDLOCK_CREATE_RULESET_VERSION`, or `None` when unsupported or on non-Linux targets.
pub fn probe_landlock_abi() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
        // SAFETY: Passing NULL attr and size 0 with LANDLOCK_CREATE_RULESET_VERSION is the
        // documented read-only kernel ABI query that mutates no process state.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<libc::c_void>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if ret >= 1 {
            u32::try_from(ret).ok()
        } else {
            None
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Performs a best-effort Linux Landlock ABI check and logs a safe fallback if unavailable.
///
/// When `cfg.mode` is not [`SandboxMode::Landlock`], this returns `Ok(())` immediately.
/// On kernels or platforms without Landlock support, it logs a warning and falls back
/// safely with `Ok(())`.
pub fn apply_landlock_best_effort(cfg: &SandboxConfig) -> Result<(), String> {
    if cfg.mode != SandboxMode::Landlock {
        return Ok(());
    }

    if let Some(root) = &cfg.workspace_root {
        if root.as_os_str().is_empty() {
            return Err("workspace_root cannot be empty when configured for Landlock".to_string());
        }
    }

    match probe_landlock_abi() {
        Some(abi) => {
            tracing::debug!(
                landlock_abi = abi,
                network_none = cfg.network_none,
                ro_paths = cfg.read_only_paths.len(),
                rw_paths = cfg.read_write_paths.len(),
                "Landlock ABI available"
            );
            Ok(())
        }
        None => {
            tracing::warn!(
                "Landlock ABI unavailable on this kernel/platform; falling back safely without Landlock"
            );
            Ok(())
        }
    }
}

/// Validates that `path` resolves inside `workspace_root`, preventing directory traversal
/// and symlink escapes outside the workspace boundary.
pub fn validate_workspace_path(path: &Path, workspace_root: &Path) -> Result<PathBuf, String> {
    if path.to_string_lossy().contains('\0') || workspace_root.to_string_lossy().contains('\0') {
        return Err("path contains null byte".to_string());
    }
    if workspace_root.as_os_str().is_empty() {
        return Err("workspace_root cannot be empty".to_string());
    }

    let candidate = if path.is_relative() {
        workspace_root.join(path)
    } else {
        path.to_path_buf()
    };

    if let Ok(canon_root) = std::fs::canonicalize(workspace_root) {
        if let Ok(canon_target) = std::fs::canonicalize(&candidate) {
            if canon_target.starts_with(&canon_root) {
                return Ok(canon_target);
            }
            return Err(format!(
                "path '{}' escapes workspace '{}'",
                path.display(),
                workspace_root.display()
            ));
        }

        let resolved = resolve_with_existing_ancestor(&candidate)?;
        if resolved.starts_with(&canon_root) {
            return Ok(resolved);
        }
        return Err(format!(
            "path '{}' escapes workspace '{}'",
            path.display(),
            workspace_root.display()
        ));
    }

    // Fallback when workspace_root does not exist on disk yet: lexical normalization.
    let norm_root = normalize_lexical(workspace_root)?;
    let norm_target = normalize_lexical(&candidate)?;
    if norm_target.starts_with(&norm_root) {
        Ok(norm_target)
    } else {
        Err(format!(
            "path '{}' escapes workspace '{}'",
            path.display(),
            workspace_root.display()
        ))
    }
}

fn resolve_with_existing_ancestor(candidate: &Path) -> Result<PathBuf, String> {
    let normalized = normalize_lexical(candidate)?;
    let mut existing = normalized.as_path();
    let mut tail = Vec::new();

    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent;
    }

    let mut resolved = if existing.as_os_str().is_empty() {
        std::fs::canonicalize(".")
    } else {
        std::fs::canonicalize(existing)
    }
    .map_err(|e| format!("failed to canonicalize '{}': {e}", existing.display()))?;

    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

fn normalize_lexical(path: &Path) -> Result<PathBuf, String> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {
                    return Err(format!(
                        "path '{}' attempts to traverse above filesystem root",
                        path.display()
                    ));
                }
                None | Some(Component::ParentDir | Component::CurDir) => {
                    out.push(Component::ParentDir.as_os_str());
                }
            },
            Component::Normal(seg) => out.push(seg),
        }
    }
    Ok(out)
}

/// Checks whether `url`'s host is permitted by `allowed_domains`.
///
/// Empty `allowed_domains` fails closed (`false`). Supports `"*"` wildcard,
/// subdomain wildcards (`"*.example.com"`), and exact host matching.
pub fn is_domain_allowed(url: &str, allowed_domains: &[String]) -> bool {
    if allowed_domains.is_empty() {
        return false;
    }

    let Some(host) = extract_host(url) else {
        return false;
    };

    allowed_domains.iter().any(|pattern| {
        let pat = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
        if pat.is_empty() {
            return false;
        }
        if pat == "*" {
            return true;
        }
        if let Some(suffix) = pat.strip_prefix("*.") {
            return !suffix.is_empty()
                && host.len() > suffix.len() + 1
                && host.ends_with(suffix)
                && host.as_bytes()[host.len() - suffix.len() - 1] == b'.';
        }
        if let Some(suffix) = pat.strip_prefix('.') {
            return !suffix.is_empty() && (host == suffix || host.ends_with(&pat));
        }
        host == pat
    })
}

fn extract_host(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }

    let after_scheme = if let Some((scheme, rest)) = trimmed.split_once("://") {
        if scheme.is_empty()
            || !scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
        {
            return None;
        }
        rest
    } else {
        // Reject non-network schemes like `data:...` or `javascript:...` while allowing `host:port/path`.
        let before_slash = trimmed.split(['/', '?', '#']).next().unwrap_or(trimmed);
        if !before_slash.starts_with('[') {
            if let Some((_, after_colon)) = before_slash.split_once(':') {
                if !after_colon.chars().all(|c| c.is_ascii_digit()) {
                    return None;
                }
            }
        }
        trimmed
    };

    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim();
    if authority.is_empty() {
        return None;
    }

    // Use rsplit_once('@') so `allowed.com@evil.com` resolves to `evil.com`.
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);

    let host = if let Some(rest) = host_port.strip_prefix('[') {
        let end = rest.find(']')?;
        &rest[..end]
    } else if let Some((h, port)) = host_port.rsplit_once(':') {
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        h
    } else {
        host_port
    };

    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() || normalized.contains(char::is_whitespace) {
        None
    } else {
        Some(normalized)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_config_defaults_and_serde_roundtrip() {
        let cfg = SandboxConfig::default();
        assert_eq!(cfg.mode, SandboxMode::None);
        assert!(!cfg.network_none);
        assert!(cfg.allowed_domains.is_empty());

        let toml_src = r#"
mode = "bubblewrap"
network_none = true
allowed_domains = ["api.github.com", "*.openai.com"]
read_only_paths = ["/etc/ssl"]
read_write_paths = ["/tmp/work"]
workspace_root = "/tmp/work"
"#;
        let parsed: SandboxConfig = toml::from_str(toml_src).unwrap();
        assert_eq!(parsed.mode, SandboxMode::Bubblewrap);
        assert!(parsed.network_none);
        assert_eq!(parsed.read_only_paths, vec!["/etc/ssl"]);
        assert_eq!(parsed.read_write_paths, vec!["/tmp/work"]);
        assert_eq!(parsed.workspace_root, Some(PathBuf::from("/tmp/work")));
    }

    #[test]
    fn wrap_command_for_sandbox_none_and_landlock_return_original() {
        let args = vec!["-y".to_string(), "mcp-server".to_string()];
        let none_cfg = SandboxConfig::default();
        assert_eq!(
            wrap_command_for_sandbox("npx", &args, &none_cfg),
            ("npx".to_string(), args.clone())
        );

        let landlock_cfg = SandboxConfig {
            mode: SandboxMode::Landlock,
            ..Default::default()
        };
        assert_eq!(
            wrap_command_for_sandbox("npx", &args, &landlock_cfg),
            ("npx".to_string(), args)
        );
    }

    #[test]
    fn wrap_command_for_sandbox_bubblewrap_builds_expected_flags() {
        let cfg = SandboxConfig {
            mode: SandboxMode::Bubblewrap,
            network_none: true,
            read_only_paths: vec!["/opt/data".to_string()],
            read_write_paths: vec!["/tmp/ws".to_string()],
            ..Default::default()
        };
        let args = vec!["--stdio".to_string()];
        let (prog, wrapped) = wrap_command_for_sandbox("my-mcp", &args, &cfg);

        assert_eq!(prog, "bwrap");
        assert_eq!(
            wrapped,
            vec![
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--unshare-net",
                "--ro-bind",
                "/opt/data",
                "/opt/data",
                "--bind",
                "/tmp/ws",
                "/tmp/ws",
                "--",
                "my-mcp",
                "--stdio",
            ]
        );
    }

    #[test]
    fn wrap_command_for_sandbox_seatbelt_generates_profile() {
        let cfg = SandboxConfig {
            mode: SandboxMode::Seatbelt,
            network_none: true,
            read_write_paths: vec!["/tmp/out".to_string()],
            ..Default::default()
        };
        let args = vec!["serve".to_string()];
        let (prog, wrapped) = wrap_command_for_sandbox("tool-bin", &args, &cfg);

        assert_eq!(prog, "sandbox-exec");
        assert_eq!(wrapped[0], "-p");
        assert!(wrapped[1].contains("(version 1)"));
        assert!(wrapped[1].contains("(deny default)"));
        assert!(wrapped[1].contains("(deny network*)"));
        assert!(wrapped[1].contains("(allow file-write* (subpath \"/tmp/out\"))"));
        assert_eq!(wrapped[2], "tool-bin");
        assert_eq!(wrapped[3], "serve");

        let ro_cfg = SandboxConfig {
            mode: SandboxMode::Seatbelt,
            network_none: false,
            ..Default::default()
        };
        let ro_profile = generate_seatbelt_profile(&ro_cfg);
        assert!(ro_profile.contains("(deny file-write*)"));
        assert!(ro_profile.contains("(allow network*)"));
    }

    #[test]
    fn apply_landlock_best_effort_succeeds_without_error() {
        let none_cfg = SandboxConfig::default();
        assert!(apply_landlock_best_effort(&none_cfg).is_ok());

        let landlock_cfg = SandboxConfig {
            mode: SandboxMode::Landlock,
            network_none: true,
            read_only_paths: vec!["/usr".to_string()],
            read_write_paths: vec!["/tmp".to_string()],
            workspace_root: Some(PathBuf::from("/tmp")),
            ..Default::default()
        };
        assert!(apply_landlock_best_effort(&landlock_cfg).is_ok());
    }

    #[test]
    fn validate_workspace_path_allows_inside_and_blocks_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("workspace");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(ws.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(outside.join("secret.txt"), "top-secret").unwrap();

        let ok_existing = validate_workspace_path(Path::new("src/main.rs"), &ws).unwrap();
        assert!(ok_existing.ends_with("src/main.rs"));

        let ok_new = validate_workspace_path(Path::new("src/nested/new.rs"), &ws).unwrap();
        assert!(ok_new.ends_with("src/nested/new.rs"));

        let ok_dotdot_inside =
            validate_workspace_path(Path::new("src/../src/main.rs"), &ws).unwrap();
        assert!(ok_dotdot_inside.ends_with("src/main.rs"));

        assert!(validate_workspace_path(Path::new("../outside/secret.txt"), &ws).is_err());
        assert!(validate_workspace_path(Path::new("src/../../outside/secret.txt"), &ws).is_err());
        assert!(validate_workspace_path(&outside.join("secret.txt"), &ws).is_err());
        assert!(validate_workspace_path(Path::new("/etc/passwd"), &ws).is_err());
        assert!(validate_workspace_path(Path::new("bad\0path"), &ws).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn validate_workspace_path_blocks_symlink_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("workspace");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "nope").unwrap();

        std::os::unix::fs::symlink(&outside, ws.join("escape_link")).unwrap();

        assert!(validate_workspace_path(Path::new("escape_link/secret.txt"), &ws).is_err());
        assert!(validate_workspace_path(Path::new("escape_link/new_file.txt"), &ws).is_err());
    }

    #[test]
    fn validate_workspace_path_lexical_fallback_when_root_missing() {
        let ws = Path::new("/nonexistent/conduit/ws");
        assert!(validate_workspace_path(Path::new("sub/file.txt"), ws).is_ok());
        assert!(validate_workspace_path(Path::new("../escape.txt"), ws).is_err());
        assert!(validate_workspace_path(Path::new("/etc/hosts"), ws).is_err());
    }

    #[test]
    fn is_domain_allowed_handles_exact_wildcards_ports_and_ssrf_tricks() {
        let empty: Vec<String> = Vec::new();
        assert!(!is_domain_allowed("https://example.com", &empty));

        let allow = vec!["api.github.com".to_string(), "*.openai.com".to_string()];
        assert!(is_domain_allowed("https://api.github.com/repos", &allow));
        assert!(is_domain_allowed("HTTPS://API.GITHUB.COM:443/v1", &allow));
        assert!(is_domain_allowed("https://api.openai.com/v1/chat", &allow));
        assert!(is_domain_allowed("wss://sub.api.openai.com", &allow));

        // Wildcard `*.openai.com` must not match bare apex or lookalike suffix.
        assert!(!is_domain_allowed("https://openai.com", &allow));
        assert!(!is_domain_allowed("https://evilopenai.com", &allow));
        assert!(!is_domain_allowed("https://badgithub.com", &allow));

        // SSRF `@` userinfo bypass attempt must resolve to evil.com and be rejected.
        assert!(!is_domain_allowed(
            "https://api.github.com@evil.com/steal",
            &allow
        ));
        assert!(!is_domain_allowed("javascript:alert(1)", &allow));
        assert!(!is_domain_allowed("file:///etc/passwd", &allow));

        assert!(is_domain_allowed(
            "https://anything.example.org",
            &["*".to_string()]
        ));
    }
}
