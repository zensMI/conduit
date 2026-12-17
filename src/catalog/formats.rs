use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::catalog::scanner::SkillEntry;
use crate::config::expand_tilde;
use crate::project_link::{split_frontmatter, ProjectLink, ProjectMcpBinding};

/// Current lockfile schema version.
pub const LOCKFILE_VERSION: u32 = 1;

const PROJECT_TOML_FILENAMES: &[&str] = &["conduit.toml", ".conduit.toml"];
const PROJECT_YAML_FILENAMES: &[&str] = &[
    "conduit.yaml",
    ".conduit.yaml",
    "conduit.yml",
    ".conduit.yml",
];

/// Supported skill and instruction file formats parsed by [`parse_multi_format_skill`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillFormat {
    SkillMd,
    CursorRules,
    AgentsMd,
    ClaudeMd,
}

/// A parsed skill or project instruction document from `SKILL.md`, `.cursorrules`,
/// `AGENTS.md`, or `CLAUDE.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedExternalSkill {
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub format: SkillFormat,
    pub path: PathBuf,
    pub content: String,
}

impl From<ParsedExternalSkill> for SkillEntry {
    fn from(value: ParsedExternalSkill) -> Self {
        Self {
            name: value.name,
            description: value.description,
            tags: value.tags,
            path: value.path,
            content: value.content,
            requires: Vec::new(),
            deprecated: false,
            replaced_by: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawTags {
    List(Vec<String>),
    Csv(String),
}

fn deserialize_tags<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<RawTags>::deserialize(deserializer)?;
    let list = match raw {
        None => Vec::new(),
        Some(RawTags::List(items)) => items,
        Some(RawTags::Csv(s)) => s.split(',').map(str::to_string).collect(),
    };
    Ok(list
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ExternalSkillFrontmatter {
    name: Option<String>,
    description: Option<String>,
    #[serde(deserialize_with = "deserialize_tags")]
    tags: Vec<String>,
}

/// Parses `.cursorrules`, `AGENTS.md`, `CLAUDE.md`, or `SKILL.md` into a
/// [`ParsedExternalSkill`].
///
/// Returns `None` for unrecognized filenames, empty content, or invalid YAML frontmatter.
pub fn parse_multi_format_skill(path: &Path, content: &str) -> Option<ParsedExternalSkill> {
    if content.trim().is_empty() {
        return None;
    }

    let file_name = path.file_name()?.to_str()?;
    let format = detect_skill_format(file_name)?;

    let (yaml_opt, body) = split_frontmatter(content);
    if has_unclosed_frontmatter(content, yaml_opt) {
        return None;
    }

    let fm: ExternalSkillFrontmatter = match yaml_opt {
        Some(yaml) if !yaml.trim().is_empty() => serde_yaml::from_str(yaml).ok()?,
        _ => ExternalSkillFrontmatter::default(),
    };

    let body_trimmed = body.trim();
    if body_trimmed.is_empty() && fm.name.is_none() && fm.description.is_none() {
        return None;
    }

    let name = fm
        .name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| derive_external_skill_name(path, format));

    let description = fm
        .description
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| extract_summary_line(body_trimmed, format));

    let mut tags = fm.tags;
    let format_tag = match format {
        SkillFormat::SkillMd => None,
        SkillFormat::CursorRules => Some("cursorrules"),
        SkillFormat::AgentsMd => Some("agents"),
        SkillFormat::ClaudeMd => Some("claude"),
    };
    if let Some(tag) = format_tag {
        if !tags.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
            tags.push(tag.to_string());
        }
    }

    Some(ParsedExternalSkill {
        name,
        description,
        tags,
        format,
        path: path.to_path_buf(),
        content: body_trimmed.to_string(),
    })
}

fn detect_skill_format(file_name: &str) -> Option<SkillFormat> {
    if file_name.eq_ignore_ascii_case("SKILL.md") {
        Some(SkillFormat::SkillMd)
    } else if file_name == ".cursorrules" {
        Some(SkillFormat::CursorRules)
    } else if file_name.eq_ignore_ascii_case("AGENTS.md") {
        Some(SkillFormat::AgentsMd)
    } else if file_name.eq_ignore_ascii_case("CLAUDE.md") {
        Some(SkillFormat::ClaudeMd)
    } else {
        None
    }
}

fn has_unclosed_frontmatter(content: &str, yaml_opt: Option<&str>) -> bool {
    if yaml_opt.is_some() {
        return false;
    }
    let normalized = content.strip_prefix('\u{feff}').unwrap_or(content);
    normalized
        .lines()
        .next()
        .is_some_and(|line| line.trim_end_matches('\r') == "---")
}

fn derive_external_skill_name(path: &Path, format: SkillFormat) -> String {
    let parent_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match (format, parent_name) {
        (SkillFormat::SkillMd, Some(dir)) => dir.to_string(),
        (SkillFormat::SkillMd, None) => "skill".to_string(),
        (SkillFormat::CursorRules, Some(dir)) => format!("{dir}-cursorrules"),
        (SkillFormat::CursorRules, None) => "cursorrules".to_string(),
        (SkillFormat::AgentsMd, Some(dir)) => format!("{dir}-agents"),
        (SkillFormat::AgentsMd, None) => "agents".to_string(),
        (SkillFormat::ClaudeMd, Some(dir)) => format!("{dir}-claude"),
        (SkillFormat::ClaudeMd, None) => "claude".to_string(),
    }
}

fn extract_summary_line(body: &str, format: SkillFormat) -> String {
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = trimmed.trim_start_matches('#').trim();
        if !cleaned.is_empty() {
            return cleaned.chars().take(160).collect();
        }
    }
    match format {
        SkillFormat::SkillMd => "Skill instructions".to_string(),
        SkillFormat::CursorRules => "Cursor project rules".to_string(),
        SkillFormat::AgentsMd => "Repository agent instructions (AGENTS.md)".to_string(),
        SkillFormat::ClaudeMd => "Repository Claude instructions (CLAUDE.md)".to_string(),
    }
}

