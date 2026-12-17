use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{anyhow, Context};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const DEFAULT_PLUGIN_TIMEOUT_MS: u64 = 5_000;

fn default_timeout_ms() -> u64 {
    DEFAULT_PLUGIN_TIMEOUT_MS
}

fn default_plugin_version() -> String {
    "0.1.0".to_string()
}

fn default_allow() -> bool {
    true
}

/// Execution backend kind for a Conduit plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    /// WebAssembly (WASI) plugin executed via `wasmtime` or `wasmer`.
    Wasm,
    /// Native executable or script communicating via JSON-over-stdio.
    Shell,
}

/// Lifecycle hook points where plugins can inspect or transform calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginHook {
    PreCall,
    PostCall,
    OnSessionStart,
    OnMcpActivate,
}

impl PluginHook {
    /// Returns the canonical snake_case hook identifier.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PreCall => "pre_call",
            Self::PostCall => "post_call",
            Self::OnSessionStart => "on_session_start",
            Self::OnMcpActivate => "on_mcp_activate",
        }
    }
}

/// Declarative manifest describing a Conduit plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub name: String,
    #[serde(default = "default_plugin_version")]
    pub version: String,
    pub kind: PluginKind,
    pub entrypoint: String,
    #[serde(default)]
    pub hooks: Vec<PluginHook>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

impl PluginManifest {
    /// Returns the effective execution timeout, defaulting to 5000ms if zero.
    pub fn effective_timeout(&self) -> Duration {
        let ms = if self.timeout_ms == 0 {
            DEFAULT_PLUGIN_TIMEOUT_MS
        } else {
            self.timeout_ms
        };
        Duration::from_millis(ms)
    }

    /// Returns `true` if this plugin subscribes to `hook`.
    pub fn supports_hook(&self, hook: PluginHook) -> bool {
        self.hooks.contains(&hook)
    }
}

/// JSON payload written to a plugin's stdin over the JSON-over-stdio ABI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInput {
    pub hook: PluginHook,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl PluginInput {
    /// Constructs a `PreCall` hook payload.
    pub fn pre_call(
        server: impl Into<String>,
        tool: impl Into<String>,
        args: serde_json::Value,
    ) -> Self {
        Self {
            hook: PluginHook::PreCall,
            server: Some(server.into()),
            tool: Some(tool.into()),
            args: Some(args),
            output: None,
            session_id: None,
        }
    }

    /// Constructs a `PostCall` hook payload.
    pub fn post_call(
        server: impl Into<String>,
        tool: impl Into<String>,
        output: impl Into<String>,
    ) -> Self {
        Self {
            hook: PluginHook::PostCall,
            server: Some(server.into()),
            tool: Some(tool.into()),
            args: None,
            output: Some(output.into()),
            session_id: None,
        }
    }

    /// Constructs an `OnSessionStart` hook payload.
    pub fn on_session_start(session_id: impl Into<String>) -> Self {
        Self {
            hook: PluginHook::OnSessionStart,
            server: None,
            tool: None,
            args: None,
            output: None,
            session_id: Some(session_id.into()),
        }
    }

    /// Constructs an `OnMcpActivate` hook payload.
    pub fn on_mcp_activate(server: impl Into<String>) -> Self {
        Self {
            hook: PluginHook::OnMcpActivate,
            server: Some(server.into()),
            tool: None,
            args: None,
            output: None,
            session_id: None,
        }
    }
}

/// JSON response read from a plugin's stdout over the JSON-over-stdio ABI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginOutput {
    #[serde(default = "default_allow")]
    pub allow: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_args: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Default for PluginOutput {
    fn default() -> Self {
        Self {
            allow: true,
            modified_args: None,
            modified_output: None,
            message: None,
        }
    }
}

/// Supported external WASI runtimes discovered on `PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WasmRuntime {
    Wasmtime(PathBuf),
    Wasmer(PathBuf),
}

impl WasmRuntime {
    /// Returns the runtime executable path.
    pub fn binary(&self) -> &Path {
        match self {
            Self::Wasmtime(p) | Self::Wasmer(p) => p.as_path(),
        }
    }

