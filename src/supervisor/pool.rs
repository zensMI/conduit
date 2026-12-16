use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use tokio::sync::Mutex as AsyncMutex;

use crate::config::{expand_env_vars, McpServerConfig};
use crate::protocol::mcp::Tool;

use super::child::ChildProcess;

/// Resolved runtime configuration for spawning and keying a downstream MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveServerConfig {
    /// Pool identity key, e.g. `"github"` or `"postgres@a1b2c3d4"`.
    pub pool_key: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub idle_timeout: Duration,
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
        let mut env = cfg.resolved_env();
        if let Some(overrides) = env_overrides {
            for (k, v) in overrides {
                env.insert(k.clone(), expand_env_vars(v));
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

        Self {
            pool_key,
            command: cfg.command.clone(),
            args,
            env,
            idle_timeout,
        }
    }
}

struct PoolEntry {
    process: AsyncMutex<Option<Arc<ChildProcess>>>,
    idle_timeout: Duration,
}

/// Manages active downstream MCP server processes with singleflight spawn protection
/// and per-server cached tool schemas.
pub struct McpPool {
    entries: DashMap<String, Arc<PoolEntry>>,
    pub cached_tools: DashMap<String, Vec<Tool>>,
}

impl McpPool {
    /// Creates an empty `McpPool`.
    pub fn new() -> Self {
        Self {
            entries: DashMap::new(),
            cached_tools: DashMap::new(),
        }
    }

    /// Returns an existing initialized process for `cfg.pool_key`, or spawns and initializes
    /// one under per-key singleflight locking so concurrent callers share a single spawn.
    pub async fn get_or_spawn(
        &self,
        cfg: &EffectiveServerConfig,
    ) -> anyhow::Result<Arc<ChildProcess>> {
        loop {
            let entry = self
                .entries
                .entry(cfg.pool_key.clone())
                .or_insert_with(|| {
                    Arc::new(PoolEntry {
                        process: AsyncMutex::new(None),
                        idle_timeout: cfg.idle_timeout,
                    })
                })
                .clone();

            let mut guard = entry.process.lock().await;

            // Ensure this entry was not removed by shutdown while we awaited the lock.
            let still_registered = self
                .entries
                .get(&cfg.pool_key)
                .map(|current| Arc::ptr_eq(current.value(), &entry))
                .unwrap_or(false);
            if !still_registered {
                drop(guard);
                continue;
            }

            if let Some(existing) = guard.as_ref() {
                if existing.is_alive() {
                    existing.touch();
                    return Ok(Arc::clone(existing));
                }
                // Previous child exited; discard it and stale cached tools before respawning.
                guard.take();
                self.cached_tools.remove(&cfg.pool_key);
            }

            let child = Arc::new(ChildProcess::spawn(&cfg.command, &cfg.args, &cfg.env)?);
            if let Err(err) = child.initialize().await {
                child.shutdown().await;
                return Err(err);
            }

            // Re-check registration in case shutdown_all/remove_and_shutdown ran during initialize.
            let still_registered = self
                .entries
                .get(&cfg.pool_key)
                .map(|current| Arc::ptr_eq(current.value(), &entry))
                .unwrap_or(false);
            if !still_registered {
                drop(guard);
                child.shutdown().await;
                anyhow::bail!(
                    "MCP server '{}' was shut down during initialization",
                    cfg.pool_key
                );
            }

            child.touch();
            *guard = Some(Arc::clone(&child));
            return Ok(child);
        }
    }

    /// Returns `(pool_key, idle_duration)` for all currently active child processes.
    pub fn list_active(&self) -> Vec<(String, Duration)> {
        self.active_snapshot()
            .into_iter()
            .map(|(key, idle, _)| (key, idle))
            .collect()
    }

    /// Returns `(pool_key, idle_duration, idle_timeout)` for all currently active processes.
    pub(crate) fn active_snapshot(&self) -> Vec<(String, Duration, Duration)> {
        let mut out = Vec::new();
        for item in self.entries.iter() {
            let key = item.key();
            let entry = item.value();
            if let Ok(guard) = entry.process.try_lock() {
                if let Some(child) = guard.as_ref() {
                    if child.is_alive() {
                        out.push((key.clone(), child.idle_duration(), entry.idle_timeout));
                    }
                }
            }
        }
        out
    }

    /// Returns cached tools for `pool_key`, or queries `tools/list` from the server and caches them.
    pub async fn get_or_fetch_tools(
        &self,
        cfg: &EffectiveServerConfig,
    ) -> anyhow::Result<Vec<Tool>> {
        if let Some(tools) = self.cached_tools.get(&cfg.pool_key) {
            return Ok(tools.value().clone());
        }
        let child = self.get_or_spawn(cfg).await?;
        let tools = child.list_tools().await?;
        self.cached_tools
            .insert(cfg.pool_key.clone(), tools.clone());
        Ok(tools)
    }

    /// Removes `pool_key` from the pool and shuts down its child process if active.
    pub async fn remove_and_shutdown(&self, pool_key: &str) {
        self.cached_tools.remove(pool_key);
        if let Some((_, entry)) = self.entries.remove(pool_key) {
            let mut guard = entry.process.lock().await;
            if let Some(child) = guard.take() {
                child.shutdown().await;
            }
        }
    }

    /// Removes and shuts down all active MCP server processes concurrently.
    pub async fn shutdown_all(&self) {
        let keys: Vec<String> = self.entries.iter().map(|e| e.key().clone()).collect();
        let mut join_handles = Vec::with_capacity(keys.len());

        for key in keys {
            self.cached_tools.remove(&key);
            if let Some((_, entry)) = self.entries.remove(&key) {
                join_handles.push(tokio::spawn(async move {
                    let mut guard = entry.process.lock().await;
                    if let Some(child) = guard.take() {
                        child.shutdown().await;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
            env: HashMap::new(),
            idle_timeout: Duration::from_secs(30),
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
        assert_eq!(eff.args, vec!["override-arg"]);
        assert_eq!(eff.idle_timeout, Duration::from_secs(300));
        assert_eq!(eff.env.get("BASE_KEY").unwrap(), "secret-val");
        assert_eq!(eff.env.get("OVERRIDE_ME").unwrap(), "new-secret-val");
    }
}