/// Reusable pack of related skills and MCP servers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillBundle {
    pub name: String,
    pub description: String,
    pub skills: Vec<String>,
    pub mcps: Vec<String>,
}

impl SkillBundle {
    /// Parses a [`SkillBundle`] from TOML.
    pub fn from_toml(content: &str) -> anyhow::Result<Self> {
        toml::from_str(content).context("failed to parse skill bundle TOML")
    }

    /// Parses a [`SkillBundle`] from YAML.
    pub fn from_yaml(content: &str) -> anyhow::Result<Self> {
        serde_yaml::from_str(content).context("failed to parse skill bundle YAML")
    }

    /// Serializes this [`SkillBundle`] as pretty TOML.
    pub fn to_toml(&self) -> anyhow::Result<String> {
        toml::to_string_pretty(self).context("failed to serialize skill bundle as TOML")
    }

    /// Appends this bundle's `skills` and `mcps` into target lists without duplicating
    /// already-present entries.
    pub fn merge_into(&self, target_skills: &mut Vec<String>, target_mcps: &mut Vec<String>) {
        extend_unique(target_skills, &self.skills);
        extend_unique(target_mcps, &self.mcps);
    }
}

fn extend_unique(target: &mut Vec<String>, items: &[String]) {
    let mut seen: HashSet<String> = target.iter().cloned().collect();
    for item in items {
        if seen.insert(item.clone()) {
            target.push(item.clone());
        }
    }
}

/// Exports discovered skills as pretty-printed JSON.
pub fn export_catalog_json(skills: &[SkillEntry]) -> anyhow::Result<String> {
    serde_json::to_string_pretty(skills).context("failed to serialize catalog skills as JSON")
}

/// Exports discovered skills as a structured Markdown summary table and detail list.
pub fn export_catalog_markdown(skills: &[SkillEntry]) -> String {
    let mut out = String::new();
    out.push_str("# Conduit Skill Catalog\n\n");
    if skills.is_empty() {
        out.push_str("_No skills discovered._\n");
        return out;
    }

    out.push_str("| Name | Description | Tags | Requires | Status | Path |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- |\n");
    for skill in skills {
        let tags = if skill.tags.is_empty() {
            "-".to_string()
        } else {
            skill.tags.join(", ")
        };
        let requires = if skill.requires.is_empty() {
            "-".to_string()
        } else {
            skill.requires.join(", ")
        };
        let status = if skill.deprecated {
            match &skill.replaced_by {
                Some(rep) => format!("deprecated -> {rep}"),
                None => "deprecated".to_string(),
            }
        } else {
            "active".to_string()
        };
        let path_str = skill.path.display().to_string();
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} |",
            escape_md_cell(&skill.name),
            escape_md_cell(&skill.description),
            escape_md_cell(&tags),
            escape_md_cell(&requires),
            escape_md_cell(&status),
            escape_md_cell(&path_str),
        );
    }

    out
}

