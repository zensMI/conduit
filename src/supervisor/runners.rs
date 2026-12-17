use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const BASE64URL_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Execution runner backend for spawning downstream MCP servers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerKind {
    #[default]
    Native,
    Docker,
    Podman,
    Nix,
    Ssh,
}

/// Configuration for how a downstream MCP server command is wrapped and launched.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunnerConfig {
    pub kind: RunnerKind,
    pub image: Option<String>,
    pub volumes: Vec<String>,
    pub flake: Option<String>,
    pub ssh_host: Option<String>,
    pub ssh_user: Option<String>,
    pub fallback_commands: Vec<String>,
}

/// Wraps `(command, args, env)` according to the configured `RunnerConfig` (Docker, Podman, Nix,
/// SSH, or Native with binary fallback resolution).
pub fn build_runner_command(
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
    runner: &RunnerConfig,
) -> (String, Vec<String>) {
    match runner.kind {
        RunnerKind::Native => {
            let resolved = resolve_binary_with_fallback(command, &runner.fallback_commands);
            (resolved, args.to_vec())
        }
        RunnerKind::Docker | RunnerKind::Podman => {
            let bin = match runner.kind {
                RunnerKind::Docker => "docker",
                RunnerKind::Podman => "podman",
                _ => unreachable!(),
            };
            let mut out = vec!["run".to_string(), "--rm".to_string(), "-i".to_string()];

            let sorted_env: BTreeMap<&String, &String> = env.iter().collect();
            for (k, v) in sorted_env {
                out.push("-e".to_string());
                out.push(format!("{k}={v}"));
            }

            for vol in &runner.volumes {
                out.push("-v".to_string());
                out.push(vol.clone());
            }

            let image = runner
                .image
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("alpine:latest");
            out.push(image.to_string());
            out.push(command.to_string());
            out.extend(args.iter().cloned());

            (bin.to_string(), out)
        }
        RunnerKind::Nix => {
            let mut out = Vec::new();
            if let Some(flake) = runner.flake.as_deref().filter(|s| !s.is_empty()) {
                out.push("shell".to_string());
                out.push(flake.to_string());
                out.push("--command".to_string());
                if !env.is_empty() {
                    out.push("env".to_string());
                    let sorted_env: BTreeMap<&String, &String> = env.iter().collect();
                    for (k, v) in sorted_env {
                        out.push(format!("{k}={v}"));
                    }
                }
                out.push(command.to_string());
                out.extend(args.iter().cloned());
            } else {
                out.push("run".to_string());
                out.push(command.to_string());
                if !args.is_empty() {
                    out.push("--".to_string());
                    out.extend(args.iter().cloned());
                }
            }
            ("nix".to_string(), out)
        }
        RunnerKind::Ssh => {
            let host = runner
                .ssh_host
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("localhost");
            let target = match runner.ssh_user.as_deref().filter(|s| !s.is_empty()) {
                Some(user) => format!("{user}@{host}"),
                None => host.to_string(),
            };

            let mut remote_parts = Vec::new();
            if !env.is_empty() {
                remote_parts.push("env".to_string());
                let sorted_env: BTreeMap<&String, &String> = env.iter().collect();
                for (k, v) in sorted_env {
                    remote_parts.push(shell_escape(&format!("{k}={v}")));
                }
            }
            remote_parts.push(shell_escape(command));
            for arg in args {
                remote_parts.push(shell_escape(arg));
            }

            let out = vec!["-T".to_string(), target, remote_parts.join(" ")];
            ("ssh".to_string(), out)
        }
    }
}

fn shell_escape(token: &str) -> String {
    if !token.is_empty()
        && token.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b'=')
        })
    {
        return token.to_string();
    }
    let escaped = token.replace('\'', "'\\''");
    format!("'{escaped}'")
}

/// Resolves `primary` on `PATH` (or as a file path), falling back to the first available entry in
/// `fallbacks` (for example `bunx` -> `npx` or `uvx` -> `pipx`). Returns `primary` if none exist.
pub fn resolve_binary_with_fallback(primary: &str, fallbacks: &[String]) -> String {
    if binary_exists(primary) {
        return primary.to_string();
    }
    for candidate in fallbacks {
        if binary_exists(candidate) {
            return candidate.clone();
        }
    }
    primary.to_string()
}

