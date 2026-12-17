use std::collections::HashSet;
use std::path::{Path, PathBuf};

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;

use conduit::catalog::scanner::scan_skills;
use conduit::catalog::schema_cache::SchemaCache;
use conduit::catalog::search::{HybridSearch, SearchResult};
use conduit::config::Config;
use conduit::project_link::ProjectLink;
use conduit::router::ToolFilter;
use conduit::supervisor::pool::{EffectiveServerConfig, McpPool};

fn to_py_err(err: impl std::fmt::Display) -> PyErr {
    PyRuntimeError::new_err(err.to_string())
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
#[pyclass(get_all)]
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

#[pymethods]
impl SearchHit {
    fn __repr__(&self) -> String {
        format!(
            "SearchHit(id={:?}, kind={:?}, score={:.2}, pinned={})",
            self.id, self.kind, self.score, self.pinned
        )
    }
}

/// Embedded Python client backed by Conduit's Config, SchemaCache, HybridSearch, and McpPool.
#[pyclass]
pub struct ConduitClient {
    config: Config,
    project_dir: PathBuf,
}

#[pymethods]
impl ConduitClient {
    /// Creates a new ConduitClient.
    ///
    /// Optionally specify `config_path` (defaults to `~/.config/conduit/config.toml`)
    /// and `project_dir` (defaults to the current working directory).
    #[new]
    #[pyo3(signature = (config_path = None, project_dir = None))]
    pub fn new(config_path: Option<String>, project_dir: Option<String>) -> PyResult<Self> {
        let config = match config_path {
            Some(path) => Config::load_from_path(Path::new(&path)).map_err(to_py_err)?,
            None => Config::load().map_err(to_py_err)?,
        };
        let cwd = match project_dir {
            Some(dir) => PathBuf::from(dir),
            None => std::env::current_dir().map_err(to_py_err)?,
        };
        Ok(Self {
            config,
            project_dir: cwd,
        })
    }

    /// Searches indexed skills, MCP servers, and cached MCP tools via HybridSearch.
    #[pyo3(signature = (query, kind = None, limit = 10))]
    pub fn search_skills(
        &self,
        query: &str,
        kind: Option<&str>,
        limit: usize,
    ) -> PyResult<Vec<SearchHit>> {
        let project_link = ProjectLink::discover(&self.project_dir);
        let cache = SchemaCache::open(&self.config.general.cache_db).ok();
        let skill_paths = collect_skill_paths(&self.config, project_link.as_ref());
        let skills = scan_skills(&skill_paths);

        let kind_filter = match kind {
            Some("all") | None => None,
            Some(other) => Some(other),
        };

        let searcher = HybridSearch::new(
            cache.as_ref(),
            &skills,
            &self.config.mcp_servers,
            project_link.as_ref(),
        );
        Ok(searcher
            .search(query, kind_filter, limit.clamp(1, 200))
            .into_iter()
            .map(SearchHit::from)
            .collect())
    }

    /// Loads the full Markdown content of a skill by name (including `"project"`).
    pub fn load_skill(&self, name: &str) -> PyResult<Option<String>> {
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
    pub fn list_mcp_servers(&self) -> Vec<String> {
        let mut names: Vec<String> = self.config.mcp_servers.keys().cloned().collect();
        names.sort();
        names
    }

    /// Invokes a tool on a configured MCP server and returns the serialized JSON result.
    #[pyo3(signature = (server, tool, args_json = None))]
    pub fn call_tool(
        &self,
        server: &str,
        tool: &str,
        args_json: Option<&str>,
    ) -> PyResult<String> {
        let server_cfg = self
            .config
            .mcp_servers
            .get(server)
            .ok_or_else(|| to_py_err(format!("unknown MCP server '{server}'")))?;

        let filter = ToolFilter::from_config(&server_cfg.allow_tools, &server_cfg.deny_tools)
            .map_err(to_py_err)?;
        if !filter.is_allowed(tool) {
            return Err(to_py_err(format!(
                "tool '{tool}' on MCP server '{server}' is denied by tool filter"
            )));
        }

        let args: serde_json::Value = match args_json {
            Some(raw) if !raw.trim().is_empty() => serde_json::from_str(raw).map_err(to_py_err)?,
            _ => serde_json::json!({}),
        };

        let project_link = ProjectLink::discover(&self.project_dir);
        let binding = project_link.as_ref().and_then(|pl| pl.mcp_binding(server));
        let override_hash = project_link
            .as_ref()
            .and_then(|pl| pl.mcp_override_hash(server));

        let eff = EffectiveServerConfig::from_server_config(
            server,
            server_cfg,
            self.config.general.default_idle_timeout_secs,
            binding.map(|b| &b.env),
            binding.and_then(|b| b.args.as_deref()),
            override_hash.as_deref(),
        );

        let rt = tokio::runtime::Runtime::new().map_err(to_py_err)?;
        let result = rt
            .block_on(async move {
                let pool = McpPool::new();
                let res = pool.call_tool(&eff, tool, args).await;
                pool.shutdown_all().await;
                res
            })
            .map_err(to_py_err)?;

        serde_json::to_string(&result).map_err(to_py_err)
    }

    /// Returns a JSON string summarizing Conduit paths, skills, and cache statistics.
    pub fn status_json(&self) -> PyResult<String> {
        let project_link = ProjectLink::discover(&self.project_dir);
        let skill_paths = collect_skill_paths(&self.config, project_link.as_ref());
        let skills = scan_skills(&skill_paths);
        let cache = SchemaCache::open(&self.config.general.cache_db).map_err(to_py_err)?;
        let stats = cache.stats().map_err(to_py_err)?;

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
        serde_json::to_string_pretty(&payload).map_err(to_py_err)
    }
}

/// Convenience function to search Conduit skills, MCP servers, and tools using default config.
#[pyfunction]
#[pyo3(signature = (query, kind = None, limit = 10, project_dir = None))]
pub fn search_skills(
    query: &str,
    kind: Option<&str>,
    limit: usize,
    project_dir: Option<&str>,
) -> PyResult<Vec<SearchHit>> {
    let client = ConduitClient::new(None, project_dir.map(str::to_string))?;
    client.search_skills(query, kind, limit)
}

#[pymodule]
fn conduit_mcp(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<SearchHit>()?;
    m.add_class::<ConduitClient>()?;
    m.add_function(wrap_pyfunction!(search_skills, m)?)?;
    Ok(())
}
