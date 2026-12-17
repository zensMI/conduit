use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use anyhow::Context;
use dashmap::DashMap;
use futures_util::future::join_all;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

use crate::config::{
    expand_env_vars, expand_tilde, maybe_resolve_secret_uri, Config, McpServerConfig,
};
use crate::project_link::ProjectLink;
use crate::protocol::mcp::{
    CallToolResult, GetPromptResult, McpError, Prompt, ReadResourceResult, Resource, Tool,
};
use crate::security::sandbox::{wrap_command_for_sandbox, SandboxConfig};
use crate::supervisor::runners::{
    build_runner_command, resolve_binary_with_fallback, RunnerConfig, RunnerKind,
};

use super::child::ChildProcess;
use super::http::{HttpMcpClient, HttpTransport};

const DEFAULT_INIT_TIMEOUT_SECS: u64 = 30;
const DEFAULT_CALL_TIMEOUT_SECS: u64 = 60;
const DEFAULT_MAX_RESTARTS: u32 = 3;
const DEFAULT_CIRCUIT_BREAKER_THRESHOLD: u32 = 5;
const DEFAULT_CIRCUIT_BREAKER_COOLDOWN_SECS: u64 = 30;
const RESTART_BACKOFF_BASE_MS: u64 = 100;
const RESTART_BACKOFF_MAX: Duration = Duration::from_secs(5);

/// Resolved runtime configuration for spawning/connecting and keying a downstream MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveServerConfig {
    /// Pool identity key, e.g. `"github"` or `"postgres@a1b2c3d4"`.
    pub pool_key: String,
    /// Logical server name from config (without any `@override_hash` suffix).
    pub server_name: String,
    /// Transport type (`"stdio"`, `"http"`, or `"sse"`).
    pub transport: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub idle_timeout: Duration,
    pub init_timeout: Duration,
    pub call_timeout: Duration,
    pub max_restarts: u32,
    pub circuit_breaker_threshold: u32,
    pub circuit_breaker_cooldown: Duration,
    pub healthcheck_interval: Option<Duration>,
    pub cwd: Option<String>,
    pub env_clear: bool,
    pub max_inflight: Option<usize>,
    pub sandbox: Option<SandboxConfig>,
    pub runner: Option<RunnerConfig>,
}

impl Default for EffectiveServerConfig {
    fn default() -> Self {
        Self {
            pool_key: String::new(),
            server_name: String::new(),
            transport: "stdio".to_string(),
            command: String::new(),
            args: Vec::new(),
            env: HashMap::new(),
            url: None,
            headers: BTreeMap::new(),
            idle_timeout: Duration::from_secs(300),
            init_timeout: Duration::from_secs(DEFAULT_INIT_TIMEOUT_SECS),
            call_timeout: Duration::from_secs(DEFAULT_CALL_TIMEOUT_SECS),
            max_restarts: DEFAULT_MAX_RESTARTS,
            circuit_breaker_threshold: DEFAULT_CIRCUIT_BREAKER_THRESHOLD,
            circuit_breaker_cooldown: Duration::from_secs(DEFAULT_CIRCUIT_BREAKER_COOLDOWN_SECS),
            healthcheck_interval: None,
            cwd: None,
            env_clear: false,
            max_inflight: None,
            sandbox: None,
            runner: None,
        }
    }
}

impl EffectiveServerConfig {
    /// Builds an `EffectiveServerConfig` from global server config plus optional project overrides.
    pub fn from_server_config(
        server_name: &str,
        cfg: &McpServerConfig,
        default_idle_timeout_secs: u64,
        env_overrides: Option<&HashMap<String, String>>,
        args_override: Option<&[String]>,
        override_hash: Option<&str>,
    ) -> Self {
        Self::build_effective(
            server_name,
            cfg,
            default_idle_timeout_secs,
            env_overrides,
            args_override,
            override_hash,
            None,
        )
    }

    /// Builds an `EffectiveServerConfig` using `project_link` for overrides and `.env`/`.env.local`
    /// `${VAR}` fallback expansion across `env`, `url`, `headers`, and `cwd`.
    pub fn from_server_config_with_project_link(
        server_name: &str,
        cfg: &McpServerConfig,
        default_idle_timeout_secs: u64,
        project_link: Option<&ProjectLink>,
    ) -> Self {
        let binding = project_link.and_then(|pl| pl.mcp_binding(server_name));
        let env_overrides = binding.map(|b| &b.env);
        let args_override = binding.and_then(|b| b.args.as_deref());
        let override_hash = project_link.and_then(|pl| pl.mcp_override_hash(server_name));
        Self::build_effective(
            server_name,
            cfg,
            default_idle_timeout_secs,
            env_overrides,
            args_override,
            override_hash.as_deref(),
            project_link,
        )
    }

    /// Applies `${VAR}` expansion from `project_link.env_vars` across `env`, `url`, `headers`, and `cwd`,
    /// resolving any secret-manager URIs (`op://`, `bw://`, `vault://`, `keyring://`).
    pub fn apply_project_env(&mut self, project_link: &ProjectLink) {
        for v in self.env.values_mut() {
            *v = maybe_resolve_secret_uri(&project_link.expand_env_vars(v));
        }
        if let Some(url) = self.url.as_mut() {
            *url = maybe_resolve_secret_uri(&project_link.expand_env_vars(url));
        }
        for v in self.headers.values_mut() {
            *v = maybe_resolve_secret_uri(&project_link.expand_env_vars(v));
        }
        if let Some(cwd) = self.cwd.as_mut() {
            *cwd = project_link.expand_env_vars(cwd);
        }
    }

    fn build_effective(
        server_name: &str,
        cfg: &McpServerConfig,
        default_idle_timeout_secs: u64,
        env_overrides: Option<&HashMap<String, String>>,
        args_override: Option<&[String]>,
        override_hash: Option<&str>,
        project_link: Option<&ProjectLink>,
    ) -> Self {
        let expand = |val: &str| -> String {
            match project_link {
                Some(pl) => maybe_resolve_secret_uri(&pl.expand_env_vars(val)),
                None => expand_env_vars(val),
            }
        };

        let mut env: HashMap<String, String> = cfg
            .env
            .iter()
            .map(|(k, v)| (k.clone(), expand(v)))
            .collect();
        if let Some(overrides) = env_overrides {
            for (k, v) in overrides {
                env.insert(k.clone(), expand(v));
            }
        }

        let args = args_override
            .map(|a| a.to_vec())
            .unwrap_or_else(|| cfg.args.clone());

        let pool_key = match override_hash {
            Some(hash) if !hash.is_empty() => format!("{server_name}@{hash}"),
            _ => server_name.to_string(),
        };

        let idle_timeout =
            Duration::from_secs(cfg.idle_timeout_secs.unwrap_or(default_idle_timeout_secs));
        let init_timeout =
            Duration::from_secs(cfg.init_timeout_secs.unwrap_or(DEFAULT_INIT_TIMEOUT_SECS));
        let call_timeout =
            Duration::from_secs(cfg.call_timeout_secs.unwrap_or(DEFAULT_CALL_TIMEOUT_SECS));
        let max_restarts = cfg.max_restarts.unwrap_or(DEFAULT_MAX_RESTARTS);
        let circuit_breaker_threshold = cfg
            .circuit_breaker_threshold
            .unwrap_or(DEFAULT_CIRCUIT_BREAKER_THRESHOLD);
        let circuit_breaker_cooldown = Duration::from_secs(
            cfg.circuit_breaker_cooldown_secs
                .unwrap_or(DEFAULT_CIRCUIT_BREAKER_COOLDOWN_SECS),
        );
        let healthcheck_interval = cfg
            .healthcheck_interval_secs
            .filter(|&secs| secs > 0)
            .map(Duration::from_secs);
        let url = cfg.url.as_deref().map(expand);
        let headers = cfg
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), expand(v)))
            .collect();
        let cwd = cfg.cwd.as_deref().map(expand);
        let max_inflight = cfg.max_inflight.filter(|&n| n > 0);

        Self {
            pool_key,
            server_name: server_name.to_string(),
            transport: cfg.effective_transport().to_string(),
            command: cfg.command.clone(),
            args,
            env,
            url,
            headers,
            idle_timeout,
            init_timeout,
            call_timeout,
            max_restarts,
            circuit_breaker_threshold,
            circuit_breaker_cooldown,
            healthcheck_interval,
            cwd,
            env_clear: cfg.env_clear,
            max_inflight,
            sandbox: cfg.sandbox.clone(),
            runner: cfg.runner.clone(),
        }
    }

    /// Returns the logical server name, falling back to the prefix of `pool_key` before `@`.
    pub fn effective_server_name(&self) -> &str {
        if !self.server_name.is_empty() {
            &self.server_name
        } else {
            self.pool_key.split('@').next().unwrap_or(&self.pool_key)
        }
    }
}

/// Circuit breaker state for a managed MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    Closed,
    Open { opened_at: Instant },
    HalfOpen,
}

#[derive(Debug)]
struct CircuitBreaker {
    state: CircuitState,
    consecutive_failures: u32,
    threshold: u32,
    cooldown: Duration,
    half_open_probe_in_flight: bool,
}

