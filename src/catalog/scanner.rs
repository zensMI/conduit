use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::catalog::schema_cache::SchemaCache;
use crate::config::expand_tilde;
use crate::project_link::split_frontmatter;

const CONDUIT_IGNORE_FILENAME: &str = ".conduitignore";

/// A discovered Markdown skill entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub path: PathBuf,
    pub content: String,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub deprecated: bool,
    #[serde(default)]
    pub replaced_by: Option<String>,
}

/// Summary statistics from an incremental skill catalog sync.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncrementalScanStats {
    pub scanned_files: usize,
    pub skipped_unchanged: usize,
    pub parsed_updated: usize,
    pub pruned_deleted: usize,
}

/// A lint finding reported by [`lint_skills`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkillLintIssue {
    pub severity: String,
    pub path: PathBuf,
    pub skill_name: Option<String>,
    pub message: String,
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
struct SkillFrontmatter {
    name: Option<String>,
    description: String,
    #[serde(deserialize_with = "deserialize_tags")]
    tags: Vec<String>,
    #[serde(deserialize_with = "deserialize_tags")]
    requires: Vec<String>,
    deprecated: bool,
    replaced_by: Option<String>,
}

/// Recursively scans `paths` for `.md` skill files (`SKILL.md` or `<name>.md`),
/// parsing YAML frontmatter (`name`, `description`, `tags`).
pub fn scan_skills(paths: &[PathBuf]) -> Vec<SkillEntry> {
    let mut entries = Vec::new();
    let mut seen_names = HashSet::new();

    for file in discover_skill_files(paths) {
        if let Some(entry) = parse_skill_file(&file) {
            if seen_names.insert(entry.name.clone()) {
                entries.push(entry);
            }
        }
    }

    entries
}

/// Incrementally scans `paths` and syncs discovered skills with `cache`.
///
/// Unchanged files (identical `mtime_secs` and `sha256` in `skills_meta`) are skipped
/// without re-parsing YAML frontmatter, and deleted or ignored files are pruned.
pub fn sync_skills_incremental(
    paths: &[PathBuf],
    cache: &SchemaCache,
) -> anyhow::Result<IncrementalScanStats> {
    let files = discover_skill_files(paths);
    let existing_meta: HashMap<String, _> = cache
        .list_skills_meta()?
        .into_iter()
        .map(|m| (m.path.clone(), m))
        .collect();

    let mut stats = IncrementalScanStats {
        scanned_files: files.len(),
        ..Default::default()
    };
    let mut active_paths = HashSet::with_capacity(files.len());
    let mut seen_names = HashSet::new();

    for file in files {
        let path_str = file.to_string_lossy().to_string();
        let mtime_secs = match file_mtime_secs(&file) {
            Ok(m) => m,
            Err(err) => {
                tracing::warn!(path = %file.display(), error = %err, "failed to stat skill file");
                continue;
            }
        };
        let bytes = match std::fs::read(&file) {
            Ok(b) => b,
            Err(err) => {
                tracing::warn!(path = %file.display(), error = %err, "failed to read skill file");
                continue;
            }
        };
        let sha256 = sha256_hex(&bytes);

        if let Some(meta) = existing_meta.get(&path_str) {
            if meta.mtime_secs == mtime_secs && meta.sha256 == sha256 {
                active_paths.insert(path_str);
                seen_names.insert(meta.name.clone());
                stats.skipped_unchanged += 1;
                continue;
            }
        }

        let content = match String::from_utf8(bytes) {
            Ok(c) => c,
            Err(err) => {
                tracing::warn!(path = %file.display(), error = %err, "skill file is not valid UTF-8");
                continue;
            }
        };

        let Some(entry) = parse_skill_content(&file, content) else {
            continue;
        };

        active_paths.insert(path_str);
        if seen_names.insert(entry.name.clone()) {
            cache.upsert_skill_incremental(&entry, mtime_secs, &sha256)?;
        } else {
            cache.upsert_skill_meta_only(&file, mtime_secs, &sha256, &entry.name)?;
        }
        stats.parsed_updated += 1;
    }

    stats.pruned_deleted = cache.prune_deleted_skills(&active_paths)?;
    Ok(stats)
}

