use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

/// A single MCP tool call metric sample persisted by [`MetricsStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolMetricRecord {
    pub ts: i64,
    pub server: String,
    pub tool: String,
    pub duration_ms: u64,
    pub ok: bool,
    pub cold_start: bool,
    pub cache_hit: bool,
    pub input_bytes: u64,
    pub output_bytes: u64,
}

impl ToolMetricRecord {
    /// Creates a metric record stamped with the current Unix epoch timestamp in seconds.
    #[allow(clippy::too_many_arguments)]
    pub fn now(
        server: impl Into<String>,
        tool: impl Into<String>,
        duration_ms: u64,
        ok: bool,
        cold_start: bool,
        cache_hit: bool,
        input_bytes: u64,
        output_bytes: u64,
    ) -> Self {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        Self {
            ts,
            server: server.into(),
            tool: tool.into(),
            duration_ms,
            ok,
            cold_start,
            cache_hit,
            input_bytes,
            output_bytes,
        }
    }
}

/// Per-tool latency and call statistics returned inside [`MetricsSummary`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolStats {
    pub server: String,
    pub tool: String,
    pub calls: u64,
    pub errors: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub p99_ms: u64,
    pub avg_ms: f64,
}

/// Aggregated observability summary across all recorded tool calls.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricsSummary {
    pub total_calls: u64,
    pub error_count: u64,
    pub cache_hits: u64,
    pub cold_starts: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub p99_ms: u64,
    pub top_tools: Vec<ToolStats>,
}

#[derive(Default)]
struct PromToolCounters {
    calls: u64,
    errors: u64,
    cache_hits: u64,
    cold_starts: u64,
}

/// SQLite-backed store for MCP tool call latency, errors, cache hits, and FinOps byte counters.
pub struct MetricsStore {
    conn: Mutex<Connection>,
}

