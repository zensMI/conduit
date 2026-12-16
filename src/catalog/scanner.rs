use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::config::expand_tilde;
use crate::project_link::split_frontmatter;

/// A discovered Markdown skill entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub path: PathBuf,
    pub content: String,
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
}

/// Recursively scans `paths` for `.md` skill files (`SKILL.md` or `<name>.md`),
/// parsing YAML frontmatter (`name`, `description`, `tags`).
pub fn scan_skills(paths: &[PathBuf]) -> Vec<SkillEntry> {
    let mut entries = Vec::new();
    let mut seen_names = HashSet::new();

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
                if let Some(entry) = parse_skill_file(&resolved) {
                    if seen_names.insert(entry.name.clone()) {
                        entries.push(entry);
                    }
                }
            }
            continue;
        }

        let mut files = Vec::new();
        collect_markdown_files(&resolved, &mut files);
        for file in files {
            if let Some(entry) = parse_skill_file(&file) {
                if seen_names.insert(entry.name.clone()) {
                    entries.push(entry);
                }
            }
        }
    }

    entries
}

fn collect_markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        tracing::warn!(path = %dir.display(), "failed to read skills directory");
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

        if path.is_dir() {
            collect_markdown_files(&path, out);
        } else if path.is_file() && is_markdown_file(&path) {
            out.push(path);
        }
    }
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

    Some(SkillEntry {
        name,
        description: fm.description.trim().to_string(),
        tags: fm.tags,
        path: path.to_path_buf(),
        content,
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
}
