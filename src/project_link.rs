use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::config::expand_tilde;

const PROJECT_LINK_FILENAMES: &[&str] = &["conduit.md", ".conduit.md"];
const PROJECT_LOCAL_FILENAMES: &[&str] = &["conduit.local.md", ".conduit.local.md"];

/// MCP server binding declared inside a project's `conduit.md` frontmatter.
///
/// Supports both short string syntax (`- github`) and object syntax
/// (`- name: postgres`, optional `env`, optional `args`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectMcpBinding {
    pub name: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawProjectMcpBinding {
    Short(String),
    Object {
        name: String,
        #[serde(default)]
        env: HashMap<String, String>,
        #[serde(default)]
        args: Option<Vec<String>>,
    },
}

impl<'de> Deserialize<'de> for ProjectMcpBinding {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match RawProjectMcpBinding::deserialize(deserializer)? {
            RawProjectMcpBinding::Short(name) => Ok(Self {
                name,
                env: HashMap::new(),
                args: None,
            }),
            RawProjectMcpBinding::Object { name, env, args } => Ok(Self { name, env, args }),
        }
    }
}

impl ProjectMcpBinding {
    /// Creates a short binding with no `env` or `args` overrides.
    pub fn short(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            env: HashMap::new(),
            args: None,
        }
    }

    /// Returns `true` if this binding overrides `env` or `args` on the global server config.
    pub fn has_overrides(&self) -> bool {
        !self.env.is_empty() || self.args.is_some()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ProjectLinkFrontmatter {
    project: Option<String>,
    skills: Vec<String>,
    mcps: Vec<ProjectMcpBinding>,
    boost_tags: Vec<String>,
    extra_skills_paths: Vec<String>,
    strict: Option<bool>,
}

/// Stack languages, skills, and MCP servers detected from project files in a directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedStack {
    pub languages: Vec<String>,
    pub suggested_skills: Vec<String>,
    pub suggested_mcps: Vec<String>,
}

/// Project-level configuration and context loaded from `conduit.md` or `.conduit.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectLink {
    pub path: PathBuf,
    pub project: Option<String>,
    pub skills: Vec<String>,
    pub mcps: Vec<ProjectMcpBinding>,
    pub boost_tags: Vec<String>,
    pub extra_skills_paths: Vec<PathBuf>,
    pub strict: bool,
    pub env_vars: BTreeMap<String, String>,
    pub body: String,
}

#[derive(Debug, Clone)]
struct ParsedProjectLayer {
    path: PathBuf,
    project: Option<String>,
    skills: Vec<String>,
    mcps: Vec<ProjectMcpBinding>,
    boost_tags: Vec<String>,
    extra_skills_paths: Vec<PathBuf>,
    strict: Option<bool>,
    body: String,
}

impl ParsedProjectLayer {
    fn from_file(path: &Path) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read project link {}", path.display()))?;
        Self::parse(path.to_path_buf(), &content)
    }

    fn parse(path: PathBuf, content: &str) -> anyhow::Result<Self> {
        let (yaml_opt, body) = split_frontmatter(content);
        let fm: ProjectLinkFrontmatter = match yaml_opt {
            Some(yaml) if !yaml.trim().is_empty() => serde_yaml::from_str(yaml)
                .with_context(|| format!("invalid YAML frontmatter in {}", path.display()))?,
            _ => ProjectLinkFrontmatter::default(),
        };

        let base_dir = path.parent();
        let extra_skills_paths = fm
            .extra_skills_paths
            .into_iter()
            .map(|raw| {
                let expanded = expand_tilde(&raw);
                if expanded.is_relative() {
                    if let Some(dir) = base_dir {
                        return dir.join(expanded);
                    }
                }
                expanded
            })
            .collect();

        Ok(Self {
            path,
            project: fm.project,
            skills: fm.skills,
            mcps: fm.mcps,
            boost_tags: fm.boost_tags,
            extra_skills_paths,
            strict: fm.strict,
            body,
        })
    }

    fn merge_child(mut self, child: Self) -> Self {
        self.path = child.path;
        if child.project.is_some() {
            self.project = child.project;
        }
        if child.strict.is_some() {
            self.strict = child.strict;
        }
        extend_unique_strings(&mut self.skills, child.skills);
        extend_unique_strings(&mut self.boost_tags, child.boost_tags);
        extend_unique_paths(&mut self.extra_skills_paths, child.extra_skills_paths);

        for binding in child.mcps {
            if let Some(existing) = self.mcps.iter_mut().find(|m| m.name == binding.name) {
                *existing = binding;
            } else {
                self.mcps.push(binding);
            }
        }

        let parent_trimmed = self.body.trim();
        let child_trimmed = child.body.trim();
        self.body = match (parent_trimmed.is_empty(), child_trimmed.is_empty()) {
            (true, true) => String::new(),
            (false, true) => self.body,
            (true, false) => child.body,
            (false, false) => format!(
                "{}\n\n{}",
                self.body.trim_end_matches('\n'),
                child.body.trim_start_matches('\n')
            ),
        };

        self
    }

    fn into_project_link(self, env_vars: BTreeMap<String, String>) -> ProjectLink {
        ProjectLink {
            path: self.path,
            project: self.project,
            skills: self.skills,
            mcps: self.mcps,
            boost_tags: self.boost_tags,
            extra_skills_paths: self.extra_skills_paths,
            strict: self.strict.unwrap_or(false),
            env_vars,
            body: self.body,
        }
    }
}