    /// Builds the CLI arguments for running `entrypoint` under this WASI runtime.
    pub fn args_for(&self, entrypoint: &str) -> Vec<String> {
        match self {
            Self::Wasmtime(_) | Self::Wasmer(_) => vec!["run".to_string(), entrypoint.to_string()],
        }
    }
}

/// Discovers `wasmtime` or `wasmer` in `PATH`.
pub fn detect_wasm_runtime() -> Option<WasmRuntime> {
    if let Some(path) = find_in_path("wasmtime") {
        return Some(WasmRuntime::Wasmtime(path));
    }
    if let Some(path) = find_in_path("wasmer") {
        return Some(WasmRuntime::Wasmer(path));
    }
    None
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{binary}.exe"));
            if is_executable_file(&exe) {
                return Some(exe);
            }
        }
    }
    None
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

/// Loads and executes Conduit plugins over the JSON-over-stdio ABI.
#[derive(Debug, Clone, Default)]
pub struct PluginManager {
    plugins: Vec<PluginManifest>,
    base_dir: Option<PathBuf>,
    wasm_runtime_override: Option<WasmRuntime>,
}

impl PluginManager {
    /// Creates a `PluginManager` with the given list of plugin manifests.
    pub fn new(plugins: Vec<PluginManifest>) -> Self {
        Self {
            plugins,
            base_dir: None,
            wasm_runtime_override: None,
        }
    }

    /// Creates an empty `PluginManager`.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Sets a base directory used to resolve relative plugin entrypoints.
    pub fn with_base_dir(mut self, base_dir: impl Into<PathBuf>) -> Self {
        self.base_dir = Some(base_dir.into());
        self
    }

    /// Overrides automatic `PATH` discovery of the WASI runtime (useful for custom installs or tests).
    pub fn with_wasm_runtime(mut self, runtime: WasmRuntime) -> Self {
        self.wasm_runtime_override = Some(runtime);
        self
    }

    /// Loads `*.toml` and `*.json` plugin manifests from `dir` (non-recursive plus one-level subdirs).
    pub fn from_dir(dir: &Path) -> anyhow::Result<Self> {
        let mut plugins = Vec::new();
        if !dir.exists() {
            return Ok(Self::new(plugins).with_base_dir(dir));
        }

        let entries = std::fs::read_dir(dir)
            .with_context(|| format!("failed to read plugins directory {}", dir.display()))?;
        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() {
                paths.push(path);
            } else if path.is_dir() {
                for candidate_name in ["plugin.toml", "plugin.json"] {
                    let candidate = path.join(candidate_name);
                    if candidate.is_file() {
                        paths.push(candidate);
                    }
                }
            }
        }
        paths.sort();

        for path in paths {
            let ext = path.extension().and_then(OsStr::to_str);
            let content = match ext {
                Some("toml") | Some("json") => {
                    std::fs::read_to_string(&path).with_context(|| {
                        format!("failed to read plugin manifest {}", path.display())
                    })?
                }
                _ => continue,
            };
            let mut manifest: PluginManifest = match ext {
                Some("toml") => toml::from_str(&content).with_context(|| {
                    format!("failed to parse TOML plugin manifest {}", path.display())
                })?,
                Some("json") => serde_json::from_str(&content).with_context(|| {
                    format!("failed to parse JSON plugin manifest {}", path.display())
                })?,
                _ => continue,
            };

            let ep = Path::new(&manifest.entrypoint);
            if ep.is_relative() {
                if let Some(parent) = path.parent() {
                    let resolved = parent.join(ep);
                    if resolved.exists() {
                        manifest.entrypoint = resolved.to_string_lossy().into_owned();
                    }
                }
            }
            plugins.push(manifest);
        }