fn binary_exists(binary: &str) -> bool {
    if binary.is_empty() {
        return false;
    }
    if binary.contains('/') || binary.contains('\\') {
        return is_executable_file(Path::new(binary));
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        if is_executable_file(&dir.join(binary)) {
            return true;
        }
        #[cfg(windows)]
        if is_executable_file(&dir.join(format!("{binary}.exe"))) {
            return true;
        }
    }
    false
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

/// OAuth 2.1 PKCE client configuration for remote HTTP/SSE MCP servers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OAuthPkceConfig {
    pub client_id: String,
    pub auth_url: String,
    pub token_url: String,
    pub redirect_uri: Option<String>,
    pub scopes: Vec<String>,
}

impl OAuthPkceConfig {
    /// Returns the PKCE code challenge method (`"S256"`).
    pub fn challenge_method() -> &'static str {
        "S256"
    }

    /// Builds an OAuth authorization URL carrying the `S256` PKCE challenge and `state`.
    pub fn authorization_url(&self, code_challenge: &str, state: &str) -> String {
        let sep = if self.auth_url.contains('?') {
            '&'
        } else {
            '?'
        };
        let mut params = vec![
            ("response_type", "code".to_string()),
            ("client_id", url_encode(&self.client_id)),
            ("code_challenge", url_encode(code_challenge)),
            (
                "code_challenge_method",
                Self::challenge_method().to_string(),
            ),
            ("state", url_encode(state)),
        ];
        if let Some(ref redirect) = self.redirect_uri {
            if !redirect.is_empty() {
                params.push(("redirect_uri", url_encode(redirect)));
            }
        }
        if !self.scopes.is_empty() {
            params.push(("scope", url_encode(&self.scopes.join(" "))));
        }

        let query: Vec<String> = params
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        format!("{}{}{}", self.auth_url, sep, query.join("&"))
    }
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Computes an RFC 7636 `S256` PKCE challenge (`BASE64URL(SHA256(verifier))` without padding).
pub fn generate_pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64url_encode_no_pad(&digest)
}