impl ProjectLink {
    /// Walks up parent directories from `start_dir` (stopping at `.git` root or filesystem root),
    /// merging inherited `conduit.md` / `.conduit.md` layers, `conduit.local.md` overrides,
    /// and `.env` / `.env.local` environment variables.
    pub fn discover(start_dir: &Path) -> Option<Self> {
        let abs_start = if start_dir.is_absolute() {
            start_dir.to_path_buf()
        } else {
            std::env::current_dir().ok()?.join(start_dir)
        };

        let search_root = if abs_start.is_file() {
            abs_start.parent()?.to_path_buf()
        } else {
            abs_start
        };

        let mut dirs = Vec::new();
        for dir in search_root.ancestors() {
            dirs.push(dir.to_path_buf());
            if dir.join(".git").exists() {
                break;
            }
        }
        dirs.reverse();

        let mut merged: Option<ParsedProjectLayer> = None;
        let mut env_vars = BTreeMap::new();

        for dir in &dirs {
            let primary = find_first_file(dir, PROJECT_LINK_FILENAMES);
            let local = find_first_file(dir, PROJECT_LOCAL_FILENAMES);

            if primary.is_none() && local.is_none() {
                continue;
            }

            if let Some(candidate) = primary {
                match ParsedProjectLayer::from_file(&candidate) {
                    Ok(layer) => {
                        merged = Some(match merged {
                            Some(acc) => acc.merge_child(layer),
                            None => layer,
                        });
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %candidate.display(),
                            error = %err,
                            "failed to parse project link file"
                        );
                        return None;
                    }
                }
            }

            if let Some(local_path) = local {
                match ParsedProjectLayer::from_file(&local_path) {
                    Ok(layer) => {
                        merged = Some(match merged {
                            Some(acc) => acc.merge_child(layer),
                            None => layer,
                        });
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %local_path.display(),
                            error = %err,
                            "failed to parse local project link file"
                        );
                        return None;
                    }
                }
            }

