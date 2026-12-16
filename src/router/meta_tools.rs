use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::catalog::scanner::SkillEntry;
use crate::catalog::schema_cache::SchemaCache;
use crate::catalog::search::{load_skills, HybridSearch};
use crate::config::Config;
use crate::project_link::ProjectLink;
use crate::protocol::mcp::{CallToolParams, CallToolResult, McpError, Tool};
use crate::supervisor::pool::{EffectiveServerConfig, McpPool};

pub const META_TOOL_NAMES: &[&str] = &[
    "hub_search",
    "hub_load_skills",
    "hub_activate_mcp",
    "hub_call",
];

/// Shared runtime state used by the MCP router and meta-tool handlers.
pub struct RouterContext {
    pub config: Config,
    pub project_link: Option<ProjectLink>,
    pub cache: Option<Arc<SchemaCache>>,
    pub skills: Vec<SkillEntry>,
    pub pool: Arc<McpPool>,
    activated_servers: RwLock<BTreeMap<String, Vec<Tool>>>,
}

impl RouterContext {
    pub fn new(
        config: Config,
        project_link: Option<ProjectLink>,
        cache: Option<Arc<SchemaCache>>,
        skills: Vec<SkillEntry>,
        pool: Arc<McpPool>,
    ) -> Self {
        Self {
            config,
            project_link,
            cache,
            skills,
            pool,
            activated_servers: RwLock::new(BTreeMap::new()),
        }
    }

    /// Resolves `server_name` from global config + optional `ProjectLink` overrides.
    pub fn resolve_server_config(
        &self,
        server_name: &str,
    ) -> Result<EffectiveServerConfig, McpError> {
        let global_cfg =
            self.config.mcp_servers.get(server_name).ok_or_else(|| {
                McpError::InvalidParams(format!("unknown MCP server: {server_name}"))
            })?;

        let binding = self
            .project_link
            .as_ref()
            .and_then(|pl| pl.mcp_binding(server_name));
        let env_overrides = binding.map(|b| &b.env);
        let args_override = binding.and_then(|b| b.args.as_deref());
        let override_hash = self
            .project_link
            .as_ref()
            .and_then(|pl| pl.mcp_override_hash(server_name));

        Ok(EffectiveServerConfig::from_server_config(
            server_name,
            global_cfg,
            self.config.general.default_idle_timeout_secs,
            env_overrides,
            args_override,
            override_hash.as_deref(),
        ))
    }

    /// Records activated tools for `server_name`. Returns `true` if the exposed tool set changed.
    pub fn record_activated_tools(&self, server_name: &str, tools: Vec<Tool>) -> bool {
        let mut guard = self
            .activated_servers
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let changed = guard.get(server_name) != Some(&tools);
        guard.insert(server_name.to_string(), tools);
        changed
    }

    /// Returns all dynamically activated downstream tools prefixed as `<server>__<tool>`.
    pub fn activated_prefixed_tools(&self) -> Vec<Tool> {
        let guard = self
            .activated_servers
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut out = Vec::new();
        for (server, tools) in guard.iter() {
            for tool in tools {
                out.push(Tool {
                    name: format!("{server}__{}", tool.name),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                    annotations: tool.annotations.clone(),
                });
            }
        }
        out
    }
}

