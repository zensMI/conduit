use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::pool::McpPool;

const MIN_HEALTHCHECK_PING_TIMEOUT: Duration = Duration::from_millis(50);
const MAX_HEALTHCHECK_PING_TIMEOUT: Duration = Duration::from_secs(5);

/// Scans `pool` once, shutting down every active server whose idle duration has reached or
/// exceeded its configured non-zero `idle_timeout`, and pinging servers with a configured
/// `healthcheck_interval` to evict deadlocked/unhealthy backends.
///
/// Servers with `idle_timeout == Duration::ZERO` (`idle_timeout_secs == 0`) are keep-alive
/// and are never reaped for idleness. Returns the number of reaped/evicted servers.
pub async fn reap_once(pool: &McpPool) -> usize {
    let candidates = pool.reaper_candidates();
    let mut reaped = 0;

    for candidate in candidates {
        if !candidate.idle_timeout.is_zero() && candidate.idle_duration >= candidate.idle_timeout {
            tracing::info!(
                pool_key = %candidate.pool_key,
                idle_secs = candidate.idle_duration.as_secs_f64(),
                timeout_secs = candidate.idle_timeout.as_secs_f64(),
                "reaping idle MCP server"
            );
            pool.remove_and_shutdown(&candidate.pool_key).await;
            reaped += 1;
            continue;
        }

        if let Some(interval) = candidate.healthcheck_interval {
            if candidate.since_last_healthcheck >= interval {
                pool.mark_healthcheck_ran(&candidate.pool_key);
                let ping_timeout =
                    interval.clamp(MIN_HEALTHCHECK_PING_TIMEOUT, MAX_HEALTHCHECK_PING_TIMEOUT);
                if let Err(err) = candidate.client.ping_healthcheck(ping_timeout).await {
                    tracing::warn!(
                        pool_key = %candidate.pool_key,
                        error = %err,
                        "MCP server failed healthcheck ping; evicting"
                    );
                    pool.evict_unhealthy(&candidate.pool_key).await;
                    reaped += 1;
                }
            }
        }
    }

    reaped
}

/// Spawns a background reaper task that periodically checks active servers in `pool`
/// and shuts down those that exceed their `idle_timeout` or fail healthcheck pings.
///
/// The task exits cleanly when `shutdown` receives `true` or its sender is dropped.
pub fn spawn_reaper(
    pool: Arc<McpPool>,
    check_interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if *shutdown.borrow() {
            return;
        }

        let mut interval = tokio::time::interval(check_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume the immediate first tick so the first scan happens after `check_interval`.
        interval.tick().await;

        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    let _ = reap_once(&pool).await;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::supervisor::pool::EffectiveServerConfig;

    const MOCK_IDLE_SCRIPT: &str = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"idle-test","version":"0.1.0"}}}\n' "$id"
      ;;
    *'"method":"ping"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
  esac
done
"#;

    const MOCK_DEADLOCKED_PING_SCRIPT: &str = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"deadlocked","version":"0.1.0"}}}\n' "$id"
      ;;
    *'"method":"ping"'*)
      # Simulate deadlock by ignoring ping requests.
      ;;
  esac
done
"#;

    #[tokio::test]
    async fn reaper_shuts_down_expired_server_and_stops_on_watch_signal() {
        let pool = Arc::new(McpPool::new());

        let short_cfg = EffectiveServerConfig {
            pool_key: "short-ttl".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), MOCK_IDLE_SCRIPT.to_string()],
            idle_timeout: Duration::from_millis(80),
            ..Default::default()
        };
        let long_cfg = EffectiveServerConfig {
            pool_key: "long-ttl".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), MOCK_IDLE_SCRIPT.to_string()],
            idle_timeout: Duration::from_secs(60),
            ..Default::default()
        };

        let _short = pool.get_or_spawn(&short_cfg).await.unwrap();
        let _long = pool.get_or_spawn(&long_cfg).await.unwrap();
        assert_eq!(pool.list_active().len(), 2);

        let (tx, rx) = watch::channel(false);
        let handle = spawn_reaper(Arc::clone(&pool), Duration::from_millis(30), rx);

        tokio::time::sleep(Duration::from_millis(200)).await;

        let active = pool.list_active();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].0, "long-ttl");

        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("reaper should exit promptly on watch signal")
            .unwrap();

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn keep_alive_zero_idle_timeout_is_never_reaped() {
        let pool = Arc::new(McpPool::new());

        let keep_alive_cfg = EffectiveServerConfig {
            pool_key: "keep-alive".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), MOCK_IDLE_SCRIPT.to_string()],
            idle_timeout: Duration::ZERO,
            ..Default::default()
        };
        let ephemeral_cfg = EffectiveServerConfig {
            pool_key: "ephemeral".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), MOCK_IDLE_SCRIPT.to_string()],
            idle_timeout: Duration::from_millis(40),
            ..Default::default()
        };

        let _k = pool.get_or_spawn(&keep_alive_cfg).await.unwrap();
        let _e = pool.get_or_spawn(&ephemeral_cfg).await.unwrap();

        tokio::time::sleep(Duration::from_millis(80)).await;
        let reaped = reap_once(&pool).await;
        assert_eq!(reaped, 1);

        let active = pool.list_active();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].0, "keep-alive");

        // Even after another wait and reap, keep-alive remains active.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(reap_once(&pool).await, 0);
        assert_eq!(pool.list_active().len(), 1);

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn healthcheck_ping_evicts_deadlocked_server_and_preserves_healthy() {
        let pool = Arc::new(McpPool::new());

        let healthy_cfg = EffectiveServerConfig {
            pool_key: "healthy-hc".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), MOCK_IDLE_SCRIPT.to_string()],
            idle_timeout: Duration::ZERO,
            healthcheck_interval: Some(Duration::from_millis(50)),
            ..Default::default()
        };
        let deadlocked_cfg = EffectiveServerConfig {
            pool_key: "deadlocked-hc".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), MOCK_DEADLOCKED_PING_SCRIPT.to_string()],
            idle_timeout: Duration::ZERO,
            healthcheck_interval: Some(Duration::from_millis(50)),
            ..Default::default()
        };

        let _h = pool.get_or_spawn(&healthy_cfg).await.unwrap();
        let _d = pool.get_or_spawn(&deadlocked_cfg).await.unwrap();
        assert_eq!(pool.list_active().len(), 2);

        tokio::time::sleep(Duration::from_millis(70)).await;
        let reaped = reap_once(&pool).await;
        assert_eq!(reaped, 1);

        let active = pool.list_active();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].0, "healthy-hc");

        pool.shutdown_all().await;
    }
}
