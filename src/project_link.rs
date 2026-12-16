use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::config::expand_tilde;

const PROJECT_LINK_FILENAMES: &[&str] = &["conduit.md", ".conduit.md"];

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
    pub body: String,
}

impl ProjectLink {
    /// Walks up parent directories from `start_dir` looking for `conduit.md` or `.conduit.md`.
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

        for dir in search_root.ancestors() {
            for filename in PROJECT_LINK_FILENAMES {
                let candidate = dir.join(filename);
                if candidate.is_file() {
                    match Self::from_file(&candidate) {
                        Ok(link) => return Some(link),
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
            }
        }

        None
    }

    /// Reads and parses a `ProjectLink` from `path`.
    pub fn from_file(path: &Path) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read project link {}", path.display()))?;
        Self::parse(path.to_path_buf(), &content)
    }

    /// Parses YAML frontmatter (`--- ... ---`) and Markdown body from `content`.
    pub fn parse(path: PathBuf, content: &str) -> anyhow::Result<Self> {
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
            body,
        })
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
        assert!(parsed.body.contains("# conduit-app"));
    }
}
