use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Serialize;
use serde_json::Value;

use conduit::config::Config;

use super::install::{backup_file, write_with_parents};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiscoveredServer {
    pub name: String,
    pub source_client: String,
    pub source_path: PathBuf,
    pub transport: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

impl DiscoveredServer {
    fn to_toml_table(&self) -> toml::Table {
        let mut tbl = toml::Table::new();
        if self.transport != "stdio" {
            tbl.insert(
                "transport".to_string(),
                toml::Value::String(self.transport.clone()),
            );
        }
        if !self.command.is_empty() {
            tbl.insert(
                "command".to_string(),
                toml::Value::String(self.command.clone()),
            );
        }
        if !self.args.is_empty() {
            tbl.insert(
                "args".to_string(),
                toml::Value::Array(
                    self.args
                        .iter()
                        .map(|a| toml::Value::String(a.clone()))
                        .collect(),
                ),
            );
        }
        if let Some(url) = &self.url {
            tbl.insert("url".to_string(), toml::Value::String(url.clone()));
        }
        if !self.env.is_empty() {
            let mut env_tbl = toml::Table::new();
            for (k, v) in &self.env {
                env_tbl.insert(k.clone(), toml::Value::String(v.clone()));
            }
            tbl.insert("env".to_string(), toml::Value::Table(env_tbl));
        }
        if !self.headers.is_empty() {
            let mut hdr_tbl = toml::Table::new();
            for (k, v) in &self.headers {
                hdr_tbl.insert(k.clone(), toml::Value::String(v.clone()));
            }
            tbl.insert("headers".to_string(), toml::Value::Table(hdr_tbl));
        }
        tbl
    }
}

pub fn cmd_import(apply: bool, json_output: bool) -> anyhow::Result<()> {
    let home = dirs::home_dir().context("failed to determine home directory")?;
    let discovered = discover_all_servers(&home);

    if !apply {
        let preview_toml = render_preview_toml(&discovered);
        if json_output {
            let payload = serde_json::json!({
                "applied": false,
                "count": discovered.len(),
                "discovered": discovered,
                "toml_preview": preview_toml,
            });
            println!("{}", serde_json::to_string_pretty(&payload)?);
        } else if discovered.is_empty() {
            println!("No external MCP server definitions discovered.");
        } else {
            println!(
                "Discovered {} external MCP server(s) (pass --apply to merge into {}):\n",
                discovered.len(),
                Config::default_path().display()
            );
            for srv in &discovered {
                println!(
                    "  - {} ({}, from {})",
                    srv.name,
                    srv.transport,
                    srv.source_path.display()
                );
            }
            println!("\n{preview_toml}");
        }
        return Ok(());
    }

    let config_path = Config::default_path();
    let existed = config_path.exists();
    let mut root: toml::Table = if existed {
        let raw = std::fs::read_to_string(&config_path)
            .with_context(|| format!("failed to read {}", config_path.display()))?;
        if raw.trim().is_empty() {
            toml::Table::new()
        } else {
            toml::from_str(&raw)
                .with_context(|| format!("failed to parse {}", config_path.display()))?
        }
    } else {
        toml::Table::new()
    };

    let servers_val = root
        .entry("mcp_servers".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let servers_tbl = servers_val
        .as_table_mut()
        .context("expected 'mcp_servers' in config.toml to be a table")?;

    let mut added = Vec::new();
    let mut skipped_existing = Vec::new();

    for srv in &discovered {
        if servers_tbl.contains_key(&srv.name) {
            skipped_existing.push(srv.name.clone());
        } else {
            servers_tbl.insert(srv.name.clone(), toml::Value::Table(srv.to_toml_table()));
            added.push(srv.name.clone());
        }
    }

    let mut backup_path: Option<PathBuf> = None;
    if !added.is_empty() {
        if existed {
            backup_path = Some(backup_file(&config_path)?);
        }
        let serialized =
            toml::to_string_pretty(&root).context("failed to serialize config.toml")?;
        write_with_parents(&config_path, &serialized)?;
    }

    if json_output {
        let payload = serde_json::json!({
            "applied": true,
            "config_path": config_path,
            "backup_path": backup_path,
            "added": added,
            "skipped_existing": skipped_existing,
            "discovered": discovered,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        if let Some(bak) = &backup_path {
            println!("[BACKUP] {}", bak.display());
        }
        if added.is_empty() {
            println!(
                "No new MCP servers added to {} ({} already present, {} discovered).",
                config_path.display(),
                skipped_existing.len(),
                discovered.len()
            );
        } else {
            println!(
                "Merged {} MCP server(s) into {}: {}",
                added.len(),
                config_path.display(),
                added.join(", ")
            );
            if !skipped_existing.is_empty() {
                println!("Skipped existing: {}", skipped_existing.join(", "));
            }
        }
    }

    Ok(())
}

pub(crate) fn discover_all_servers(home: &Path) -> Vec<DiscoveredServer> {
    let mut sources: Vec<(&'static str, PathBuf, SourceFormat)> = vec![
        (
            "claude",
            home.join(".claude.json"),
            SourceFormat::JsonMcpServers,
        ),
        (
            "claude-desktop",
            home.join(".config/Claude/claude_desktop_config.json"),
            SourceFormat::JsonMcpServers,
        ),
        (
            "claude-desktop-macos",
            home.join("Library/Application Support/Claude/claude_desktop_config.json"),
            SourceFormat::JsonMcpServers,
        ),
        (
            "gemini",
            home.join(".gemini/settings.json"),
            SourceFormat::JsonMcpServers,
        ),
        (
            "cursor",
            home.join(".cursor/mcp.json"),
            SourceFormat::JsonMcpServers,
        ),
        (
            "opencode",
            home.join(".config/opencode/opencode.json"),
            SourceFormat::JsonOpencode,
        ),
        (
            "opencode",
            home.join(".config/opencode/config.json"),
            SourceFormat::JsonOpencode,
        ),
        (
            "codex",
            home.join(".codex/config.toml"),
            SourceFormat::TomlCodex,
        ),
    ];

    let mut seen_names: HashMap<String, usize> = HashMap::new();
    let mut results = Vec::new();

    for (client, path, fmt) in sources.drain(..) {
        if !path.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };

        let found = match fmt {
            SourceFormat::JsonMcpServers => {
                parse_json_mcp_servers(&raw, client, &path, "mcpServers")
            }
            SourceFormat::JsonOpencode => parse_opencode_mcp(&raw, client, &path),
            SourceFormat::TomlCodex => parse_codex_toml(&raw, client, &path),
        };

        for srv in found {
            if srv.name == "conduit" {
                continue;
            }
            if !seen_names.contains_key(&srv.name) {
                seen_names.insert(srv.name.clone(), results.len());
                results.push(srv);
            }
        }
    }

    results
}

#[derive(Debug, Clone, Copy)]
enum SourceFormat {
    JsonMcpServers,
    JsonOpencode,
    TomlCodex,
}

fn parse_json_mcp_servers(
    raw: &str,
    client: &str,
    path: &Path,
    section_key: &str,
) -> Vec<DiscoveredServer> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(section) = val.get(section_key).and_then(|v| v.as_object()) else {
        return Vec::new();
    };

    let mut names: Vec<&String> = section.keys().collect();
    names.sort();

    let mut out = Vec::new();
    for name in names {
        let Some(obj) = section[name].as_object() else {
            continue;
        };
        let command = obj
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let args = extract_string_array(obj.get("args"));
        let env = extract_string_map(obj.get("env"));
        let headers = extract_string_map(obj.get("headers"));
        let url = obj
            .get("url")
            .or_else(|| obj.get("httpUrl"))
            .or_else(|| obj.get("serverUrl"))
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let transport = infer_transport(
            obj.get("transport")
                .or_else(|| obj.get("type"))
                .and_then(|v| v.as_str()),
            &command,
            url.as_deref(),
        );

        if command.is_empty() && url.is_none() {
            continue;
        }

        out.push(DiscoveredServer {
            name: name.clone(),
            source_client: client.to_string(),
            source_path: path.to_path_buf(),
            transport,
            command,
            args,
            env,
            url,
            headers,
        });
    }
    out
}

fn parse_opencode_mcp(raw: &str, client: &str, path: &Path) -> Vec<DiscoveredServer> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(section) = val.get("mcp").and_then(|v| v.as_object()) else {
        return Vec::new();
    };

    let mut names: Vec<&String> = section.keys().collect();
    names.sort();

    let mut out = Vec::new();
    for name in names {
        let Some(obj) = section[name].as_object() else {
            continue;
        };

        let (command, args) = match obj.get("command") {
            Some(Value::Array(arr)) => {
                let items: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                if let Some((first, rest)) = items.split_first() {
                    (first.clone(), rest.to_vec())
                } else {
                    (String::new(), Vec::new())
                }
            }
            Some(Value::String(cmd)) => (cmd.clone(), extract_string_array(obj.get("args"))),
            _ => (String::new(), Vec::new()),
        };

        let env = extract_string_map(obj.get("environment").or_else(|| obj.get("env")));
        let headers = extract_string_map(obj.get("headers"));
        let url = obj.get("url").and_then(|v| v.as_str()).map(str::to_string);
        let transport = infer_transport(
            obj.get("type").and_then(|v| v.as_str()),
            &command,
            url.as_deref(),
        );

        if command.is_empty() && url.is_none() {
            continue;
        }

        out.push(DiscoveredServer {
            name: name.clone(),
            source_client: client.to_string(),
            source_path: path.to_path_buf(),
            transport,
            command,
            args,
            env,
            url,
            headers,
        });
    }
    out
}

fn parse_codex_toml(raw: &str, client: &str, path: &Path) -> Vec<DiscoveredServer> {
    let Ok(root) = toml::from_str::<toml::Table>(raw) else {
        return Vec::new();
    };
    let Some(servers) = root.get("mcp_servers").and_then(|v| v.as_table()) else {
        return Vec::new();
    };

    let mut names: Vec<&String> = servers.keys().collect();
    names.sort();

    let mut out = Vec::new();
    for name in names {
        let Some(tbl) = servers[name].as_table() else {
            continue;
        };
        let command = tbl
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let args = tbl
            .get("args")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let env = extract_toml_string_map(tbl.get("env"));
        let headers =
            extract_toml_string_map(tbl.get("headers").or_else(|| tbl.get("http_headers")));
        let url = tbl.get("url").and_then(|v| v.as_str()).map(str::to_string);
        let transport = infer_transport(
            tbl.get("transport").and_then(|v| v.as_str()),
            &command,
            url.as_deref(),
        );

        if command.is_empty() && url.is_none() {
            continue;
        }

        out.push(DiscoveredServer {
            name: name.clone(),
            source_client: client.to_string(),
            source_path: path.to_path_buf(),
            transport,
            command,
            args,
            env,
            url,
            headers,
        });
    }
    out
}

fn infer_transport(explicit: Option<&str>, command: &str, url: Option<&str>) -> String {
    match explicit {
        Some("sse") => "sse".to_string(),
        Some("http" | "streamable-http" | "streamableHttp" | "remote") => "http".to_string(),
        Some("stdio" | "local") => "stdio".to_string(),
        _ => {
            if !command.is_empty() {
                "stdio".to_string()
            } else if let Some(u) = url {
                if u.trim_end_matches('/').ends_with("/sse") {
                    "sse".to_string()
                } else {
                    "http".to_string()
                }
            } else {
                "stdio".to_string()
            }
        }
    }
}

fn extract_string_array(val: Option<&Value>) -> Vec<String> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn extract_string_map(val: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(obj) = val.and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                map.insert(k.clone(), s.to_string());
            }
        }
    }
    map
}