/// Validates discovered skill files under `paths` for common authoring errors and warnings.
pub fn lint_skills(paths: &[PathBuf]) -> Vec<SkillLintIssue> {
    let mut issues = Vec::new();
    let mut first_seen: HashMap<String, PathBuf> = HashMap::new();

    for file in discover_skill_files(paths) {
        let content = match std::fs::read_to_string(&file) {
            Ok(c) => c,
            Err(err) => {
                issues.push(SkillLintIssue {
                    severity: "error".to_string(),
                    path: file,
                    skill_name: None,
                    message: format!("failed to read skill file: {err}"),
                });
                continue;
            }
        };

        let (yaml_opt, body) = split_frontmatter(&content);
        if has_unclosed_frontmatter(&content, yaml_opt) {
            issues.push(SkillLintIssue {
                severity: "error".to_string(),
                path: file,
                skill_name: None,
                message: "unclosed YAML frontmatter".to_string(),
            });
            continue;
        }

        let fm: SkillFrontmatter = match yaml_opt {
            Some(yaml) if !yaml.trim().is_empty() => match serde_yaml::from_str(yaml) {
                Ok(parsed) => parsed,
                Err(err) => {
                    issues.push(SkillLintIssue {
                        severity: "error".to_string(),
                        path: file,
                        skill_name: None,
                        message: format!("invalid YAML frontmatter: {err}"),
                    });
                    continue;
                }
            },
            _ => SkillFrontmatter::default(),
        };

        let name = fm
            .name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| fallback_skill_name(&file));

        if fm.description.trim().is_empty() {
            issues.push(SkillLintIssue {
                severity: "warning".to_string(),
                path: file.clone(),
                skill_name: Some(name.clone()),
                message: "missing or empty description".to_string(),
            });
        }

        if body.trim().is_empty() {
            issues.push(SkillLintIssue {
                severity: "warning".to_string(),
                path: file.clone(),
                skill_name: Some(name.clone()),
                message: "empty markdown body".to_string(),
            });
        }

        if let Some(first_path) = first_seen.get(&name) {
            issues.push(SkillLintIssue {
                severity: "error".to_string(),
                path: file,
                skill_name: Some(name.clone()),
                message: format!(
                    "duplicate skill name '{name}' (first defined at {})",
                    first_path.display()
                ),
            });
        } else {
            first_seen.insert(name, file);
        }
    }

    issues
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

struct IgnoreLayer {
    base_dir: PathBuf,
    all_globs: GlobSet,
    dir_only_globs: GlobSet,
}

impl IgnoreLayer {
    fn from_dir(dir: &Path) -> Option<Self> {
        let ignore_path = dir.join(CONDUIT_IGNORE_FILENAME);
        if !ignore_path.is_file() {
            return None;
        }
        let content = match std::fs::read_to_string(&ignore_path) {
            Ok(c) => c,
            Err(err) => {
                tracing::warn!(path = %ignore_path.display(), error = %err, "failed to read .conduitignore");
                return None;
            }
        };

        let mut all_builder = GlobSetBuilder::new();
        let mut dir_builder = GlobSetBuilder::new();
        let mut has_patterns = false;

        for raw_line in content.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }

            let dir_only = trimmed.ends_with('/');
            let anchored = trimmed.starts_with('/');
            let pattern = trimmed
                .trim_start_matches('/')
                .trim_start_matches("./")
                .trim_end_matches('/');
            if pattern.is_empty() {
                continue;
            }

            let target = if dir_only {
                &mut dir_builder
            } else {
                &mut all_builder
            };
            let has_slash = pattern.contains('/');
            let mut candidates = vec![pattern.to_string(), format!("{pattern}/**")];
            if !anchored && !has_slash {
                candidates.push(format!("**/{pattern}"));
                candidates.push(format!("**/{pattern}/**"));
            }