impl MetricsStore {
    /// Opens (or creates) a persistent SQLite metrics database at `path`.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create metrics directory {}", parent.display())
                })?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open metrics db {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.init_schema()?;
        Ok(store)
    }

    /// Opens an in-memory SQLite metrics store (useful for unit tests).
    pub fn open_in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory().context("failed to open in-memory metrics db")?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> anyhow::Result<()> {
        let conn = self.lock_conn()?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS tool_metrics (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts INTEGER NOT NULL,
                server TEXT NOT NULL,
                tool TEXT NOT NULL,
                duration_ms INTEGER NOT NULL,
                ok INTEGER NOT NULL,
                cold_start INTEGER NOT NULL,
                cache_hit INTEGER NOT NULL,
                input_bytes INTEGER NOT NULL,
                output_bytes INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_tool_metrics_ts ON tool_metrics (ts);
            "#,
        )
        .context("failed to initialize tool_metrics table")?;
        Ok(())
    }

    fn lock_conn(&self) -> anyhow::Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow::anyhow!("metrics store mutex poisoned"))
    }

    /// Inserts a single tool call metric record into `tool_metrics`.
    pub fn record_call(&self, rec: &ToolMetricRecord) -> anyhow::Result<()> {
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT INTO tool_metrics
             (ts, server, tool, duration_ms, ok, cold_start, cache_hit, input_bytes, output_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                rec.ts,
                rec.server,
                rec.tool,
                rec.duration_ms as i64,
                i64::from(rec.ok),
                i64::from(rec.cold_start),
                i64::from(rec.cache_hit),
                rec.input_bytes as i64,
                rec.output_bytes as i64,
            ],
        )
        .context("failed to insert tool_metric record")?;
        Ok(())
    }

    /// Deletes metric rows older than `days` days from now and returns the deleted row count.
    pub fn prune_older_than_days(&self, days: u32) -> anyhow::Result<usize> {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let cutoff = now_secs.saturating_sub(i64::from(days) * 86_400);
        let conn = self.lock_conn()?;
        let deleted = conn
            .execute("DELETE FROM tool_metrics WHERE ts < ?1", params![cutoff])
            .context("failed to prune old tool_metrics rows")?;
        Ok(deleted)
    }

    /// Computes overall latency percentiles, call/error/cache/cold-start totals, and top `top_n` tools.
    pub fn summary(&self, top_n: usize) -> anyhow::Result<MetricsSummary> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT server, tool, duration_ms, ok, cold_start, cache_hit
             FROM tool_metrics",
        )?;

        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?;

        let mut all_durations: Vec<u64> = Vec::new();
        let mut error_count = 0u64;
        let mut cache_hits = 0u64;
        let mut cold_starts = 0u64;

        let mut per_tool: HashMap<(String, String), (Vec<u64>, u64)> = HashMap::new();

        for row in rows {
            let (server, tool, duration_ms, ok, cold_start, cache_hit) = row?;
            let dur = u64::try_from(duration_ms).unwrap_or(0);
            all_durations.push(dur);

            let is_err = ok == 0;
            if is_err {
                error_count += 1;
            }
            if cache_hit != 0 {
                cache_hits += 1;
            }
            if cold_start != 0 {
                cold_starts += 1;
            }

            let entry = per_tool
                .entry((server, tool))
                .or_insert_with(|| (Vec::new(), 0));
            entry.0.push(dur);
            if is_err {
                entry.1 += 1;
            }
        }

        all_durations.sort_unstable();
        let total_calls = all_durations.len() as u64;

        let mut top_tools: Vec<ToolStats> = per_tool
            .into_iter()
            .map(|((server, tool), (mut durations, errors))| {
                durations.sort_unstable();
                let calls = durations.len() as u64;
                let sum: u128 = durations.iter().map(|&d| u128::from(d)).sum();
                let avg_ms = if calls == 0 {
                    0.0
                } else {
                    sum as f64 / calls as f64
                };
                ToolStats {
                    server,
                    tool,
                    calls,
                    errors,
                    p50_ms: percentile(&durations, 50),
                    p95_ms: percentile(&durations, 95),
                    p99_ms: percentile(&durations, 99),
                    avg_ms,
                }
            })
            .collect();

        top_tools.sort_by(|a, b| {
            b.calls
                .cmp(&a.calls)
                .then_with(|| a.server.cmp(&b.server))
                .then_with(|| a.tool.cmp(&b.tool))
        });
        top_tools.truncate(top_n);

        Ok(MetricsSummary {
            total_calls,
            error_count,
            cache_hits,
            cold_starts,
            p50_ms: percentile(&all_durations, 50),
            p95_ms: percentile(&all_durations, 95),
            p99_ms: percentile(&all_durations, 99),
            top_tools,
        })
    }

    /// Exports accumulated tool metrics in Prometheus 0.0.4 text exposition format.
    pub fn render_prometheus(&self) -> String {
        let grouped = match self.collect_prometheus_counters() {
            Ok(g) => g,
            Err(err) => {
                tracing::warn!(error = %err, "failed to query tool_metrics for prometheus output");
                Vec::new()
            }
        };

        let mut out = String::new();
        out.push_str("# HELP conduit_tool_calls_total Total MCP tool calls executed.\n");
        out.push_str("# TYPE conduit_tool_calls_total counter\n");
        for ((server, tool), c) in &grouped {
            let _ = writeln!(
                out,
                "conduit_tool_calls_total{{server=\"{}\",tool=\"{}\"}} {}",
                escape_prom_label(server),
                escape_prom_label(tool),
                c.calls
            );
        }

        out.push_str("# HELP conduit_tool_errors_total Total failed MCP tool calls.\n");
        out.push_str("# TYPE conduit_tool_errors_total counter\n");
        for ((server, tool), c) in &grouped {
            let _ = writeln!(
                out,
                "conduit_tool_errors_total{{server=\"{}\",tool=\"{}\"}} {}",
                escape_prom_label(server),
                escape_prom_label(tool),
                c.errors
            );
        }

        out.push_str("# HELP conduit_cache_hits_total Total response cache hits.\n");
        out.push_str("# TYPE conduit_cache_hits_total counter\n");
        for ((server, tool), c) in &grouped {
            let _ = writeln!(
                out,
                "conduit_cache_hits_total{{server=\"{}\",tool=\"{}\"}} {}",
                escape_prom_label(server),
                escape_prom_label(tool),
                c.cache_hits
            );
        }

        out.push_str("# HELP conduit_cold_starts_total Total cold-start MCP tool invocations.\n");
        out.push_str("# TYPE conduit_cold_starts_total counter\n");
        for ((server, tool), c) in &grouped {
            let _ = writeln!(
                out,
                "conduit_cold_starts_total{{server=\"{}\",tool=\"{}\"}} {}",
                escape_prom_label(server),
                escape_prom_label(tool),
                c.cold_starts
            );
        }

        out
    }

    fn collect_prometheus_counters(
        &self,
    ) -> anyhow::Result<Vec<((String, String), PromToolCounters)>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT server, tool,
                    COUNT(*),
                    SUM(CASE WHEN ok = 0 THEN 1 ELSE 0 END),
                    SUM(CASE WHEN cache_hit != 0 THEN 1 ELSE 0 END),
                    SUM(CASE WHEN cold_start != 0 THEN 1 ELSE 0 END)
             FROM tool_metrics
             GROUP BY server, tool
             ORDER BY server ASC, tool ASC",
        )?;

        let rows = stmt.query_map([], |row| {
            let server: String = row.get(0)?;
            let tool: String = row.get(1)?;
            let calls: i64 = row.get(2)?;
            let errors: i64 = row.get(3)?;
            let cache_hits: i64 = row.get(4)?;
            let cold_starts: i64 = row.get(5)?;
            Ok((
                (server, tool),
                PromToolCounters {
                    calls: u64::try_from(calls).unwrap_or(0),
                    errors: u64::try_from(errors).unwrap_or(0),
                    cache_hits: u64::try_from(cache_hits).unwrap_or(0),
                    cold_starts: u64::try_from(cold_starts).unwrap_or(0),
                },
            ))
        })?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (pct * sorted.len()).div_ceil(100);
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