fn extract_toml_string_map(val: Option<&toml::Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(tbl) = val.and_then(|v| v.as_table()) {
        for (k, v) in tbl {
            if let Some(s) = v.as_str() {
                map.insert(k.clone(), s.to_string());
            }
        }
    }
    map
}

fn render_preview_toml(discovered: &[DiscoveredServer]) -> String {
    if discovered.is_empty() {
        return String::new();
    }
    let mut root = toml::Table::new();
    let mut servers_tbl = toml::Table::new();
    for srv in discovered {
        servers_tbl.insert(srv.name.clone(), toml::Value::Table(srv.to_toml_table()));
    }
    root.insert("mcp_servers".to_string(), toml::Value::Table(servers_tbl));
    toml::to_string_pretty(&root).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_from_claude_gemini_cursor_opencode_and_codex_skipping_conduit() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        std::fs::write(
            home.join(".claude.json"),
            r#"{
  "mcpServers": {
    "conduit": { "command": "conduit", "args": ["serve"] },
    "github": { "command": "npx", "args": ["-y", "@mcp/github"], "env": { "GITHUB_TOKEN": "abc" } }
  }
}"#,
        )
        .unwrap();

        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        std::fs::write(
            home.join(".gemini/settings.json"),
            r#"{
  "mcpServers": {
    "remote_docs": { "httpUrl": "https://docs.example.com/mcp", "headers": { "Authorization": "Bearer x" } }
  }
}"#,
        )
        .unwrap();

        std::fs::create_dir_all(home.join(".config/opencode")).unwrap();
        std::fs::write(
            home.join(".config/opencode/opencode.json"),
            r#"{
  "mcp": {
    "filesystem": { "type": "local", "command": ["npx", "-y", "@mcp/fs"], "environment": { "ROOT": "/tmp" } }
  }
}"#,
        )
        .unwrap();

        let found = discover_all_servers(home);
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["github", "remote_docs", "filesystem"]);
        assert_eq!(
            found[0].env.get("GITHUB_TOKEN").map(String::as_str),
            Some("abc")
        );
        assert_eq!(found[1].transport, "http");
        assert_eq!(
            found[1].url.as_deref(),
            Some("https://docs.example.com/mcp")
        );
        assert_eq!(found[2].command, "npx");
        assert_eq!(found[2].args, vec!["-y", "@mcp/fs"]);
    }
}