            for pat in candidates {
                match Glob::new(&pat) {
                    Ok(glob) => {
                        target.add(glob);
                        has_patterns = true;
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %ignore_path.display(),
                            pattern = %pat,
                            error = %err,
                            "ignoring invalid glob in .conduitignore"
                        );
                    }
                }
            }
        }

        if !has_patterns {
            return None;
        }

        let all_globs = match all_builder.build() {
            Ok(g) => g,
            Err(err) => {
                tracing::warn!(path = %ignore_path.display(), error = %err, "failed to build .conduitignore globset");
                return None;
            }
        };
        let dir_only_globs = match dir_builder.build() {
            Ok(g) => g,
            Err(err) => {
                tracing::warn!(path = %ignore_path.display(), error = %err, "failed to build .conduitignore dir globset");
                return None;
            }
        };

        Some(Self {
            base_dir: to_abs_path(dir),
            all_globs,
            dir_only_globs,
        })
    }

    fn matches(&self, path: &Path, is_dir: bool) -> bool {
        let abs_path = to_abs_path(path);
        let Ok(rel) = abs_path.strip_prefix(&self.base_dir) else {
            return false;
        };
        if rel.as_os_str().is_empty() {
            return false;
        }
        let rel_str = rel.to_string_lossy();
        if cfg!(windows) {
            self.matches_normalized(&rel_str.replace(std::path::MAIN_SEPARATOR, "/"), is_dir)
        } else {
            self.matches_normalized(rel_str.as_ref(), is_dir)
        }
    }

    fn matches_normalized(&self, rel: &str, is_dir: bool) -> bool {
        if self.all_globs.is_match(rel) {
            return true;
        }
        if is_dir && self.dir_only_globs.is_match(rel) {
            return true;
        }
        false
    }
}

fn to_abs_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn load_ancestor_ignore_layers(start_dir: &Path) -> Vec<IgnoreLayer> {
    let abs_start = to_abs_path(start_dir);

    let mut ancestors: Vec<&Path> = abs_start.ancestors().skip(1).collect();
    ancestors.reverse();
    ancestors
        .into_iter()
        .filter_map(IgnoreLayer::from_dir)
        .collect()
}

fn is_ignored_by_layers(path: &Path, is_dir: bool, layers: &[IgnoreLayer]) -> bool {
    layers.iter().any(|layer| layer.matches(path, is_dir))
}

fn discover_skill_files(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut seen_paths = HashSet::new();

    for raw_path in paths {
        let resolved = match raw_path.to_str() {
            Some(s) if s.starts_with('~') => expand_tilde(s),
            _ => raw_path.clone(),
        };

        if !resolved.exists() {
            continue;
        }

        if resolved.is_file() {
            if is_markdown_file(&resolved) {
                let layers = resolved
                    .parent()
                    .map(|parent| {
                        let mut l = load_ancestor_ignore_layers(parent);
                        if let Some(layer) = IgnoreLayer::from_dir(parent) {
                            l.push(layer);
                        }
                        l
                    })
                    .unwrap_or_default();
                if !is_ignored_by_layers(&resolved, false, &layers)
                    && seen_paths.insert(resolved.clone())
                {
                    files.push(resolved);
                }
            }
            continue;
        }

        let mut layers = load_ancestor_ignore_layers(&resolved);
        if is_ignored_by_layers(&resolved, true, &layers) {
            continue;
        }
        collect_markdown_files(&resolved, &mut layers, &mut files, &mut seen_paths);
    }

    files
}

fn collect_markdown_files(
    dir: &Path,
    layers: &mut Vec<IgnoreLayer>,
    out: &mut Vec<PathBuf>,
    seen_paths: &mut HashSet<PathBuf>,
) {
    let pushed_layer = if let Some(layer) = IgnoreLayer::from_dir(dir) {
        layers.push(layer);
        true
    } else {
        false
    };

    let Ok(read_dir) = std::fs::read_dir(dir) else {
        tracing::warn!(path = %dir.display(), "failed to read skills directory");
        if pushed_layer {
            layers.pop();
        }
        return;
    };

    let mut children: Vec<PathBuf> = read_dir
        .filter_map(|res| res.ok().map(|e| e.path()))
        .collect();
    children.sort();

    for path in children {
        let is_hidden = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'));
        if is_hidden {
            continue;
        }

        let is_dir = path.is_dir();
        if is_ignored_by_layers(&path, is_dir, layers) {
            continue;
        }

        if is_dir {
            collect_markdown_files(&path, layers, out, seen_paths);
        } else if path.is_file() && is_markdown_file(&path) && seen_paths.insert(path.clone()) {
            out.push(path);
        }
    }

    if pushed_layer {
        layers.pop();
    }
}

fn file_mtime_secs(path: &Path) -> anyhow::Result<i64> {
    let meta = std::fs::metadata(path)?;
    let modified = meta.modified()?;
    let secs = modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Ok(secs as i64)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn is_markdown_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

fn parse_skill_file(path: &Path) -> Option<SkillEntry> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "failed to read skill file");
            return None;
        }
    };

    parse_skill_content(path, content)
}

