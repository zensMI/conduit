use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use serde_json::{Map, Value};

use crate::protocol::mcp::CallToolResult;

type CacheKey = (String, String, String);

#[derive(Debug, Clone)]
struct CacheEntry {
    result: CallToolResult,
    expires_at: Instant,
}

/// Thread-safe TTL response cache for read-only downstream MCP tool calls.
#[derive(Debug, Default)]
pub struct ResponseCache {
    entries: DashMap<CacheKey, CacheEntry>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl ResponseCache {
    /// Creates an empty `ResponseCache`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Looks up a cached tool response for `(server, tool, args)`.
    ///
    /// Increments the atomic `hits` counter on a fresh hit, or `misses` on absence/expiry.
    pub fn get(&self, server: &str, tool: &str, args: &Value) -> Option<CallToolResult> {
        let key = build_key(server, tool, args);
        let now = Instant::now();

        if let Some(entry) = self.entries.get(&key) {
            if now < entry.expires_at {
                let res = entry.result.clone();
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Some(res);
            }
            drop(entry);
            self.entries
                .remove_if(&key, |_, v| Instant::now() >= v.expires_at);
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Inserts a successful `CallToolResult` into the cache with the given `ttl`.
    ///
    /// Zero-duration TTLs and MCP error results (`is_error == Some(true)`) are not cached.
    pub fn insert(
        &self,
        server: &str,
        tool: &str,
        args: &Value,
        result: CallToolResult,
        ttl: Duration,
    ) {
        if ttl.is_zero() || result.is_error == Some(true) {
            return;
        }
        let key = build_key(server, tool, args);
        let expires_at = Instant::now() + ttl;
        self.entries.insert(key, CacheEntry { result, expires_at });
    }

    /// Returns `(hits, misses)` counts since cache creation.
    pub fn stats(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }

    /// Removes all cached responses belonging to `server`.
    pub fn invalidate_server(&self, server: &str) {
        self.entries.retain(|(srv, _, _), _| srv != server);
    }

    /// Returns the number of entries currently stored in the cache (including unexpired entries).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn build_key(server: &str, tool: &str, args: &Value) -> CacheKey {
    (server.to_string(), tool.to_string(), canonical_json(args))
}

/// Serializes `value` deterministically with object keys sorted recursively.
pub fn canonical_json(value: &Value) -> String {
    serde_json::to_string(&sort_value(value)).unwrap_or_else(|_| "null".to_string())
}

fn sort_value(value: &Value) -> Value {
    match value {
        Value::Array(arr) => Value::Array(arr.iter().map(sort_value).collect()),
        Value::Object(map) => {
            let sorted: BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, sort_value(v))).collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hit_miss_and_canonical_key_matching() {
        let cache = ResponseCache::new();
        let args_a = json!({ "b": 2, "a": { "y": true, "x": [1, 2] } });
        let args_b = json!({ "a": { "x": [1, 2], "y": true }, "b": 2 });

        assert!(cache.get("srv", "read", &args_a).is_none());
        assert_eq!(cache.stats(), (0, 1));

        cache.insert(
            "srv",
            "read",
            &args_a,
            CallToolResult::text("ok"),
            Duration::from_secs(30),
        );

        let hit = cache.get("srv", "read", &args_b).unwrap();
        assert_eq!(hit, CallToolResult::text("ok"));
        assert_eq!(cache.stats(), (1, 1));

        // Different tool or server misses
        assert!(cache.get("srv", "other", &args_a).is_none());
        assert!(cache.get("other_srv", "read", &args_a).is_none());
        assert_eq!(cache.stats(), (1, 3));
    }

    #[test]
    fn ttl_expiry_evicts_and_counts_miss() {
        let cache = ResponseCache::new();
        let args = json!({ "id": 1 });

        cache.insert(
            "srv",
            "get_item",
            &args,
            CallToolResult::text("cached-val"),
            Duration::from_millis(25),
        );

        assert!(cache.get("srv", "get_item", &args).is_some());
        assert_eq!(cache.stats(), (1, 0));

        std::thread::sleep(Duration::from_millis(45));

        assert!(cache.get("srv", "get_item", &args).is_none());
        assert_eq!(cache.stats(), (1, 1));
        assert!(cache.is_empty());
    }

    #[test]
    fn invalidate_server_clears_only_target_server() {
        let cache = ResponseCache::new();
        let ttl = Duration::from_secs(60);

        cache.insert("alpha", "t1", &json!({}), CallToolResult::text("a1"), ttl);
        cache.insert("alpha", "t2", &json!({}), CallToolResult::text("a2"), ttl);
        cache.insert("beta", "t1", &json!({}), CallToolResult::text("b1"), ttl);
        assert_eq!(cache.len(), 3);

        cache.invalidate_server("alpha");
        assert_eq!(cache.len(), 1);
        assert!(cache.get("alpha", "t1", &json!({})).is_none());
        assert!(cache.get("beta", "t1", &json!({})).is_some());
    }

    #[test]
    fn error_and_zero_ttl_are_not_cached() {
        let cache = ResponseCache::new();
        cache.insert(
            "srv",
            "read",
            &json!({}),
            CallToolResult::error("boom"),
            Duration::from_secs(60),
        );
        cache.insert(
            "srv",
            "read",
            &json!({ "zero": true }),
            CallToolResult::text("nope"),
            Duration::ZERO,
        );
        assert!(cache.is_empty());
    }
}