fn escape_prom_label(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_store_records_computes_percentiles_prometheus_and_prunes() {
        let store = MetricsStore::open_in_memory().unwrap();
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        // Record 100 samples for github:list_issues with durations 1..=100 ms.
        for i in 1..=100u64 {
            store
                .record_call(&ToolMetricRecord {
                    ts: now_secs,
                    server: "github".to_string(),
                    tool: "list_issues".to_string(),
                    duration_ms: i,
                    ok: i % 10 != 0, // 10 errors
                    cold_start: i == 1,
                    cache_hit: i % 5 == 0, // 20 cache hits
                    input_bytes: 50,
                    output_bytes: 200,
                })
                .unwrap();
        }

        // Record 2 older samples (10 days ago) for postgres:query.
        let ten_days_ago = now_secs - 10 * 86_400;
        for _ in 0..2 {
            store
                .record_call(&ToolMetricRecord {
                    ts: ten_days_ago,
                    server: "postgres".to_string(),
                    tool: "query".to_string(),
                    duration_ms: 200,
                    ok: true,
                    cold_start: false,
                    cache_hit: false,
                    input_bytes: 30,
                    output_bytes: 400,
                })
                .unwrap();
        }

        let summary = store.summary(5).unwrap();
        assert_eq!(summary.total_calls, 102);
        assert_eq!(summary.error_count, 10);
        assert_eq!(summary.cache_hits, 20);
        assert_eq!(summary.cold_starts, 1);
        assert_eq!(summary.top_tools.len(), 2);
        assert_eq!(summary.top_tools[0].server, "github");
        assert_eq!(summary.top_tools[0].tool, "list_issues");
        assert_eq!(summary.top_tools[0].calls, 100);
        assert_eq!(summary.top_tools[0].errors, 10);
        assert_eq!(summary.top_tools[0].p50_ms, 50);
        assert_eq!(summary.top_tools[0].p95_ms, 95);
        assert_eq!(summary.top_tools[0].p99_ms, 99);
        assert!((summary.top_tools[0].avg_ms - 50.5).abs() < 1e-6);

        let prom = store.render_prometheus();
        assert!(
            prom.contains("conduit_tool_calls_total{server=\"github\",tool=\"list_issues\"} 100")
        );
        assert!(
            prom.contains("conduit_tool_errors_total{server=\"github\",tool=\"list_issues\"} 10")
        );
        assert!(
            prom.contains("conduit_cache_hits_total{server=\"github\",tool=\"list_issues\"} 20")
        );
        assert!(
            prom.contains("conduit_cold_starts_total{server=\"github\",tool=\"list_issues\"} 1")
        );

        // Prune rows older than 7 days -> removes the 2 postgres rows.
        let pruned = store.prune_older_than_days(7).unwrap();
        assert_eq!(pruned, 2);

        let after_prune = store.summary(5).unwrap();
        assert_eq!(after_prune.total_calls, 100);
        assert_eq!(after_prune.p50_ms, 50);
        assert_eq!(after_prune.p95_ms, 95);
        assert_eq!(after_prune.p99_ms, 99);
    }
}