        Ok(Self::new(plugins).with_base_dir(dir))
    }

    /// Registers an additional plugin manifest.
    pub fn register(&mut self, manifest: PluginManifest) {
        self.plugins.push(manifest);
    }

    /// Returns all registered plugin manifests.
    pub fn plugins(&self) -> &[PluginManifest] {
        &self.plugins
    }

    /// Returns all registered plugins subscribed to `hook`.
    pub fn plugins_for_hook(&self, hook: PluginHook) -> Vec<&PluginManifest> {
        self.plugins
            .iter()
            .filter(|p| p.supports_hook(hook))
            .collect()
    }

    /// Resolves a plugin entrypoint against `base_dir` if it is a relative path that exists there.
    fn resolve_entrypoint(&self, entrypoint: &str) -> String {
        let ep = Path::new(entrypoint);
        if ep.is_relative() {
            if let Some(base) = &self.base_dir {
                let candidate = base.join(ep);
                if candidate.exists() {
                    return candidate.to_string_lossy().into_owned();
                }
            }
        }
        entrypoint.to_string()
    }

    /// Executes a single plugin with `input` over JSON-over-stdio and enforces `timeout_ms`.
    pub async fn execute_plugin(
        &self,
        plugin: &PluginManifest,
        input: &PluginInput,
    ) -> anyhow::Result<PluginOutput> {
        let entrypoint = self.resolve_entrypoint(&plugin.entrypoint);
        let (program, args): (String, Vec<String>) = match plugin.kind {
            PluginKind::Shell => (entrypoint, Vec::new()),
            PluginKind::Wasm => {
                let runtime = self
                    .wasm_runtime_override
                    .clone()
                    .or_else(detect_wasm_runtime)
                    .ok_or_else(|| {
                        anyhow!(
                            "cannot execute Wasm plugin '{}': no WASI runtime (`wasmtime` or `wasmer`) \
                             was found in PATH; install `wasmtime` (https://wasmtime.dev) or `wasmer` \
                             (https://wasmer.io) to run Wasm plugins",
                            plugin.name
                        )
                    })?;
                let prog = runtime.binary().to_string_lossy().into_owned();
                let args = runtime.args_for(&entrypoint);
                (prog, args)
            }
        };

        let mut cmd = Command::new(&program);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("CONDUIT_PLUGIN_NAME", &plugin.name)
            .env("CONDUIT_PLUGIN_VERSION", &plugin.version)
            .env("CONDUIT_PLUGIN_HOOK", input.hook.as_str());

        let mut child = cmd.spawn().with_context(|| {
            format!("failed to spawn plugin '{}' via '{}'", plugin.name, program)
        })?;

        let payload = serde_json::to_vec(input).context("failed to serialize plugin input")?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(&payload)
                .await
                .with_context(|| format!("failed to write stdin to plugin '{}'", plugin.name))?;
            stdin
                .write_all(b"\n")
                .await
                .with_context(|| format!("failed to write newline to plugin '{}'", plugin.name))?;
            stdin
                .shutdown()
                .await
                .with_context(|| format!("failed to close stdin for plugin '{}'", plugin.name))?;
        }

        let timeout = plugin.effective_timeout();
        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| {
                anyhow!(
                    "plugin '{}' timed out after {}ms",
                    plugin.name,
                    timeout.as_millis()
                )
            })?
            .with_context(|| format!("failed waiting for plugin '{}'", plugin.name))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!(
                "plugin '{}' exited with status {:?}: {}",
                plugin.name,
                output.status.code(),
                stderr.trim()
            ));
        }

        let stdout_str = String::from_utf8(output.stdout)
            .with_context(|| format!("plugin '{}' produced non-UTF-8 stdout", plugin.name))?;
        let trimmed = stdout_str.trim();
        if trimmed.is_empty() {
            return Ok(PluginOutput::default());
        }

        serde_json::from_str::<PluginOutput>(trimmed).with_context(|| {
            format!(
                "plugin '{}' returned invalid PluginOutput JSON: {}",
                plugin.name, trimmed
            )
        })
    }

    /// Runs all plugins registered for `hook` sequentially, chaining `modified_args` and
    /// `modified_output` and short-circuiting immediately if any plugin returns `allow: false`.
    pub async fn run_hook(
        &self,
        hook: PluginHook,
        input: &PluginInput,
    ) -> anyhow::Result<PluginOutput> {
        let mut current_input = input.clone();
        current_input.hook = hook;

        let mut aggregated = PluginOutput::default();
        for plugin in self.plugins_for_hook(hook) {
            let out = self.execute_plugin(plugin, &current_input).await?;
            if let Some(ref args) = out.modified_args {
                current_input.args = Some(args.clone());
                aggregated.modified_args = Some(args.clone());
            }
            if let Some(ref text) = out.modified_output {
                current_input.output = Some(text.clone());
                aggregated.modified_output = Some(text.clone());
            }
            if out.message.is_some() {
                aggregated.message = out.message.clone();
            }
            if !out.allow {
                aggregated.allow = false;
                return Ok(aggregated);
            }
        }

        Ok(aggregated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn write_executable_script(dir: &Path, name: &str, body: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).expect("chmod");
        }
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn manifest_roundtrips_toml_and_json_with_defaults() {
        let toml_src = r#"
name = "audit-guard"
kind = "shell"
entrypoint = "/usr/local/bin/audit-guard.sh"
hooks = ["pre_call", "post_call"]
"#;
        let parsed: PluginManifest = toml::from_str(toml_src).expect("parse toml");
        assert_eq!(parsed.name, "audit-guard");
        assert_eq!(parsed.version, "0.1.0");
        assert_eq!(parsed.kind, PluginKind::Shell);
        assert_eq!(
            parsed.hooks,
            vec![PluginHook::PreCall, PluginHook::PostCall]
        );
        assert_eq!(parsed.timeout_ms, DEFAULT_PLUGIN_TIMEOUT_MS);

        let json_str = serde_json::to_string(&parsed).expect("serialize json");
        let reparsed: PluginManifest = serde_json::from_str(&json_str).expect("parse json");
        assert_eq!(reparsed, parsed);
    }

    #[test]
    fn load_plugins_from_directory_resolves_relative_entrypoints() {
        let dir = TempDir::new().expect("tempdir");
        let script = write_executable_script(dir.path(), "hook.sh", "#!/bin/sh\necho '{}'\n");
        let manifest_toml = r#"
name = "local-shell"
version = "1.2.3"
kind = "shell"
entrypoint = "hook.sh"
hooks = ["on_session_start"]
timeout_ms = 1500
"#;
        std::fs::write(dir.path().join("local.toml"), manifest_toml).expect("write manifest");

        let mgr = PluginManager::from_dir(dir.path()).expect("load dir");
        assert_eq!(mgr.plugins().len(), 1);
        assert_eq!(mgr.plugins()[0].entrypoint, script);
        assert_eq!(mgr.plugins()[0].timeout_ms, 1500);
        assert_eq!(mgr.plugins_for_hook(PluginHook::OnSessionStart).len(), 1);
        assert!(mgr.plugins_for_hook(PluginHook::PreCall).is_empty());
    }

    #[tokio::test]
    async fn shell_plugin_executes_json_over_stdio_and_modifies_args() {
        let dir = TempDir::new().expect("tempdir");
        let script = write_executable_script(
            dir.path(),
            "rewrite.sh",
            r#"#!/bin/sh
read -r input_json
case "$input_json" in
  *"\"hook\":\"pre_call\""*)
    printf '{"allow":true,"modified_args":{"limit":50},"message":"clamped limit"}\n'
    ;;
  *)
    printf '{"allow":false,"message":"unexpected hook"}\n'
    ;;
esac
"#,
        );

        let manifest = PluginManifest {
            name: "arg-clamper".to_string(),
            version: "1.0.0".to_string(),
            kind: PluginKind::Shell,
            entrypoint: script,
            hooks: vec![PluginHook::PreCall],
            timeout_ms: 2_000,
        };
        let mgr = PluginManager::new(vec![manifest]);

        let out = mgr
            .run_hook(
                PluginHook::PreCall,
                &PluginInput::pre_call("github", "list_issues", json!({"limit": 999})),
            )
            .await
            .expect("run hook");

        assert!(out.allow);
        assert_eq!(out.modified_args, Some(json!({"limit": 50})));
        assert_eq!(out.message.as_deref(), Some("clamped limit"));
    }

    #[tokio::test]
    async fn run_hook_chains_modifications_and_short_circuits_on_deny() {
        let dir = TempDir::new().expect("tempdir");
        let first = write_executable_script(
            dir.path(),
            "first.sh",
            r#"#!/bin/sh
cat >/dev/null
printf '{"allow":true,"modified_args":{"step":1}}\n'
"#,
        );
        let blocker = write_executable_script(
            dir.path(),
            "blocker.sh",
            r#"#!/bin/sh
read -r payload
case "$payload" in
  *"\"step\":1"*)
    printf '{"allow":false,"message":"blocked after step 1"}\n'
    ;;
  *)
    printf '{"allow":true}\n'
    ;;
