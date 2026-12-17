use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as MatcherConfig, Matcher, Utf32Str};
use serde::{Deserialize, Serialize};

/// Metadata describing a curated MCP server in the Conduit built-in registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub name: String,
    pub description: String,
    pub command: String,
    pub args: Vec<String>,
    pub tags: Vec<String>,
    pub homepage: String,
    pub env_required: Vec<String>,
}

fn entry(
    name: &str,
    description: &str,
    command: &str,
    args: &[&str],
    tags: &[&str],
    homepage: &str,
    env_required: &[&str],
) -> RegistryEntry {
    RegistryEntry {
        name: name.to_string(),
        description: description.to_string(),
        command: command.to_string(),
        args: args.iter().map(|s| (*s).to_string()).collect(),
        tags: tags.iter().map(|s| (*s).to_string()).collect(),
        homepage: homepage.to_string(),
        env_required: env_required.iter().map(|s| (*s).to_string()).collect(),
    }
}

/// Returns the built-in catalog of popular real-world MCP servers.
pub fn builtin_registry() -> Vec<RegistryEntry> {
    vec![
        entry(
            "github",
            "GitHub repositories, issues, pull requests, branches, and code search via GitHub API.",
            "npx",
            &["-y", "@modelcontextprotocol/server-github"],
            &["git", "github", "vcs", "issues", "pr", "code"],
            "https://github.com/modelcontextprotocol/servers/tree/main/src/github",
            &["GITHUB_PERSONAL_ACCESS_TOKEN"],
        ),
        entry(
            "postgres",
            "Read-only PostgreSQL database schema inspection and SQL query execution.",
            "npx",
            &["-y", "@modelcontextprotocol/server-postgres", "${DATABASE_URL}"],
            &["database", "sql", "postgres", "postgresql", "db"],
            "https://github.com/modelcontextprotocol/servers/tree/main/src/postgres",
            &["DATABASE_URL"],
        ),
        entry(
            "sqlite",
            "SQLite database interaction, schema analysis, and business intelligence queries.",
            "uvx",
            &["mcp-server-sqlite", "--db-path", "./data.db"],
            &["database", "sql", "sqlite", "db", "local"],
            "https://github.com/modelcontextprotocol/servers/tree/main/src/sqlite",
            &[],
        ),
        entry(
            "filesystem",
            "Secure configurable local filesystem access for reading, writing, and searching files.",
            "npx",
            &["-y", "@modelcontextprotocol/server-filesystem", "."],
            &["files", "filesystem", "fs", "local", "io"],
            "https://github.com/modelcontextprotocol/servers/tree/main/src/filesystem",
            &[],
        ),
        entry(
            "memory",
            "Knowledge graph-based persistent memory across sessions using local entities and relations.",
            "npx",
            &["-y", "@modelcontextprotocol/server-memory"],
            &["memory", "knowledge-graph", "context", "persistence"],
            "https://github.com/modelcontextprotocol/servers/tree/main/src/memory",
            &[],
        ),
        entry(
            "fetch",
            "Web content fetching and HTML-to-Markdown conversion for efficient LLM consumption.",
            "uvx",
            &["mcp-server-fetch"],
            &["http", "web", "fetch", "markdown", "scraping"],
            "https://github.com/modelcontextprotocol/servers/tree/main/src/fetch",
            &[],
        ),
        entry(
            "brave-search",
            "Web and local search powered by the Brave Search API.",
            "npx",
            &["-y", "@modelcontextprotocol/server-brave-search"],
            &["search", "web", "brave", "internet"],
            "https://github.com/modelcontextprotocol/servers/tree/main/src/brave-search",
            &["BRAVE_API_KEY"],
        ),
        entry(
            "puppeteer",
            "Headless Chrome browser automation for navigation, screenshots, and DOM interaction.",
            "npx",
            &["-y", "@modelcontextprotocol/server-puppeteer"],
            &["browser", "automation", "puppeteer", "chrome", "e2e"],
            "https://github.com/modelcontextprotocol/servers/tree/main/src/puppeteer",
            &[],
        ),
        entry(
            "playwright",
            "Cross-browser automation and accessibility-tree inspection via Microsoft Playwright.",
            "npx",
            &["-y", "@playwright/mcp@latest"],
            &["browser", "automation", "playwright", "testing", "e2e"],
            "https://github.com/microsoft/playwright-mcp",
            &[],
        ),
        entry(
            "slack",
            "Slack workspace messaging, channel listing, thread replies, and user lookup.",
            "npx",
            &["-y", "@modelcontextprotocol/server-slack"],
            &["chat", "messaging", "slack", "team"],
            "https://github.com/modelcontextprotocol/servers/tree/main/src/slack",
            &["SLACK_BOT_TOKEN", "SLACK_TEAM_ID"],
        ),
        entry(
            "linear",
            "Linear issue tracking, project cycles, triage, and roadmap management.",
            "npx",
            &["-y", "mcp-remote", "https://mcp.linear.app/sse"],
            &["issues", "project-management", "linear", "tickets"],
            "https://linear.app/docs/mcp",
            &["LINEAR_API_KEY"],
        ),
        entry(
            "sentry",
            "Retrieve and analyze Sentry error events, stack traces, and release issues.",
            "uvx",
            &["mcp-server-sentry"],
            &["observability", "errors", "sentry", "monitoring", "logs"],
            "https://github.com/modelcontextprotocol/servers/tree/main/src/sentry",
            &["SENTRY_AUTH_TOKEN"],
        ),
        entry(
            "cloudflare",
            "Manage Cloudflare Workers, KV, R2, D1, and DNS configurations.",
            "npx",
            &["-y", "@cloudflare/mcp-server-cloudflare"],
            &["cloud", "cloudflare", "workers", "dns", "edge"],
            "https://github.com/cloudflare/mcp-server-cloudflare",
            &["CLOUDFLARE_API_TOKEN"],
        ),
        entry(
            "docker",
            "Inspect and manage Docker containers, images, volumes, and compose stacks.",
            "uvx",
            &["mcp-server-docker"],
            &["containers", "docker", "devops", "infra"],
            "https://github.com/ckreiling/mcp-server-docker",
            &[],
        ),
        entry(
            "kubernetes",
            "Kubernetes cluster inspection, pods, deployments, logs, and kubectl operations.",
            "npx",
            &["-y", "mcp-server-kubernetes"],
            &["k8s", "kubernetes", "containers", "devops", "cluster"],
            "https://github.com/Flux159/mcp-server-kubernetes",
            &[],
        ),
        entry(
            "git",
            "Local Git repository inspection, diffs, commit history, branches, and status.",
            "uvx",
            &["mcp-server-git"],
            &["git", "vcs", "diff", "repository", "local"],
            "https://github.com/modelcontextprotocol/servers/tree/main/src/git",
            &[],
        ),
        entry(
            "sequential-thinking",
            "Dynamic and reflective problem-solving through structured sequential thought chains.",
            "npx",
            &["-y", "@modelcontextprotocol/server-sequential-thinking"],
            &["reasoning", "planning", "thinking"],
            "https://github.com/modelcontextprotocol/servers/tree/main/src/sequentialthinking",
            &[],
        ),
        entry(
            "context7",
            "Up-to-date, version-specific library documentation and code examples for LLMs.",
            "npx",
            &["-y", "@upstash/context7-mcp"],
            &["docs", "documentation", "libraries", "search"],
            "https://github.com/upstash/context7",
            &[],
        ),
    ]
}

