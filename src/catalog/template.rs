use std::collections::{BTreeMap, HashMap, HashSet};

use crate::catalog::scanner::SkillEntry;

/// Resolves requested skill names into a dependency-ordered list (dependencies first),
/// following `deprecated` + `replaced_by` redirections with cycle protection.
///
/// Returns `(ordered_names_including_deps, deprecation_notices)`.
pub fn resolve_skill_dependencies(
    requested: &[String],
    all_skills: &[SkillEntry],
) -> (Vec<String>, Vec<String>) {
    let mut by_name: HashMap<String, &SkillEntry> = HashMap::with_capacity(all_skills.len());
    for skill in all_skills {
        by_name
            .entry(skill.name.to_ascii_lowercase())
            .or_insert(skill);
    }

    let mut ordered = Vec::new();
    let mut visited = HashSet::new();
    let mut visiting = HashSet::new();
    let mut notices = Vec::new();
    let mut seen_notices = HashSet::new();

    for req in requested {
        visit_skill(
            req,
            &by_name,
            &mut visiting,
            &mut visited,
            &mut ordered,
            &mut notices,
            &mut seen_notices,
        );
    }

    (ordered, notices)
}

fn find_skill<'a>(name: &str, by_name: &HashMap<String, &'a SkillEntry>) -> Option<&'a SkillEntry> {
    by_name.get(&name.to_ascii_lowercase()).copied()
}

fn resolve_deprecation_target<'a>(
    initial: &'a SkillEntry,
    by_name: &HashMap<String, &'a SkillEntry>,
    notices: &mut Vec<String>,
    seen_notices: &mut HashSet<String>,
) -> &'a SkillEntry {
    let mut current = initial;
    let mut redirect_chain = HashSet::new();
    redirect_chain.insert(current.name.to_ascii_lowercase());

    while current.deprecated {
        if let Some(ref replacement) = current.replaced_by {
            let notice = format!(
                "skill '{}' is deprecated; redirected to '{}'",
                current.name, replacement
            );
            if seen_notices.insert(notice.clone()) {
                notices.push(notice);
            }

            let key = replacement.to_ascii_lowercase();
            if !redirect_chain.insert(key) {
                break;
            }
            if let Some(next) = find_skill(replacement, by_name) {
                current = next;
                continue;
            }
        } else {
            let notice = format!("skill '{}' is deprecated", current.name);
            if seen_notices.insert(notice.clone()) {
                notices.push(notice);
            }
        }
        break;
    }

    current
}

fn visit_skill(
    raw_name: &str,
    by_name: &HashMap<String, &SkillEntry>,
    visiting: &mut HashSet<String>,
    visited: &mut HashSet<String>,
    ordered: &mut Vec<String>,
    notices: &mut Vec<String>,
    seen_notices: &mut HashSet<String>,
) {
    if raw_name == "project" {
        if visited.insert("project".to_string()) {
            ordered.push("project".to_string());
        }
        return;
    }

    let Some(initial) = find_skill(raw_name, by_name) else {
        let key = raw_name.to_ascii_lowercase();
        if visited.insert(key) {
            ordered.push(raw_name.to_string());
        }
        return;
    };

    let target = resolve_deprecation_target(initial, by_name, notices, seen_notices);

    // If a deprecated skill pointed to a missing replacement, keep the replacement name
    // so callers surface a clear missing-skill error for the redirected target.
    if initial.deprecated {
        if let Some(ref replacement) = initial.replaced_by {
            if find_skill(replacement, by_name).is_none() {
                let key = replacement.to_ascii_lowercase();
                if visited.insert(key) {
                    ordered.push(replacement.clone());
                }
                return;
            }
        }
    }

    let key = target.name.to_ascii_lowercase();
    if visited.contains(&key) || !visiting.insert(key.clone()) {
        return;
    }

    for dep in &target.requires {
        visit_skill(
            dep,
            by_name,
            visiting,
            visited,
            ordered,
            notices,
            seen_notices,
        );
    }

    visiting.remove(&key);
    if visited.insert(key) {
        ordered.push(target.name.clone());
    }
}