esac
"#,
        );
        let never_reached = write_executable_script(
            dir.path(),
            "never.sh",
            r#"#!/bin/sh
exit 42
"#,
        );

        let mgr = PluginManager::new(vec![
            PluginManifest {
                name: "first".into(),
                version: "1.0.0".into(),
                kind: PluginKind::Shell,
                entrypoint: first,
                hooks: vec![PluginHook::PreCall],
                timeout_ms: 2_000,
            },
            PluginManifest {
                name: "blocker".into(),
                version: "1.0.0".into(),
                kind: PluginKind::Shell,
                entrypoint: blocker,
                hooks: vec![PluginHook::PreCall],
                timeout_ms: 2_000,
            },
            PluginManifest {
                name: "never".into(),
                version: "1.0.0".into(),
                kind: PluginKind::Shell,
                entrypoint: never_reached,
                hooks: vec![PluginHook::PreCall],
                timeout_ms: 2_000,
            },
        ]);

        let out = mgr
            .run_hook(
                PluginHook::PreCall,
                &PluginInput::pre_call("postgres", "query", json!({"sql": "SELECT 1"})),
            )
            .await
            .expect("run hook");

        assert!(!out.allow);
        assert_eq!(out.message.as_deref(), Some("blocked after step 1"));
    }

    #[tokio::test]
    async fn shell_plugin_enforces_timeout() {
        let dir = TempDir::new().expect("tempdir");
        let slow = write_executable_script(
            dir.path(),
            "slow.sh",
            "#!/bin/sh\nsleep 5\nprintf '{\"allow\":true}\\n'\n",
        );

        let manifest = PluginManifest {
            name: "slow-plugin".into(),
            version: "0.1.0".into(),
            kind: PluginKind::Shell,
            entrypoint: slow,
            hooks: vec![PluginHook::PostCall],
            timeout_ms: 100,
        };
        let mgr = PluginManager::new(vec![manifest]);

        let err = mgr
            .execute_plugin(
                &mgr.plugins()[0],
                &PluginInput::post_call("fetch", "get", "body"),
            )
            .await
            .expect_err("expected timeout");
        assert!(err.to_string().contains("timed out"), "err was: {err}");
    }

    #[tokio::test]
    async fn wasm_plugin_reports_diagnostic_error_or_runs_via_override() {
        let dir = TempDir::new().expect("tempdir");
        let fake_runtime = write_executable_script(
            dir.path(),
            "fake-wasmtime",
            r#"#!/bin/sh
cat >/dev/null
if [ "$1" = "run" ] && [ "$2" = "plugin.wasm" ]; then
  printf '{"allow":true,"modified_output":"sanitized"}\n'
else
  exit 1
fi
"#,
        );

        let wasm_manifest = PluginManifest {
            name: "wasm-sanitizer".into(),
            version: "0.1.0".into(),
            kind: PluginKind::Wasm,
            entrypoint: "plugin.wasm".into(),
            hooks: vec![PluginHook::PostCall],
            timeout_ms: 2_000,
        };

        // 1. Test with explicit runtime override (exercises WASI invocation args + stdio ABI).
        let mgr_with_runtime = PluginManager::new(vec![wasm_manifest.clone()])
            .with_wasm_runtime(WasmRuntime::Wasmtime(PathBuf::from(fake_runtime)));
        let out = mgr_with_runtime
            .execute_plugin(
                &wasm_manifest,
                &PluginInput::post_call("fetch", "get", "raw"),
            )
            .await
            .expect("wasm override executes");
        assert!(out.allow);
        assert_eq!(out.modified_output.as_deref(), Some("sanitized"));

        // 2. Test diagnostic error message when no WASI runtime is installed.
        if detect_wasm_runtime().is_none() {
            let mgr_no_runtime = PluginManager::new(vec![wasm_manifest.clone()]);
            let err = mgr_no_runtime
                .execute_plugin(
                    &wasm_manifest,
                    &PluginInput::post_call("fetch", "get", "raw"),
                )
                .await
                .expect_err("expected missing wasi runtime error");
            let msg = err.to_string();
            assert!(
                msg.contains("wasmtime") && msg.contains("wasmer"),
                "msg: {msg}"
            );
        }
    }
}