fn escape_md_cell(raw: &str) -> String {
    raw.replace('|', "\\|").replace('\r', "").replace('\n', " ")
}

/// Exports discovered skills as RFC 4180 CSV with header:
/// `name,description,tags,requires,deprecated,replaced_by,path`.
pub fn export_catalog_csv(skills: &[SkillEntry]) -> String {
    let mut out = String::from("name,description,tags,requires,deprecated,replaced_by,path\n");
    for skill in skills {
        let tags = skill.tags.join(";");
        let requires = skill.requires.join(";");
        let deprecated = if skill.deprecated { "true" } else { "false" };
        let replaced_by = skill.replaced_by.as_deref().unwrap_or("");
        let path_str = skill.path.display().to_string();

        let fields = [
            skill.name.as_str(),
            skill.description.as_str(),
            tags.as_str(),
            requires.as_str(),
            deprecated,
            replaced_by,
            path_str.as_str(),
        ];
        for (idx, field) in fields.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            push_csv_field(&mut out, field);
        }
        out.push('\n');
    }
    out
}

fn push_csv_field(out: &mut String, field: &str) {
    let needs_quotes =
        field.contains(',') || field.contains('"') || field.contains('\n') || field.contains('\r');
    if !needs_quotes {
        out.push_str(field);
        return;
    }
    out.push('"');
    for ch in field.chars() {
        if ch == '"' {
            out.push_str("\"\"");
        } else {
            out.push(ch);
        }
    }
    out.push('"');
}

/// Kind of integrity mismatch reported by [`ConduitLockfile::verify`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockfileMismatchKind {
    Missing,
    Modified,
    Unexpected,
    VersionMismatch,
}

/// Individual mismatch entry reported by [`ConduitLockfile::verify`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockfileMismatch {
    /// `"skill"`, `"mcp_schema"`, or `"lockfile"`.
    pub category: String,
    pub name: String,
    pub kind: LockfileMismatchKind,
    pub expected: Option<String>,
    pub actual: Option<String>,
}

/// Result of verifying current skill and MCP schema digests against a [`ConduitLockfile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockfileVerification {
    pub valid: bool,
    pub mismatches: Vec<LockfileMismatch>,
}

/// Reproducible snapshot of pinned skill hashes and MCP tool schema hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConduitLockfile {
    pub version: u32,
    pub generated_at: u64,
    #[serde(default)]
    pub skills: BTreeMap<String, String>,
    #[serde(default)]
    pub mcp_schemas: BTreeMap<String, String>,
}

impl Default for ConduitLockfile {
    fn default() -> Self {
        Self {
            version: LOCKFILE_VERSION,
            generated_at: current_unix_secs(),
            skills: BTreeMap::new(),
            mcp_schemas: BTreeMap::new(),
        }
    }
}

impl ConduitLockfile {
    /// Creates a new version-1 lockfile stamped with the current Unix timestamp.
    pub fn new(skills: BTreeMap<String, String>, mcp_schemas: BTreeMap<String, String>) -> Self {
        Self {
            version: LOCKFILE_VERSION,
            generated_at: current_unix_secs(),
            skills,
            mcp_schemas,
        }
    }

    /// Saves the lockfile as pretty JSON to `path`, creating parent directories as needed.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create lockfile directory {}", parent.display())
                })?;
            }
        }
        let json =
            serde_json::to_string_pretty(self).context("failed to serialize conduit lockfile")?;
        std::fs::write(path, json)
            .with_context(|| format!("failed to write lockfile {}", path.display()))?;
        Ok(())
    }

    /// Loads a lockfile from `path` (accepts JSON or TOML).
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read lockfile {}", path.display()))?;
        let parsed: Self = match serde_json::from_str(&raw) {
            Ok(lock) => lock,
            Err(json_err) => toml::from_str(&raw).with_context(|| {
                format!(
                    "failed to parse lockfile {} as JSON ({json_err}) or TOML",
                    path.display()
                )
            })?,
        };
        if parsed.version != LOCKFILE_VERSION {
            bail!(
                "unsupported lockfile version {} in {} (expected {})",
                parsed.version,
                path.display(),
                LOCKFILE_VERSION
            );
        }
        Ok(parsed)
    }

    /// Verifies `current_skills` and `current_mcp_schemas` hashes against this lockfile.
    pub fn verify(
        &self,
        current_skills: &BTreeMap<String, String>,
        current_mcp_schemas: &BTreeMap<String, String>,
    ) -> LockfileVerification {
        let mut mismatches = Vec::new();
        if self.version != LOCKFILE_VERSION {
            mismatches.push(LockfileMismatch {
                category: "lockfile".to_string(),
                name: "version".to_string(),
                kind: LockfileMismatchKind::VersionMismatch,
                expected: Some(LOCKFILE_VERSION.to_string()),
                actual: Some(self.version.to_string()),
            });
        }

        diff_digest_maps("skill", &self.skills, current_skills, &mut mismatches);
        diff_digest_maps(
            "mcp_schema",
            &self.mcp_schemas,
            current_mcp_schemas,
            &mut mismatches,
        );

        LockfileVerification {
            valid: mismatches.is_empty(),
            mismatches,
        }
    }
}