/// Searches the built-in MCP server registry by name, tags, description, and command.
/// Empty queries return the full built-in registry.
pub fn search_registry(query: &str) -> Vec<RegistryEntry> {
    let entries = builtin_registry();
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return entries;
    }

    let query_lower = trimmed.to_lowercase();
    let tokens: Vec<&str> = query_lower.split_whitespace().collect();
    let mut matcher = Matcher::new(MatcherConfig::DEFAULT);
    let pattern = Pattern::new(
        trimmed,
        CaseMatching::Ignore,
        Normalization::Smart,
        AtomKind::Fuzzy,
    );

    let mut scored: Vec<(u32, usize, RegistryEntry)> = Vec::new();
    for (idx, item) in entries.into_iter().enumerate() {
        let name_lower = item.name.to_lowercase();
        let desc_lower = item.description.to_lowercase();
        let cmd_lower = item.command.to_lowercase();
        let tags_lower: Vec<String> = item.tags.iter().map(|t| t.to_lowercase()).collect();

        let mut score: u32 = 0;

        if name_lower == query_lower {
            score += 10_000;
        } else if name_lower.starts_with(&query_lower) {
            score += 5_000;
        } else if name_lower.contains(&query_lower) {
            score += 2_500;
        }

        if tags_lower.iter().any(|t| t == &query_lower) {
            score += 3_000;
        } else if tags_lower.iter().any(|t| t.contains(&query_lower)) {
            score += 1_500;
        }

        if desc_lower.contains(&query_lower) {
            score += 800;
        }
        if cmd_lower.contains(&query_lower) {
            score += 400;
        }

        if tokens.len() > 1 {
            let haystack = format!(
                "{} {} {} {}",
                name_lower,
                tags_lower.join(" "),
                desc_lower,
                cmd_lower
            );
            if tokens.iter().all(|tok| haystack.contains(tok)) {
                score += 1_200;
            }
        }

        if score == 0 {
            let combined = format!("{} {} {}", item.name, item.tags.join(" "), item.description);
            let mut buf = Vec::new();
            let hay = Utf32Str::new(&combined, &mut buf);
            if let Some(fuzzy) = pattern.score(hay, &mut matcher) {
                score = fuzzy;
            }
        }

        if score > 0 {
            scored.push((score, idx, item));
        }
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, item)| item).collect()
}