impl CircuitBreaker {
    fn new(threshold: u32, cooldown: Duration) -> Self {
        Self {
            state: CircuitState::Closed,
            consecutive_failures: 0,
            threshold,
            cooldown,
            half_open_probe_in_flight: false,
        }
    }

    fn effective_state(&self) -> CircuitState {
        match self.state {
            CircuitState::Open { opened_at } if opened_at.elapsed() >= self.cooldown => {
                CircuitState::HalfOpen
            }
            other => other,
        }
    }

    fn state_label(&self) -> &'static str {
        match self.effective_state() {
            CircuitState::Closed => "closed",
            CircuitState::Open { .. } => "open",
            CircuitState::HalfOpen => "half_open",
        }
    }

    fn before_attempt(&mut self, server_name: &str) -> anyhow::Result<()> {
        match self.state {
            CircuitState::Closed => Ok(()),
            CircuitState::Open { opened_at } => {
                let elapsed = opened_at.elapsed();
                if elapsed < self.cooldown {
                    let remaining = (self.cooldown - elapsed).as_secs_f64();
                    anyhow::bail!(
                        "circuit breaker is open for MCP server '{server_name}' ({remaining:.1}s cooldown remaining)"
                    );
                }
                self.state = CircuitState::HalfOpen;
                self.half_open_probe_in_flight = true;
                Ok(())
            }
            CircuitState::HalfOpen => {
                if self.half_open_probe_in_flight {
                    anyhow::bail!(
                        "circuit breaker is half-open for MCP server '{server_name}' (probe already in flight)"
                    );
                }
                self.half_open_probe_in_flight = true;
                Ok(())
            }
        }
    }

    fn record_success(&mut self) {
        self.state = CircuitState::Closed;
        self.consecutive_failures = 0;
        self.half_open_probe_in_flight = false;
    }

    fn record_failure(&mut self) {
        self.half_open_probe_in_flight = false;
        match self.state {
            CircuitState::HalfOpen => {
                self.state = CircuitState::Open {
                    opened_at: Instant::now(),
                };
            }
            CircuitState::Closed => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.threshold > 0 && self.consecutive_failures >= self.threshold {
                    self.state = CircuitState::Open {
                        opened_at: Instant::now(),
                    };
                }
            }
            CircuitState::Open { .. } => {
                self.state = CircuitState::Open {
                    opened_at: Instant::now(),
                };
            }
        }
    }
}

/// Runtime status snapshot for a server tracked by `McpPool`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServerStatusSnapshot {
    pub name: String,
    pub transport: String,
    pub active: bool,
    pub uptime_secs: u64,
    pub call_count: u64,
    pub restart_count: u32,
    pub circuit_state: String,
}

enum McpBackend {
    Stdio(Arc<ChildProcess>),
    Http(Arc<HttpMcpClient>),
}

impl McpBackend {
    fn is_alive(&self) -> bool {
        match self {
            Self::Stdio(c) => c.is_alive(),
            Self::Http(h) => h.is_alive(),
        }
    }

    fn is_stdio(&self) -> bool {
        matches!(self, Self::Stdio(_))
    }

    fn idle_duration(&self) -> Duration {
        match self {
            Self::Stdio(c) => c.idle_duration(),
            Self::Http(h) => h.idle_duration(),
        }
    }

    fn started_at(&self) -> Instant {
        match self {
            Self::Stdio(c) => c.started_at(),
            Self::Http(h) => h.started_at(),
        }
    }

    fn recent_stderr(&self) -> Vec<String> {
        match self {
            Self::Stdio(c) => c.recent_stderr(),
            Self::Http(_) => Vec::new(),
        }
    }

    fn supports_resources(&self) -> bool {
        match self {
            Self::Stdio(c) => c.supports_resources(),
            Self::Http(h) => h.supports_resources(),
        }
    }

    fn supports_prompts(&self) -> bool {
        match self {
            Self::Stdio(c) => c.supports_prompts(),
            Self::Http(h) => h.supports_prompts(),
        }
    }

    async fn list_tools(&self) -> anyhow::Result<Vec<Tool>> {
        match self {
            Self::Stdio(c) => c.list_tools().await,
            Self::Http(h) => h.list_tools().await,
        }
    }

    async fn list_resources(&self) -> anyhow::Result<Vec<Resource>> {
        match self {
            Self::Stdio(c) => c.list_resources().await,
            Self::Http(h) => h.list_resources().await,
        }
    }

    async fn read_resource(&self, uri: &str) -> anyhow::Result<ReadResourceResult> {
        match self {
            Self::Stdio(c) => c.read_resource(uri).await,
            Self::Http(h) => h.read_resource(uri).await,
        }
    }

    async fn list_prompts(&self) -> anyhow::Result<Vec<Prompt>> {
        match self {
            Self::Stdio(c) => c.list_prompts().await,
            Self::Http(h) => h.list_prompts().await,
        }
    }

    async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<BTreeMap<String, String>>,
    ) -> anyhow::Result<GetPromptResult> {
        match self {
            Self::Stdio(c) => c.get_prompt(name, arguments).await,
            Self::Http(h) => h.get_prompt(name, arguments).await,
        }
    }

    async fn call_tool(&self, name: &str, arguments: Value) -> anyhow::Result<CallToolResult> {
        match self {
            Self::Stdio(c) => c.call_tool(name, arguments).await,
            Self::Http(h) => h.call_tool(name, arguments).await,
        }
    }

    async fn call_tool_with_timeout(
        &self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> anyhow::Result<CallToolResult> {
        match self {
            Self::Stdio(c) => c.call_tool_with_timeout(name, arguments, timeout).await,
            Self::Http(h) => h.call_tool_with_timeout(name, arguments, timeout).await,
        }
    }

    async fn ping(&self) -> anyhow::Result<()> {
        match self {
            Self::Stdio(c) => c.ping().await,
            Self::Http(h) => h.ping().await,
        }
    }

    async fn ping_healthcheck(&self, timeout: Duration) -> anyhow::Result<()> {
        match self {
            Self::Stdio(c) => c.ping_healthcheck(timeout).await,
            Self::Http(h) => h.ping_healthcheck(timeout).await,
        }
    }

    async fn shutdown(&self) {
        match self {
            Self::Stdio(c) => c.shutdown().await,
            Self::Http(h) => h.shutdown().await,
        }
    }
}

/// Unified client handle returned by `McpPool::get_or_spawn` supporting both Stdio and HTTP/SSE
/// backends transparently, with circuit breaker tracking and stdio auto-restart.
pub struct McpClient {
    backend: StdMutex<Arc<McpBackend>>,
    entry: Weak<PoolEntry>,
    cfg: EffectiveServerConfig,
    cached_tools: Weak<DashMap<String, Vec<Tool>>>,
}

impl McpClient {
    fn current_backend(&self) -> Arc<McpBackend> {
        self.backend
            .lock()
            .map(|g| Arc::clone(&*g))
            .unwrap_or_else(|p| Arc::clone(&*p.into_inner()))
    }

    fn replace_backend(&self, next: Arc<McpBackend>) {
        if let Ok(mut guard) = self.backend.lock() {
            *guard = next;
        }
    }

    /// Returns `true` if the underlying transport is alive.
    pub fn is_alive(&self) -> bool {
        self.current_backend().is_alive()
    }

    /// Returns how long this client has been idle since its last MCP activity.
    pub fn idle_duration(&self) -> Duration {
        self.current_backend().idle_duration()
    }

    /// Returns the `Instant` when the current backend instance was started.
    pub fn started_at(&self) -> Instant {
        self.current_backend().started_at()
    }

    /// Returns recent stderr lines if backed by a stdio child process, or empty for HTTP/SSE.
    pub fn recent_stderr(&self) -> Vec<String> {
        self.current_backend().recent_stderr()
    }

    /// Returns `true` if the server advertised `resources` capability during `initialize`.
    pub fn supports_resources(&self) -> bool {
        self.current_backend().supports_resources()
    }

    /// Returns `true` if the server advertised `prompts` capability during `initialize`.
    pub fn supports_prompts(&self) -> bool {
        self.current_backend().supports_prompts()
    }

    /// Lists all tools exposed by the server.
    pub async fn list_tools(&self) -> anyhow::Result<Vec<Tool>> {
        self.current_backend().list_tools().await
    }

    /// Lists all resources exposed by the server via `resources/list`.
    pub async fn list_resources(&self) -> anyhow::Result<Vec<Resource>> {
        self.current_backend().list_resources().await
    }

    /// Reads a resource by URI via `resources/read`.
    pub async fn read_resource(&self, uri: &str) -> anyhow::Result<ReadResourceResult> {
        self.current_backend().read_resource(uri).await
    }

    /// Lists all prompts exposed by the server via `prompts/list`.
    pub async fn list_prompts(&self) -> anyhow::Result<Vec<Prompt>> {
        self.current_backend().list_prompts().await
    }

