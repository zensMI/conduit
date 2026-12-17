use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::catalog::scanner::SkillEntry;
use crate::protocol::mcp::Tool;

/// A record returned from the FTS5 catalog index.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogRecord {
    pub id: String,
    pub kind: String,
    pub server: Option<String>,
    pub title: String,
    pub description: String,
    pub tags: Vec<String>,
    /// Positive relevance score derived from SQLite `bm25()`.
    pub score: f64,
}

/// Summary counts of cached catalog entries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheStats {
    pub mcp_tools_count: usize,
    pub mcp_servers_count: usize,
    pub skills_count: usize,
    pub fts_rows_count: usize,
}

/// Metadata tracked per skill file for incremental indexing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillMeta {
    pub path: String,
    pub mtime_secs: i64,
    pub sha256: String,
    pub name: String,
}

/// SQLite + FTS5 cache for discovered skills and downstream MCP tool schemas.
pub struct SchemaCache {
    conn: Mutex<Connection>,
}

impl SchemaCache {
    /// Opens (or creates) a persistent SQLite schema cache at `path`.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create cache directory {}", parent.display())
                })?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open schema cache {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let cache = Self {
            conn: Mutex::new(conn),
        };
        cache.init_schema()?;
        Ok(cache)
    }

    /// Opens an in-memory SQLite schema cache (useful for tests).
    pub fn open_in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory().context("failed to open in-memory schema cache")?;
        let cache = Self {
            conn: Mutex::new(conn),
        };
        cache.init_schema()?;
        Ok(cache)
    }

    fn init_schema(&self) -> anyhow::Result<()> {
        let conn = self.lock_conn()?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS mcp_tools (
                server TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                input_schema_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (server, tool_name)
            );

            CREATE TABLE IF NOT EXISTS skills_cache (
                name TEXT PRIMARY KEY,
                description TEXT NOT NULL DEFAULT '',
                tags TEXT NOT NULL DEFAULT '',
                path TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS skills_meta (
                path TEXT PRIMARY KEY,
                mtime_secs INTEGER NOT NULL,
                sha256 TEXT NOT NULL,
                name TEXT NOT NULL
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS catalog_fts USING fts5(
                id,
                kind UNINDEXED,
                server,
                title,
                description,
                tags,
                tokenize='unicode61'
            );
            "#,
        )
        .context("failed to initialize schema cache tables")?;
        Ok(())
    }

    fn lock_conn(&self) -> anyhow::Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow::anyhow!("schema cache mutex poisoned"))
    }

    /// Replaces the cached tools and FTS5 entries for `server`.
    pub fn upsert_mcp_tools(&self, server: &str, tools: &[Tool]) -> anyhow::Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        tx.execute("DELETE FROM mcp_tools WHERE server = ?1", params![server])?;
        tx.execute(
            "DELETE FROM catalog_fts WHERE kind = 'mcp_tool' AND server = ?1",
            params![server],
        )?;

        {
            let mut insert_tool = tx.prepare(
                "INSERT INTO mcp_tools (server, tool_name, description, input_schema_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            let mut insert_fts = tx.prepare(
                "INSERT INTO catalog_fts (id, kind, server, title, description, tags)
                 VALUES (?1, 'mcp_tool', ?2, ?3, ?4, '')",
            )?;

            for tool in tools {
                let desc = tool.description.as_deref().unwrap_or("");
                let schema_json = serde_json::to_string(&tool.input_schema).with_context(|| {
                    format!("failed to serialize inputSchema for {}", tool.name)
                })?;
                let fts_id = format!("{server}:{}", tool.name);

                insert_tool.execute(params![server, tool.name, desc, schema_json, now])?;
                insert_fts.execute(params![fts_id, server, tool.name, desc])?;
            }
        }

        tx.commit()?;
        Ok(())
    }

    /// Loads cached `Tool` definitions for `server`.
    pub fn get_mcp_tools(&self, server: &str) -> anyhow::Result<Vec<Tool>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT tool_name, description, input_schema_json
             FROM mcp_tools
             WHERE server = ?1
             ORDER BY tool_name ASC",
        )?;

        let rows = stmt.query_map(params![server], |row| {
            let name: String = row.get(0)?;
            let desc: String = row.get(1)?;
            let schema_json: String = row.get(2)?;
            Ok((name, desc, schema_json))
        })?;

        let mut tools = Vec::new();
        for row in rows {
            let (name, desc, schema_json) = row?;
            let input_schema = serde_json::from_str(&schema_json)
                .with_context(|| format!("invalid cached input_schema_json for {server}:{name}"))?;
            tools.push(Tool {
                name,
                description: if desc.is_empty() { None } else { Some(desc) },
                input_schema,
                annotations: None,
            });
        }
        Ok(tools)
    }

    /// Loads a single cached `Tool` definition by `server` and `tool_name`.
    pub fn get_mcp_tool(&self, server: &str, tool_name: &str) -> anyhow::Result<Option<Tool>> {
        let conn = self.lock_conn()?;
        let row = conn
            .query_row(
                "SELECT description, input_schema_json
                 FROM mcp_tools
                 WHERE server = ?1 AND tool_name = ?2",
                params![server, tool_name],
                |row| {
                    let desc: String = row.get(0)?;
                    let schema_json: String = row.get(1)?;
                    Ok((desc, schema_json))
                },
            )
            .optional()?;

        match row {
            Some((desc, schema_json)) => {
                let input_schema = serde_json::from_str(&schema_json)?;
                Ok(Some(Tool {
                    name: tool_name.to_string(),
                    description: if desc.is_empty() { None } else { Some(desc) },
                    input_schema,
                    annotations: None,
                }))
            }
            None => Ok(None),
        }
    }

    /// Lists all cached `(server, Tool)` pairs across every server.
    pub fn list_all_mcp_tools(&self) -> anyhow::Result<Vec<(String, Tool)>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT server, tool_name, description, input_schema_json
             FROM mcp_tools
             ORDER BY server ASC, tool_name ASC",
        )?;

        let rows = stmt.query_map([], |row| {
            let server: String = row.get(0)?;
            let name: String = row.get(1)?;
            let desc: String = row.get(2)?;
            let schema_json: String = row.get(3)?;
            Ok((server, name, desc, schema_json))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (server, name, desc, schema_json) = row?;
            let input_schema = serde_json::from_str(&schema_json)
                .with_context(|| format!("invalid cached input_schema_json for {server}:{name}"))?;
            out.push((
                server,
                Tool {
                    name,
                    description: if desc.is_empty() { None } else { Some(desc) },
                    input_schema,
                    annotations: None,
                },
            ));
        }
        Ok(out)
    }

    /// Replaces the cached skills and their FTS5 index rows.
    pub fn upsert_skills(&self, skills: &[SkillEntry]) -> anyhow::Result<()> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        tx.execute("DELETE FROM skills_cache", [])?;
        tx.execute("DELETE FROM skills_meta", [])?;
        tx.execute("DELETE FROM catalog_fts WHERE kind = 'skill'", [])?;

        {
            let mut insert_skill = tx.prepare(
                "INSERT INTO skills_cache (name, description, tags, path)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            let mut insert_fts = tx.prepare(
                "INSERT INTO catalog_fts (id, kind, server, title, description, tags)
                 VALUES (?1, 'skill', '', ?2, ?3, ?4)",
            )?;

            for skill in skills {
                let tags_json = serde_json::to_string(&skill.tags)?;
                let tags_fts = skill.tags.join(" ");
                let path_str = skill.path.to_string_lossy();

                insert_skill.execute(params![
                    skill.name,
                    skill.description,
                    tags_json,
                    path_str.as_ref()
                ])?;
                insert_fts.execute(params![skill.name, skill.name, skill.description, tags_fts])?;
            }
        }

        tx.commit()?;
        Ok(())
    }

    /// Returns stored incremental-indexing metadata for `path`, if present.
    pub fn get_skill_meta(&self, path: &Path) -> anyhow::Result<Option<SkillMeta>> {
        let path_str = path.to_string_lossy();
        let conn = self.lock_conn()?;
        let row = conn
            .query_row(
                "SELECT path, mtime_secs, sha256, name
                 FROM skills_meta
                 WHERE path = ?1",
                params![path_str.as_ref()],
                |row| {
                    Ok(SkillMeta {
                        path: row.get(0)?,
                        mtime_secs: row.get(1)?,
                        sha256: row.get(2)?,
                        name: row.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Lists all `skills_meta` rows currently tracked in SQLite.
    pub fn list_skills_meta(&self) -> anyhow::Result<Vec<SkillMeta>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT path, mtime_secs, sha256, name
             FROM skills_meta
             ORDER BY path ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SkillMeta {
                path: row.get(0)?,
                mtime_secs: row.get(1)?,
                sha256: row.get(2)?,
                name: row.get(3)?,
            })
        })?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Updates only `skills_meta` for `path` (e.g., for shadowed duplicate-name files).
    pub fn upsert_skill_meta_only(
        &self,
        path: &Path,
        mtime_secs: i64,
        sha256: &str,
        name: &str,
    ) -> anyhow::Result<()> {
        let path_str = path.to_string_lossy();
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT OR REPLACE INTO skills_meta (path, mtime_secs, sha256, name)
             VALUES (?1, ?2, ?3, ?4)",
            params![path_str.as_ref(), mtime_secs, sha256, name],
        )?;
        Ok(())
    }

    /// Incrementally upserts a single parsed skill into `skills_cache`, `catalog_fts`, and `skills_meta`.
    pub fn upsert_skill_incremental(
        &self,
        skill: &SkillEntry,
        mtime_secs: i64,
        sha256: &str,
    ) -> anyhow::Result<()> {
        let path_str = skill.path.to_string_lossy();
        let tags_json = serde_json::to_string(&skill.tags)?;
        let tags_fts = skill.tags.join(" ");

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        let prev_name: Option<String> = tx
            .query_row(
                "SELECT name FROM skills_meta WHERE path = ?1",
                params![path_str.as_ref()],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(old_name) = prev_name {
            if old_name != skill.name {
                tx.execute(
                    "DELETE FROM skills_cache WHERE name = ?1 AND path = ?2",
                    params![old_name, path_str.as_ref()],
                )?;
                let remaining: usize = tx.query_row(
                    "SELECT COUNT(*) FROM skills_cache WHERE name = ?1",
                    params![old_name],
                    |row| row.get(0),
                )?;
                if remaining == 0 {
                    tx.execute(
                        "DELETE FROM catalog_fts WHERE kind = 'skill' AND id = ?1",
                        params![old_name],
                    )?;
                }
            }
        }

        tx.execute(
            "DELETE FROM skills_cache WHERE path = ?1 AND name != ?2",
            params![path_str.as_ref(), skill.name],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO skills_cache (name, description, tags, path)
             VALUES (?1, ?2, ?3, ?4)",
            params![skill.name, skill.description, tags_json, path_str.as_ref()],
        )?;

        tx.execute(
            "DELETE FROM catalog_fts WHERE kind = 'skill' AND id = ?1",
            params![skill.name],
        )?;
        tx.execute(
            "INSERT INTO catalog_fts (id, kind, server, title, description, tags)
             VALUES (?1, 'skill', '', ?2, ?3, ?4)",
            params![skill.name, skill.name, skill.description, tags_fts],
        )?;

        tx.execute(
            "INSERT OR REPLACE INTO skills_meta (path, mtime_secs, sha256, name)
             VALUES (?1, ?2, ?3, ?4)",
            params![path_str.as_ref(), mtime_secs, sha256, skill.name],
        )?;

        tx.commit()?;
        Ok(())
    }

    /// Prunes skills from `skills_meta`, `skills_cache`, and `catalog_fts` whose paths
    /// are no longer present in `active_paths`. Returns the number of pruned file paths.
    pub fn prune_deleted_skills(&self, active_paths: &HashSet<String>) -> anyhow::Result<usize> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        let mut stale_paths: HashSet<String> = HashSet::new();
        let mut affected_names: HashSet<String> = HashSet::new();

        {
            let mut stmt = tx.prepare("SELECT path, name FROM skills_meta")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (path, name) = row?;
                if !active_paths.contains(&path) {
                    stale_paths.insert(path);
                    affected_names.insert(name);
                }
            }
        }

        {
            let mut stmt = tx.prepare("SELECT path, name FROM skills_cache")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (path, name) = row?;
                if !active_paths.contains(&path) {
                    stale_paths.insert(path);
                    affected_names.insert(name);
                }
            }
        }

        for path in &stale_paths {
            tx.execute("DELETE FROM skills_meta WHERE path = ?1", params![path])?;
            tx.execute("DELETE FROM skills_cache WHERE path = ?1", params![path])?;
        }

        for name in &affected_names {
            let remaining: usize = tx.query_row(
                "SELECT COUNT(*) FROM skills_cache WHERE name = ?1",
                params![name],
                |row| row.get(0),
            )?;
            if remaining == 0 {
                tx.execute(
                    "DELETE FROM catalog_fts WHERE kind = 'skill' AND id = ?1",
                    params![name],
                )?;
            }
        }

        tx.commit()?;
        Ok(stale_paths.len())
    }

    /// Queries the FTS5 index using a sanitized prefix-OR query, optionally filtered by `kind`.
    pub fn fts_query(
        &self,
        query: &str,
        kind: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<Vec<CatalogRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(match_expr) = build_fts_match_expr(query) else {
            return Ok(Vec::new());
        };

        let conn = self.lock_conn()?;
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

        let mut records = Vec::new();
        if let Some(kind_filter) = kind {
            let mut stmt = conn.prepare(
                "SELECT id, kind, server, title, description, tags, -bm25(catalog_fts) AS score
                 FROM catalog_fts
                 WHERE catalog_fts MATCH ?1 AND kind = ?2
                 ORDER BY bm25(catalog_fts) ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![match_expr, kind_filter, limit_i64], map_fts_row)?;
            for row in rows {
                records.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, kind, server, title, description, tags, -bm25(catalog_fts) AS score
                 FROM catalog_fts
                 WHERE catalog_fts MATCH ?1
                 ORDER BY bm25(catalog_fts) ASC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![match_expr, limit_i64], map_fts_row)?;
            for row in rows {
                records.push(row?);
            }
        }

        Ok(records)
    }

    /// Returns counts of cached tools, servers, skills, and FTS5 rows.
    pub fn stats(&self) -> anyhow::Result<CacheStats> {
        let conn = self.lock_conn()?;
        let mcp_tools_count: usize =
            conn.query_row("SELECT COUNT(*) FROM mcp_tools", [], |r| r.get(0))?;
        let mcp_servers_count: usize =
            conn.query_row("SELECT COUNT(DISTINCT server) FROM mcp_tools", [], |r| {
                r.get(0)
            })?;
        let skills_count: usize =
            conn.query_row("SELECT COUNT(*) FROM skills_cache", [], |r| r.get(0))?;
        let fts_rows_count: usize =
            conn.query_row("SELECT COUNT(*) FROM catalog_fts", [], |r| r.get(0))?;

        Ok(CacheStats {
            mcp_tools_count,
            mcp_servers_count,
            skills_count,
            fts_rows_count,
        })
    }
}