            load_env_files_into(dir, &mut env_vars);
        }

        let merged = merged?;
        load_env_files_into(&search_root, &mut env_vars);
        Some(merged.into_project_link(env_vars))
    }

    /// Reads and parses a `ProjectLink` from `path`, loading `.env` / `.env.local` in `path.parent()`.
    pub fn from_file(path: &Path) -> anyhow::Result<Self> {
        let layer = ParsedProjectLayer::from_file(path)?;
        let mut env_vars = BTreeMap::new();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                load_env_files_into(parent, &mut env_vars);
            }
        }
        Ok(layer.into_project_link(env_vars))
    }

    /// Parses YAML frontmatter (`--- ... ---`) and Markdown body from `content`.
    pub fn parse(path: PathBuf, content: &str) -> anyhow::Result<Self> {
        Ok(ParsedProjectLayer::parse(path, content)?.into_project_link(BTreeMap::new()))
    }

    /// Resolves `name` from the process environment first, falling back to `self.env_vars`.
    pub fn resolve_env_var(&self, name: &str) -> Option<String> {
        std::env::var(name)
            .ok()
            .or_else(|| self.env_vars.get(name).cloned())
    }

    /// Expands `${VAR}` placeholders using process environment variables with fallback to `self.env_vars`.
    pub fn expand_env_vars(&self, input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut rest = input;

        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            let after_prefix = &rest[start + 2..];
            if let Some(end) = after_prefix.find('}') {
                let var_name = &after_prefix[..end];
                if !var_name.is_empty() {
                    if let Some(val) = self.resolve_env_var(var_name) {
                        out.push_str(&val);
                    } else {
                        out.push_str(&rest[start..start + 2 + end + 1]);
                    }
                } else {
                    out.push_str("${}");
                }
                rest = &after_prefix[end + 1..];
            } else {
                out.push_str(&rest[start..]);
                return out;
            }
        }

        out.push_str(rest);
        out
    }

    /// Generates a starter `conduit.md` file for `conduit init`.
    pub fn template(project_name: &str) -> String {
        format!(
            r#"---
project: {project_name}
skills: []
mcps: []
boost_tags: []
extra_skills_paths: []
---

# {project_name}

Project-specific architecture notes, conventions, and tool guidance for Conduit.
"#
        )
    }

    /// Returns the MCP binding for `server_name`, if declared in this project.
    pub fn mcp_binding(&self, server_name: &str) -> Option<&ProjectMcpBinding> {
        self.mcps.iter().find(|binding| binding.name == server_name)
    }

    /// Returns a deterministic 8-character lowercase SHA-256 hex digest if this project
    /// overrides `env` or `args` for `server_name`.
    pub fn mcp_override_hash(&self, server_name: &str) -> Option<String> {
        let binding = self.mcp_binding(server_name)?;
        if !binding.has_overrides() {
            return None;
        }

        let mut hasher = Sha256::new();
        hasher.update(server_name.as_bytes());
        hasher.update(b"\0");

        match &binding.args {
            Some(args) => {
                hasher.update(b"args:some\0");
                hasher.update((args.len() as u64).to_le_bytes());
                for arg in args {
                    hasher.update((arg.len() as u64).to_le_bytes());
                    hasher.update(arg.as_bytes());
                }
            }
            None => {
                hasher.update(b"args:none\0");
            }
        }

        // Sort keys via BTreeMap so hash output is independent of HashMap iteration order.
        let sorted_env: BTreeMap<&str, &str> = binding
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        hasher.update(b"env\0");
        hasher.update((sorted_env.len() as u64).to_le_bytes());
        for (k, v) in sorted_env {
            hasher.update((k.len() as u64).to_le_bytes());
            hasher.update(k.as_bytes());
            hasher.update((v.len() as u64).to_le_bytes());
            hasher.update(v.as_bytes());
        }

        let digest = hasher.finalize();
        Some(format!(
            "{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        ))
    }

    /// Renders the project link as a virtual `"project"` skill Markdown document.
    pub fn as_virtual_skill_markdown(&self) -> String {
        let mut out = String::new();
        let title = self.project.as_deref().unwrap_or("Project Context");
        out.push_str(&format!("# Project: {title}\n\n"));
        out.push_str(&format!("Source: {}\n", self.path.display()));
        if !self.skills.is_empty() {
            out.push_str(&format!("Pinned skills: {}\n", self.skills.join(", ")));
        }
        if !self.mcps.is_empty() {
            let names: Vec<&str> = self.mcps.iter().map(|m| m.name.as_str()).collect();
            out.push_str(&format!("Pinned MCPs: {}\n", names.join(", ")));
        }
        if !self.boost_tags.is_empty() {
            out.push_str(&format!("Boost tags: {}\n", self.boost_tags.join(", ")));
        }
        if !self.body.trim().is_empty() {
            out.push('\n');
            out.push_str(self.body.trim_start_matches('\n'));
        }
        out
    }
}

/// Splits optional YAML frontmatter delimited by `---` lines from the Markdown body.
pub(crate) fn split_frontmatter(input: &str) -> (Option<&str>, String) {
    let normalized_start = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut lines = normalized_start.split_inclusive('\n');

    let Some(first_line) = lines.next() else {
        return (None, String::new());
    };
    if first_line.trim_end_matches(&['\r', '\n'][..]) != "---" {
        return (None, normalized_start.to_string());
    }

    let yaml_start = first_line.len();
    let mut offset = yaml_start;
    for line in lines {
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed == "---" {
            let yaml = &normalized_start[yaml_start..offset];
            let body_raw = &normalized_start[offset + line.len()..];
            let body = body_raw
                .strip_prefix("\r\n")
                .or_else(|| body_raw.strip_prefix('\n'))
                .unwrap_or(body_raw)
                .to_string();
            return (Some(yaml), body);
        }
        offset += line.len();
    }

    // Unclosed frontmatter fence: treat the whole file as body.
    (None, normalized_start.to_string())
}

/// Inspects project manifest files in `dir` (`Cargo.toml`, `package.json`, `pyproject.toml`,
/// `go.mod`, `Dockerfile`, `*.tf`) and returns detected languages and suggested skills/MCPs.
pub fn detect_project_stack(dir: &Path) -> DetectedStack {
    let mut stack = DetectedStack::default();
    if !dir.is_dir() {
        return stack;
    }

    if dir.join("Cargo.toml").is_file() {
        push_unique(&mut stack.languages, "rust");
        push_unique(&mut stack.suggested_skills, "rust-async");
        push_unique(&mut stack.suggested_mcps, "rust-analyzer");
    }

    let pkg_json = dir.join("package.json");
    let tsconfig = dir.join("tsconfig.json");
    if pkg_json.is_file() || tsconfig.is_file() {
        let is_ts = tsconfig.is_file()
            || std::fs::read_to_string(&pkg_json)
                .map(|c| c.contains("typescript"))
                .unwrap_or(false);
        if is_ts {
            push_unique(&mut stack.languages, "typescript");
            push_unique(&mut stack.suggested_skills, "typescript-patterns");
        } else {
            push_unique(&mut stack.languages, "javascript");
            push_unique(&mut stack.suggested_skills, "nodejs-patterns");
        }
        push_unique(&mut stack.suggested_mcps, "filesystem");
    }

    if dir.join("pyproject.toml").is_file() {
        push_unique(&mut stack.languages, "python");
        push_unique(&mut stack.suggested_skills, "python-patterns");
        push_unique(&mut stack.suggested_mcps, "python");
    }

    if dir.join("go.mod").is_file() {
        push_unique(&mut stack.languages, "go");
        push_unique(&mut stack.suggested_skills, "go-patterns");
        push_unique(&mut stack.suggested_mcps, "gopls");
    }

    if dir.join("Dockerfile").is_file() {
        push_unique(&mut stack.languages, "docker");
        push_unique(&mut stack.suggested_skills, "docker-best-practices");
        push_unique(&mut stack.suggested_mcps, "docker");
    }

    if has_terraform_files(dir) {
        push_unique(&mut stack.languages, "terraform");
        push_unique(&mut stack.suggested_skills, "terraform-patterns");
        push_unique(&mut stack.suggested_mcps, "terraform");
    }

    stack
}

fn has_terraform_files(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.filter_map(Result::ok).any(|entry| {
        let p = entry.path();
        p.is_file()
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("tf"))
    })
}