/// Interpolates `{{key}}` template placeholders in `body` using values from `vars`.
///
/// Unknown placeholders are left unchanged. Replacement values are not re-scanned.
pub fn render_skill_template(body: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;

    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        if let Some(end) = after_open.find("}}") {
            let key_raw = &after_open[..end];
            let key_trimmed = key_raw.trim();
            if let Some(val) = vars.get(key_raw).or_else(|| vars.get(key_trimmed)) {
                out.push_str(val);
            } else {
                out.push_str(&rest[start..start + 4 + end]);
            }
            rest = &after_open[end + 2..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }

    out.push_str(rest);
    out
}

/// Truncates `content` to an approximate `max_tokens` budget (~4 characters per token)
/// on a valid UTF-8 character boundary, appending a clear truncation notice when cut.
pub fn truncate_to_token_budget(content: &str, max_tokens: usize) -> String {
    let max_chars = max_tokens.saturating_mul(4);
    let Some((byte_idx, _)) = content.char_indices().nth(max_chars) else {
        return content.to_string();
    };

    let notice = format!("[truncated to ~{max_tokens} tokens budget]");
    if byte_idx == 0 {
        return notice;
    }

    let prefix = content[..byte_idx].trim_end();
    format!("{prefix}\n\n{notice}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn make_skill(
        name: &str,
        requires: &[&str],
        deprecated: bool,
        replaced_by: Option<&str>,
    ) -> SkillEntry {
        SkillEntry {
            name: name.to_string(),
            description: format!("{name} description"),
            tags: vec![],
            path: PathBuf::from(format!("/skills/{name}.md")),
            content: format!("# {name}\n"),
            requires: requires.iter().map(|s| s.to_string()).collect(),
            deprecated,
            replaced_by: replaced_by.map(str::to_string),
        }
    }

    #[test]
    fn resolve_skill_dependencies_orders_deps_handles_cycles_and_redirects_deprecated() {
        let skills = vec![
            make_skill("base", &[], false, None),
            make_skill("mid", &["base"], false, None),
            make_skill("app", &["mid"], false, None),
            make_skill("old-app", &[], true, Some("app")),
            make_skill("cyc-a", &["cyc-b"], false, None),
            make_skill("cyc-b", &["cyc-a"], false, None),
            make_skill("legacy-only", &[], true, None),
        ];

        let (ordered, notices) = resolve_skill_dependencies(
            &[
                "old-app".to_string(),
                "cyc-a".to_string(),
                "legacy-only".to_string(),
            ],
            &skills,
        );

        assert_eq!(
            ordered,
            vec!["base", "mid", "app", "cyc-b", "cyc-a", "legacy-only"]
        );
        assert_eq!(notices.len(), 2);
        assert!(notices[0].contains("old-app") && notices[0].contains("app"));
        assert!(notices[1].contains("legacy-only") && notices[1].contains("deprecated"));
    }

    #[test]
    fn render_skill_template_replaces_known_and_preserves_unknown() {
        let mut vars = BTreeMap::new();
        vars.insert("project_name".to_string(), "conduit".to_string());
        vars.insert("git_branch".to_string(), "main".to_string());

        let tpl =
            "Project={{project_name}} Branch={{ git_branch }} Missing={{unknown}} Unclosed={{oops";
        let rendered = render_skill_template(tpl, &vars);
        assert_eq!(
            rendered,
            "Project=conduit Branch=main Missing={{unknown}} Unclosed={{oops"
        );
    }

    #[test]
    fn truncate_to_token_budget_is_utf8_safe_and_appends_notice() {
        let short = "hello world";
        assert_eq!(truncate_to_token_budget(short, 100), short);

        let text = "Ação rápida ✓ ".repeat(10);
        let cut = truncate_to_token_budget(&text, 5); // 20 chars budget
        assert!(cut.contains("[truncated to ~5 tokens budget]"));
        assert!(cut.is_char_boundary(cut.len()));
        assert!(cut.starts_with("Ação rápida ✓"));

        assert_eq!(
            truncate_to_token_budget("anything", 0),
            "[truncated to ~0 tokens budget]"
        );
    }
}