    /// Fetches a rendered prompt via `prompts/get`.
    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<BTreeMap<String, String>>,
    ) -> anyhow::Result<GetPromptResult> {
        self.current_backend().get_prompt(name, arguments).await
    }

    /// Sends a JSON-RPC `ping` request.
    pub async fn ping(&self) -> anyhow::Result<()> {
        self.current_backend().ping().await
    }

    pub(crate) async fn ping_healthcheck(&self, timeout: Duration) -> anyhow::Result<()> {
        self.current_backend().ping_healthcheck(timeout).await
    }

    /// Invokes an MCP tool via `tools/call` with circuit breaker tracking and stdio auto-restart.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> anyhow::Result<CallToolResult> {
        self.call_tool_inner(name, arguments, None, false).await
    }

    /// Invokes an MCP tool via `tools/call` with an explicit timeout.
    pub async fn call_tool_with_timeout(
        &self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> anyhow::Result<CallToolResult> {
        self.call_tool_inner(name, arguments, Some(timeout), false)
            .await
    }

    async fn call_tool_inner(
        &self,
        name: &str,
        arguments: Value,
        timeout_override: Option<Duration>,
        skip_before_check: bool,
    ) -> anyhow::Result<CallToolResult> {
        let entry = self.entry.upgrade();
        let inflight_sem = entry.as_ref().and_then(|e| e.inflight_semaphore());
        let _inflight_permit = match inflight_sem {
            Some(ref sem) => Some(sem.acquire().await.map_err(|_| {
                anyhow::anyhow!("inflight semaphore closed for '{}'", self.cfg.pool_key)
            })?),
            None => None,
        };

        if let Some(ref e) = entry {
            e.call_count.fetch_add(1, Ordering::Relaxed);
            if !skip_before_check {
                if let Ok(mut cb) = e.circuit.lock() {
                    cb.before_attempt(&self.cfg.pool_key)?;
                }
            }
        }

        let res = self
            .execute_with_auto_restart(name, arguments, timeout_override, entry.as_ref())
            .await;

        if let Some(ref e) = entry {
            match &res {
                Ok(_) => {
                    if let Ok(mut cb) = e.circuit.lock() {
                        cb.record_success();
                    }
                }
                Err(err) => {
                    if is_circuit_failure(err) {
                        if let Ok(mut cb) = e.circuit.lock() {
                            cb.record_failure();
                        }
                    } else if let Ok(mut cb) = e.circuit.lock() {
                        // Reset half-open probe flag on non-health application errors.
                        if matches!(cb.state, CircuitState::HalfOpen) {
                            cb.record_success();
                        }
                    }
                }
            }
        }

        res
    }

    async fn execute_with_auto_restart(
        &self,
        name: &str,
        arguments: Value,
        timeout_override: Option<Duration>,
        entry: Option<&Arc<PoolEntry>>,
    ) -> anyhow::Result<CallToolResult> {
        let mut backend = self.current_backend();
        let first_res = match timeout_override {
            Some(t) => {
                backend
                    .call_tool_with_timeout(name, arguments.clone(), t)
                    .await
            }
            None => backend.call_tool(name, arguments.clone()).await,
        };

        let mut last_err = match first_res {
            Ok(ok) => return Ok(ok),
            Err(err) => err,
        };

        if !backend.is_stdio()
            || self.cfg.max_restarts == 0
            || !is_unexpected_stdio_death(&backend, &last_err)
        {
            return Err(last_err);
        }

        for attempt in 1..=self.cfg.max_restarts {
            if let Some(e) = entry {
                if e.deactivated.load(Ordering::Acquire) {
                    return Err(last_err);
                }
            }

            let backoff = restart_backoff(attempt);
            tracing::warn!(
                pool_key = %self.cfg.pool_key,
                attempt,
                max_restarts = self.cfg.max_restarts,
                backoff_ms = backoff.as_millis() as u64,
                error = %last_err,
                "stdio MCP child died unexpectedly during call; restarting with backoff"
            );
            tokio::time::sleep(backoff).await;

            if let Some(e) = entry {
                if e.deactivated.load(Ordering::Acquire) {
                    return Err(last_err);
                }
                e.restart_count.fetch_add(1, Ordering::Relaxed);
            }

            backend.shutdown().await;
            if let Some(cache) = self.cached_tools.upgrade() {
                cache.remove(&self.cfg.pool_key);
            }

            let fresh = match spawn_and_init_backend(&self.cfg).await {
                Ok(b) => Arc::new(b),
                Err(spawn_err) => {
                    last_err = spawn_err;
                    continue;
                }
            };

            self.replace_backend(Arc::clone(&fresh));
            backend = fresh;

            let retry_res = match timeout_override {
                Some(t) => {
                    backend
                        .call_tool_with_timeout(name, arguments.clone(), t)
                        .await
                }
                None => backend.call_tool(name, arguments.clone()).await,
            };

            match retry_res {
                Ok(ok) => return Ok(ok),
                Err(err) => {
                    last_err = err;
                    if !is_unexpected_stdio_death(&backend, &last_err) {
                        return Err(last_err);
                    }
                }
            }
        }

        Err(last_err)
    }

    /// Gracefully shuts down the underlying transport.
    pub async fn shutdown(&self) {
        self.current_backend().shutdown().await;
    }
}

pub(crate) struct PoolEntry {
    pool_key: String,
    server_name: String,
    transport: String,
    client: AsyncMutex<Option<Arc<McpClient>>>,
    idle_timeout: Duration,
    healthcheck_interval: Option<Duration>,
    last_healthcheck: StdMutex<Instant>,
    call_count: AtomicU64,
    restart_count: AtomicU32,
    deactivated: AtomicBool,
    circuit: StdMutex<CircuitBreaker>,
    inflight_sem: StdMutex<Option<(usize, Arc<Semaphore>)>>,
}

impl PoolEntry {
    fn inflight_semaphore(&self) -> Option<Arc<Semaphore>> {
        self.inflight_sem
            .lock()
            .map(|g| g.as_ref().map(|(_, sem)| Arc::clone(sem)))
            .unwrap_or_else(|p| p.into_inner().as_ref().map(|(_, sem)| Arc::clone(sem)))
    }

    fn sync_inflight_limit(&self, max_inflight: Option<usize>) {
        if let Ok(mut guard) = self.inflight_sem.lock() {
            match max_inflight.filter(|&n| n > 0) {
                Some(limit) => {
                    let needs_replace =
                        guard.as_ref().map(|(cur, _)| *cur != limit).unwrap_or(true);
                    if needs_replace {
                        *guard = Some((limit, Arc::new(Semaphore::new(limit))));
                    }
                }
                None => {
                    *guard = None;
                }
            }
        }
    }
}

pub(crate) struct ReaperCandidate {
    pub pool_key: String,
    pub idle_duration: Duration,
    pub idle_timeout: Duration,
    pub healthcheck_interval: Option<Duration>,
    pub since_last_healthcheck: Duration,
    pub client: Arc<McpClient>,
}

/// Manages active downstream MCP servers (both stdio and HTTP/SSE) with singleflight spawn
/// protection, circuit breakers, auto-restart, keep-alive, and cached tool schemas.
pub struct McpPool {
    entries: DashMap<String, Arc<PoolEntry>>,
    pub cached_tools: Arc<DashMap<String, Vec<Tool>>>,
}

impl McpPool {
    /// Creates an empty `McpPool`.
    pub fn new() -> Self {
        Self {
            entries: DashMap::new(),
            cached_tools: Arc::new(DashMap::new()),
        }
    }

    /// Returns an existing initialized client for `cfg.pool_key`, or spawns/connects and
    /// initializes one under per-key singleflight locking so concurrent callers share a single
    /// initialization. Enforces per-server circuit breaker state.
    pub async fn get_or_spawn(
        &self,
        cfg: &EffectiveServerConfig,
    ) -> anyhow::Result<Arc<McpClient>> {
        self.get_or_spawn_inner(cfg, true).await
    }