fn push_unique(target: &mut Vec<String>, item: &str) {
    if !target.iter().any(|existing| existing == item) {
        target.push(item.to_string());
    }
}

fn find_first_file(dir: &Path, filenames: &[&str]) -> Option<PathBuf> {
    filenames
        .iter()
        .map(|name| dir.join(name))
        .find(|candidate| candidate.is_file())
}

fn extend_unique_strings(target: &mut Vec<String>, extra: Vec<String>) {
    let mut seen: HashSet<String> = target.iter().cloned().collect();
    for item in extra {
        if seen.insert(item.clone()) {
            target.push(item);
        }
    }
}

fn extend_unique_paths(target: &mut Vec<PathBuf>, extra: Vec<PathBuf>) {
    let mut seen: HashSet<PathBuf> = target.iter().cloned().collect();
    for item in extra {
        if seen.insert(item.clone()) {
            target.push(item);
        }
    }
}

fn load_env_files_into(dir: &Path, out: &mut BTreeMap<String, String>) {
    for filename in [".env", ".env.local"] {
        let path = dir.join(filename);
        if path.is_file() {
            match std::fs::read_to_string(&path) {
                Ok(contents) => {
                    for (k, v) in parse_dotenv(&contents) {
                        out.insert(k, v);
                    }
                }
                Err(err) => {
                    tracing::warn!(path = %path.display(), error = %err, "failed to read env file");
                }
            }
        }
    }
}

/// Parses simple `KEY=VALUE` lines from `.env` / `.env.local`, ignoring blanks and `#` comments.
pub fn parse_dotenv(contents: &str) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    for raw_line in contents.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line = trimmed
            .strip_prefix("export ")
            .or_else(|| trimmed.strip_prefix("export\t"))
            .map(str::trim_start)
            .unwrap_or(trimmed);
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() {
            continue;
        }
        let val = parse_env_value(raw_val.trim());
        vars.insert(key.to_string(), val);
    }
    vars
}

