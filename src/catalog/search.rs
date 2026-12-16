use std::cmp::Ordering;
use std::collections::HashMap;

use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as MatcherConfig, Matcher, Utf32Str};
use serde::{Deserialize, Serialize};

use crate::catalog::scanner::SkillEntry;
use crate::catalog::schema_cache::SchemaCache;
use crate::config::McpServerConfig;
use crate::project_link::ProjectLink;

const PINNED_MULTIPLIER: f64 = 1.5;
const PINNED_BONUS: f64 = 100.0;
const FTS_WEIGHT: f64 = 20.0;

/// Ranked result returned by [`HybridSearch::search`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchResult {
    pub id: String,
    /// One of `"skill"`, `"mcp_tool"`, or `"mcp_server"`.
    pub kind: String,
    pub score: f64,
    pub pinned: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
}

/// Hybrid FTS5 + `nucleo-matcher` fuzzy search across skills, cached MCP tools,
/// configured MCP servers, and the virtual `"project"` skill.
pub struct HybridSearch<'a> {
    pub cache: Option<&'a SchemaCache>,
    pub skills: &'a [SkillEntry],
    pub mcp_servers: &'a HashMap<String, McpServerConfig>,
    pub project_link: Option<&'a ProjectLink>,
}

struct Candidate {
    id: String,
    kind: &'static str,
    primary_name: String,
    summary: String,
    haystack: String,
    pinned: bool,
    server: Option<String>,
}

impl<'a> HybridSearch<'a> {
    pub fn new(
        cache: Option<&'a SchemaCache>,
        skills: &'a [SkillEntry],
        mcp_servers: &'a HashMap<String, McpServerConfig>,
        project_link: Option<&'a ProjectLink>,
    ) -> Self {
        Self {
            cache,
            skills,
            mcp_servers,
            project_link,
        }
    }