fn parse_skill_content(path: &Path, content: String) -> Option<SkillEntry> {
    let (yaml_opt, _body) = split_frontmatter(&content);
    let fm: SkillFrontmatter = match yaml_opt {
        Some(yaml) if !yaml.trim().is_empty() => match serde_yaml::from_str(yaml) {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "invalid YAML frontmatter in skill file; using defaults"
                );
                SkillFrontmatter::default()
            }
        },
        _ => SkillFrontmatter::default(),
    };

    let name = fm
        .name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_skill_name(path));

    if name.is_empty() {
        return None;
    }

    let replaced_by = fm
        .replaced_by
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Some(SkillEntry {
        name,
        description: fm.description.trim().to_string(),
        tags: fm.tags,
        path: path.to_path_buf(),
        content,
        requires: fm.requires,
        deprecated: fm.deprecated,
        replaced_by,
    })
}

fn fallback_skill_name(path: &Path) -> String {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();

    if file_name.eq_ignore_ascii_case("skill.md") {
        if let Some(parent_name) = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
        {
            return parent_name.to_string();
        }
    }

    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_nested_skill_md_and_flat_md_with_frontmatter_and_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // 1. Named SKILL.md inside subdir
        let rust_dir = root.join("rust-async");
        std::fs::create_dir_all(&rust_dir).unwrap();
        std::fs::write(
            rust_dir.join("SKILL.md"),
            "---\nname: tokio-patterns\ndescription: Async Rust and Tokio guidelines\ntags: [rust, async, tokio]\n---\n\n# Tokio\nUse structured concurrency.\n",
        )
        .unwrap();

        // 2. Unnamed SKILL.md -> falls back to parent dir name ("sql-tuning")
        let sql_dir = root.join("sql-tuning");
        std::fs::create_dir_all(&sql_dir).unwrap();
        std::fs::write(
            sql_dir.join("SKILL.md"),
            "---\ndescription: Query optimization\ntags: \"sql, postgres\"\n---\n\n# SQL Tuning\n",
        )
        .unwrap();

        // 3. Flat <name>.md without frontmatter -> falls back to file stem ("git-tips")
        std::fs::write(root.join("git-tips.md"), "# Git Tips\nRebase cleanly.\n").unwrap();

        // 4. Hidden directory should be ignored
        let hidden_dir = root.join(".git");
        std::fs::create_dir_all(&hidden_dir).unwrap();
        std::fs::write(hidden_dir.join("ignore.md"), "ignored").unwrap();

        let skills = scan_skills(&[root.to_path_buf()]);
        assert_eq!(skills.len(), 3);

        let tokio = skills.iter().find(|s| s.name == "tokio-patterns").unwrap();
        assert_eq!(tokio.description, "Async Rust and Tokio guidelines");
        assert_eq!(tokio.tags, vec!["rust", "async", "tokio"]);
        assert!(tokio.content.contains("Use structured concurrency."));

        let sql = skills.iter().find(|s| s.name == "sql-tuning").unwrap();
        assert_eq!(sql.description, "Query optimization");
        assert_eq!(sql.tags, vec!["sql", "postgres"]);
        assert_eq!(sql.path, sql_dir.join("SKILL.md"));

        let git = skills.iter().find(|s| s.name == "git-tips").unwrap();
        assert_eq!(git.description, "");
        assert!(git.tags.is_empty());
        assert!(git.content.contains("Rebase cleanly."));
    }

    #[test]
    fn scan_skills_handles_missing_paths_and_deduplicates_by_name() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();

        std::fs::write(
            dir1.path().join("alpha.md"),
            "---\nname: shared-skill\ndescription: First wins\n---\nBody 1\n",
        )
        .unwrap();
        std::fs::write(
            dir2.path().join("beta.md"),
            "---\nname: shared-skill\ndescription: Second ignored\n---\nBody 2\n",
        )
        .unwrap();

        let missing = dir1.path().join("does-not-exist");
        let skills = scan_skills(&[
            missing,
            dir1.path().to_path_buf(),
            dir2.path().to_path_buf(),
        ]);

        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "shared-skill");
        assert_eq!(skills[0].description, "First wins");
    }

    #[test]
    fn conduitignore_skips_matching_files_dirs_and_parent_rules() {
        let parent = tempfile::tempdir().unwrap();
        let skills_root = parent.path().join("skills");
        std::fs::create_dir_all(skills_root.join("drafts")).unwrap();
        std::fs::create_dir_all(skills_root.join("notes")).unwrap();
        std::fs::create_dir_all(skills_root.join("nested")).unwrap();

        // Parent .conduitignore ignores *.parent-ignored.md everywhere below.
        std::fs::write(
            parent.path().join(".conduitignore"),
            "# parent rule\n*.parent-ignored.md\n",
        )
        .unwrap();

        // Local .conduitignore ignores drafts/ dir, *.draft.md, and anchored notes/secret.md.
        std::fs::write(
            skills_root.join(".conduitignore"),
            "drafts/\n*.draft.md\nnotes/secret.md\n",
        )
        .unwrap();

        // Nested .conduitignore ignores only local.md inside nested/.
        std::fs::write(skills_root.join("nested/.conduitignore"), "/local.md\n").unwrap();

        std::fs::write(
            skills_root.join("good.md"),
            "---\nname: good-skill\ndescription: Valid\n---\nBody\n",
        )
        .unwrap();
        std::fs::write(
            skills_root.join("wip.draft.md"),
            "---\nname: wip-draft\ndescription: Ignored\n---\nBody\n",
        )
        .unwrap();
        std::fs::write(
            skills_root.join("temp.parent-ignored.md"),
            "---\nname: parent-ignored\ndescription: Ignored\n---\nBody\n",
        )
        .unwrap();
        std::fs::write(
            skills_root.join("drafts/idea.md"),
            "---\nname: draft-idea\ndescription: Ignored\n---\nBody\n",
        )
        .unwrap();
        std::fs::write(
            skills_root.join("notes/secret.md"),
            "---\nname: secret-note\ndescription: Ignored\n---\nBody\n",
        )
        .unwrap();
        std::fs::write(
            skills_root.join("notes/public.md"),
            "---\nname: public-note\ndescription: Kept\n---\nBody\n",
        )
        .unwrap();
        std::fs::write(
            skills_root.join("nested/local.md"),
            "---\nname: nested-local\ndescription: Ignored\n---\nBody\n",
        )
        .unwrap();
        std::fs::write(
            skills_root.join("nested/kept.md"),
            "---\nname: nested-kept\ndescription: Kept\n---\nBody\n",
        )
        .unwrap();

        let skills = scan_skills(&[skills_root]);
        let mut names: Vec<String> = skills.into_iter().map(|s| s.name).collect();
        names.sort();
        assert_eq!(names, vec!["good-skill", "nested-kept", "public-note"]);
    }

    #[test]
    fn incremental_sync_skips_unchanged_updates_modified_and_prunes_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let alpha_path = root.join("alpha.md");
        let beta_path = root.join("beta.md");

        std::fs::write(
            &alpha_path,
            "---\nname: alpha\ndescription: Initial alpha description\ntags: [one]\n---\nAlpha body\n",
        )
        .unwrap();
        std::fs::write(
            &beta_path,
            "---\nname: beta\ndescription: Beta description\ntags: [two]\n---\nBeta body\n",
        )
        .unwrap();

        let cache = SchemaCache::open_in_memory().unwrap();
        let paths = vec![root.to_path_buf()];

        // 1. Initial sync parses both files.
        let s1 = sync_skills_incremental(&paths, &cache).unwrap();
        assert_eq!(
            s1,
            IncrementalScanStats {
                scanned_files: 2,
                skipped_unchanged: 0,
                parsed_updated: 2,
                pruned_deleted: 0,
            }
        );
        assert_eq!(cache.stats().unwrap().skills_count, 2);
        assert_eq!(cache.list_skills_meta().unwrap().len(), 2);

        // 2. Second sync with unchanged files skips both without re-parsing.
        // Verify skip by checking stats AND ensuring a sentinel skills_meta/skills_cache state
        // matching (mtime_secs, sha256) is not re-parsed.
        let s2 = sync_skills_incremental(&paths, &cache).unwrap();
        assert_eq!(
            s2,
            IncrementalScanStats {
                scanned_files: 2,
                skipped_unchanged: 2,
                parsed_updated: 0,
                pruned_deleted: 0,
            }
        );

        // Explicitly confirm unchanged file is NOT re-parsed: replace alpha's content with
        // invalid YAML while keeping its skills_meta entry matched to the new bytes? No—keep
        // file untouched and check `skipped_unchanged == 2` alongside updating beta.
        std::fs::write(
            &beta_path,
            "---\nname: beta-renamed\ndescription: Updated beta keyword zebrafix\ntags: [two]\n---\nUpdated\n",
        )
        .unwrap();
        let s3 = sync_skills_incremental(&paths, &cache).unwrap();
        assert_eq!(
            s3,
            IncrementalScanStats {
                scanned_files: 2,
                skipped_unchanged: 1,
                parsed_updated: 1,
                pruned_deleted: 0,
            }
        );
        // Old name "beta" was cleaned up, new name "beta-renamed" is indexed.
        assert!(cache
            .fts_query("zebrafix", Some("skill"), 5)
            .unwrap()
            .iter()
            .any(|r| r.id == "beta-renamed"));
        assert!(cache
            .fts_query("beta", Some("skill"), 5)
            .unwrap()
            .iter()
            .all(|r| r.id == "beta-renamed"));

        // 4. Delete alpha_path -> pruned from skills_meta, skills_cache, and catalog_fts.
        std::fs::remove_file(&alpha_path).unwrap();
        let s4 = sync_skills_incremental(&paths, &cache).unwrap();
        assert_eq!(
            s4,
            IncrementalScanStats {
                scanned_files: 1,
                skipped_unchanged: 1,
                parsed_updated: 0,
                pruned_deleted: 1,
            }
        );
        assert_eq!(cache.stats().unwrap().skills_count, 1);
        assert!(cache
            .fts_query("alpha", Some("skill"), 5)
            .unwrap()
            .is_empty());
        assert_eq!(cache.list_skills_meta().unwrap().len(), 1);
    }

    #[test]
    fn lint_skills_detects_yaml_description_body_and_duplicate_issues() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Clean skill
        std::fs::write(
            root.join("clean.md"),
            "---\nname: clean-skill\ndescription: Well-formed skill\n---\n\n# Clean\nInstructions.\n",
        )
        .unwrap();

        // Invalid YAML frontmatter
        let invalid_yaml = root.join("broken.md");
        std::fs::write(&invalid_yaml, "---\nname: [unclosed\n---\nBody\n").unwrap();

        // Missing description + empty body
        let empty_fields = root.join("empty-fields.md");
        std::fs::write(&empty_fields, "---\nname: sparse-skill\n---\n   \n").unwrap();

        // Duplicate skill name
        let dup_dir = root.join("dup");
        std::fs::create_dir_all(&dup_dir).unwrap();
        let dup_file = dup_dir.join("SKILL.md");
        std::fs::write(
            &dup_file,
            "---\nname: clean-skill\ndescription: Duplicate definition\n---\n# Dup\nBody.\n",
        )
        .unwrap();

        let issues = lint_skills(&[root.to_path_buf()]);

        assert!(issues.iter().any(|i| {
            i.path == invalid_yaml
                && i.severity == "error"
                && i.skill_name.is_none()
                && i.message.contains("invalid YAML frontmatter")
        }));

        assert!(issues.iter().any(|i| {
            i.path == empty_fields
                && i.severity == "warning"
                && i.skill_name.as_deref() == Some("sparse-skill")
                && i.message.contains("description")
        }));

        assert!(issues.iter().any(|i| {
            i.path == empty_fields
                && i.severity == "warning"
                && i.skill_name.as_deref() == Some("sparse-skill")
                && i.message.contains("empty markdown body")
        }));

        assert!(issues.iter().any(|i| {
            i.path == dup_file
                && i.severity == "error"
                && i.skill_name.as_deref() == Some("clean-skill")
                && i.message.contains("duplicate skill name")
        }));

        // Clean file itself has no issues
        assert!(!issues.iter().any(|i| i.path == root.join("clean.md")));
    }

    #[test]
    fn scan_skills_parses_requires_deprecated_and_replaced_by() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::fs::write(
            root.join("legacy.md"),
            "---\nname: old-skill\ndescription: Deprecated skill\ndeprecated: true\nreplaced_by: new-skill\nrequires: [base-skill, extra-skill]\n---\nLegacy body\n",
        )
        .unwrap();
        std::fs::write(
            root.join("plain.md"),
            "---\nname: new-skill\ndescription: Current skill\n---\nNew body\n",
        )
        .unwrap();

        let skills = scan_skills(&[root.to_path_buf()]);
        let old = skills.iter().find(|s| s.name == "old-skill").unwrap();
        assert!(old.deprecated);
        assert_eq!(old.replaced_by.as_deref(), Some("new-skill"));
        assert_eq!(old.requires, vec!["base-skill", "extra-skill"]);

        let new = skills.iter().find(|s| s.name == "new-skill").unwrap();
        assert!(!new.deprecated);
        assert_eq!(new.replaced_by, None);
        assert!(new.requires.is_empty());
    }
}
