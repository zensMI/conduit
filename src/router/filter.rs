use anyhow::Context;
use globset::{Glob, GlobSet, GlobSetBuilder};

use crate::protocol::mcp::Tool;

/// Glob-based allow/deny filter for downstream MCP tool names.
#[derive(Debug, Clone, Default)]
pub struct ToolFilter {
    allow: Option<GlobSet>,
    deny: Option<GlobSet>,
}

impl ToolFilter {
    /// Builds a `ToolFilter` from `allow` and `deny` glob pattern lists.
    ///
    /// Semantics:
    /// - If `allow` is non-empty, a tool name must match at least one `allow` glob.
    /// - If `deny` matches, the tool is excluded (`deny` takes precedence over `allow`).
    pub fn from_config(allow: &[String], deny: &[String]) -> anyhow::Result<Self> {
        let allow_set = if allow.is_empty() {
            None
        } else {
            Some(build_globset(allow, "allow_tools")?)
        };

        let deny_set = if deny.is_empty() {
            None
        } else {
            Some(build_globset(deny, "deny_tools")?)
        };

        Ok(Self {
            allow: allow_set,
            deny: deny_set,
        })
    }

    /// Returns `true` if `tool_name` is permitted by this filter.
    pub fn is_allowed(&self, tool_name: &str) -> bool {
        if let Some(deny) = &self.deny {
            if deny.is_match(tool_name) {
                return false;
            }
        }
        match &self.allow {
            Some(allow) => allow.is_match(tool_name),
            None => true,
        }
    }

    /// Filters `tools`, keeping only tools permitted by this filter.
    pub fn filter_tools(&self, tools: Vec<Tool>) -> Vec<Tool> {
        tools
            .into_iter()
            .filter(|t| self.is_allowed(&t.name))
            .collect()
    }
}

fn build_globset(patterns: &[String], field: &str) -> anyhow::Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        let glob =
            Glob::new(pat).with_context(|| format!("invalid glob pattern '{pat}' in {field}"))?;
        builder.add(glob);
    }
    builder
        .build()
        .with_context(|| format!("failed to compile globset for {field}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dummy_tool(name: &str) -> Tool {
        Tool {
            name: name.to_string(),
            description: None,
            input_schema: json!({ "type": "object" }),
            annotations: None,
        }
    }

    #[test]
    fn empty_allow_and_deny_allows_everything() {
        let filter = ToolFilter::from_config(&[], &[]).unwrap();
        assert!(filter.is_allowed("read_file"));
        assert!(filter.is_allowed("delete_everything"));
    }

    #[test]
    fn allow_only_restricts_to_matching_globs() {
        let filter =
            ToolFilter::from_config(&["read_*".to_string(), "list_*".to_string()], &[]).unwrap();
        assert!(filter.is_allowed("read_file"));
        assert!(filter.is_allowed("list_issues"));
        assert!(!filter.is_allowed("write_file"));
        assert!(!filter.is_allowed("delete_issue"));
    }

    #[test]
    fn deny_takes_precedence_over_allow() {
        let filter = ToolFilter::from_config(
            &["read_*".to_string(), "*_file".to_string()],
            &["*_secret*".to_string(), "read_env".to_string()],
        )
        .unwrap();

        assert!(filter.is_allowed("read_file"));
        assert!(filter.is_allowed("write_file"));
        assert!(!filter.is_allowed("read_secret_file"));
        assert!(!filter.is_allowed("read_env"));
    }

    #[test]
    fn deny_only_excludes_matching_and_allows_others() {
        let filter =
            ToolFilter::from_config(&[], &["drop_*".to_string(), "*_danger".to_string()]).unwrap();
        assert!(filter.is_allowed("select_rows"));
        assert!(!filter.is_allowed("drop_table"));
        assert!(!filter.is_allowed("exec_danger"));
    }

    #[test]
    fn filter_tools_preserves_allowed_order() {
        let filter =
            ToolFilter::from_config(&["get_*".to_string()], &["*_raw".to_string()]).unwrap();
        let tools = vec![
            dummy_tool("get_user"),
            dummy_tool("get_user_raw"),
            dummy_tool("create_user"),
            dummy_tool("get_repo"),
        ];
        let filtered = filter.filter_tools(tools);
        let names: Vec<&str> = filtered.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["get_user", "get_repo"]);
    }

    #[test]
    fn invalid_glob_returns_error() {
        let err = ToolFilter::from_config(&["[unclosed".to_string()], &[]).unwrap_err();
        assert!(err.to_string().contains("allow_tools"));
    }
}