    /// Searches the catalog, returning up to `limit` results sorted by descending relevance.
    pub fn search(
        &self,
        query: &str,
        kind_filter: Option<&str>,
        limit: usize,
    ) -> Vec<SearchResult> {
        if limit == 0 {
            return Vec::new();
        }

        let trimmed_query = query.trim();
        let fts_scores = self.collect_fts_scores(trimmed_query, kind_filter, limit);
        let candidates = self.collect_candidates(kind_filter);

        let mut matcher = Matcher::new(MatcherConfig::DEFAULT);
        let pattern = if trimmed_query.is_empty() {
            None
        } else {
            Some(Pattern::new(
                trimmed_query,
                CaseMatching::Ignore,
                Normalization::Smart,
                AtomKind::Fuzzy,
            ))
        };
        let mut utf32_buf = Vec::new();

        let mut results = Vec::new();
        for cand in candidates {
            let base_score = match &pattern {
                None => 1.0,
                Some(pat) => {
                    let name_fuzzy = pat
                        .score(
                            Utf32Str::new(&cand.primary_name, &mut utf32_buf),
                            &mut matcher,
                        )
                        .unwrap_or(0) as f64;
                    let id_fuzzy = if cand.id != cand.primary_name {
                        pat.score(Utf32Str::new(&cand.id, &mut utf32_buf), &mut matcher)
                            .unwrap_or(0) as f64
                    } else {
                        name_fuzzy
                    };
                    let text_fuzzy = pat
                        .score(Utf32Str::new(&cand.haystack, &mut utf32_buf), &mut matcher)
                        .unwrap_or(0) as f64;
                    let fts = fts_scores
                        .get(&(cand.kind.to_string(), cand.id.clone()))
                        .copied()
                        .unwrap_or(0.0);

                    let best_name = name_fuzzy.max(id_fuzzy);
                    if best_name == 0.0 && text_fuzzy == 0.0 && fts == 0.0 {
                        continue;
                    }

                    best_name * 1.5 + text_fuzzy + fts
                }
            };

            let final_score = if cand.pinned {
                base_score * PINNED_MULTIPLIER + PINNED_BONUS
            } else {
                base_score
            };

            results.push(SearchResult {
                id: cand.id,
                kind: cand.kind.to_string(),
                score: final_score,
                pinned: cand.pinned,
                summary: cand.summary,
                server: cand.server,
            });
        }

        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(Ordering::Equal)
                .then_with(|| b.pinned.cmp(&a.pinned))
                .then_with(|| a.id.cmp(&b.id))
        });
        results.truncate(limit);
        results
    }

    fn collect_fts_scores(
        &self,
        query: &str,
        kind_filter: Option<&str>,
        limit: usize,
    ) -> HashMap<(String, String), f64> {
        let mut scores = HashMap::new();
        let Some(cache) = self.cache else {
            return scores;
        };
        if query.is_empty() {
            return scores;
        }

        let fts_kind = match kind_filter {
            Some("skill") => Some("skill"),
            Some("mcp_tool") => Some("mcp_tool"),
            Some("mcp_server") => return scores,
            _ => None,
        };

        let fetch_limit = limit.saturating_mul(4).max(50);
        match cache.fts_query(query, fts_kind, fetch_limit) {
            Ok(records) => {
                for rec in records {
                    let normalized = (rec.score.max(0.0) + 1.0) * FTS_WEIGHT;
                    scores.insert((rec.kind, rec.id), normalized);
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "FTS5 query failed; falling back to fuzzy matching");
            }
        }
        scores
    }

    fn collect_candidates(&self, kind_filter: Option<&str>) -> Vec<Candidate> {
        let mut out = Vec::new();
        let include_skill = matches_kind(kind_filter, "skill");
        let include_server = matches_kind(kind_filter, "mcp_server");
        let include_tool = matches_kind(kind_filter, "mcp_tool");

        if include_skill {
            if let Some(pl) = self.project_link {
                let title = pl.project.as_deref().unwrap_or("local");
                let first_line = pl
                    .body
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("Project conduit.md context");
                let body_snippet: String = pl.body.chars().take(1024).collect();
                out.push(Candidate {
                    id: "project".to_string(),
                    kind: "skill",
                    primary_name: "project".to_string(),
                    summary: format!("Project link ({title}): {first_line}"),
                    haystack: format!(
                        "project {title} {} {} {body_snippet}",
                        pl.skills.join(" "),
                        pl.boost_tags.join(" ")
                    ),
                    pinned: true,
                    server: None,
                });
            }

            for skill in self.skills {
                let pinned = self.is_skill_pinned(skill);
                let tags = skill.tags.join(" ");
                out.push(Candidate {
                    id: skill.name.clone(),
                    kind: "skill",
                    primary_name: skill.name.clone(),
                    summary: skill.description.clone(),
                    haystack: format!("{} {} {}", skill.name, skill.description, tags),
                    pinned,
                    server: None,
                });
            }
        }

        if include_server {
            for (name, cfg) in self.mcp_servers {
                let pinned = self.is_server_pinned(name, &cfg.tags);
                let tags = cfg.tags.join(" ");
                out.push(Candidate {
                    id: name.clone(),
                    kind: "mcp_server",
                    primary_name: name.clone(),
                    summary: cfg.description.clone(),
                    haystack: format!("{} {} {}", name, cfg.description, tags),
                    pinned,
                    server: Some(name.clone()),
                });
            }
        }

        if include_tool {
            if let Some(cache) = self.cache {
                match cache.list_all_mcp_tools() {
                    Ok(tools) => {
                        for (server, tool) in tools {
                            let server_tags = self
                                .mcp_servers
                                .get(&server)
                                .map(|c| c.tags.as_slice())
                                .unwrap_or(&[]);
                            let pinned = self.is_server_pinned(&server, server_tags);
                            let desc = tool.description.unwrap_or_default();
                            let id = format!("{server}:{}", tool.name);
                            let tags = server_tags.join(" ");
                            out.push(Candidate {
                                id,
                                kind: "mcp_tool",
                                primary_name: tool.name.clone(),
                                summary: desc.clone(),
                                haystack: format!("{server} {} {desc} {tags}", tool.name),
                                pinned,
                                server: Some(server),
                            });
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to list cached MCP tools");
                    }
                }
            }
        }

        out
    }

    fn is_skill_pinned(&self, skill: &SkillEntry) -> bool {
        let Some(pl) = self.project_link else {
            return false;
        };
        pl.skills
            .iter()
            .any(|s| s.eq_ignore_ascii_case(&skill.name))
            || shares_any_tag(&skill.tags, &pl.boost_tags)
    }

    fn is_server_pinned(&self, server_name: &str, tags: &[String]) -> bool {
        let Some(pl) = self.project_link else {
            return false;
        };
        pl.mcps
            .iter()
            .any(|m| m.name.eq_ignore_ascii_case(server_name))
            || shares_any_tag(tags, &pl.boost_tags)
    }
}

/// Loads Markdown content for each requested skill name, including the virtual `"project"` skill.
pub fn load_skills(
    names: &[String],
    skills: &[SkillEntry],
    project_link: Option<&ProjectLink>,
) -> Vec<(String, Result<String, String>)> {
    names
        .iter()
        .map(|name| {
            if name == "project" {
                let res = match project_link {
                    Some(pl) => Ok(pl.as_virtual_skill_markdown()),
                    None => Err("no project conduit.md found".to_string()),
                };
                return (name.clone(), res);
            }

            let found = skills
                .iter()
                .find(|s| s.name == *name)
                .or_else(|| skills.iter().find(|s| s.name.eq_ignore_ascii_case(name)));

            let res = match found {
                Some(entry) => Ok(entry.content.clone()),
                None => Err(format!("skill not found: {name}")),
            };
            (name.clone(), res)
        })
        .collect()
}

fn matches_kind(filter: Option<&str>, kind: &str) -> bool {
    match filter {
        None | Some("") | Some("all") => true,
        Some("mcp") => kind == "mcp_tool" || kind == "mcp_server",
        Some(other) => other == kind,
    }
}