/// Parses a GitHub skill/MCP spec of the form `github:user/repo[/path]` into
/// `(user, repo, Option<path>)`.
pub fn parse_github_skill_spec(spec: &str) -> Option<(String, String, Option<String>)> {
    let trimmed = spec.trim();
    let rest = trimmed.strip_prefix("github:")?;
    if rest.is_empty() {
        return None;
    }

    let mut parts = rest.splitn(3, '/');
    let user = parts.next()?.trim();
    let repo = parts.next()?.trim();
    let raw_path = parts.next().map(|p| p.trim_matches('/'));

    if !is_valid_github_segment(user) || !is_valid_github_segment(repo) {
        return None;
    }

    let path = match raw_path {
        Some(p) if !p.is_empty() => {
            if p.split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
            {
                return None;
            }
            Some(p.to_string())
        }
        _ => None,
    };

    Some((user.to_string(), repo.to_string(), path))
}

fn is_valid_github_segment(seg: &str) -> bool {
    !seg.is_empty() && seg != "." && seg != ".." && !seg.chars().any(char::is_whitespace)
}

fn format_toml_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        key.to_string()
    } else {
        toml::Value::String(key.to_string()).to_string()
    }
}

fn format_toml_string(val: &str) -> String {
    toml::Value::String(val.to_string()).to_string()
}

fn format_toml_string_array(items: &[String]) -> String {
    let formatted: Vec<String> = items.iter().map(|s| format_toml_string(s)).collect();
    format!("[{}]", formatted.join(", "))
}