    async fn get_or_spawn_inner(
        &self,
        cfg: &EffectiveServerConfig,
        close_half_open_on_init: bool,
    ) -> anyhow::Result<Arc<McpClient>> {
        loop {
            let entry = self
                .entries
                .entry(cfg.pool_key.clone())
                .or_insert_with(|| {
                    Arc::new(PoolEntry {
                        pool_key: cfg.pool_key.clone(),
                        server_name: cfg.effective_server_name().to_string(),
                        transport: cfg.transport.clone(),
                        client: AsyncMutex::new(None),
                        idle_timeout: cfg.idle_timeout,
                        healthcheck_interval: cfg.healthcheck_interval,
                        last_healthcheck: StdMutex::new(Instant::now()),
                        call_count: AtomicU64::new(0),
                        restart_count: AtomicU32::new(0),
                        deactivated: AtomicBool::new(false),
                        circuit: StdMutex::new(CircuitBreaker::new(
                            cfg.circuit_breaker_threshold,
                            cfg.circuit_breaker_cooldown,
                        )),
                        inflight_sem: StdMutex::new(
                            cfg.max_inflight
                                .filter(|&n| n > 0)
                                .map(|n| (n, Arc::new(Semaphore::new(n)))),
                        ),
                    })
                })
                .clone();

            entry.sync_inflight_limit(cfg.max_inflight);

            {
                let mut cb = entry.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.threshold = cfg.circuit_breaker_threshold;
                cb.cooldown = cfg.circuit_breaker_cooldown;
                cb.before_attempt(&cfg.pool_key)?;
            }

            let mut guard = entry.client.lock().await;

            // Ensure this entry was not removed by shutdown while we awaited the lock.
            let still_registered = self
                .entries
                .get(&cfg.pool_key)
                .map(|current| Arc::ptr_eq(current.value(), &entry))
                .unwrap_or(false);
            if !still_registered {
                if let Ok(mut cb) = entry.circuit.lock() {
                    cb.half_open_probe_in_flight = false;
                }
                drop(guard);
                continue;
            }

            if let Some(existing) = guard.as_ref() {
                if existing.is_alive() {
                    if close_half_open_on_init {
                        if let Ok(mut cb) = entry.circuit.lock() {
                            if matches!(cb.state, CircuitState::HalfOpen) {
                                cb.record_success();
                            }
                        }
                    }
                    return Ok(Arc::clone(existing));
                }
                // Previous instance exited; discard it and stale cached tools before respawning.
                guard.take();
                self.cached_tools.remove(&cfg.pool_key);
            }

            entry.deactivated.store(false, Ordering::Release);
            let backend = match spawn_and_init_backend(cfg).await {
                Ok(b) => b,
                Err(err) => {
                    if let Ok(mut cb) = entry.circuit.lock() {
                        cb.record_failure();
                    }
                    return Err(err);
                }
            };

            // Re-check registration in case shutdown_all/remove_and_shutdown ran during initialize.
            let still_registered = self
                .entries
                .get(&cfg.pool_key)
                .map(|current| Arc::ptr_eq(current.value(), &entry))
                .unwrap_or(false);
            if !still_registered {
                if let Ok(mut cb) = entry.circuit.lock() {
                    cb.half_open_probe_in_flight = false;
                }
                drop(guard);
                backend.shutdown().await;
                anyhow::bail!(
                    "MCP server '{}' was shut down during initialization",
                    cfg.pool_key
                );
            }

            if let Ok(mut lh) = entry.last_healthcheck.lock() {
                *lh = Instant::now();
            }
            if close_half_open_on_init {
                if let Ok(mut cb) = entry.circuit.lock() {
                    cb.record_success();
                }
            }

            let client = Arc::new(McpClient {
                backend: StdMutex::new(Arc::new(backend)),
                entry: Arc::downgrade(&entry),
                cfg: cfg.clone(),
                cached_tools: Arc::downgrade(&self.cached_tools),
            });

            *guard = Some(Arc::clone(&client));
            return Ok(client);
        }
    }

    /// Invokes a tool on `cfg.pool_key`, handling circuit breaking, lazy spawning, and stdio
    /// auto-restart with exponential backoff.
    pub async fn call_tool(
        &self,
        cfg: &EffectiveServerConfig,
        name: &str,
        arguments: Value,
    ) -> anyhow::Result<CallToolResult> {
        let client = self.get_or_spawn_inner(cfg, false).await?;
        client.call_tool_inner(name, arguments, None, true).await
    }

    /// Pre-warms all MCP servers configured with `eager = true` concurrently.
    pub async fn warm_eager_servers(
        &self,
        config: &Config,
        project_link: Option<&ProjectLink>,
    ) -> Vec<(String, Result<(), String>)> {
        let mut eager_names: Vec<String> = config
            .mcp_servers
            .iter()
            .filter(|(_, srv)| srv.eager)
            .map(|(name, _)| name.clone())
            .collect();
        eager_names.sort();

        let futs = eager_names.into_iter().map(|name| {
            let server_cfg = &config.mcp_servers[&name];
            let eff = EffectiveServerConfig::from_server_config_with_project_link(
                &name,
                server_cfg,
                config.general.default_idle_timeout_secs,
                project_link,
            );
            async move {
                let res = self
                    .get_or_spawn(&eff)
                    .await
                    .map(|_| ())
                    .map_err(|e| format!("{e:#}"));
                (name, res)
            }
        });

        join_all(futs).await
    }

    /// Returns `(pool_key, idle_duration)` for all currently active servers.
    pub fn list_active(&self) -> Vec<(String, Duration)> {
        self.active_snapshot()
            .into_iter()
            .map(|(key, idle, _)| (key, idle))
            .collect()
    }

    /// Returns `(pool_key, idle_duration, idle_timeout)` for all currently active servers.
    pub(crate) fn active_snapshot(&self) -> Vec<(String, Duration, Duration)> {
        let mut out = Vec::new();
        for item in self.entries.iter() {
            let key = item.key();
            let entry = item.value();
            if let Ok(guard) = entry.client.try_lock() {
                if let Some(client) = guard.as_ref() {
                    if client.is_alive() {
                        out.push((key.clone(), client.idle_duration(), entry.idle_timeout));
                    }
                }
            }
        }
        out
    }

    pub(crate) fn reaper_candidates(&self) -> Vec<ReaperCandidate> {
        let mut out = Vec::new();
        for item in self.entries.iter() {
            let entry = item.value();
            if let Ok(guard) = entry.client.try_lock() {
                if let Some(client) = guard.as_ref() {
                    if client.is_alive() {
                        let since_last_healthcheck = entry
                            .last_healthcheck
                            .lock()
                            .map(|t| t.elapsed())
                            .unwrap_or_else(|p| p.into_inner().elapsed());
                        out.push(ReaperCandidate {
                            pool_key: entry.pool_key.clone(),
                            idle_duration: client.idle_duration(),
                            idle_timeout: entry.idle_timeout,
                            healthcheck_interval: entry.healthcheck_interval,
                            since_last_healthcheck,
                            client: Arc::clone(client),
                        });
                    }
                }
            }
        }
        out
    }

    pub(crate) fn mark_healthcheck_ran(&self, pool_key: &str) {
        if let Some(entry) = self.entries.get(pool_key) {
            if let Ok(mut guard) = entry.last_healthcheck.lock() {
                *guard = Instant::now();
            }
        }
    }

    /// Returns cached tools for `pool_key`, or queries `tools/list` from the server and caches them.
    pub async fn get_or_fetch_tools(
        &self,
        cfg: &EffectiveServerConfig,
    ) -> anyhow::Result<Vec<Tool>> {
        if let Some(tools) = self.cached_tools.get(&cfg.pool_key) {
            return Ok(tools.value().clone());
        }
        let client = self.get_or_spawn_inner(cfg, false).await?;
        let res = client.list_tools().await;
        if let Some(entry) = self.entries.get(&cfg.pool_key) {
            match &res {
                Ok(_) => {
                    if let Ok(mut cb) = entry.circuit.lock() {
                        cb.record_success();
                    }
                }
                Err(err) => {
                    if is_circuit_failure(err) {
                        if let Ok(mut cb) = entry.circuit.lock() {
                            cb.record_failure();
                        }
                    }
                }
            }
        }
        let tools = res?;
        self.cached_tools
            .insert(cfg.pool_key.clone(), tools.clone());
        Ok(tools)
    }