/// Returns the 4 compact hub meta-tool definitions (~400 tokens total).
pub fn meta_tool_definitions() -> Vec<Tool> {
    vec![
        Tool {
            name: "hub_search".to_string(),
            description: Some("Search skills, MCP servers, and cached MCP tools".to_string()),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query" },
                    "kind": { "type": "string", "enum": ["all", "skill", "mcp"], "description": "Filter kind" },
                    "limit": { "type": "integer", "minimum": 1, "description": "Max results (default 10)" }
                },
                "required": ["query"]
            }),
            annotations: None,
        },
        Tool {
            name: "hub_load_skills".to_string(),
            description: Some("Load Markdown content for skills or 'project'".to_string()),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "names": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Skill names to load"
                    }
                },
                "required": ["names"]
            }),
            annotations: None,
        },
        Tool {
            name: "hub_activate_mcp".to_string(),
            description: Some("Activate MCP servers and return their tool schemas".to_string()),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "servers": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Server names to activate"
                    }
                },
                "required": ["servers"]
            }),
            annotations: None,
        },
        Tool {
            name: "hub_call".to_string(),
            description: Some("Call a tool on an MCP server (auto-spawns if needed)".to_string()),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "MCP server name" },
                    "tool": { "type": "string", "description": "Tool name" },
                    "arguments": { "type": "object", "description": "Tool arguments" }
                },
                "required": ["server", "tool"]
            }),
            annotations: None,
        },
    ]
}

/// Returns `true` if `name` is one of the 4 built-in meta-tools.
pub fn is_meta_tool(name: &str) -> bool {
    META_TOOL_NAMES.contains(&name)
}