fn map_fts_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CatalogRecord> {
    let id: String = row.get(0)?;
    let kind: String = row.get(1)?;
    let server_raw: String = row.get(2)?;
    let title: String = row.get(3)?;
    let description: String = row.get(4)?;
    let tags_raw: String = row.get(5)?;
    let score: f64 = row.get(6)?;

    Ok(CatalogRecord {
        id,
        kind,
        server: if server_raw.is_empty() {
            None
        } else {
            Some(server_raw)
        },
        title,
        description,
        tags: tags_raw.split_whitespace().map(str::to_string).collect(),
        score,
    })
}

fn build_fts_match_expr(query: &str) -> Option<String> {
    let tokens: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{t}\"*"))
        .collect();

    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" OR "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn sample_tool(name: &str, desc: &str) -> Tool {
        Tool {
            name: name.to_string(),
            description: Some(desc.to_string()),
            input_schema: json!({
                "type": "object",
                "properties": { "q": { "type": "string" } }
            }),
            annotations: None,
        }
    }

    #[test]
    fn upsert_and_query_tools_and_skills_and_stats() {
        let cache = SchemaCache::open_in_memory().unwrap();

        let gh_tools = vec![
            sample_tool("create_issue", "Create a new GitHub issue"),
            sample_tool("list_pulls", "List pull requests in a repository"),
        ];
        cache.upsert_mcp_tools("github", &gh_tools).unwrap();

        let pg_tools = vec![sample_tool("query_sql", "Run a read-only PostgreSQL query")];
        cache.upsert_mcp_tools("postgres", &pg_tools).unwrap();

        let skills = vec![
            SkillEntry {
                name: "rust-async".to_string(),
                description: "Structured concurrency with Tokio".to_string(),
                tags: vec!["rust".to_string(), "tokio".to_string()],
                path: PathBuf::from("/skills/rust-async/SKILL.md"),
                content: "# Rust Async".to_string(),
                ..Default::default()
            },
            SkillEntry {
                name: "sql-tuning".to_string(),
                description: "Explain analyze and index tuning".to_string(),
                tags: vec!["sql".to_string(), "postgres".to_string()],
                path: PathBuf::from("/skills/sql-tuning.md"),
                content: "# SQL Tuning".to_string(),
                ..Default::default()
            },
        ];
        cache.upsert_skills(&skills).unwrap();

        let stats = cache.stats().unwrap();
        assert_eq!(
            stats,
            CacheStats {
                mcp_tools_count: 3,
                mcp_servers_count: 2,
                skills_count: 2,
                fts_rows_count: 5,
            }
        );

        let loaded_gh = cache.get_mcp_tools("github").unwrap();
        assert_eq!(loaded_gh, gh_tools);

        // Hyphenated queries and punctuation must not trigger FTS5 syntax errors.
        let hyphen_hits = cache.fts_query("rust-async", Some("skill"), 10).unwrap();
        assert_eq!(hyphen_hits.len(), 1);
        assert_eq!(hyphen_hits[0].id, "rust-async");
        assert_eq!(hyphen_hits[0].kind, "skill");
        assert_eq!(hyphen_hits[0].server, None);

        // Cross-kind query for "postgres" finds both the skill and the mcp_tool.
        let pg_hits = cache.fts_query("postgres", None, 10).unwrap();
        assert_eq!(pg_hits.len(), 2);
        assert!(pg_hits
            .iter()
            .any(|r| r.id == "postgres:query_sql" && r.kind == "mcp_tool"));
        assert!(pg_hits
            .iter()
            .any(|r| r.id == "sql-tuning" && r.kind == "skill"));

        // Re-upserting tools for a server replaces stale tools cleanly.
        cache
            .upsert_mcp_tools("github", &[sample_tool("get_repo", "Fetch repo metadata")])
            .unwrap();
        let updated_gh = cache.get_mcp_tools("github").unwrap();
        assert_eq!(updated_gh.len(), 1);
        assert_eq!(updated_gh[0].name, "get_repo");
        assert_eq!(cache.stats().unwrap().mcp_tools_count, 2);
    }

    #[test]
    fn open_persists_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("nested/catalog.db");

        {
            let cache = SchemaCache::open(&db_path).unwrap();
            cache
                .upsert_mcp_tools("fs", &[sample_tool("read_file", "Read file contents")])
                .unwrap();
        }

        let reopened = SchemaCache::open(&db_path).unwrap();
        let tools = reopened.get_mcp_tools("fs").unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "read_file");
    }

    #[test]
    fn skills_meta_incremental_upsert_and_prune() {
        let cache = SchemaCache::open_in_memory().unwrap();
        let path_a = PathBuf::from("/skills/a.md");
        let path_b = PathBuf::from("/skills/b.md");

        let skill_a = SkillEntry {
            name: "alpha".to_string(),
            description: "Alpha skill".to_string(),
            tags: vec!["rust".to_string()],
            path: path_a.clone(),
            content: "# Alpha".to_string(),
            ..Default::default()
        };
        let skill_b = SkillEntry {
            name: "beta".to_string(),
            description: "Beta skill".to_string(),
            tags: vec!["sql".to_string()],
            path: path_b.clone(),
            content: "# Beta".to_string(),
            ..Default::default()
        };

        cache
            .upsert_skill_incremental(&skill_a, 100, "hash_a")
            .unwrap();
        cache
            .upsert_skill_incremental(&skill_b, 200, "hash_b")
            .unwrap();

        let meta_a = cache.get_skill_meta(&path_a).unwrap().unwrap();
        assert_eq!(meta_a.mtime_secs, 100);
        assert_eq!(meta_a.sha256, "hash_a");
        assert_eq!(meta_a.name, "alpha");
        assert_eq!(cache.stats().unwrap().skills_count, 2);

        let mut active = HashSet::new();
        active.insert(path_a.to_string_lossy().to_string());
        let pruned = cache.prune_deleted_skills(&active).unwrap();
        assert_eq!(pruned, 1);
        assert!(cache.get_skill_meta(&path_b).unwrap().is_none());
        assert_eq!(cache.stats().unwrap().skills_count, 1);
        assert!(cache
            .fts_query("beta", Some("skill"), 5)
            .unwrap()
            .is_empty());
    }
}
