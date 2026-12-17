use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as MatcherConfig, Matcher, Utf32Str};
use serde::{Deserialize, Serialize};

use crate::catalog::embeddings::{expand_synonyms, rrf_fuse, SemanticIndex};
use crate::catalog::scanner::SkillEntry;
use crate::catalog::schema_cache::SchemaCache;
use crate::config::McpServerConfig;
use crate::project_link::ProjectLink;

const PINNED_MULTIPLIER: f64 = 1.5;
const PINNED_BONUS: f64 = 100.0;
const FTS_WEIGHT: f64 = 20.0;
const SYNONYM_FTS_WEIGHT: f64 = 12.0;
const SYNONYM_NAME_BONUS: f64 = 40.0;
const SYNONYM_TEXT_BONUS: f64 = 25.0;
const RRF_K: f64 = 60.0;
const RRF_SCORE_SCALE: f64 = 3_000.0;
const MIN_SEMANTIC_SIMILARITY: f64 = 0.12;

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

/// Hybrid FTS5 + `nucleo-matcher` fuzzy + semantic RRF search across skills,
/// cached MCP tools, configured MCP servers, and the virtual `"project"` skill.
pub struct HybridSearch<'a> {
    pub cache: Option<&'a SchemaCache>,
    pub skills: &'a [SkillEntry],
    pub mcp_servers: &'a HashMap<String, McpServerConfig>,
    pub project_link: Option<&'a ProjectLink>,
    semantic_index: OnceLock<SemanticIndex>,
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
            semantic_index: OnceLock::new(),
        }
    }

    fn skill_semantic_index(&self) -> &SemanticIndex {
        self.semantic_index.get_or_init(|| {
            let mut index = SemanticIndex::default();
            if let Some(pl) = self.project_link {
                let title = pl.project.as_deref().unwrap_or("local");
                let body_snippet: String = pl.body.chars().take(1024).collect();
                let text = format!(
                    "project {title} {} {} {body_snippet}",
                    pl.skills.join(" "),
                    pl.boost_tags.join(" ")
                );
                index.upsert_document("project", &text);
            }
            for skill in self.skills {
                let text = format!(
                    "{} {} {}",
                    skill.name,
                    skill.description,
                    skill.tags.join(" ")
                );
                index.upsert_document(skill.name.clone(), &text);
            }
            index
        })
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
        let expanded_terms = expand_synonyms(trimmed_query);
        let extra_synonyms = extract_extra_synonyms(trimmed_query, &expanded_terms);
        let fts_scores =
            self.collect_fts_scores(trimmed_query, &extra_synonyms, kind_filter, limit);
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

        let mut skill_candidates: Vec<(Candidate, f64)> = Vec::new();
        let mut results = Vec::new();

        for cand in candidates {
            let lex_score = match &pattern {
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
                    let syn_score = compute_synonym_score(&cand, &extra_synonyms);

                    let best_name = name_fuzzy.max(id_fuzzy);
                    if best_name == 0.0 && text_fuzzy == 0.0 && fts == 0.0 && syn_score == 0.0 {
                        0.0
                    } else {
                        best_name * 1.5 + text_fuzzy + fts + syn_score
                    }
                }
            };

            if cand.kind == "skill" && pattern.is_some() {
                skill_candidates.push((cand, lex_score));
                continue;
            }

            if pattern.is_some() && lex_score == 0.0 {
                continue;
            }

            let final_score = apply_pin_boost(lex_score, cand.pinned);
            results.push(SearchResult {
                id: cand.id,
                kind: cand.kind.to_string(),
                score: final_score,
                pinned: cand.pinned,
                summary: cand.summary,
                server: cand.server,
            });
        }

        if !skill_candidates.is_empty() {
            let mut skill_lex_ranking: Vec<(String, f64)> = skill_candidates
                .iter()
                .filter(|(_, score)| *score > 0.0)
                .map(|(cand, score)| (cand.id.clone(), *score))
                .collect();
            skill_lex_ranking.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });

            let semantic_query = if expanded_terms.is_empty() {
                trimmed_query.to_string()
            } else {
                format!("{trimmed_query} {}", expanded_terms.join(" "))
            };
            let sem_limit = skill_candidates.len().max(limit);
            let skill_sem_ranking: Vec<(String, f64)> = self
                .skill_semantic_index()
                .search(&semantic_query, sem_limit)
                .into_iter()
                .filter(|(_, sim)| *sim >= MIN_SEMANTIC_SIMILARITY)
                .collect();

            let fused_scores: HashMap<String, f64> =
                rrf_fuse(&[skill_lex_ranking, skill_sem_ranking], RRF_K)
                    .into_iter()
                    .map(|(id, rrf)| (id, rrf * RRF_SCORE_SCALE))
                    .collect();

            for (cand, _) in skill_candidates {
                let Some(&base_score) = fused_scores.get(&cand.id) else {
                    continue;
                };
                let final_score = apply_pin_boost(base_score, cand.pinned);
                results.push(SearchResult {
                    id: cand.id,
                    kind: cand.kind.to_string(),
                    score: final_score,
                    pinned: cand.pinned,
                    summary: cand.summary,
                    server: cand.server,
                });
            }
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

    /// Suggests up to `limit` closest skill names for a misspelled/missing skill name
    /// using `nucleo-matcher` fuzzy scoring combined with typo edit-distance ranking.
    pub fn suggest_skill_names(&self, missing_name: &str, limit: usize) -> Vec<String> {
        let trimmed = missing_name.trim();
        if limit == 0 || trimmed.is_empty() {
            return Vec::new();
        }

        let mut candidate_names: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        if self.project_link.is_some() && seen.insert("project".to_string()) {
            candidate_names.push("project".to_string());
        }
        for skill in self.skills {
            if seen.insert(skill.name.clone()) {
                candidate_names.push(skill.name.clone());
            }
        }
        if candidate_names.is_empty() {
            return Vec::new();
        }

        let mut matcher = Matcher::new(MatcherConfig::DEFAULT);
        let mut utf32_buf = Vec::new();
        let full_pattern = Pattern::new(
            trimmed,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
        );
        let token_patterns: Vec<Pattern> = trimmed
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| t.chars().count() >= 2)
            .map(|tok| {
                Pattern::new(
                    tok,
                    CaseMatching::Ignore,
                    Normalization::Smart,
                    AtomKind::Fuzzy,
                )
            })
            .collect();

        let query_lower = trimmed.to_ascii_lowercase();
        let query_len = query_lower.chars().count();
        let max_edits = match query_len {
            0..=3 => 1,
            4..=8 => 2,
            _ => 3,
        };

        let mut scored: Vec<(i64, usize, String)> = Vec::new();
        for name in candidate_names {
            let full_fuzzy = full_pattern
                .score(Utf32Str::new(&name, &mut utf32_buf), &mut matcher)
                .unwrap_or(0) as i64;

            let token_fuzzy: i64 = token_patterns
                .iter()
                .filter_map(|pat| {
                    pat.score(Utf32Str::new(&name, &mut utf32_buf), &mut matcher)
                        .map(i64::from)
                })
                .sum();

            let dist = damerau_levenshtein(&query_lower, &name.to_ascii_lowercase());
            if full_fuzzy == 0 && token_fuzzy == 0 && dist > max_edits {
                continue;
            }

            let edit_bonus = if dist <= max_edits {
                ((max_edits + 1 - dist) as i64) * 100
            } else {
                0
            };
            let composite = full_fuzzy * 10 + token_fuzzy * 3 + edit_bonus;
            scored.push((composite, dist, name));
        }

        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });

        scored
            .into_iter()
            .take(limit)
            .map(|(_, _, name)| name)
            .collect()
    }

    fn collect_fts_scores(
        &self,
        query: &str,
        extra_synonyms: &[String],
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

        if !extra_synonyms.is_empty() {
            let syn_query = extra_synonyms.join(" ");
            match cache.fts_query(&syn_query, fts_kind, fetch_limit) {
                Ok(records) => {
                    for rec in records {
                        let normalized = (rec.score.max(0.0) + 1.0) * SYNONYM_FTS_WEIGHT;
                        scores
                            .entry((rec.kind, rec.id))
                            .and_modify(|existing| *existing = existing.max(normalized))
                            .or_insert(normalized);
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "FTS5 synonym query failed");
                }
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

fn apply_pin_boost(base_score: f64, pinned: bool) -> f64 {
    if pinned {
        base_score * PINNED_MULTIPLIER + PINNED_BONUS
    } else {
        base_score
    }
}

fn tokenize_alnum_lower(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in input.chars() {
        if ch.is_alphanumeric() {
            if ch.is_uppercase()
                && !current.is_empty()
                && current
                    .chars()
                    .last()
                    .is_some_and(|prev| prev.is_lowercase())
            {
                tokens.push(std::mem::take(&mut current));
            }
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn extract_extra_synonyms(query: &str, expanded_terms: &[String]) -> Vec<String> {
    let orig_tokens: HashSet<String> = tokenize_alnum_lower(query).into_iter().collect();
    expanded_terms
        .iter()
        .filter(|term| !orig_tokens.contains(*term))
        .cloned()
        .collect()
}

fn matches_synonym(text: &str, syn: &str) -> bool {
    if tokenize_alnum_lower(text).iter().any(|tok| tok == syn) {
        return true;
    }
    syn.len() >= 4 && text.to_ascii_lowercase().contains(syn)
}

fn compute_synonym_score(cand: &Candidate, extra_synonyms: &[String]) -> f64 {
    if extra_synonyms.is_empty() {
        return 0.0;
    }
    let mut total = 0.0;
    for syn in extra_synonyms {
        let name_hit = matches_synonym(&cand.primary_name, syn)
            || (cand.id != cand.primary_name && matches_synonym(&cand.id, syn));
        if name_hit {
            total += SYNONYM_NAME_BONUS;
        } else if matches_synonym(&cand.haystack, syn) {
            total += SYNONYM_TEXT_BONUS;
        }
    }
    total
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

fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let n = a_chars.len();
    let m = b_chars.len();
    if n == 0 {
        return m;
    }
    if m == 0 {
        return n;
    }

    let mut d = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }

    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(a_chars[i - 1] != b_chars[j - 1]);
            let mut val = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1
                && j > 1
                && a_chars[i - 1] == b_chars[j - 2]
                && a_chars[i - 2] == b_chars[j - 1]
            {
                val = val.min(d[i - 2][j - 2] + cost);
            }
            d[i][j] = val;
        }
    }

    d[n][m]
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
            ..Default::default()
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
            ..Default::default()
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

    #[test]
    fn suggest_skill_names_handles_typos_limits_and_project_link() {
        let skills = vec![
            make_skill("rust-async", "Tokio async patterns", &["rust"]),
            make_skill("tokio-patterns", "Structured concurrency", &["tokio"]),
            make_skill("sql-tuning", "Query optimization", &["sql"]),
            make_skill("git-tips", "Clean git history", &["git"]),
        ];
        let servers = HashMap::new();
        let project_link = ProjectLink::parse(
            PathBuf::from("/repo/conduit.md"),
            "---\nproject: demo\n---\nNotes.\n",
        )
        .unwrap();

        let engine = HybridSearch::new(None, &skills, &servers, Some(&project_link));

        // Missing char / subsequence typo
        let s1 = engine.suggest_skill_names("rst-async", 3);
        assert_eq!(s1.first().map(String::as_str), Some("rust-async"));

        // Transposition typo
        let s2 = engine.suggest_skill_names("rust-asnyc", 3);
        assert_eq!(s2.first().map(String::as_str), Some("rust-async"));

        // Extra char typo
        let s3 = engine.suggest_skill_names("sql-tunning", 3);
        assert_eq!(s3.first().map(String::as_str), Some("sql-tuning"));

        // Typo for virtual "project" skill
        let s4 = engine.suggest_skill_names("projct", 2);
        assert_eq!(s4.first().map(String::as_str), Some("project"));

        // Unrelated gibberish returns empty
        assert!(engine.suggest_skill_names("zzzzzzzzzz", 3).is_empty());
        assert!(engine.suggest_skill_names("rust-async", 0).is_empty());
    }

    #[test]
    fn hybrid_search_expands_synonyms_and_fuses_semantic_skill_scores() {
        let cache = SchemaCache::open_in_memory().unwrap();
        let skills = vec![
            make_skill(
                "kubernetes-deploy",
                "Cluster deployment and pod autoscaling",
                &["infra"],
            ),
            make_skill(
                "postgres-perf",
                "Optimize SQL queries and database indexes",
                &["sql", "db"],
            ),
            make_skill("pinned-db-notes", "Database notes", &["db"]),
            make_skill("react-hooks", "React state and effect hooks", &["frontend"]),
        ];
        cache.upsert_skills(&skills).unwrap();
        cache
            .upsert_mcp_tools(
                "helm",
                &[make_tool(
                    "upgrade_chart",
                    "Upgrade a Helm release in Kubernetes",
                )],
            )
            .unwrap();

        let servers = HashMap::new();
        let project_link = ProjectLink::parse(
            PathBuf::from("/repo/conduit.md"),
            "---\nproject: demo\nskills:\n  - pinned-db-notes\n---\nNotes.\n",
        )
        .unwrap();

        // 1. Synonym expansion ("k8s" -> "kubernetes", "helm") finds both skill & MCP tool.
        let engine = HybridSearch::new(Some(&cache), &skills, &servers, Some(&project_link));
        let k8s_skills = engine.search("k8s", Some("skill"), 5);
        assert!(
            k8s_skills.iter().any(|r| r.id == "kubernetes-deploy"),
            "k8s query should match kubernetes-deploy via synonym expansion: {k8s_skills:?}"
        );
        let k8s_tools = engine.search("k8s", Some("mcp_tool"), 5);
        assert!(
            k8s_tools.iter().any(|r| r.id == "helm:upgrade_chart"),
            "k8s query should match helm:upgrade_chart via synonym expansion: {k8s_tools:?}"
        );

        // 2. Semantic + RRF fusion without FTS cache: out-of-order multi-word conceptual query
        //    ("indexing database optimize") where nucleo full-phrase fuzzy fails, yet SemanticIndex
        //    + RRF finds "postgres-perf", while pinned skills still rank above unpinned skills.
        let no_cache_engine = HybridSearch::new(None, &skills, &servers, Some(&project_link));
        let semantic_hits = no_cache_engine.search("indexing database optimize", Some("skill"), 5);
        assert!(
            semantic_hits.iter().any(|r| r.id == "postgres-perf"),
            "semantic RRF should surface postgres-perf: {semantic_hits:?}"
        );

        // Pinned skill still outranks unpinned skill for matching query "db".
        let db_hits = engine.search("db", Some("skill"), 5);
        let pinned_pos = db_hits
            .iter()
            .position(|r| r.id == "pinned-db-notes")
            .unwrap();
        let unpinned_pos = db_hits
            .iter()
            .position(|r| r.id == "postgres-perf")
            .unwrap();
        assert!(pinned_pos < unpinned_pos);

        // Unrelated gibberish does not produce false-positive skill matches.
        assert!(no_cache_engine
            .search("zzzzzzzzzz", Some("skill"), 5)
            .is_empty());
    }
}