fn base64url_encode_no_pad(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        match chunk {
            [b0, b1, b2] => {
                out.push(BASE64URL_ALPHABET[(b0 >> 2) as usize] as char);
                out.push(BASE64URL_ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
                out.push(BASE64URL_ALPHABET[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
                out.push(BASE64URL_ALPHABET[(b2 & 0x3F) as usize] as char);
            }
            [b0, b1] => {
                out.push(BASE64URL_ALPHABET[(b0 >> 2) as usize] as char);
                out.push(BASE64URL_ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
                out.push(BASE64URL_ALPHABET[((b1 & 0x0F) << 2) as usize] as char);
            }
            [b0] => {
                out.push(BASE64URL_ALPHABET[(b0 >> 2) as usize] as char);
                out.push(BASE64URL_ALPHABET[((b0 & 0x03) << 4) as usize] as char);
            }
            _ => {}
        }
    }
    out
}

/// Mutual TLS configuration for remote HTTP/SSE MCP servers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MtlsConfig {
    pub ca_cert_path: Option<PathBuf>,
    pub client_cert_path: Option<PathBuf>,
    pub client_key_path: Option<PathBuf>,
    pub danger_accept_invalid_certs: bool,
}

impl MtlsConfig {
    /// Returns `true` when both a client certificate and private key path are configured.
    pub fn has_client_identity(&self) -> bool {
        self.client_cert_path.is_some() && self.client_key_path.is_some()
    }

    /// Validates that client certificate and private key are paired and any specified paths exist.
    pub fn validate(&self) -> anyhow::Result<()> {
        match (&self.client_cert_path, &self.client_key_path) {
            (Some(_), None) => {
                return Err(anyhow!(
                    "mTLS config specifies client_cert_path without client_key_path"
                ));
            }
            (None, Some(_)) => {
                return Err(anyhow!(
                    "mTLS config specifies client_key_path without client_cert_path"
                ));
            }
            _ => {}
        }

        for (label, path) in [
            ("ca_cert_path", &self.ca_cert_path),
            ("client_cert_path", &self.client_cert_path),
            ("client_key_path", &self.client_key_path),
        ] {
            if let Some(p) = path {
                if !p.exists() {
                    return Err(anyhow!("mTLS {label} does not exist: {}", p.display()));
                }
            }
        }
        Ok(())
    }
}

/// Outbound HTTP/HTTPS/SOCKS proxy configuration for remote MCP servers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxyConfig {
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub all_proxy: Option<String>,
    pub no_proxy: Vec<String>,
}

impl ProxyConfig {
    /// Converts configured proxy endpoints into standard environment variables.
    pub fn to_env_vars(&self) -> HashMap<String, String> {
        let mut vars = HashMap::new();
        if let Some(ref p) = self.http_proxy {
            if !p.is_empty() {
                vars.insert("HTTP_PROXY".to_string(), p.clone());
            }
        }
        if let Some(ref p) = self.https_proxy {
            if !p.is_empty() {
                vars.insert("HTTPS_PROXY".to_string(), p.clone());
            }
        }
        if let Some(ref p) = self.all_proxy {
            if !p.is_empty() {
                vars.insert("ALL_PROXY".to_string(), p.clone());
            }
        }
        if !self.no_proxy.is_empty() {
            vars.insert("NO_PROXY".to_string(), self.no_proxy.join(","));
        }
        vars
    }

    /// Returns `true` if `host` matches any entry in `no_proxy` (exact, `.suffix`, or `*`).
    pub fn should_bypass(&self, host: &str) -> bool {
        let host_lower = host.trim().to_ascii_lowercase();
        for rule in &self.no_proxy {
            let rule_lower = rule.trim().to_ascii_lowercase();
            if rule_lower.is_empty() {
                continue;
            }
            if rule_lower == "*" || rule_lower == host_lower {
                return true;
            }
            let suffix = rule_lower.trim_start_matches('.');
            if !suffix.is_empty()
                && (host_lower == suffix || host_lower.ends_with(&format!(".{suffix}")))
            {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn build_runner_command_docker_and_podman() {
        let mut env = HashMap::new();
        env.insert("B_VAR".to_string(), "2".to_string());
        env.insert("A_VAR".to_string(), "1".to_string());

        let docker_cfg = RunnerConfig {
            kind: RunnerKind::Docker,
            image: Some("node:22-alpine".to_string()),
            volumes: vec!["/data:/data:ro".to_string()],
            ..Default::default()
        };

        let (prog, args) = build_runner_command(
            "npx",
            &["-y".to_string(), "mcp-server".to_string()],
            &env,
            &docker_cfg,
        );
        assert_eq!(prog, "docker");
        assert_eq!(
            args,
            vec![
                "run",
                "--rm",
                "-i",
                "-e",
                "A_VAR=1",
                "-e",
                "B_VAR=2",
                "-v",
                "/data:/data:ro",
                "node:22-alpine",
                "npx",
                "-y",
                "mcp-server",
            ]
        );

        let podman_cfg = RunnerConfig {
            kind: RunnerKind::Podman,
            image: None,
            ..Default::default()
        };
        let (p_prog, p_args) = build_runner_command("mcp-bin", &[], &HashMap::new(), &podman_cfg);
        assert_eq!(p_prog, "podman");
        assert_eq!(
            p_args,
            vec!["run", "--rm", "-i", "alpine:latest", "mcp-bin"]
        );
    }

    #[test]
    fn build_runner_command_nix_and_ssh() {
        let nix_cfg = RunnerConfig {
            kind: RunnerKind::Nix,
            flake: Some("nixpkgs#nodejs_22".to_string()),
            ..Default::default()
        };
        let (nix_prog, nix_args) = build_runner_command(
            "npx",
            &["-y".to_string(), "server".to_string()],
            &HashMap::new(),
            &nix_cfg,
        );
        assert_eq!(nix_prog, "nix");
        assert_eq!(
            nix_args,
            vec![
                "shell",
                "nixpkgs#nodejs_22",
                "--command",
                "npx",
                "-y",
                "server"
            ]
        );

        let mut env = HashMap::new();
        env.insert("TOKEN".to_string(), "abc 123".to_string());
        let ssh_cfg = RunnerConfig {
            kind: RunnerKind::Ssh,
            ssh_host: Some("prod.internal".to_string()),
            ssh_user: Some("deploy".to_string()),
            ..Default::default()
        };
        let (ssh_prog, ssh_args) = build_runner_command(
            "mcp-server",
            &["--root".to_string(), "/var/app data".to_string()],
            &env,
            &ssh_cfg,
        );
        assert_eq!(ssh_prog, "ssh");
        assert_eq!(ssh_args[0], "-T");
        assert_eq!(ssh_args[1], "deploy@prod.internal");
        assert_eq!(
            ssh_args[2],
            "env 'TOKEN=abc 123' mcp-server --root '/var/app data'"
        );
    }

    #[test]
    fn resolve_binary_with_fallback_picks_existing_fallback_or_primary() {
        let dir = TempDir::new().expect("tempdir");
        let fake_npx = dir.path().join("fake-npx");
        std::fs::write(&fake_npx, "#!/bin/sh\n").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_npx).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_npx, perms).expect("chmod");
        }

        let missing_primary = dir
            .path()
            .join("missing-bunx")
            .to_string_lossy()
            .into_owned();
        let fallback_str = fake_npx.to_string_lossy().into_owned();

        let resolved =
            resolve_binary_with_fallback(&missing_primary, std::slice::from_ref(&fallback_str));
        assert_eq!(resolved, fallback_str);

        let still_missing = resolve_binary_with_fallback(
            "definitely-missing-bin-xyz",
            &["also-missing-xyz".into()],
        );
        assert_eq!(still_missing, "definitely-missing-bin-xyz");

        let native_cfg = RunnerConfig {
            kind: RunnerKind::Native,
            fallback_commands: vec![fallback_str.clone()],
            ..Default::default()
        };
        let (cmd, _) = build_runner_command(&missing_primary, &[], &HashMap::new(), &native_cfg);
        assert_eq!(cmd, fallback_str);
    }

    #[test]
    fn generate_pkce_challenge_matches_rfc7636_test_vector() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(generate_pkce_challenge(verifier), expected);

        let oauth = OAuthPkceConfig {
            client_id: "conduit-cli".to_string(),
            auth_url: "https://auth.example.com/authorize".to_string(),
            token_url: "https://auth.example.com/token".to_string(),
            redirect_uri: Some("http://127.0.0.1:8787/callback".to_string()),
            scopes: vec!["read".to_string(), "write".to_string()],
        };
        let url = oauth.authorization_url(expected, "state-1");
        assert!(url.starts_with("https://auth.example.com/authorize?"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains(&format!("code_challenge={expected}")));
        assert!(url.contains("scope=read%20write"));
    }

    #[test]
    fn mtls_and_proxy_configs_validate_and_match() {
        let dir = TempDir::new().expect("tempdir");
        let cert = dir.path().join("client.crt");
        let key = dir.path().join("client.key");
        std::fs::write(&cert, "CERT").expect("write cert");
        std::fs::write(&key, "KEY").expect("write key");

        let invalid = MtlsConfig {
            client_cert_path: Some(cert.clone()),
            client_key_path: None,
            ..Default::default()
        };
        assert!(invalid.validate().is_err());

        let valid = MtlsConfig {
            ca_cert_path: None,
            client_cert_path: Some(cert),
            client_key_path: Some(key),
            danger_accept_invalid_certs: false,
        };
        assert!(valid.has_client_identity());
        valid.validate().expect("valid mTLS");

        let proxy = ProxyConfig {
            http_proxy: Some("http://proxy.internal:8080".to_string()),
            https_proxy: Some("https://proxy.internal:8443".to_string()),
            all_proxy: None,
            no_proxy: vec!["localhost".to_string(), ".internal.local".to_string()],
        };
        let env = proxy.to_env_vars();
        assert_eq!(
            env.get("HTTP_PROXY").map(String::as_str),
            Some("http://proxy.internal:8080")
        );
        assert_eq!(
            env.get("NO_PROXY").map(String::as_str),
            Some("localhost,.internal.local")
        );
        assert!(proxy.should_bypass("localhost"));
        assert!(proxy.should_bypass("api.internal.local"));
        assert!(!proxy.should_bypass("api.github.com"));
    }

    #[test]
    fn runner_config_serde_roundtrip() {
        let cfg = RunnerConfig {
            kind: RunnerKind::Docker,
            image: Some("ghcr.io/example/mcp:1.0".to_string()),
            volumes: vec!["/tmp:/tmp".to_string()],
            flake: None,
            ssh_host: None,
            ssh_user: None,
            fallback_commands: vec!["npx".to_string()],
        };
        let toml_str = toml::to_string(&cfg).expect("serialize");
        let parsed: RunnerConfig = toml::from_str(&toml_str).expect("deserialize");
        assert_eq!(parsed, cfg);
    }
}