    async fn active_clients(&self) -> Vec<(String, String, Arc<McpClient>)> {
        let entries: Vec<Arc<PoolEntry>> =
            self.entries.iter().map(|e| Arc::clone(e.value())).collect();
        let mut out = Vec::new();
        for entry in entries {
            let guard = entry.client.lock().await;
            if let Some(client) = guard.as_ref() {
                if client.is_alive() {
                    out.push((
                        entry.pool_key.clone(),
                        entry.server_name.clone(),
                        Arc::clone(client),
                    ));
                }
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Lists resources from all currently active MCP servers that support the `resources`
    /// capability, skipping servers that do not support resources or return an error.
    pub async fn list_active_resources(&self) -> Vec<(String, Vec<Resource>)> {
        let clients = self.active_clients().await;
        let futs = clients
            .into_iter()
            .filter(|(_, _, client)| client.supports_resources())
            .map(|(key, _, client)| async move {
                match client.list_resources().await {
                    Ok(resources) => Some((key, resources)),
                    Err(err) => {
                        tracing::debug!(
                            pool_key = %key,
                            error = %err,
                            "skipping active server on resources/list failure"
                        );
                        None
                    }
                }
            });
        join_all(futs).await.into_iter().flatten().collect()
    }

    /// Reads an MCP resource by URI from `server_name` (or searches active resource-capable
    /// servers if `server_name` is empty).
    pub async fn read_resource(
        &self,
        server_name: &str,
        uri: &str,
    ) -> anyhow::Result<ReadResourceResult> {
        let clients = self.active_clients().await;
        if !server_name.trim().is_empty() {
            let (_, _, client) = clients
                .into_iter()
                .find(|(key, srv, _)| key == server_name || srv == server_name)
                .with_context(|| format!("MCP server '{server_name}' is not active"))?;
            return client.read_resource(uri).await;
        }

        for (key, _, client) in clients
            .into_iter()
            .filter(|(_, _, c)| c.supports_resources())
        {
            if let Ok(resources) = client.list_resources().await {
                if resources.iter().any(|r| r.uri == uri) {
                    return client.read_resource(uri).await;
                }
            }
            if let Ok(res) = client.read_resource(uri).await {
                return Ok(res);
            }
            tracing::debug!(pool_key = %key, uri = %uri, "resource not found on active server");
        }
        anyhow::bail!("resource '{uri}' not found on any active MCP server")
    }

    /// Lists prompts from all currently active MCP servers that support the `prompts`
    /// capability, skipping servers that do not support prompts or return an error.
    pub async fn list_active_prompts(&self) -> Vec<(String, Vec<Prompt>)> {
        let clients = self.active_clients().await;
        let futs = clients
            .into_iter()
            .filter(|(_, _, client)| client.supports_prompts())
            .map(|(key, _, client)| async move {
                match client.list_prompts().await {
                    Ok(prompts) => Some((key, prompts)),
                    Err(err) => {
                        tracing::debug!(
                            pool_key = %key,
                            error = %err,
                            "skipping active server on prompts/list failure"
                        );
                        None
                    }
                }
            });
        join_all(futs).await.into_iter().flatten().collect()
    }

    /// Fetches a rendered prompt from `server_name` (or searches active prompt-capable
    /// servers if `server_name` is empty).
    pub async fn get_prompt(
        &self,
        server_name: &str,
        prompt_name: &str,
        arguments: Option<BTreeMap<String, String>>,
    ) -> anyhow::Result<GetPromptResult> {
        let clients = self.active_clients().await;
        if !server_name.trim().is_empty() {
            let (_, _, client) = clients
                .into_iter()
                .find(|(key, srv, _)| key == server_name || srv == server_name)
                .with_context(|| format!("MCP server '{server_name}' is not active"))?;
            return client.get_prompt(prompt_name, arguments).await;
        }

        for (key, _, client) in clients.into_iter().filter(|(_, _, c)| c.supports_prompts()) {
            if let Ok(prompts) = client.list_prompts().await {
                if prompts.iter().any(|p| p.name == prompt_name) {
                    return client.get_prompt(prompt_name, arguments).await;
                }
            }
            tracing::debug!(pool_key = %key, prompt = %prompt_name, "prompt not found on active server");
        }
        anyhow::bail!("prompt '{prompt_name}' not found on any active MCP server")
    }

    /// Shuts down matching active server(s) immediately (by `server_name` or `pool_key`).
    /// Returns `Ok(true)` if any matching server was active.
    pub async fn deactivate(&self, server_name: &str) -> anyhow::Result<bool> {
        let matching_keys: Vec<String> = self
            .entries
            .iter()
            .filter(|item| {
                let entry = item.value();
                entry.pool_key == server_name || entry.server_name == server_name
            })
            .map(|item| item.key().clone())
            .collect();

        let mut any_active = false;
        for key in matching_keys {
            self.cached_tools.remove(&key);
            if let Some(entry_ref) = self.entries.get(&key) {
                let entry = Arc::clone(entry_ref.value());
                drop(entry_ref);
                entry.deactivated.store(true, Ordering::Release);
                let mut guard = entry.client.lock().await;
                if let Some(client) = guard.take() {
                    if client.is_alive() {
                        any_active = true;
                    }
                    client.shutdown().await;
                }
            }
        }
        Ok(any_active)
    }

    /// Returns a sorted status snapshot of all servers tracked in the pool.
    pub async fn status_snapshot(&self) -> Vec<ServerStatusSnapshot> {
        let entries: Vec<Arc<PoolEntry>> =
            self.entries.iter().map(|e| Arc::clone(e.value())).collect();
        let mut out = Vec::with_capacity(entries.len());

        for entry in entries {
            let client_opt = {
                let guard = entry.client.lock().await;
                guard.clone()
            };
            let (active, uptime_secs) = match client_opt {
                Some(c) if c.is_alive() => (true, c.started_at().elapsed().as_secs()),
                _ => (false, 0),
            };
            let circuit_state = entry
                .circuit
                .lock()
                .map(|cb| cb.state_label().to_string())
                .unwrap_or_else(|p| p.into_inner().state_label().to_string());

            out.push(ServerStatusSnapshot {
                name: entry.pool_key.clone(),
                transport: entry.transport.clone(),
                active,
                uptime_secs,
                call_count: entry.call_count.load(Ordering::Relaxed),
                restart_count: entry.restart_count.load(Ordering::Relaxed),
                circuit_state,
            });
        }

        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Shuts down an unhealthy/deadlocked server while preserving its entry & circuit breaker state.
    pub(crate) async fn evict_unhealthy(&self, pool_key: &str) {
        self.cached_tools.remove(pool_key);
        if let Some(entry_ref) = self.entries.get(pool_key) {
            let entry = Arc::clone(entry_ref.value());
            drop(entry_ref);
            let mut guard = entry.client.lock().await;
            if let Some(client) = guard.take() {
                client.shutdown().await;
            }
            if let Ok(mut cb) = entry.circuit.lock() {
                cb.record_failure();
            };
        }
    }

    /// Removes `pool_key` from the pool and shuts down its active server if running.
    pub async fn remove_and_shutdown(&self, pool_key: &str) {
        self.cached_tools.remove(pool_key);
        if let Some((_, entry)) = self.entries.remove(pool_key) {
            entry.deactivated.store(true, Ordering::Release);
            let mut guard = entry.client.lock().await;
            if let Some(client) = guard.take() {
                client.shutdown().await;
            }
        }
    }

    /// Removes and shuts down all active MCP server instances concurrently.
    pub async fn shutdown_all(&self) {
        let keys: Vec<String> = self.entries.iter().map(|e| e.key().clone()).collect();
        let mut join_handles = Vec::with_capacity(keys.len());

        for key in keys {
            self.cached_tools.remove(&key);
            if let Some((_, entry)) = self.entries.remove(&key) {
                entry.deactivated.store(true, Ordering::Release);
                join_handles.push(tokio::spawn(async move {
                    let mut guard = entry.client.lock().await;
                    if let Some(client) = guard.take() {
                        client.shutdown().await;
                    }
                }));
            }
        }

        for jh in join_handles {
            let _ = jh.await;
        }
        self.cached_tools.clear();
    }
}

impl Default for McpPool {
    fn default() -> Self {
        Self::new()
    }
}

async fn spawn_and_init_backend(cfg: &EffectiveServerConfig) -> anyhow::Result<McpBackend> {
    match cfg.transport.as_str() {
        "stdio" => {
            if cfg.command.trim().is_empty() {
                anyhow::bail!(
                    "MCP server '{}' uses 'stdio' transport but has no command configured",
                    cfg.pool_key
                );
            }
            let cwd_path: Option<PathBuf> = cfg.cwd.as_deref().map(expand_tilde);
            let (command, args) = resolve_stdio_command(cfg);
            let child = Arc::new(ChildProcess::spawn_with_options(
                &command,
                &args,
                &cfg.env,
                cfg.init_timeout,
                cfg.call_timeout,
                cwd_path.as_deref(),
                cfg.env_clear,
            )?);
            if let Err(err) = child.initialize().await {
                child.shutdown().await;
                return Err(err);
            }
            child.touch();
            Ok(McpBackend::Stdio(child))
        }
        "http" | "sse" => {
            let kind = if cfg.transport == "sse" {
                HttpTransport::Sse
            } else {
                HttpTransport::StreamableHttp
            };
            let url = cfg
                .url
                .as_deref()
                .filter(|u| !u.trim().is_empty())
                .with_context(|| {
                    format!(
                        "MCP server '{}' uses '{}' transport but has no url configured",
                        cfg.pool_key, cfg.transport
                    )
                })?;
            let http = Arc::new(HttpMcpClient::with_timeouts(
                url,
                kind,
                &cfg.headers,
                cfg.init_timeout,
                cfg.call_timeout,
            )?);
            if let Err(err) = http.initialize().await {
                http.shutdown().await;
                return Err(err);
            }
            http.touch();
            Ok(McpBackend::Http(http))
        }
        other => {
            anyhow::bail!(
                "unsupported MCP transport '{}' for server '{}'",
                other,
                cfg.pool_key
            );
        }
    }
}

fn resolve_stdio_command(cfg: &EffectiveServerConfig) -> (String, Vec<String>) {
    let mut command = cfg.command.clone();
    let mut args = cfg.args.clone();

    if let Some(ref runner) = cfg.runner {
        if runner.kind == RunnerKind::Native && !runner.fallback_commands.is_empty() {
            command = resolve_binary_with_fallback(&command, &runner.fallback_commands);
        }
        let (runner_cmd, runner_args) = build_runner_command(&command, &args, &cfg.env, runner);
        command = runner_cmd;
        args = runner_args;
    }

    if let Some(ref sandbox) = cfg.sandbox {
        let (sandbox_cmd, sandbox_args) = wrap_command_for_sandbox(&command, &args, sandbox);
        command = sandbox_cmd;
        args = sandbox_args;
    }

    (command, args)
}

fn restart_backoff(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(10);
    let ms = RESTART_BACKOFF_BASE_MS.saturating_mul(1u64 << shift);
    Duration::from_millis(ms).min(RESTART_BACKOFF_MAX)
}

fn is_unexpected_stdio_death(backend: &McpBackend, err: &anyhow::Error) -> bool {
    if !backend.is_alive() {
        return true;
    }
    let msg = format!("{err:#}");
    msg.contains("closed connection")
        || msg.contains("is no longer alive")
        || msg.contains("stdin is closed")
        || msg.contains("Broken pipe")
}

fn is_circuit_failure(err: &anyhow::Error) -> bool {
    if let Some(mcp_err) = err.downcast_ref::<McpError>() {
        match mcp_err {
            McpError::ServerError { code, .. } => {
                // Invalid Request (-32600), Method Not Found (-32601), Invalid Params (-32602)
                // indicate caller errors rather than an unhealthy backend.
                !matches!(*code, -32602..=-32600)
            }
            McpError::InvalidParams(_) | McpError::ToolNotFound(_) => false,
            _ => true,
        }
    } else {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::mcp::ToolContent;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const MOCK_INIT_SCRIPT: &str = r#"
if [ -n "$SPAWN_COUNT_FILE" ]; then
  echo x >> "$SPAWN_COUNT_FILE"
fi
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      sleep 0.1
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mock-pool","version":"0.1.0"}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"ping","description":"Ping","inputSchema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"stdio-ok"}]}}\n' "$id"
      ;;
  esac
done
"#;

    #[tokio::test]
    async fn singleflight_spawns_only_once_under_concurrent_calls() {
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("spawns.log");

        let mut env = HashMap::new();
        env.insert(
            "SPAWN_COUNT_FILE".to_string(),
            count_file.to_string_lossy().to_string(),
        );

        let cfg = EffectiveServerConfig {
            pool_key: "mock-singleflight".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), MOCK_INIT_SCRIPT.to_string()],
            env,
            idle_timeout: Duration::from_secs(60),
            ..Default::default()
        };