fn parse_env_value(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        return inner
            .replace("\\\"", "\"")
            .replace("\\n", "\n")
            .replace("\\r", "\r")
            .replace("\\t", "\t")
            .replace("\\\\", "\\");
    }
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return raw[1..raw.len() - 1].to_string();
    }
    if let Some((before_comment, _)) = raw.split_once(" #") {
        before_comment.trim_end().to_string()
    } else {
        raw.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_short_and_object_mcp_bindings_and_body() {
        let raw = r#"---
project: payment-gateway
skills:
  - rust-async
  - sql-tuning
mcps:
  - github
  - name: postgres
    env:
      DATABASE_URL: "postgres://localhost/payments"
      PGSSLMODE: disable
    args:
      - "--read-only"
  - name: redis
    env:
      REDIS_URL: "redis://localhost:6379"
boost_tags:
  - rust
  - sql
extra_skills_paths:
  - ./local-skills
---

# Payment Gateway

Use prepared statements everywhere.
"#;

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("conduit.md");
        let link = ProjectLink::parse(file_path.clone(), raw).unwrap();

        assert_eq!(link.path, file_path);
        assert_eq!(link.project.as_deref(), Some("payment-gateway"));
        assert_eq!(link.skills, vec!["rust-async", "sql-tuning"]);
        assert_eq!(link.boost_tags, vec!["rust", "sql"]);
        assert_eq!(
            link.extra_skills_paths,
            vec![dir.path().join("local-skills")]
        );
        assert!(link.body.starts_with("# Payment Gateway"));
        assert!(link.body.contains("Use prepared statements everywhere."));

        assert_eq!(link.mcps.len(), 3);
        assert_eq!(link.mcps[0], ProjectMcpBinding::short("github"));
        assert!(!link.mcps[0].has_overrides());

        assert_eq!(link.mcps[1].name, "postgres");
        assert_eq!(
            link.mcps[1].env.get("DATABASE_URL").map(String::as_str),
            Some("postgres://localhost/payments")
        );
        assert_eq!(link.mcps[1].args, Some(vec!["--read-only".to_string()]));
        assert!(link.mcps[1].has_overrides());

        assert_eq!(link.mcps[2].name, "redis");
        assert_eq!(link.mcps[2].args, None);
        assert!(link.mcps[2].has_overrides());
    }

    #[test]
    fn discover_walks_up_parent_directories_and_prefers_conduit_md() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("services/api/src");
        std::fs::create_dir_all(&nested).unwrap();

        let hidden = root.path().join("services/.conduit.md");
        std::fs::write(&hidden, "---\nproject: services-hidden\n---\nHidden\n").unwrap();

        let primary = root.path().join("services/conduit.md");
        std::fs::write(&primary, "---\nproject: services-primary\n---\nPrimary\n").unwrap();

        let found = ProjectLink::discover(&nested).expect("should find conduit.md");
        assert_eq!(found.path, primary);
        assert_eq!(found.project.as_deref(), Some("services-primary"));
        assert_eq!(found.body.trim(), "Primary");

        std::fs::remove_file(&primary).unwrap();
        let fallback = ProjectLink::discover(&nested).expect("should find .conduit.md");
        assert_eq!(fallback.path, hidden);
        assert_eq!(fallback.project.as_deref(), Some("services-hidden"));
    }

    #[test]
    fn override_hash_is_deterministic_and_none_without_overrides() {
        let raw = r#"---
project: demo
mcps:
  - github
  - name: postgres
    env:
      B_KEY: "2"
      A_KEY: "1"
    args:
      - "--ro"
---
"#;
        let link = ProjectLink::parse(PathBuf::from("/tmp/conduit.md"), raw).unwrap();
        assert_eq!(link.mcp_override_hash("github"), None);
        assert_eq!(link.mcp_override_hash("unknown"), None);

        let h1 = link.mcp_override_hash("postgres").unwrap();
        let h2 = link.mcp_override_hash("postgres").unwrap();
        assert_eq!(h1.len(), 8);
        assert_eq!(h1, h2);
        assert!(h1.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn template_roundtrips_through_parse() {
        let tpl = ProjectLink::template("conduit-app");
        let parsed = ProjectLink::parse(PathBuf::from("conduit.md"), &tpl).unwrap();
        assert_eq!(parsed.project.as_deref(), Some("conduit-app"));
        assert!(!parsed.strict);
        assert!(parsed.env_vars.is_empty());
        assert!(parsed.body.contains("# conduit-app"));
    }

    #[test]
    fn discover_merges_hierarchy_stops_at_git_root_and_applies_local_and_env() {
        let outer = tempfile::tempdir().unwrap();
        // Above .git root -> must NOT be inherited.
        std::fs::write(
            outer.path().join("conduit.md"),
            "---\nproject: outer\nskills:\n  - outside-skill\n---\nOutside\n",
        )
        .unwrap();

        let repo = outer.path().join("repo");
        let sub = repo.join("services/api");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();

        // Repo root conduit.md (with strict: true)
        std::fs::write(
            repo.join("conduit.md"),
            "---\nproject: mono\nstrict: true\nskills:\n  - rust-async\nmcps:\n  - github\n  - name: postgres\n    args:\n      - \"--ro\"\n---\nRepo guidelines.\n",
        )
        .unwrap();

        // Subdirectory conduit.md overrides postgres MCP & adds skill
        std::fs::write(
            sub.join("conduit.md"),
            "---\nproject: api-service\nskills:\n  - sql-tuning\nmcps:\n  - name: postgres\n    args:\n      - \"--rw\"\n---\nAPI guidelines.\n",
        )
        .unwrap();

        // Local personal override in subdirectory
        std::fs::write(
            sub.join("conduit.local.md"),
            "---\nstrict: false\nskills:\n  - local-debug\n---\nLocal override note.\n",
        )
        .unwrap();

        // .env and .env.local in repo and sub
        std::fs::write(
            repo.join(".env"),
            "# comment\nSHARED_TOKEN=from-repo\nREPO_ONLY=123\n",
        )
        .unwrap();
        std::fs::write(
            sub.join(".env"),
            "export SHARED_TOKEN=\"from-sub-env\"\nQUOTED='hello world'\n",
        )
        .unwrap();
        std::fs::write(
            sub.join(".env.local"),
            "SHARED_TOKEN=from-sub-local # inline comment\n",
        )
        .unwrap();

        let link = ProjectLink::discover(&sub).expect("should discover project link");
        assert_eq!(link.project.as_deref(), Some("api-service"));
        assert!(!link.strict); // overridden by conduit.local.md
        assert_eq!(link.skills, vec!["rust-async", "sql-tuning", "local-debug"]);
        assert!(!link.skills.contains(&"outside-skill".to_string()));

        // Child postgres binding overrides parent postgres binding; github inherited.
        assert_eq!(link.mcps.len(), 2);
        let pg = link.mcp_binding("postgres").unwrap();
        assert_eq!(pg.args, Some(vec!["--rw".to_string()]));
        assert!(link.mcp_binding("github").is_some());

        // Concatenated bodies in ancestor -> child -> local order.
        assert!(link.body.contains("Repo guidelines."));
        assert!(link.body.contains("API guidelines."));
        assert!(link.body.contains("Local override note."));

        // .env & .env.local precedence and ${VAR} fallback expansion.
        assert_eq!(
            link.env_vars.get("SHARED_TOKEN").map(String::as_str),
            Some("from-sub-local")
        );
        assert_eq!(
            link.env_vars.get("REPO_ONLY").map(String::as_str),
            Some("123")
        );
        assert_eq!(
            link.env_vars.get("QUOTED").map(String::as_str),
            Some("hello world")
        );
        assert_eq!(
            link.expand_env_vars("token=${SHARED_TOKEN}&q=${QUOTED}&missing=${NOPE}"),
            "token=from-sub-local&q=hello world&missing=${NOPE}"
        );
    }

    #[test]
    fn detect_project_stack_identifies_languages_and_suggestions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        std::fs::write(
            root.join("package.json"),
            "{\"devDependencies\": {\"typescript\": \"^5.0.0\"}}",
        )
        .unwrap();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"py\"\n").unwrap();
        std::fs::write(root.join("go.mod"), "module example.com/app\n").unwrap();
        std::fs::write(root.join("Dockerfile"), "FROM rust:1.80\n").unwrap();
        std::fs::write(root.join("main.tf"), "terraform {}\n").unwrap();

        let stack = detect_project_stack(root);
        assert_eq!(
            stack.languages,
            vec!["rust", "typescript", "python", "go", "docker", "terraform"]
        );
        assert!(stack.suggested_skills.contains(&"rust-async".to_string()));
        assert!(stack.suggested_mcps.contains(&"terraform".to_string()));
    }
}
