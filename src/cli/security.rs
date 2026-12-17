use clap::Subcommand;
use serde_json::json;

use conduit::config::Config;
use conduit::security::verify_audit_chain;

#[derive(Debug, Subcommand)]
pub enum SecurityCommand {
    /// Audit security settings, hash-chained audit log integrity, and MCP sandboxing flags
    Audit {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
}

pub fn cmd_security(action: SecurityCommand) -> anyhow::Result<()> {
    match action {
        SecurityCommand::Audit { json } => cmd_security_audit(json),
    }
}

fn cmd_security_audit(json_output: bool) -> anyhow::Result<()> {
    let cfg = Config::load()?;
    let audit_log_path = cfg.security.effective_audit_log_path();

    let mut audit_log_exists = false;
    let mut audit_chain_valid: Option<bool> = None;
    let mut audit_entries: Option<usize> = None;
    let mut audit_error: Option<String> = None;

    if let Some(ref path) = audit_log_path {
        if path.exists() {
            audit_log_exists = true;
            match verify_audit_chain(path) {
                Ok(count) => {
                    audit_chain_valid = Some(true);
                    audit_entries = Some(count);
                }
                Err(err) => {
                    audit_chain_valid = Some(false);
                    audit_error = Some(err.to_string());
                }
            }
        }
    }

    let mut server_names: Vec<&String> = cfg.mcp_servers.keys().collect();
    server_names.sort();

    let mut mcps_missing_allow_tools = Vec::new();
    let mut mcps_missing_env_clear = Vec::new();

    for name in server_names {
        let srv = &cfg.mcp_servers[name];
        if srv.allow_tools.is_empty() {
            mcps_missing_allow_tools.push(name.clone());
        }
        if !srv.env_clear {
            mcps_missing_env_clear.push(name.clone());
        }
    }

    let chain_ok = audit_chain_valid != Some(false);

    if json_output {
        let payload = json!({
            "ok": chain_ok,
            "read_only_mode": cfg.security.read_only_mode,
            "redact_secrets": cfg.security.redact_secrets,
            "max_calls_per_minute": cfg.security.max_calls_per_minute,
            "audit_log_path": audit_log_path,
            "audit_log_exists": audit_log_exists,
            "audit_chain_valid": audit_chain_valid,
            "audit_entries": audit_entries,
            "audit_error": audit_error,
            "mcp_servers_checked": cfg.mcp_servers.len(),
            "mcps_missing_allow_tools": mcps_missing_allow_tools,
            "mcps_missing_env_clear": mcps_missing_env_clear,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "Security policy: read_only_mode={}, redact_secrets={}, max_calls_per_minute={}",
            cfg.security.read_only_mode,
            cfg.security.redact_secrets,
            cfg.security
                .max_calls_per_minute
                .map(|v| v.to_string())
                .unwrap_or_else(|| "unlimited".to_string())
        );

        match (&audit_log_path, audit_chain_valid) {
            (None, _) => println!("Audit log:       not configured"),
            (Some(p), None) => println!("Audit log:       {} (not created yet)", p.display()),
            (Some(p), Some(true)) => println!(
                "[OK] Audit log:  {} ({} verified hash-chained entries)",
                p.display(),
                audit_entries.unwrap_or(0)
            ),
            (Some(p), Some(false)) => println!(
                "[FAIL] Audit log: {} ({})",
                p.display(),
                audit_error
                    .as_deref()
                    .unwrap_or("chain verification failed")
            ),
        }

        if mcps_missing_allow_tools.is_empty() {
            println!("[OK] All MCP servers specify allow_tools");
        } else {
            println!(
                "[WARN] MCP servers missing allow_tools: {}",
                mcps_missing_allow_tools.join(", ")
            );
        }

        if mcps_missing_env_clear.is_empty() {
            println!("[OK] All MCP servers enable env_clear");
        } else {
            println!(
                "[WARN] MCP servers missing env_clear: {}",
                mcps_missing_env_clear.join(", ")
            );
        }
    }

    if !chain_ok {
        anyhow::bail!(
            "audit log hash-chain verification failed: {}",
            audit_error.unwrap_or_else(|| "unknown error".to_string())
        );
    }
    Ok(())
}