#[derive(Debug, Deserialize)]
struct HubSearchArgs {
    query: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct HubLoadSkillsArgs {
    names: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct HubActivateMcpArgs {
    servers: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct HubCallArgs {
    server: String,
    tool: String,
    #[serde(default)]
    arguments: Option<Value>,
}

/// Outcome of executing a meta-tool.
pub struct MetaToolOutcome {
    pub result: CallToolResult,
    pub tools_list_changed: bool,
}

fn parse_args<T: for<'de> Deserialize<'de>>(arguments: Option<Value>) -> Result<T, McpError> {
    let value = arguments.unwrap_or_else(|| json!({}));
    serde_json::from_value(value).map_err(|e| McpError::InvalidParams(e.to_string()))
}

/// Executes one of the 4 hub meta-tools.
pub async fn execute_meta_tool(
    ctx: &RouterContext,
    params: &CallToolParams,
) -> Result<MetaToolOutcome, McpError> {
    match params.name.as_str() {
        "hub_search" => {
            let args: HubSearchArgs = parse_args(params.arguments.clone())?;
            let kind = match args.kind.as_deref() {
                None | Some("") | Some("all") => None,
                Some(k @ ("skill" | "mcp" | "mcp_tool" | "mcp_server")) => Some(k),
                Some(other) => {
                    return Err(McpError::InvalidParams(format!(
                        "invalid search kind '{other}'; expected 'all', 'skill', or 'mcp'"
                    )));
                }
            };
            let limit = args.limit.unwrap_or(10).clamp(1, 100);
            let search = HybridSearch::new(
                ctx.cache.as_deref(),
                &ctx.skills,
                &ctx.config.mcp_servers,
                ctx.project_link.as_ref(),
            );
            let results = search.search(&args.query, kind, limit);
            let text = serde_json::to_string_pretty(&results)?;
            Ok(MetaToolOutcome {
                result: CallToolResult::text(text),
                tools_list_changed: false,
            })
        }
        "hub_load_skills" => {
            let args: HubLoadSkillsArgs = parse_args(params.arguments.clone())?;
            if args.names.is_empty() {
                return Err(McpError::InvalidParams(
                    "names must contain at least one skill".to_string(),
                ));
            }
            let loaded = load_skills(&args.names, &ctx.skills, ctx.project_link.as_ref());
            let mut all_err = true;
            let mut sections = Vec::with_capacity(loaded.len());

            for (name, res) in loaded {
                match res {
                    Ok(content) => {
                        all_err = false;
                        sections.push(format!("## Skill: {name}\n\n{content}"));
                    }
                    Err(err) => {
                        sections.push(format!("## Skill: {name} (error)\n\n{err}"));
                    }
                }
            }

            let body = sections.join("\n\n---\n\n");
            let result = if all_err {
                CallToolResult::error(body)
            } else {
                CallToolResult::text(body)
            };
            Ok(MetaToolOutcome {
                result,
                tools_list_changed: false,
            })
        }
        "hub_activate_mcp" => {
            let args: HubActivateMcpArgs = parse_args(params.arguments.clone())?;
            if args.servers.is_empty() {
                return Err(McpError::InvalidParams(
                    "servers must contain at least one server name".to_string(),
                ));
            }

            let mut activated_payload = Vec::new();
            let mut errors: HashMap<String, String> = HashMap::new();
            let mut list_changed = false;

            for server_name in &args.servers {
                let eff = match ctx.resolve_server_config(server_name) {
                    Ok(eff) => eff,
                    Err(err) => {
                        errors.insert(server_name.clone(), err.to_string());
                        continue;
                    }
                };

                match ctx.pool.get_or_fetch_tools(&eff).await {
                    Ok(tools) => {
                        if let Some(cache) = &ctx.cache {
                            if let Err(err) = cache.upsert_mcp_tools(server_name, &tools) {
                                tracing::warn!(
                                    server = %server_name,
                                    error = %err,
                                    "failed to update schema cache after server activation"
                                );
                            }
                        }
                        if ctx.record_activated_tools(server_name, tools.clone()) {
                            list_changed = true;
                        }
                        activated_payload.push(json!({
                            "server": server_name,
                            "pool_key": eff.pool_key,
                            "tools": tools,
                        }));
                    }
                    Err(err) => {
                        errors.insert(server_name.clone(), err.to_string());
                    }
                }
            }

            let payload = json!({
                "activated": activated_payload,
                "errors": errors,
            });
            let text = serde_json::to_string_pretty(&payload)?;
            let result = if activated_payload.is_empty() && !errors.is_empty() {
                CallToolResult::error(text)
            } else {
                CallToolResult::text(text)
            };
            Ok(MetaToolOutcome {
                result,
                tools_list_changed: list_changed,
            })
        }
        "hub_call" => {
            let args: HubCallArgs = parse_args(params.arguments.clone())?;
            let result =
                call_downstream_tool(ctx, &args.server, &args.tool, args.arguments).await?;
            Ok(MetaToolOutcome {
                result,
                tools_list_changed: false,
            })
        }
        other => Err(McpError::ToolNotFound(other.to_string())),
    }
}

/// Calls `tool` on downstream `server` via `McpPool` (auto-spawning if needed).
pub async fn call_downstream_tool(
    ctx: &RouterContext,
    server: &str,
    tool: &str,
    arguments: Option<Value>,
) -> Result<CallToolResult, McpError> {
    let eff = ctx.resolve_server_config(server)?;
    let child = ctx
        .pool
        .get_or_spawn(&eff)
        .await
        .map_err(|e| McpError::Transport(format!("failed to spawn MCP '{server}': {e}")))?;

    let args = match arguments {
        None | Some(Value::Null) => json!({}),
        Some(other) => other,
    };

    match child.call_tool(tool, args).await {
        Ok(res) => Ok(res),
        Err(err) => match err.downcast::<McpError>() {
            Ok(mcp_err) => Err(mcp_err),
            Err(other) => Err(McpError::Transport(other.to_string())),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use crate::config::McpServerConfig;

    const MOCK_MCP_SERVER_SCRIPT: &str = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mock-echo","version":"0.1.0"}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object","properties":{"msg":{"type":"string"}}}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"echo-ok:%s"}]}}\n' "$id" "${CONDUIT_ECHO_TAG:-default}"
      ;;
  esac
done
"#;