        let pool = Arc::new(McpPool::new());

        let (r1, r2, r3) = tokio::join!(
            pool.get_or_spawn(&cfg),
            pool.get_or_spawn(&cfg),
            pool.get_or_spawn(&cfg),
        );

        let c1 = r1.unwrap();
        let c2 = r2.unwrap();
        let c3 = r3.unwrap();

        assert!(Arc::ptr_eq(&c1, &c2));
        assert!(Arc::ptr_eq(&c2, &c3));

        let spawns = std::fs::read_to_string(&count_file).unwrap();
        assert_eq!(spawns.lines().count(), 1);

        let active = pool.list_active();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].0, "mock-singleflight");

        let tools = pool.get_or_fetch_tools(&cfg).await.unwrap();
        assert_eq!(tools.len(), 1);
        assert!(pool.cached_tools.contains_key("mock-singleflight"));

        pool.shutdown_all().await;
        assert!(pool.list_active().is_empty());
        assert!(pool.cached_tools.is_empty());
    }

    #[tokio::test]
    async fn remove_and_shutdown_clears_entry_and_cache() {
        let cfg = EffectiveServerConfig {
            pool_key: "ephemeral".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), MOCK_INIT_SCRIPT.to_string()],
            idle_timeout: Duration::from_secs(30),
            ..Default::default()
        };

        let pool = McpPool::new();
        let tools = pool.get_or_fetch_tools(&cfg).await.unwrap();
        assert_eq!(tools[0].name, "ping");
        assert_eq!(pool.list_active().len(), 1);

        pool.remove_and_shutdown("ephemeral").await;
        assert!(pool.list_active().is_empty());
        assert!(!pool.cached_tools.contains_key("ephemeral"));
    }

    #[test]
    fn effective_config_merges_overrides_and_expands_env() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let var_name = format!("CONDUIT_POOL_TEST_VAR_{n}");
        std::env::set_var(&var_name, "secret-val");

        let mut base_env = HashMap::new();
        base_env.insert("BASE_KEY".to_string(), format!("${{{var_name}}}"));
        base_env.insert("OVERRIDE_ME".to_string(), "old".to_string());

        let server_cfg = McpServerConfig {
            command: "npx".to_string(),
            args: vec!["base-arg".to_string()],
            env: base_env,
            idle_timeout_secs: None,
            description: "test".to_string(),
            tags: vec![],
            init_timeout_secs: Some(12),
            call_timeout_secs: Some(45),
            max_restarts: Some(2),
            circuit_breaker_threshold: Some(4),
            circuit_breaker_cooldown_secs: Some(15),
            healthcheck_interval_secs: Some(20),
            ..Default::default()
        };

        let mut overrides = HashMap::new();
        overrides.insert("OVERRIDE_ME".to_string(), format!("new-${{{var_name}}}"));

        let eff = EffectiveServerConfig::from_server_config(
            "postgres",
            &server_cfg,
            300,
            Some(&overrides),
            Some(&["override-arg".to_string()]),
            Some("a1b2c3d4"),
        );

        std::env::remove_var(&var_name);

        assert_eq!(eff.pool_key, "postgres@a1b2c3d4");
        assert_eq!(eff.server_name, "postgres");
        assert_eq!(eff.transport, "stdio");
        assert_eq!(eff.args, vec!["override-arg"]);
        assert_eq!(eff.idle_timeout, Duration::from_secs(300));
        assert_eq!(eff.init_timeout, Duration::from_secs(12));
        assert_eq!(eff.call_timeout, Duration::from_secs(45));
        assert_eq!(eff.max_restarts, 2);
        assert_eq!(eff.circuit_breaker_threshold, 4);
        assert_eq!(eff.circuit_breaker_cooldown, Duration::from_secs(15));
        assert_eq!(eff.healthcheck_interval, Some(Duration::from_secs(20)));
        assert_eq!(eff.env.get("BASE_KEY").unwrap(), "secret-val");
        assert_eq!(eff.env.get("OVERRIDE_ME").unwrap(), "new-secret-val");
    }

    #[tokio::test]
    async fn circuit_breaker_opens_on_threshold_and_recovers_after_cooldown() {
        let dir = tempfile::tempdir().unwrap();
        let mode_file = dir.path().join("mode");
        std::fs::write(&mode_file, "fail").unwrap();

        let script = format!(
            r#"
mode=$(cat "{mode}")
if [ "$mode" = "fail" ]; then
  echo "simulated startup crash" >&2
  exit 1
fi
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2024-11-05","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"cb-ok","version":"0.1.0"}}}}}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":[{{"type":"text","text":"recovered"}}]}}}}\n' "$id"
      ;;
  esac
done
"#,
            mode = mode_file.display()
        );

        let cfg = EffectiveServerConfig {
            pool_key: "cb-server".to_string(),
            server_name: "cb-server".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), script],
            circuit_breaker_threshold: 3,
            circuit_breaker_cooldown: Duration::from_millis(120),
            max_restarts: 0,
            ..Default::default()
        };

        let pool = McpPool::new();

        for _ in 0..3 {
            let err = pool.get_or_spawn(&cfg).await.err().unwrap();
            assert!(format!("{err:#}").contains("simulated startup crash"));
        }

        // Circuit should now be open and fail fast without spawning.
        let snap = pool.status_snapshot().await;
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].circuit_state, "open");
        assert!(!snap[0].active);

        let fast_err = pool.get_or_spawn(&cfg).await.err().unwrap();
        assert!(format!("{fast_err:#}").contains("circuit breaker is open"));

        // Wait for cooldown -> HalfOpen.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let snap_half = pool.status_snapshot().await;
        assert_eq!(snap_half[0].circuit_state, "half_open");

        // Fix the server and probe -> Closed.
        std::fs::write(&mode_file, "ok").unwrap();
        let res = pool.call_tool(&cfg, "echo", json!({})).await.unwrap();
        assert_eq!(
            res.content,
            vec![ToolContent::Text {
                text: "recovered".to_string()
            }]
        );

        let snap_closed = pool.status_snapshot().await;
        assert_eq!(snap_closed[0].circuit_state, "closed");
        assert!(snap_closed[0].active);
        assert_eq!(snap_closed[0].call_count, 1);

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn stdio_auto_restarts_with_backoff_when_child_dies_during_call() {
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("spawns");
        std::fs::write(&count_file, "0").unwrap();

        let script = format!(
            r#"
n=$(cat "{cnt}")
n=$((n + 1))
echo "$n" > "{cnt}"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2024-11-05","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"flaky","version":"0.1.0"}}}}}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      if [ "$n" -eq 1 ]; then
        echo "unexpected crash on first call" >&2
        exit 1
      fi
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":[{{"type":"text","text":"ok-after-restart"}}]}}}}\n' "$id"
      ;;
  esac