fn diff_digest_maps(
    category: &str,
    expected: &BTreeMap<String, String>,
    actual: &BTreeMap<String, String>,
    mismatches: &mut Vec<LockfileMismatch>,
) {
    for (name, expected_hash) in expected {
        match actual.get(name) {
            None => mismatches.push(LockfileMismatch {
                category: category.to_string(),
                name: name.clone(),
                kind: LockfileMismatchKind::Missing,
                expected: Some(expected_hash.clone()),
                actual: None,
            }),
            Some(actual_hash) if actual_hash != expected_hash => {
                mismatches.push(LockfileMismatch {
                    category: category.to_string(),
                    name: name.clone(),
                    kind: LockfileMismatchKind::Modified,
                    expected: Some(expected_hash.clone()),
                    actual: Some(actual_hash.clone()),
                })
            }
            Some(_) => {}
        }
    }

    for (name, actual_hash) in actual {
        if !expected.contains_key(name) {
            mismatches.push(LockfileMismatch {
                category: category.to_string(),
                name: name.clone(),
                kind: LockfileMismatchKind::Unexpected,
                expected: None,
                actual: Some(actual_hash.clone()),
            });
        }
    }
}

/// Structured project configuration alternative to `conduit.md`, parsed from
/// `conduit.toml` or `conduit.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectConfigFile {
    pub project: Option<String>,
    pub skills: Vec<String>,
    pub mcps: Vec<ProjectMcpBinding>,
    pub boost_tags: Vec<String>,
    pub extra_skills_paths: Vec<String>,
    pub strict: bool,
    pub instructions: Option<String>,
    pub bundles: Vec<String>,
}

impl ProjectConfigFile {
    /// Parses a [`ProjectConfigFile`] from TOML text.
    pub fn from_toml(content: &str) -> anyhow::Result<Self> {
        toml::from_str(content).context("failed to parse conduit.toml")
    }

    /// Parses a [`ProjectConfigFile`] from YAML text.
    pub fn from_yaml(content: &str) -> anyhow::Result<Self> {
        serde_yaml::from_str(content).context("failed to parse conduit.yaml")
    }

    /// Reads and parses a [`ProjectConfigFile`] from `path`, dispatching on `.toml`
    /// vs `.yaml`/`.yml` extension.
    pub fn from_file(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read project config {}", path.display()))?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("toml") => Self::from_toml(&raw),
            Some("yaml" | "yml") => Self::from_yaml(&raw),
            _ => bail!(
                "unsupported project config extension for {} (expected .toml, .yaml, or .yml)",
                path.display()
            ),
        }
    }

    /// Discovers and parses `conduit.toml` / `.conduit.toml` / `conduit.yaml` / `.conduit.yaml`
    /// in `dir`, returning `(path, parsed)` if present and valid.
    pub fn discover(dir: &Path) -> anyhow::Result<Option<(PathBuf, Self)>> {
        for name in PROJECT_TOML_FILENAMES
            .iter()
            .chain(PROJECT_YAML_FILENAMES.iter())
        {
            let candidate = dir.join(name);
            if candidate.is_file() {
                let parsed = Self::from_file(&candidate)?;
                return Ok(Some((candidate, parsed)));
            }
        }
        Ok(None)
    }

    /// Converts this config file into a [`ProjectLink`], expanding `~` and resolving
    /// relative `extra_skills_paths` against `source_path.parent()`.
    pub fn into_project_link(&self, source_path: PathBuf) -> ProjectLink {
        let base_dir = source_path.parent();
        let extra_skills_paths = self
            .extra_skills_paths
            .iter()
            .map(|raw| {
                let expanded = expand_tilde(raw);
                if expanded.is_relative() {
                    if let Some(dir) = base_dir {
                        return dir.join(expanded);
                    }
                }
                expanded
            })
            .collect();

        ProjectLink {
            path: source_path,
            project: self.project.clone(),
            skills: self.skills.clone(),
            mcps: self.mcps.clone(),
            boost_tags: self.boost_tags.clone(),
            extra_skills_paths,
            strict: self.strict,
            env_vars: BTreeMap::new(),
            body: self.instructions.clone().unwrap_or_default(),
        }
    }
}

