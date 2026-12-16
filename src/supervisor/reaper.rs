use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::pool::McpPool;

/// Scans `pool` once and shuts down every active server whose idle duration has reached
/// or exceeded its configured `idle_timeout`. Returns the number of reaped servers.
pub async fn reap_once(pool: &McpPool) -> usize {
    let snapshot = pool.active_snapshot();
    let mut reaped = 0;

    for (key, idle_duration, idle_timeout) in snapshot {
        if idle_duration >= idle_timeout {
            tracing::info!(
                pool_key = %key,
                idle_secs = idle_duration.as_secs_f64(),
                timeout_secs = idle_timeout.as_secs_f64(),
                "reaping idle MCP server"
            );
            pool.remove_and_shutdown(&key).await;
            reaped += 1;
        }
    }

    reaped
}

/// Spawns a background reaper task that periodically checks active servers in `pool`
/// and shuts down those that exceed their `idle_timeout`.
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
    use std::collections::HashMap;

    use crate::supervisor::pool::EffectiveServerConfig;

    const MOCK_IDLE_SCRIPT: &str = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"idle-test","version":"0.1.0"}}}\n' "$id"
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
            env: HashMap::new(),
            idle_timeout: Duration::from_millis(80),
        };
        let long_cfg = EffectiveServerConfig {
            pool_key: "long-ttl".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), MOCK_IDLE_SCRIPT.to_string()],
            env: HashMap::new(),
            idle_timeout: Duration::from_secs(60),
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
}
