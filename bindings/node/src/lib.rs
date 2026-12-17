use std::collections::HashSet;
use std::path::{Path, PathBuf};

use napi::bindgen_prelude::*;
use napi_derive::napi;

use conduit::catalog::scanner::scan_skills;
use conduit::catalog::schema_cache::SchemaCache;
use conduit::catalog::search::{HybridSearch, SearchResult};
use conduit::config::Config;
use conduit::project_link::ProjectLink;
use conduit::router::ToolFilter;
use conduit::supervisor::pool::{EffectiveServerConfig, McpPool};

fn to_napi_err(err: impl std::fmt::Display) -> Error {
    Error::from_reason(err.to_string())
}

fn collect_skill_paths(cfg: &Config, project_link: Option<&ProjectLink>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();

    if let Some(pl) = project_link {
        for p in &pl.extra_skills_paths {
            if seen.insert(p.clone()) {
                paths.push(p.clone());
            }
        }
        if pl.strict {
            return paths;
        }
    }

    for p in &cfg.skills.paths {
        if seen.insert(p.clone()) {
            paths.push(p.clone());
        }
    }
    paths
}

/// Ranked catalog match returned by Conduit HybridSearch.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct SearchHit {
    pub id: String,
    pub kind: String,
    pub score: f64,
    pub pinned: bool,
    pub summary: String,
    pub server: Option<String>,
}

impl From<SearchResult> for SearchHit {
    fn from(res: SearchResult) -> Self {
        Self {
            id: res.id,
            kind: res.kind,
            score: res.score,
            pinned: res.pinned,
            summary: res.summary,
            server: res.server,
        }
    }
}

/// Embedded Node.js client backed by Conduit's Config, SchemaCache, HybridSearch, and McpPool.
#[napi]
pub struct ConduitClient {
    config: Config,
    project_dir: PathBuf,
}

#[napi]
impl ConduitClient {
    #[napi(constructor)]
    pub fn new(config_path: Option<String>, project_dir: Option<String>) -> Result<Self> {
        let config = match config_path {
            Some(path) => Config::load_from_path(Path::new(&path)).map_err(to_napi_err)?,
            None => Config::load().map_err(to_napi_err)?,
        };
        let cwd = match project_dir {
            Some(dir) => PathBuf::from(dir),
            None => std::env::current_dir().map_err(to_napi_err)?,
        };
        Ok(Self {
            config,
            project_dir: cwd,
        })
    }

    /// Searches indexed skills, MCP servers, and cached MCP tools via HybridSearch.
    #[napi]
    pub fn search_skills(
        &self,
        query: String,
        kind: Option<String>,
        limit: Option<u32>,
    ) -> Result<Vec<SearchHit>> {
        let project_link = ProjectLink::discover(&self.project_dir);
        let cache = SchemaCache::open(&self.config.general.cache_db).ok();
        let skill_paths = collect_skill_paths(&self.config, project_link.as_ref());
        let skills = scan_skills(&skill_paths);

        let kind_filter = match kind.as_deref() {
            Some("all") | None => None,
            Some(other) => Some(other),
        };
        let max_results = limit.unwrap_or(10).clamp(1, 200) as usize;

        let searcher = HybridSearch::new(
            cache.as_ref(),
            &skills,
            &self.config.mcp_servers,
            project_link.as_ref(),
        );
        Ok(searcher
            .search(&query, kind_filter, max_results)
            .into_iter()
            .map(SearchHit::from)
            .collect())
    }

    /// Loads the full Markdown content of a skill by name (including `"project"`).
    #[napi]
    pub fn load_skill(&self, name: String) -> Result<Option<String>> {
        let project_link = ProjectLink::discover(&self.project_dir);
        if name == "project" {
            return Ok(project_link.map(|pl| pl.body));
        }
        let skill_paths = collect_skill_paths(&self.config, project_link.as_ref());
        let skills = scan_skills(&skill_paths);
        Ok(skills
            .into_iter()
            .find(|s| s.name == name)
            .map(|s| s.content))
    }

    /// Lists configured MCP server names from `config.toml`.
    #[napi]
    pub fn list_mcp_servers(&self) -> Vec<String> {
        let mut names: Vec<String> = self.config.mcp_servers.keys().cloned().collect();
        names.sort();
        names
    }

    /// Invokes a tool on a configured MCP server and returns the serialized JSON result.
    #[napi]
    pub async fn call_tool(
        &self,
        server: String,
        tool: String,
        args_json: Option<String>,
    ) -> Result<String> {
        let server_cfg = self
            .config
            .mcp_servers
            .get(&server)
            .ok_or_else(|| to_napi_err(format!("unknown MCP server '{server}'")))?
            .clone();

        let filter = ToolFilter::from_config(&server_cfg.allow_tools, &server_cfg.deny_tools)
            .map_err(to_napi_err)?;
        if !filter.is_allowed(&tool) {
            return Err(to_napi_err(format!(
                "tool '{tool}' on MCP server '{server}' is denied by tool filter"
            )));
        }

        let args: serde_json::Value = match args_json {
            Some(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).map_err(to_napi_err)?,
            _ => serde_json::json!({}),
        };

        let project_link = ProjectLink::discover(&self.project_dir);
        let binding = project_link.as_ref().and_then(|pl| pl.mcp_binding(&server));
        let override_hash = project_link
            .as_ref()
            .and_then(|pl| pl.mcp_override_hash(&server));

        let eff = EffectiveServerConfig::from_server_config(
            &server,
            &server_cfg,
            self.config.general.default_idle_timeout_secs,
            binding.map(|b| &b.env),
            binding.and_then(|b| b.args.as_deref()),
            override_hash.as_deref(),
        );

        let pool = McpPool::new();
        let res = pool.call_tool(&eff, &tool, args).await;
        pool.shutdown_all().await;
        let output = res.map_err(to_napi_err)?;

        serde_json::to_string(&output).map_err(to_napi_err)
    }

    /// Returns a JSON string summarizing Conduit paths, skills, and cache statistics.
    #[napi]
    pub fn status_json(&self) -> Result<String> {
        let project_link = ProjectLink::discover(&self.project_dir);
        let skill_paths = collect_skill_paths(&self.config, project_link.as_ref());
        let skills = scan_skills(&skill_paths);
        let cache = SchemaCache::open(&self.config.general.cache_db).map_err(to_napi_err)?;
        let stats = cache.stats().map_err(to_napi_err)?;

        let payload = serde_json::json!({
            "project_link": project_link.as_ref().map(|pl| serde_json::json!({
                "path": pl.path,
                "project": pl.project,
                "skills": pl.skills,
                "mcps": pl.mcps.iter().map(|m| &m.name).collect::<Vec<_>>(),
            })),
            "skills_found": skills.len(),
            "mcp_servers": self.config.mcp_servers.len(),
            "cache_db": self.config.general.cache_db,
            "cache_stats": stats,
        });
        serde_json::to_string_pretty(&payload).map_err(to_napi_err)
    }
}

/// Convenience function to search Conduit skills, MCP servers, and tools using default config.
#[napi]
pub fn search_skills(
    query: String,
    kind: Option<String>,
    limit: Option<u32>,
    project_dir: Option<String>,
) -> Result<Vec<SearchHit>> {
    let client = ConduitClient::new(None, project_dir)?;
    client.search_skills(query, kind, limit)
}