/// Returns `true` if `workspace` contains at least one file matching `globs`.
///
/// An empty `globs` slice is treated as unconditional and returns `true`.
/// Patterns prefixed with `!` act as exclusions. Hidden dotfiles (such as `.cursorrules`
/// or `.github/workflows/*.yml`) are inspected; `.git` directories are skipped.
pub fn matches_conditional_globs(workspace: &Path, globs: &[String]) -> bool {
    if globs.is_empty() {
        return true;
    }
    if !workspace.is_dir() {
        return false;
    }

    let Some((include_set, exclude_set, has_includes)) = build_glob_sets(globs) else {
        return false;
    };

    let mut stack = vec![workspace.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if path.file_name().is_some_and(|n| n == ".git") {
                    continue;
                }
                stack.push(path);
                continue;
            }

            let Ok(rel) = path.strip_prefix(workspace) else {
                continue;
            };
            let rel_norm = normalize_rel_path(rel);
            if exclude_set.is_match(&rel_norm) {
                continue;
            }
            if !has_includes || include_set.is_match(&rel_norm) {
                return true;
            }
        }
    }

    false
}

/// Returns `true` if `current_branch` matches any branch glob in `patterns`.
///
/// An empty `patterns` slice is treated as unconditional and returns `true`.
/// Supports negated patterns prefixed with `!` (which reject if matched).
pub fn matches_git_branch(current_branch: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return true;
    }
    let branch = current_branch.trim();
    if branch.is_empty() {
        return false;
    }

    let Some((include_set, exclude_set, has_includes)) = build_glob_sets(patterns) else {
        return false;
    };

    if exclude_set.is_match(branch) {
        return false;
    }
    if has_includes {
        include_set.is_match(branch)
    } else {
        true
    }
}

fn build_glob_sets(patterns: &[String]) -> Option<(GlobSet, GlobSet, bool)> {
    let mut includes = GlobSetBuilder::new();
    let mut excludes = GlobSetBuilder::new();
    let mut has_includes = false;

    for raw in patterns {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(neg) = trimmed.strip_prefix('!') {
            let pat = neg.trim();
            if pat.is_empty() {
                continue;
            }
            if let Ok(glob) = Glob::new(pat) {
                excludes.add(glob);
            }
        } else if let Ok(glob) = Glob::new(trimmed) {
            includes.add(glob);
            has_includes = true;
        }
    }

    let include_set = includes.build().ok()?;
    let exclude_set = excludes.build().ok()?;
    Some((include_set, exclude_set, has_includes))
}

fn normalize_rel_path(rel: &Path) -> String {
    let mut parts = Vec::new();
    for comp in rel.components() {
        if let Component::Normal(os) = comp {
            parts.push(os.to_string_lossy().into_owned());
        }
    }
    parts.join("/")
}

/// Persistent trust registry mapping project workspace paths to approved SHA-256
/// hashes of `conduit.md` (or alternative project link config) to guard against
/// untrusted command/env overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustStore {
    #[serde(default)]
    pub entries: BTreeMap<PathBuf, String>,
}