    fn test_context() -> RouterContext {
        let mut config = Config::default();
        config.mcp_servers.insert(
            "echo_srv".to_string(),
            McpServerConfig {
                command: "sh".to_string(),
                args: vec!["-c".to_string(), MOCK_MCP_SERVER_SCRIPT.to_string()],
                env: HashMap::new(),
                idle_timeout_secs: Some(60),
                description: "Echo server".to_string(),
                tags: vec!["utility".to_string()],
            },
        );

        let project_link = ProjectLink::parse(
            PathBuf::from("/tmp/demo/conduit.md"),
            "---\nproject: demo\nskills: [rust-dev]\nmcps:\n  - name: echo_srv\n    env:\n      CONDUIT_ECHO_TAG: project-override\n---\n\nProject body.\n",
        )
        .unwrap();

        let skills = vec![SkillEntry {
            name: "rust-dev".to_string(),
            description: "Rust development guidelines".to_string(),
            tags: vec!["rust".to_string()],
            path: PathBuf::from("/skills/rust-dev.md"),
            content: "# Rust Dev\n\nWrite clean Rust.\n".to_string(),
        }];

        let cache = Arc::new(SchemaCache::open_in_memory().unwrap());
        cache.upsert_skills(&skills).unwrap();

        RouterContext::new(
            config,
            Some(project_link),
            Some(cache),
            skills,
            Arc::new(McpPool::new()),
        )
    }

    #[tokio::test]
    async fn meta_tools_search_load_activate_and_call() {
        let ctx = test_context();

        // 1. hub_search
        let search_out = execute_meta_tool(
            &ctx,
            &CallToolParams {
                name: "hub_search".to_string(),
                arguments: Some(json!({ "query": "rust", "kind": "skill", "limit": 5 })),
            },
        )
        .await
        .unwrap();
        assert!(!search_out.tools_list_changed);
        let tool_content_json = serde_json::to_string(&search_out.result).unwrap();
        assert!(tool_content_json.contains("rust-dev"));

        // 2. hub_load_skills (including virtual "project" skill)
        let load_out = execute_meta_tool(
            &ctx,
            &CallToolParams {
                name: "hub_load_skills".to_string(),
                arguments: Some(json!({ "names": ["project", "rust-dev"] })),
            },
        )
        .await
        .unwrap();
        let load_json = serde_json::to_string(&load_out.result).unwrap();
        assert!(load_json.contains("Project body."));
        assert!(load_json.contains("Write clean Rust."));

        // 3. hub_activate_mcp
        let act_out = execute_meta_tool(
            &ctx,
            &CallToolParams {
                name: "hub_activate_mcp".to_string(),
                arguments: Some(json!({ "servers": ["echo_srv"] })),
            },
        )
        .await
        .unwrap();
        assert!(act_out.tools_list_changed);
        let act_text = match &act_out.result.content[0] {
            crate::protocol::mcp::ToolContent::Text { text } => text,
            other => panic!("expected text content, got {other:?}"),
        };
        let act_val: Value = serde_json::from_str(act_text).unwrap();
        assert!(act_val["activated"][0]["pool_key"]
            .as_str()
            .unwrap()
            .starts_with("echo_srv@"));
        assert_eq!(act_val["activated"][0]["tools"][0]["name"], "echo");

        let prefixed = ctx.activated_prefixed_tools();
        assert_eq!(prefixed.len(), 1);
        assert_eq!(prefixed[0].name, "echo_srv__echo");

        // Verify SchemaCache was updated with downstream tools
        let cached = ctx
            .cache
            .as_ref()
            .unwrap()
            .get_mcp_tools("echo_srv")
            .unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].name, "echo");

        // 4. hub_call (verifies project override env var was applied)
        let call_out = execute_meta_tool(
            &ctx,
            &CallToolParams {
                name: "hub_call".to_string(),
                arguments: Some(json!({
                    "server": "echo_srv",
                    "tool": "echo",
                    "arguments": { "msg": "hi" }
                })),
            },
        )
        .await
        .unwrap();
        let call_json = serde_json::to_string(&call_out.result).unwrap();
        assert!(call_json.contains("echo-ok:project-override"));

        ctx.pool.shutdown_all().await;
    }
}