fn shares_any_tag(item_tags: &[String], boost_tags: &[String]) -> bool {
    item_tags
        .iter()
        .any(|t| boost_tags.iter().any(|b| t.eq_ignore_ascii_case(b)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::mcp::Tool;
    use serde_json::json;
    use std::path::PathBuf;

    fn make_skill(name: &str, desc: &str, tags: &[&str]) -> SkillEntry {
        SkillEntry {
            name: name.to_string(),
            description: desc.to_string(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
            path: PathBuf::from(format!("/skills/{name}.md")),
            content: format!("# {name}\n\n{desc}\n"),
        }
    }

    fn make_server(desc: &str, tags: &[&str]) -> McpServerConfig {
        McpServerConfig {
            command: "npx".to_string(),
            args: vec![],
            env: HashMap::new(),
            idle_timeout_secs: None,
            description: desc.to_string(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn make_tool(name: &str, desc: &str) -> Tool {
        Tool {
            name: name.to_string(),
            description: Some(desc.to_string()),
            input_schema: json!({"type": "object"}),
            annotations: None,
        }
    }

    #[test]
    fn hybrid_search_combines_fts_and_fuzzy_and_applies_project_boost() {
        let cache = SchemaCache::open_in_memory().unwrap();
        let skills = vec![
            make_skill(
                "postgres-perf",
                "Optimize SQL queries and indexes",
                &["sql", "db"],
            ),
            make_skill("postgres-backup", "Database backup procedures", &["ops"]),
            make_skill("react-hooks", "React state and effect hooks", &["frontend"]),
        ];
        cache.upsert_skills(&skills).unwrap();
        cache
            .upsert_mcp_tools(
                "postgres",
                &[make_tool(
                    "run_query",
                    "Execute a SQL query against PostgreSQL",
                )],
            )
            .unwrap();
        cache
            .upsert_mcp_tools(
                "github",
                &[make_tool("create_issue", "Open a GitHub issue")],
            )
            .unwrap();

        let mut servers = HashMap::new();
        servers.insert(
            "postgres".to_string(),
            make_server("PostgreSQL database MCP", &["sql", "db"]),
        );
        servers.insert(
            "github".to_string(),
            make_server("GitHub repository MCP", &["git"]),
        );

        let project_link = ProjectLink::parse(
            PathBuf::from("/repo/conduit.md"),
            r#"---
project: billing-api
skills:
  - postgres-backup
mcps:
  - postgres
boost_tags:
  - sql
---

Always use read replicas for analytics queries.
"#,
        )
        .unwrap();

        let engine = HybridSearch::new(Some(&cache), &skills, &servers, Some(&project_link));

        // Fuzzy + FTS match for "postgres" boosts pinned items above unpinned ones.
        let results = engine.search("postgres", None, 10);
        assert!(!results.is_empty());
        assert!(results
            .iter()
            .any(|r| r.id == "postgres:run_query" && r.kind == "mcp_tool" && r.pinned));
        assert!(results
            .iter()
            .any(|r| r.id == "postgres" && r.kind == "mcp_server" && r.pinned));
        assert!(results
            .iter()
            .any(|r| r.id == "postgres-perf" && r.kind == "skill" && r.pinned));

        // Fuzzy typo/subsequence matching ("crtissu" -> "create_issue").
        let fuzzy = engine.search("crtissu", Some("mcp_tool"), 5);
        assert_eq!(fuzzy.len(), 1);
        assert_eq!(fuzzy[0].id, "github:create_issue");
        assert_eq!(fuzzy[0].server.as_deref(), Some("github"));
        assert!(!fuzzy[0].pinned);

        // Virtual "project" skill is searchable.
        let proj = engine.search("project", Some("skill"), 5);
        assert!(proj.iter().any(|r| r.id == "project" && r.pinned));
    }

    #[test]
    fn load_skills_supports_virtual_project_skill_and_missing_errors() {
        let skills = vec![make_skill("rust-async", "Tokio patterns", &["rust"])];
        let project_link = ProjectLink::parse(
            PathBuf::from("/repo/conduit.md"),
            "---\nproject: billing-api\nskills:\n  - rust-async\n---\nUse sqlx.\n",
        )
        .unwrap();

        let requested = vec![
            "project".to_string(),
            "rust-async".to_string(),
            "nonexistent".to_string(),
        ];

        let loaded = load_skills(&requested, &skills, Some(&project_link));
        assert_eq!(loaded.len(), 3);

        assert_eq!(loaded[0].0, "project");
        let project_md = loaded[0].1.as_ref().unwrap();
        assert!(project_md.contains("# Project: billing-api"));
        assert!(project_md.contains("Use sqlx."));

        assert_eq!(loaded[1].0, "rust-async");
        assert!(loaded[1].1.as_ref().unwrap().contains("Tokio patterns"));

        assert_eq!(loaded[2].0, "nonexistent");
        assert!(loaded[2].1.is_err());

        // Without project_link, loading "project" returns an error.
        let no_proj = load_skills(&["project".to_string()], &skills, None);
        assert!(no_proj[0].1.is_err());
    }
}