impl TrustStore {
    /// Creates an empty [`TrustStore`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads a [`TrustStore`] from `path`, returning an empty store if `path` does not exist.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                if raw.trim().is_empty() {
                    Ok(Self::default())
                } else {
                    serde_json::from_str(&raw)
                        .with_context(|| format!("failed to parse trust store {}", path.display()))
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => {
                Err(err).with_context(|| format!("failed to read trust store {}", path.display()))
            }
        }
    }

    /// Saves this [`TrustStore`] as pretty JSON to `path`, creating parent directories as needed.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!(
                        "failed to create trust store directory {}",
                        parent.display()
                    )
                })?;
            }
        }
        let json = serde_json::to_string_pretty(self).context("failed to serialize trust store")?;
        std::fs::write(path, json)
            .with_context(|| format!("failed to write trust store {}", path.display()))?;
        Ok(())
    }

    /// Computes the lowercase 64-char SHA-256 hex digest of `bytes`.
    pub fn hash_bytes(bytes: &[u8]) -> String {
        let digest = Sha256::digest(bytes);
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }

    /// Computes the lowercase 64-char SHA-256 hex digest of a file at `path`.
    pub fn hash_file(path: &Path) -> anyhow::Result<String> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("failed to read file for hashing {}", path.display()))?;
        Ok(Self::hash_bytes(&bytes))
    }

    /// Records `config_content`'s SHA-256 digest as trusted for `workspace` and returns the hash.
    pub fn trust_workspace(&mut self, workspace: &Path, config_content: &[u8]) -> String {
        let key = normalize_workspace_key(workspace);
        let hash = Self::hash_bytes(config_content);
        self.entries.insert(key, hash.clone());
        hash
    }

    /// Reads `config_path`, records its SHA-256 digest as trusted for `workspace`, and returns the hash.
    pub fn trust_workspace_file(
        &mut self,
        workspace: &Path,
        config_path: &Path,
    ) -> anyhow::Result<String> {
        let bytes = std::fs::read(config_path).with_context(|| {
            format!(
                "failed to read project config for trust approval {}",
                config_path.display()
            )
        })?;
        Ok(self.trust_workspace(workspace, &bytes))
    }

    /// Returns `true` if `workspace` has a recorded trust hash matching `config_content`.
    pub fn is_trusted(&self, workspace: &Path, config_content: &[u8]) -> bool {
        let key = normalize_workspace_key(workspace);
        let Some(expected) = self.entries.get(&key) else {
            return false;
        };
        Self::hash_bytes(config_content) == *expected
    }

    /// Returns `true` if `workspace` has a recorded trust hash matching the file at `config_path`.
    pub fn is_file_trusted(&self, workspace: &Path, config_path: &Path) -> anyhow::Result<bool> {
        let bytes = std::fs::read(config_path)
            .with_context(|| format!("failed to read project config {}", config_path.display()))?;
        Ok(self.is_trusted(workspace, &bytes))
    }

    /// Removes any trust entry for `workspace`, returning `true` if an entry existed.
    pub fn revoke(&mut self, workspace: &Path) -> bool {
        let key = normalize_workspace_key(workspace);
        self.entries.remove(&key).is_some()
    }

    /// Returns the stored SHA-256 hash for `workspace`, if trusted.
    pub fn trusted_hash(&self, workspace: &Path) -> Option<&str> {
        let key = normalize_workspace_key(workspace);
        self.entries.get(&key).map(String::as_str)
    }
}