done
"#,
            cnt = count_file.display()
        );

        let cfg = EffectiveServerConfig {
            pool_key: "flaky-srv".to_string(),
            server_name: "flaky-srv".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), script],
            max_restarts: 3,
            ..Default::default()
        };

        let pool = McpPool::new();
        let res = pool.call_tool(&cfg, "run", json!({})).await.unwrap();
        assert_eq!(
            res.content,
            vec![ToolContent::Text {
                text: "ok-after-restart".to_string()
            }]
        );

        let snap = pool.status_snapshot().await;
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].restart_count, 1);
        assert_eq!(snap[0].call_count, 1);
        assert_eq!(snap[0].circuit_state, "closed");
        assert!(snap[0].active);

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn deactivate_and_status_snapshot_and_http_pool_backend() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        buf.clear();
                        let header_end = loop {
                            let Ok(n) = socket.read(&mut tmp).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..header_end - 4]).to_string();
                        let mut cl = 0usize;
                        for line in head.split("\r\n").skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    cl = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        while buf.len() < header_end + cl {
                            let Ok(n) = socket.read(&mut tmp).await else {
                                return;
                            };
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        let body =
                            String::from_utf8_lossy(&buf[header_end..header_end + cl]).to_string();
                        let val: Value = serde_json::from_str(&body).unwrap();
                        let method = val["method"].as_str().unwrap_or("");
                        let id = val.get("id").cloned();

                        if method == "notifications/initialized" {
                            let _ = socket
                                .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
                                .await;
                            continue;
                        }

                        let reply = match method {
                            "initialize" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocolVersion": "2024-11-05",
                                    "capabilities": { "tools": {} },
                                    "serverInfo": { "name": "pool-http", "version": "0.2.0" }
                                }
                            }),
                            "tools/list" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "tools": [{ "name": "http_tool", "inputSchema": { "type": "object" } }] }
                            }),
                            "tools/call" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "content": [{ "type": "text", "text": "from-http-pool" }] }
                            }),
                            _ => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                        };
                        let json_str = reply.to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            json_str.len(),
                            json_str
                        );
                        if socket.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        let pool = McpPool::new();

        let stdio_cfg = EffectiveServerConfig {
            pool_key: "alpha@12345678".to_string(),
            server_name: "alpha".to_string(),
            transport: "stdio".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), MOCK_INIT_SCRIPT.to_string()],
            ..Default::default()
        };
        let http_cfg = EffectiveServerConfig {
            pool_key: "beta".to_string(),
            server_name: "beta".to_string(),
            transport: "http".to_string(),
            url: Some(format!("http://{addr}/mcp")),
            ..Default::default()
        };

        let r1 = pool.call_tool(&stdio_cfg, "ping", json!({})).await.unwrap();
        assert_eq!(
            r1.content,
            vec![ToolContent::Text {
                text: "stdio-ok".to_string()
            }]
        );
        let r2 = pool
            .call_tool(&http_cfg, "http_tool", json!({}))
            .await
            .unwrap();
        assert_eq!(
            r2.content,
            vec![ToolContent::Text {
                text: "from-http-pool".to_string()
            }]
        );

        let snap = pool.status_snapshot().await;
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].name, "alpha@12345678");
        assert_eq!(snap[0].transport, "stdio");
        assert!(snap[0].active);
        assert_eq!(snap[0].call_count, 1);
        assert_eq!(snap[1].name, "beta");
        assert_eq!(snap[1].transport, "http");
        assert!(snap[1].active);
        assert_eq!(snap[1].call_count, 1);

        // Deactivate by logical server_name "alpha" -> shuts down "alpha@12345678".
        assert!(pool.deactivate("alpha").await.unwrap());
        assert!(!pool.deactivate("alpha").await.unwrap());
        assert!(!pool.deactivate("unknown").await.unwrap());

        let snap_after = pool.status_snapshot().await;
        assert!(!snap_after[0].active);
        assert_eq!(snap_after[0].uptime_secs, 0);
        assert!(snap_after[1].active);
        assert_eq!(pool.list_active().len(), 1);

        pool.shutdown_all().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn max_inflight_limits_concurrent_calls_with_semaphore() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let current_inflight = Arc::new(AtomicUsize::new(0));
        let max_seen_inflight = Arc::new(AtomicUsize::new(0));

        let cur_clone = Arc::clone(&current_inflight);
        let max_clone = Arc::clone(&max_seen_inflight);

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let cur = Arc::clone(&cur_clone);
                let max = Arc::clone(&max_clone);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        buf.clear();
                        let header_end = loop {
                            let Ok(n) = socket.read(&mut tmp).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..header_end - 4]).to_string();
                        let mut cl = 0usize;
                        for line in head.split("\r\n").skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    cl = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        while buf.len() < header_end + cl {
                            let Ok(n) = socket.read(&mut tmp).await else {
                                return;
                            };
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        let body =
                            String::from_utf8_lossy(&buf[header_end..header_end + cl]).to_string();
                        let val: Value = serde_json::from_str(&body).unwrap();
                        let method = val["method"].as_str().unwrap_or("");
                        let id = val.get("id").cloned();

                        if method == "notifications/initialized" {
                            let _ = socket
                                .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
                                .await;
                            continue;
                        }

                        let reply = match method {
                            "initialize" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocolVersion": "2024-11-05",
                                    "capabilities": { "tools": {} },
                                    "serverInfo": { "name": "inflight-test", "version": "0.3.0" }
                                }
                            }),
                            "tools/call" => {
                                let now_cur = cur.fetch_add(1, Ordering::SeqCst) + 1;
                                max.fetch_max(now_cur, Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_millis(60)).await;
                                cur.fetch_sub(1, Ordering::SeqCst);
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "content": [{ "type": "text", "text": "ok" }] }
                                })
                            }
                            _ => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                        };
                        let json_str = reply.to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            json_str.len(),
                            json_str
                        );
                        if socket.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        let pool = Arc::new(McpPool::new());
        let cfg = EffectiveServerConfig {
            pool_key: "limited-http".to_string(),
            server_name: "limited-http".to_string(),
            transport: "http".to_string(),
            url: Some(format!("http://{addr}/mcp")),
            max_inflight: Some(2),
            ..Default::default()
        };

        // Pre-initialize once so all 5 tool calls race against the semaphore concurrently.
        let _ = pool.get_or_spawn(&cfg).await.unwrap();

        let calls = (0..5).map(|_| {
            let p = Arc::clone(&pool);
            let c = cfg.clone();
            tokio::spawn(async move { p.call_tool(&c, "work", json!({})).await })
        });
        let results = join_all(calls).await;
        for r in results {
            assert!(r.unwrap().is_ok());
        }

        let observed_max = max_seen_inflight.load(Ordering::SeqCst);
        assert!(
            (1..=2).contains(&observed_max),
            "expected max concurrent inflight in [1, 2], got {observed_max}"
        );

        pool.shutdown_all().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn warm_eager_servers_spawns_only_eager_mcps_and_reports_failures() {
        let mut config = Config::default();
        config.mcp_servers.insert(
            "eager_ok".to_string(),
            McpServerConfig {
                command: "sh".to_string(),
                args: vec!["-c".to_string(), MOCK_INIT_SCRIPT.to_string()],
                eager: true,
                ..Default::default()
            },
        );
        config.mcp_servers.insert(
            "eager_bad".to_string(),
            McpServerConfig {
                command: "sh".to_string(),
                args: vec!["-c".to_string(), "echo boom >&2; exit 1".to_string()],
                eager: true,
                ..Default::default()
            },
        );
        config.mcp_servers.insert(
            "lazy_srv".to_string(),
            McpServerConfig {
                command: "sh".to_string(),
                args: vec!["-c".to_string(), MOCK_INIT_SCRIPT.to_string()],
                eager: false,
                ..Default::default()
            },
        );

        let pool = McpPool::new();
        let outcomes = pool.warm_eager_servers(&config, None).await;
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].0, "eager_bad");
        assert!(outcomes[0].1.is_err());
        assert_eq!(outcomes[1].0, "eager_ok");
        assert!(outcomes[1].1.is_ok());

        let active = pool.list_active();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].0, "eager_ok");

        pool.shutdown_all().await;
    }

    #[test]
    fn project_link_env_vars_expand_into_effective_config() {
        let mut pl = ProjectLink::parse(
            PathBuf::from("/tmp/conduit.md"),
            "---\nproject: env-test\nmcps:\n  - name: api\n    env:\n      OVERRIDE_TOKEN: \"ov-${CONDUIT_PL_ONLY_TOK}\"\n---\n",
        )
        .unwrap();
        pl.env_vars.insert(
            "CONDUIT_PL_ONLY_HOST".to_string(),
            "internal.local".to_string(),
        );
        pl.env_vars.insert(
            "CONDUIT_PL_ONLY_TOK".to_string(),
            "proj-secret-42".to_string(),
        );
        pl.env_vars
            .insert("CONDUIT_PL_ONLY_DIR".to_string(), "/srv/api".to_string());

        let mut base_env = HashMap::new();
        base_env.insert("BASE_TOK".to_string(), "${CONDUIT_PL_ONLY_TOK}".to_string());
        let mut headers = BTreeMap::new();
        headers.insert(
            "Authorization".to_string(),
            "Bearer ${CONDUIT_PL_ONLY_TOK}".to_string(),
        );
        let cfg = McpServerConfig {
            transport: Some("http".to_string()),
            url: Some("https://${CONDUIT_PL_ONLY_HOST}/mcp".to_string()),
            headers,
            env: base_env,
            cwd: Some("${CONDUIT_PL_ONLY_DIR}/work".to_string()),
            ..Default::default()
        };

        let eff = EffectiveServerConfig::from_server_config_with_project_link(
            "api",
            &cfg,
            300,
            Some(&pl),
        );
        assert_eq!(eff.url.as_deref(), Some("https://internal.local/mcp"));
        assert_eq!(
            eff.headers.get("Authorization").map(String::as_str),
            Some("Bearer proj-secret-42")
        );
        assert_eq!(
            eff.env.get("BASE_TOK").map(String::as_str),
            Some("proj-secret-42")
        );
        assert_eq!(
            eff.env.get("OVERRIDE_TOKEN").map(String::as_str),
            Some("ov-proj-secret-42")
        );
        assert_eq!(eff.cwd.as_deref(), Some("/srv/api/work"));
    }

    #[tokio::test]
    async fn pool_and_clients_support_resources_and_prompts_and_skip_unsupported() {
        let rp_script = r##"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{},"resources":{},"prompts":{}},"serverInfo":{"name":"rp-mock","version":"0.5.0"}}}\n' "$id"
      ;;
    *'"method":"resources/list"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"resources":[{"uri":"file:///readme.md","name":"README","mimeType":"text/markdown"}]}}\n' "$id"
      ;;
    *'"method":"resources/read"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"contents":[{"uri":"file:///readme.md","mimeType":"text/markdown","text":"# Hello Resource"}]}}\n' "$id"
      ;;
    *'"method":"prompts/list"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"prompts":[{"name":"summarize","description":"Summarize text","arguments":[{"name":"topic","required":true}]}]}}\n' "$id"
      ;;
    *'"method":"prompts/get"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"description":"Summary prompt","messages":[{"role":"user","content":{"type":"text","text":"Summarize topic: rust"}}]}}\n' "$id"
      ;;
  esac
done
"##;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let http_task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        buf.clear();
                        let header_end = loop {
                            let Ok(n) = socket.read(&mut tmp).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..header_end - 4]).to_string();
                        let mut cl = 0usize;
                        for line in head.split("\r\n").skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    cl = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        while buf.len() < header_end + cl {
                            let Ok(n) = socket.read(&mut tmp).await else {
                                return;
                            };
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        let body =
                            String::from_utf8_lossy(&buf[header_end..header_end + cl]).to_string();
                        let val: Value = serde_json::from_str(&body).unwrap();
                        let method = val["method"].as_str().unwrap_or("");
                        let id = val.get("id").cloned();

                        if method == "notifications/initialized" {
                            let _ = socket
                                .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
                                .await;
                            continue;
                        }

                        let reply = match method {
                            "initialize" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocolVersion": "2024-11-05",
                                    "capabilities": { "tools": {}, "resources": {}, "prompts": {} },
                                    "serverInfo": { "name": "http-rp", "version": "0.5.0" }
                                }
                            }),
                            "resources/list" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "resources": [{ "uri": "http://doc/1", "name": "Doc1" }]
                                }
                            }),
                            "resources/read" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "contents": [{ "uri": "http://doc/1", "text": "http-doc-body" }]
                                }
                            }),
                            "prompts/list" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "prompts": [{ "name": "review", "description": "Code review" }]
                                }
                            }),
                            "prompts/get" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "messages": [{ "role": "user", "content": { "type": "text", "text": "Review code" } }]
                                }
                            }),
                            _ => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                        };
                        let json_str = reply.to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            json_str.len(),
                            json_str
                        );
                        if socket.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        let pool = McpPool::new();
        let tools_only_cfg = EffectiveServerConfig {
            pool_key: "tools-only".to_string(),
            server_name: "tools-only".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), MOCK_INIT_SCRIPT.to_string()],
            ..Default::default()
        };
        let stdio_rp_cfg = EffectiveServerConfig {
            pool_key: "stdio-rp".to_string(),
            server_name: "stdio-rp".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), rp_script.to_string()],
            ..Default::default()
        };
        let http_rp_cfg = EffectiveServerConfig {
            pool_key: "http-rp".to_string(),
            server_name: "http-rp".to_string(),
            transport: "http".to_string(),
            url: Some(format!("http://{addr}/mcp")),
            ..Default::default()
        };

        let tools_only = pool.get_or_spawn(&tools_only_cfg).await.unwrap();
        let stdio_rp = pool.get_or_spawn(&stdio_rp_cfg).await.unwrap();
        let http_rp = pool.get_or_spawn(&http_rp_cfg).await.unwrap();

        assert!(!tools_only.supports_resources());
        assert!(!tools_only.supports_prompts());
        assert!(stdio_rp.supports_resources());
        assert!(stdio_rp.supports_prompts());
        assert!(http_rp.supports_resources());
        assert!(http_rp.supports_prompts());

        // Pool list_active_resources skips tools-only server.
        let active_resources = pool.list_active_resources().await;
        assert_eq!(active_resources.len(), 2);
        assert_eq!(active_resources[0].0, "http-rp");
        assert_eq!(active_resources[0].1[0].uri, "http://doc/1");
        assert_eq!(active_resources[1].0, "stdio-rp");
        assert_eq!(active_resources[1].1[0].uri, "file:///readme.md");

        // Explicit server read_resource and wildcard read_resource (empty server_name).
        let r_stdio = pool
            .read_resource("stdio-rp", "file:///readme.md")
            .await
            .unwrap();
        assert_eq!(
            r_stdio.contents[0].text.as_deref(),
            Some("# Hello Resource")
        );

        let r_auto = pool.read_resource("", "http://doc/1").await.unwrap();
        assert_eq!(r_auto.contents[0].text.as_deref(), Some("http-doc-body"));

        // Pool list_active_prompts skips tools-only server.
        let active_prompts = pool.list_active_prompts().await;
        assert_eq!(active_prompts.len(), 2);
        assert_eq!(active_prompts[0].0, "http-rp");
        assert_eq!(active_prompts[0].1[0].name, "review");
        assert_eq!(active_prompts[1].0, "stdio-rp");
        assert_eq!(active_prompts[1].1[0].name, "summarize");

        let mut prompt_args = BTreeMap::new();
        prompt_args.insert("topic".to_string(), "rust".to_string());
        let p_stdio = pool
            .get_prompt("stdio-rp", "summarize", Some(prompt_args))
            .await
            .unwrap();
        assert_eq!(p_stdio.description.as_deref(), Some("Summary prompt"));
        assert_eq!(
            p_stdio.messages[0].content,
            ToolContent::Text {
                text: "Summarize topic: rust".to_string()
            }
        );

        let p_http = pool.get_prompt("http-rp", "review", None).await.unwrap();
        assert_eq!(
            p_http.messages[0].content,
            ToolContent::Text {
                text: "Review code".to_string()
            }
        );

        pool.shutdown_all().await;
        http_task.abort();
    }

    #[test]
    fn effective_server_config_carries_sandbox_and_runner() {
        let srv = McpServerConfig {
            command: "bunx".to_string(),
            args: vec!["@scope/mcp".to_string()],
            sandbox: Some(SandboxConfig {
                mode: crate::security::sandbox::SandboxMode::Bubblewrap,
                network_none: true,
                ..Default::default()
            }),
            runner: Some(RunnerConfig {
                kind: RunnerKind::Native,
                fallback_commands: vec!["npx".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        };

        let eff = EffectiveServerConfig::from_server_config("test", &srv, 300, None, None, None);
        assert_eq!(eff.sandbox, srv.sandbox);
        assert_eq!(eff.runner, srv.runner);
    }

    #[test]
    fn resolve_stdio_command_applies_runner_fallback_and_sandbox() {
        let mut env = HashMap::new();
        env.insert("API_KEY".to_string(), "secret".to_string());

        // Native runner with fallback resolves missing primary to "sh" and wraps in bwrap.
        let native_cfg = EffectiveServerConfig {
            pool_key: "native-sandboxed".to_string(),
            command: "definitely-missing-mcp-bin-xyz".to_string(),
            args: vec!["-c".to_string(), "echo ok".to_string()],
            env: env.clone(),
            runner: Some(RunnerConfig {
                kind: RunnerKind::Native,
                fallback_commands: vec!["sh".to_string()],
                ..Default::default()
            }),
            sandbox: Some(SandboxConfig {
                mode: crate::security::sandbox::SandboxMode::Bubblewrap,
                network_none: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let (prog, args) = resolve_stdio_command(&native_cfg);
        assert_eq!(prog, "bwrap");
        assert!(args.contains(&"--unshare-net".to_string()));
        let sep_idx = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[sep_idx + 1], "sh");
        assert_eq!(args[sep_idx + 2], "-c");
        assert_eq!(args[sep_idx + 3], "echo ok");

        // Docker runner builds docker run args without wrapping in sandbox when sandbox is None.
        let docker_cfg = EffectiveServerConfig {
            pool_key: "docker-only".to_string(),
            command: "mcp-server".to_string(),
            args: vec!["--stdio".to_string()],
            env,
            runner: Some(RunnerConfig {
                kind: RunnerKind::Docker,
                image: Some("ghcr.io/example/mcp:latest".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (d_prog, d_args) = resolve_stdio_command(&docker_cfg);
        assert_eq!(d_prog, "docker");
        assert_eq!(
            d_args,
            vec![
                "run",
                "--rm",
                "-i",
                "-e",
                "API_KEY=secret",
                "ghcr.io/example/mcp:latest",
                "mcp-server",
                "--stdio",
            ]
        );
    }

    #[tokio::test]
    async fn pool_spawns_stdio_using_runner_fallback_command() {
        let cfg = EffectiveServerConfig {
            pool_key: "runner-fallback-spawn".to_string(),
            server_name: "runner-fallback-spawn".to_string(),
            command: "definitely-missing-conduit-bin-xyz".to_string(),
            args: vec!["-c".to_string(), MOCK_INIT_SCRIPT.to_string()],
            runner: Some(RunnerConfig {
                kind: RunnerKind::Native,
                fallback_commands: vec!["sh".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        };

        let pool = McpPool::new();
        let res = pool.call_tool(&cfg, "ping", json!({})).await.unwrap();
        assert_eq!(
            res.content,
            vec![ToolContent::Text {
                text: "stdio-ok".to_string()
            }]
        );
        pool.shutdown_all().await;
    }
}
