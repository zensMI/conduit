use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::ValueEnum;
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum InstallTarget {
    Claude,
    Gemini,
    Opencode,
    Codex,
    Cursor,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientKind {
    ClaudeCode,
    ClaudeDesktop,
    Gemini,
    Opencode,
    Codex,
    Cursor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigFormat {
    JsonStandard,
    JsonOpencode,
    TomlCodex,
}

struct TargetSpec {
    label: &'static str,
    path: PathBuf,
    format: ConfigFormat,
    only_if_exists: bool,
}

pub fn cmd_install(
    target: InstallTarget,
    dry_run: bool,
    bin_path: Option<PathBuf>,
) -> anyhow::Result<()> {
    let home = resolve_home_dir()?;
    let resolved_bin = resolve_bin_path(bin_path)?;
    let bin_str = resolved_bin.to_string_lossy().to_string();

    let specs = target_specs(target, &home);
    let mut processed = 0usize;

    for spec in specs {
        if spec.only_if_exists && !spec.path.exists() {
            continue;
        }
        processed += 1;
        install_one(&spec, &bin_str, dry_run)?;
    }

    if processed == 0 {
        anyhow::bail!("no matching client configuration targets resolved");
    }

    Ok(())
}

pub fn cmd_uninstall(target: InstallTarget, dry_run: bool) -> anyhow::Result<()> {
    let home = resolve_home_dir()?;
    let specs = target_specs(target, &home);

    for spec in specs {
        uninstall_one(&spec, dry_run)?;
    }

    Ok(())
}

fn resolve_home_dir() -> anyhow::Result<PathBuf> {
    dirs::home_dir().context("failed to determine home directory")
}

fn resolve_bin_path(explicit: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    match explicit {
        Some(path) => Ok(path),
        None => {
            std::env::current_exe().context("failed to determine current conduit executable path")
        }
    }
}

fn target_specs(target: InstallTarget, home: &Path) -> Vec<TargetSpec> {
    let kinds: &[ClientKind] = match target {
        InstallTarget::Claude => &[ClientKind::ClaudeCode, ClientKind::ClaudeDesktop],
        InstallTarget::Gemini => &[ClientKind::Gemini],
        InstallTarget::Opencode => &[ClientKind::Opencode],
        InstallTarget::Codex => &[ClientKind::Codex],
        InstallTarget::Cursor => &[ClientKind::Cursor],
        InstallTarget::All => &[
            ClientKind::ClaudeCode,
            ClientKind::ClaudeDesktop,
            ClientKind::Gemini,
            ClientKind::Opencode,
            ClientKind::Codex,
            ClientKind::Cursor,
        ],
    };

    kinds.iter().map(|&kind| build_spec(kind, home)).collect()
}

fn build_spec(kind: ClientKind, home: &Path) -> TargetSpec {
    match kind {
        ClientKind::ClaudeCode => TargetSpec {
            label: "claude",
            path: home.join(".claude.json"),
            format: ConfigFormat::JsonStandard,
            only_if_exists: false,
        },
        ClientKind::ClaudeDesktop => {
            #[cfg(target_os = "macos")]
            let path = home.join("Library/Application Support/Claude/claude_desktop_config.json");
            #[cfg(not(target_os = "macos"))]
            let path = home.join(".config/Claude/claude_desktop_config.json");
            TargetSpec {
                label: "claude-desktop",
                path,
                format: ConfigFormat::JsonStandard,
                only_if_exists: true,
            }
        }
        ClientKind::Gemini => TargetSpec {
            label: "gemini",
            path: home.join(".gemini/settings.json"),
            format: ConfigFormat::JsonStandard,
            only_if_exists: false,
        },
        ClientKind::Opencode => {
            let primary = home.join(".config/opencode/opencode.json");
            let fallback = home.join(".config/opencode/config.json");
            let path = if !primary.exists() && fallback.exists() {
                fallback
            } else {
                primary
            };
            TargetSpec {
                label: "opencode",
                path,
                format: ConfigFormat::JsonOpencode,
                only_if_exists: false,
            }
        }
        ClientKind::Codex => TargetSpec {
            label: "codex",
            path: home.join(".codex/config.toml"),
            format: ConfigFormat::TomlCodex,
            only_if_exists: false,
        },
        ClientKind::Cursor => TargetSpec {
            label: "cursor",
            path: home.join(".cursor/mcp.json"),
            format: ConfigFormat::JsonStandard,
            only_if_exists: false,
        },
    }
}

fn install_one(spec: &TargetSpec, bin_path: &str, dry_run: bool) -> anyhow::Result<()> {
    let existed = spec.path.exists();
    let existing = if existed {
        Some(
            std::fs::read_to_string(&spec.path)
                .with_context(|| format!("failed to read {}", spec.path.display()))?,
        )
    } else {
        None
    };

    let updated = match spec.format {
        ConfigFormat::JsonStandard => upsert_json_server(
            existing.as_deref(),
            "mcpServers",
            json!({
                "command": bin_path,
                "args": ["serve"]
            }),
        )
        .with_context(|| format!("failed to update {}", spec.path.display()))?,
        ConfigFormat::JsonOpencode => upsert_json_server(
            existing.as_deref(),
            "mcp",
            json!({
                "type": "local",
                "command": [bin_path, "serve"],
                "enabled": true
            }),
        )
        .with_context(|| format!("failed to update {}", spec.path.display()))?,
        ConfigFormat::TomlCodex => upsert_codex_toml(existing.as_deref(), bin_path)
            .with_context(|| format!("failed to update {}", spec.path.display()))?,
    };

    if dry_run {
        println!(
            "[DRY-RUN] {} ({}): {}conduit -> {} serve",
            spec.label,
            spec.path.display(),
            if existed {
                format!("would backup to {}.bak and update ", spec.path.display())
            } else {
                "would create ".to_string()
            },
            bin_path
        );
        println!("{updated}");
        return Ok(());
    }

    if existed {
        let bak = backup_file(&spec.path)?;
        println!("[BACKUP] {}", bak.display());
    }
    write_with_parents(&spec.path, &updated)?;
    println!(
        "[OK] Installed conduit into {} ({})",
        spec.label,
        spec.path.display()
    );
    Ok(())
}

fn uninstall_one(spec: &TargetSpec, dry_run: bool) -> anyhow::Result<()> {
    if !spec.path.exists() {
        println!(
            "[SKIP] {} ({}): file not found",
            spec.label,
            spec.path.display()
        );
        return Ok(());
    }

    let existing = std::fs::read_to_string(&spec.path)
        .with_context(|| format!("failed to read {}", spec.path.display()))?;

    let updated = match spec.format {
        ConfigFormat::JsonStandard => remove_json_server(&existing, "mcpServers")
            .with_context(|| format!("failed to parse {}", spec.path.display()))?,
        ConfigFormat::JsonOpencode => remove_json_server(&existing, "mcp")
            .with_context(|| format!("failed to parse {}", spec.path.display()))?,
        ConfigFormat::TomlCodex => remove_codex_toml(&existing)
            .with_context(|| format!("failed to parse {}", spec.path.display()))?,
    };

    let Some(new_content) = updated else {
        println!(
            "[SKIP] {} ({}): conduit entry not present",
            spec.label,
            spec.path.display()
        );
        return Ok(());
    };

    if dry_run {
        println!(
            "[DRY-RUN] {} ({}): would backup to {}.bak and remove conduit",
            spec.label,
            spec.path.display(),
            spec.path.display()
        );
        println!("{new_content}");
        return Ok(());
    }

    let bak = backup_file(&spec.path)?;
    println!("[BACKUP] {}", bak.display());
    write_with_parents(&spec.path, &new_content)?;
    println!(
        "[OK] Uninstalled conduit from {} ({})",
        spec.label,
        spec.path.display()
    );
    Ok(())
}

fn upsert_json_server(
    existing: Option<&str>,
    section_key: &str,
    entry: Value,
) -> anyhow::Result<String> {
    let mut root: Value = match existing {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str(raw)?,
        _ => Value::Object(Map::new()),
    };

    let root_obj = root
        .as_object_mut()
        .context("expected top-level JSON object")?;
    let section = root_obj
        .entry(section_key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let section_obj = section
        .as_object_mut()
        .with_context(|| format!("expected '{section_key}' to be a JSON object"))?;
    section_obj.insert("conduit".to_string(), entry);

    let mut out = serde_json::to_string_pretty(&root)?;
    out.push('\n');
    Ok(out)
}

fn remove_json_server(existing: &str, section_key: &str) -> anyhow::Result<Option<String>> {
    if existing.trim().is_empty() {
        return Ok(None);
    }
    let mut root: Value = serde_json::from_str(existing)?;
    let Some(root_obj) = root.as_object_mut() else {
        return Ok(None);
    };
    let Some(section) = root_obj
        .get_mut(section_key)
        .and_then(|v| v.as_object_mut())
    else {
        return Ok(None);
    };
    if section.remove("conduit").is_none() {
        return Ok(None);
    }

    let mut out = serde_json::to_string_pretty(&root)?;
    out.push('\n');
    Ok(Some(out))
}

fn upsert_codex_toml(existing: Option<&str>, bin_path: &str) -> anyhow::Result<String> {
    let mut root: toml::Table = match existing {
        Some(raw) if !raw.trim().is_empty() => toml::from_str(raw)?,
        _ => toml::Table::new(),
    };

    let servers_val = root
        .entry("mcp_servers".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let servers_tbl = servers_val
        .as_table_mut()
        .context("expected 'mcp_servers' to be a TOML table")?;

    let mut conduit_tbl = toml::Table::new();
    conduit_tbl.insert(
        "command".to_string(),
        toml::Value::String(bin_path.to_string()),
    );
    conduit_tbl.insert(
        "args".to_string(),
        toml::Value::Array(vec![toml::Value::String("serve".to_string())]),
    );
    servers_tbl.insert("conduit".to_string(), toml::Value::Table(conduit_tbl));

    toml::to_string_pretty(&root).context("failed to serialize TOML")
}

fn remove_codex_toml(existing: &str) -> anyhow::Result<Option<String>> {
    if existing.trim().is_empty() {
        return Ok(None);
    }
    let mut root: toml::Table = toml::from_str(existing)?;
    let Some(servers_tbl) = root.get_mut("mcp_servers").and_then(|v| v.as_table_mut()) else {
        return Ok(None);
    };
    if servers_tbl.remove("conduit").is_none() {
        return Ok(None);
    }
    let out = toml::to_string_pretty(&root).context("failed to serialize TOML")?;
    Ok(Some(out))
}

pub(crate) fn backup_file(path: &Path) -> anyhow::Result<PathBuf> {
    let backup = PathBuf::from(format!("{}.bak", path.display()));
    std::fs::copy(path, &backup).with_context(|| {
        format!(
            "failed to create backup {} from {}",
            backup.display(),
            path.display()
        )
    })?;
    Ok(backup)
}

pub(crate) fn write_with_parents(path: &Path, content: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
        }
    }
    std::fs::write(path, content).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_upsert_and_remove_preserve_other_servers() {
        let initial = r#"{
  "theme": "dark",
  "mcpServers": {
    "github": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-github"]
    }
  }
}
"#;
        let installed = upsert_json_server(
            Some(initial),
            "mcpServers",
            json!({"command": "/usr/local/bin/conduit", "args": ["serve"]}),
        )
        .unwrap();
        let val: Value = serde_json::from_str(&installed).unwrap();
        assert_eq!(val["theme"], "dark");
        assert_eq!(val["mcpServers"]["github"]["command"], "npx");
        assert_eq!(
            val["mcpServers"]["conduit"]["command"],
            "/usr/local/bin/conduit"
        );
        assert_eq!(val["mcpServers"]["conduit"]["args"], json!(["serve"]));

        let removed = remove_json_server(&installed, "mcpServers")
            .unwrap()
            .expect("conduit should be removed");
        let after: Value = serde_json::from_str(&removed).unwrap();
        assert!(after["mcpServers"].get("conduit").is_none());
        assert_eq!(after["mcpServers"]["github"]["command"], "npx");
        assert_eq!(after["theme"], "dark");
    }

    #[test]
    fn codex_toml_upsert_and_remove_preserve_other_settings() {
        let initial = r#"model = "o3"

[mcp_servers.fs]
command = "npx"
args = ["@modelcontextprotocol/server-filesystem"]
"#;
        let installed = upsert_codex_toml(Some(initial), "/bin/conduit").unwrap();
        let parsed: toml::Table = toml::from_str(&installed).unwrap();
        assert_eq!(parsed["model"].as_str(), Some("o3"));
        assert_eq!(
            parsed["mcp_servers"]["conduit"]["command"].as_str(),
            Some("/bin/conduit")
        );
        assert_eq!(parsed["mcp_servers"]["fs"]["command"].as_str(), Some("npx"));

        let removed = remove_codex_toml(&installed)
            .unwrap()
            .expect("conduit should be removed");
        let after: toml::Table = toml::from_str(&removed).unwrap();
        assert!(after["mcp_servers"]
            .as_table()
            .unwrap()
            .get("conduit")
            .is_none());
        assert_eq!(after["mcp_servers"]["fs"]["command"].as_str(), Some("npx"));
    }
}