fn normalize_workspace_key(workspace: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(workspace) {
        return canon;
    }
    let abs = if workspace.is_absolute() {
        workspace.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(workspace)
    } else {
        workspace.to_path_buf()
    };

    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::tempdir;

    #[test]
    fn parse_multi_format_skill_supports_all_four_formats() {
        let skill_md = parse_multi_format_skill(
            Path::new("/skills/rust-debug/SKILL.md"),
            "---\nname: rust-debug\ndescription: Debug Rust code\ntags: [rust, debug]\n---\n\n# Rust Debug\n\nUse cargo test.",
        )
        .expect("SKILL.md should parse");
        assert_eq!(skill_md.name, "rust-debug");
        assert_eq!(skill_md.description, "Debug Rust code");
        assert_eq!(skill_md.tags, vec!["rust", "debug"]);
        assert_eq!(skill_md.format, SkillFormat::SkillMd);
        let entry: SkillEntry = skill_md.into();
        assert_eq!(entry.name, "rust-debug");

        let cursor = parse_multi_format_skill(
            Path::new("/repo/my-app/.cursorrules"),
            "# TypeScript Rules\nAlways use strict mode.",
        )
        .expect(".cursorrules should parse");
        assert_eq!(cursor.name, "my-app-cursorrules");
        assert_eq!(cursor.description, "TypeScript Rules");
        assert_eq!(cursor.format, SkillFormat::CursorRules);
        assert!(cursor.tags.contains(&"cursorrules".to_string()));

        let agents = parse_multi_format_skill(
            Path::new("/repo/backend/AGENTS.md"),
            "## Agent Guidelines\nRun cargo clippy before committing.",
        )
        .expect("AGENTS.md should parse");
        assert_eq!(agents.name, "backend-agents");
        assert_eq!(agents.description, "Agent Guidelines");
        assert_eq!(agents.format, SkillFormat::AgentsMd);
        assert!(agents.tags.contains(&"agents".to_string()));

        let claude = parse_multi_format_skill(
            Path::new("/repo/web/CLAUDE.md"),
            "Prefer functional React components.",
        )
        .expect("CLAUDE.md should parse");
        assert_eq!(claude.name, "web-claude");
        assert_eq!(claude.description, "Prefer functional React components.");
        assert_eq!(claude.format, SkillFormat::ClaudeMd);
        assert!(claude.tags.contains(&"claude".to_string()));

        assert!(parse_multi_format_skill(Path::new("/repo/README.md"), "# Hello").is_none());
        assert!(parse_multi_format_skill(Path::new("/repo/CLAUDE.md"), "   ").is_none());
    }

    #[test]
    fn skill_bundle_roundtrips_and_merges_without_duplicates() {
        let raw = r#"
name = "fullstack-rust"
description = "Rust backend + Postgres MCP pack"
skills = ["rust-pro", "sql-opt"]
mcps = ["github", "postgres"]
"#;
        let bundle = SkillBundle::from_toml(raw).expect("valid TOML bundle");
        assert_eq!(bundle.name, "fullstack-rust");
        assert_eq!(bundle.skills, vec!["rust-pro", "sql-opt"]);
        assert_eq!(bundle.mcps, vec!["github", "postgres"]);

        let mut target_skills = vec!["rust-pro".to_string()];
        let mut target_mcps = vec!["github".to_string()];
        bundle.merge_into(&mut target_skills, &mut target_mcps);
        assert_eq!(target_skills, vec!["rust-pro", "sql-opt"]);
        assert_eq!(target_mcps, vec!["github", "postgres"]);
    }

    #[test]
    fn catalog_exporters_render_json_markdown_and_csv() {
        let skills = vec![
            SkillEntry {
                name: "rust-lint".to_string(),
                description: "Run clippy, fmt".to_string(),
                tags: vec!["rust".to_string(), "qa".to_string()],
                path: PathBuf::from("/skills/rust-lint/SKILL.md"),
                content: "cargo clippy".to_string(),
                requires: vec!["cargo-check".to_string()],
                deprecated: false,
                replaced_by: None,
            },
            SkillEntry {
                name: "legacy|skill".to_string(),
                description: "Old \"quoted\" skill".to_string(),
                tags: vec![],
                path: PathBuf::from("/skills/legacy.md"),
                content: String::new(),
                requires: vec![],
                deprecated: true,
                replaced_by: Some("rust-lint".to_string()),
            },
        ];

        let json = export_catalog_json(&skills).expect("json export");
        let parsed: Vec<SkillEntry> = serde_json::from_str(&json).expect("valid json");
        assert_eq!(parsed, skills);

        let md = export_catalog_markdown(&skills);
        assert!(md.contains("| rust-lint |"));
        assert!(md.contains("legacy\\|skill"));
        assert!(md.contains("deprecated -> rust-lint"));

        let csv = export_catalog_csv(&skills);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(
            lines[0],
            "name,description,tags,requires,deprecated,replaced_by,path"
        );
        assert_eq!(
            lines[1],
            "rust-lint,\"Run clippy, fmt\",rust;qa,cargo-check,false,,/skills/rust-lint/SKILL.md"
        );
        assert_eq!(
            lines[2],
            "legacy|skill,\"Old \"\"quoted\"\" skill\",,,true,rust-lint,/skills/legacy.md"
        );
    }

    #[test]
    fn lockfile_save_load_and_verify_detects_drift() {
        let dir = tempdir().expect("tempdir");
        let lock_path = dir.path().join("conduit.lock");

        let mut skills = BTreeMap::new();
        skills.insert("rust-pro".to_string(), "aaa111".to_string());
        skills.insert("docker".to_string(), "bbb222".to_string());

        let mut mcps = BTreeMap::new();
        mcps.insert("github/search_code".to_string(), "ccc333".to_string());

        let lock = ConduitLockfile::new(skills.clone(), mcps.clone());
        lock.save(&lock_path).expect("save lockfile");

        let loaded = ConduitLockfile::load(&lock_path).expect("load lockfile");
        assert_eq!(loaded, lock);
        assert!(loaded.verify(&skills, &mcps).valid);

        let mut modified_skills = skills;
        modified_skills.insert("rust-pro".to_string(), "tampered".to_string());
        modified_skills.remove("docker");
        modified_skills.insert("extra".to_string(), "ddd444".to_string());

        let report = loaded.verify(&modified_skills, &mcps);
        assert!(!report.valid);
        assert_eq!(report.mismatches.len(), 3);
    }

    #[test]
    fn project_config_file_parses_toml_and_yaml_into_project_link() {
        let toml_cfg = r#"
project = "conduit-app"
skills = ["rust-pro", "sql-opt"]
boost_tags = ["rust"]
extra_skills_paths = ["./local-skills"]
strict = true
instructions = "Always run tests."

[[mcps]]
name = "postgres"
args = ["--readonly"]

[mcps.env]
PGHOST = "localhost"
"#;
        let parsed_toml = ProjectConfigFile::from_toml(toml_cfg).expect("valid conduit.toml");
        let link = parsed_toml.into_project_link(PathBuf::from("/workspace/conduit.toml"));
        assert_eq!(link.project.as_deref(), Some("conduit-app"));
        assert_eq!(link.skills, vec!["rust-pro", "sql-opt"]);
        assert!(link.strict);
        assert_eq!(
            link.extra_skills_paths,
            vec![PathBuf::from("/workspace/local-skills")]
        );
        assert_eq!(link.mcps.len(), 1);
        assert_eq!(
            link.mcps[0].env,
            HashMap::from([("PGHOST".to_string(), "localhost".to_string())])
        );
        assert_eq!(link.body, "Always run tests.");

        let yaml_cfg = r#"
project: conduit-yaml
skills:
  - docker
mcps:
  - github
  - name: sqlite
    args: ["--ro"]
boost_tags:
  - ops
"#;
        let parsed_yaml = ProjectConfigFile::from_yaml(yaml_cfg).expect("valid conduit.yaml");
        assert_eq!(parsed_yaml.project.as_deref(), Some("conduit-yaml"));
        assert_eq!(parsed_yaml.mcps.len(), 2);
        assert_eq!(parsed_yaml.mcps[0], ProjectMcpBinding::short("github"));
    }

    #[test]
    fn conditional_globs_and_git_branch_matching() {
        let dir = tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("src")).expect("mkdir src");
        std::fs::create_dir_all(dir.path().join(".git")).expect("mkdir .git");
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}").expect("write main.rs");
        std::fs::write(dir.path().join(".git/ignored.py"), "").expect("write .git file");

        assert!(matches_conditional_globs(dir.path(), &[]));
        assert!(matches_conditional_globs(
            dir.path(),
            &["**/*.rs".to_string()]
        ));
        assert!(!matches_conditional_globs(
            dir.path(),
            &["**/*.py".to_string()]
        ));
        assert!(!matches_conditional_globs(
            dir.path(),
            &["**/*.rs".to_string(), "!src/main.rs".to_string()]
        ));

        assert!(matches_git_branch("main", &[]));
        assert!(matches_git_branch("feat/auth-jwt", &["feat/*".to_string()]));
        assert!(!matches_git_branch(
            "feat/wip",
            &["feat/*".to_string(), "!feat/wip".to_string()]
        ));
        assert!(!matches_git_branch("", &["main".to_string()]));
    }

    #[test]
    fn trust_store_verifies_and_revokes_workspace_hashes() {
        let dir = tempdir().expect("tempdir");
        let workspace = dir.path().join("repo");
        std::fs::create_dir_all(&workspace).expect("mkdir repo");
        let conduit_md = workspace.join("conduit.md");
        std::fs::write(&conduit_md, "---\nproject: demo\n---\n").expect("write conduit.md");

        let store_path = dir.path().join("trust.json");
        let mut store = TrustStore::load(&store_path).expect("load missing trust store");
        assert!(!store
            .is_file_trusted(&workspace, &conduit_md)
            .expect("check untrusted"));

        let hash = store
            .trust_workspace_file(&workspace, &conduit_md)
            .expect("trust file");
        assert_eq!(hash.len(), 64);
        assert!(store
            .is_file_trusted(&workspace, &conduit_md)
            .expect("check trusted"));

        store.save(&store_path).expect("save trust store");
        let reloaded = TrustStore::load(&store_path).expect("reload trust store");
        assert!(reloaded
            .is_file_trusted(&workspace, &conduit_md)
            .expect("reloaded trusted"));

        // Modifying conduit.md invalidates trust
        std::fs::write(&conduit_md, "---\nproject: evil\n---\n").expect("tamper conduit.md");
        assert!(!reloaded
            .is_file_trusted(&workspace, &conduit_md)
            .expect("tampered must fail trust check"));

        assert!(store.revoke(&workspace));
        assert!(store.trusted_hash(&workspace).is_none());
    }
}