/// Renders a `RegistryEntry` as a ready-to-paste `config.toml` `[mcp_servers.<name>]` snippet.
pub fn to_config_toml_snippet(entry: &RegistryEntry) -> String {
    let key = format_toml_key(&entry.name);
    let mut lines = vec![
        format!("[mcp_servers.{key}]"),
        format!("command = {}", format_toml_string(&entry.command)),
        format!("args = {}", format_toml_string_array(&entry.args)),
        format!("description = {}", format_toml_string(&entry.description)),
    ];

    if !entry.tags.is_empty() {
        lines.push(format!("tags = {}", format_toml_string_array(&entry.tags)));
    }

    if !entry.env_required.is_empty() {
        lines.push(String::new());
        lines.push(format!("[mcp_servers.{key}.env]"));
        for var in &entry.env_required {
            let env_key = format_toml_key(var);
            let placeholder = format!("${{{var}}}");
            lines.push(format!("{env_key} = {}", format_toml_string(&placeholder)));
        }
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_registry_contains_at_least_16_expected_servers() {
        let reg = builtin_registry();
        assert!(reg.len() >= 16, "expected >= 16 servers, got {}", reg.len());

        let expected = [
            "github",
            "postgres",
            "sqlite",
            "filesystem",
            "memory",
            "fetch",
            "brave-search",
            "puppeteer",
            "playwright",
            "slack",
            "linear",
            "sentry",
            "cloudflare",
            "docker",
            "kubernetes",
            "git",
        ];
        for name in expected {
            assert!(
                reg.iter().any(|e| e.name == name),
                "missing expected registry entry '{name}'"
            );
        }
    }

    #[test]
    fn search_registry_ranks_exact_and_semantic_matches() {
        let all = search_registry("");
        assert_eq!(all.len(), builtin_registry().len());

        let gh = search_registry("github");
        assert!(!gh.is_empty());
        assert_eq!(gh[0].name, "github");

        let sql = search_registry("sql");
        let names: Vec<&str> = sql.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"postgres"));
        assert!(names.contains(&"sqlite"));

        let k8s = search_registry("k8s");
        assert!(k8s.iter().any(|e| e.name == "kubernetes"));

        let fuzzy = search_registry("plywrght");
        assert!(fuzzy.iter().any(|e| e.name == "playwright"));
    }

    #[test]
    fn parse_github_skill_spec_handles_valid_and_invalid_inputs() {
        assert_eq!(
            parse_github_skill_spec("github:zensMI/conduit"),
            Some(("zensMI".to_string(), "conduit".to_string(), None))
        );
        assert_eq!(
            parse_github_skill_spec("  github:modelcontextprotocol/servers/src/github/  "),
            Some((
                "modelcontextprotocol".to_string(),
                "servers".to_string(),
                Some("src/github".to_string())
            ))
        );
        assert_eq!(
            parse_github_skill_spec("github:org/repo/"),
            Some(("org".to_string(), "repo".to_string(), None))
        );

        assert_eq!(parse_github_skill_spec("gitlab:user/repo"), None);
        assert_eq!(parse_github_skill_spec("github:"), None);
        assert_eq!(parse_github_skill_spec("github:onlyuser"), None);
        assert_eq!(parse_github_skill_spec("github:/repo"), None);
        assert_eq!(parse_github_skill_spec("github:user/"), None);
        assert_eq!(parse_github_skill_spec("github:user/repo/../secret"), None);
        assert_eq!(parse_github_skill_spec("github:../repo"), None);
    }

    #[test]
    fn to_config_toml_snippet_generates_valid_toml_for_every_entry() {
        for item in builtin_registry() {
            let snippet = to_config_toml_snippet(&item);
            let parsed: toml::Value = toml::from_str(&snippet)
                .unwrap_or_else(|e| panic!("invalid TOML for '{}': {e}\n{snippet}", item.name));
            let servers = parsed
                .get("mcp_servers")
                .and_then(|v| v.as_table())
                .expect("mcp_servers table");
            let server = servers
                .get(&item.name)
                .and_then(|v| v.as_table())
                .expect("server table");
            assert_eq!(
                server.get("command").and_then(|v| v.as_str()),
                Some(item.command.as_str())
            );
            if !item.env_required.is_empty() {
                let env_tbl = server
                    .get("env")
                    .and_then(|v| v.as_table())
                    .expect("env table");
                for req in &item.env_required {
                    assert_eq!(
                        env_tbl.get(req).and_then(|v| v.as_str()),
                        Some(format!("${{{req}}}").as_str())
                    );
                }
            }
        }
    }
}
