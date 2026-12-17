use std::path::{Path, PathBuf};

use anyhow::Context;

/// Generates a systemd user service unit file (`conduit.service`) pointing at `bin_path`.
pub fn generate_systemd_unit(bin_path: &Path) -> String {
    let bin_str = bin_path.display().to_string();
    let exec_bin = if bin_str.contains(' ') {
        format!("\"{bin_str}\"")
    } else {
        bin_str
    };

    format!(
        r#"[Unit]
Description=Conduit Meta-MCP Background Daemon
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart={exec_bin} daemon start --foreground
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
"#
    )
}

/// Returns the default user systemd unit path (`~/.config/systemd/user/conduit.service`).
pub fn systemd_unit_path() -> anyhow::Result<PathBuf> {
    let config_dir =
        dirs::config_dir().context("could not resolve user config directory for systemd unit")?;
    Ok(config_dir.join("systemd/user/conduit.service"))
}

/// Writes the Conduit systemd user unit to `~/.config/systemd/user/conduit.service`.
pub fn install_systemd_service(bin_path: &Path) -> anyhow::Result<PathBuf> {
    let unit_path = systemd_unit_path()?;
    install_systemd_service_to(&unit_path, bin_path)
}

/// Writes the generated systemd user unit to `unit_path`, creating parent directories if needed.
pub fn install_systemd_service_to(unit_path: &Path, bin_path: &Path) -> anyhow::Result<PathBuf> {
    if let Some(parent) = unit_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create systemd user unit directory {}",
                parent.display()
            )
        })?;
    }
    let contents = generate_systemd_unit(bin_path);
    std::fs::write(unit_path, contents).with_context(|| {
        format!(
            "failed to write systemd user unit to {}",
            unit_path.display()
        )
    })?;
    Ok(unit_path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_systemd_unit_contains_expected_sections_and_exec_start() {
        let unit = generate_systemd_unit(Path::new("/usr/local/bin/conduit"));
        assert!(unit.contains("[Unit]"));
        assert!(unit.contains("[Service]"));
        assert!(unit.contains("[Install]"));
        assert!(unit.contains("ExecStart=/usr/local/bin/conduit daemon start --foreground"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn generate_systemd_unit_quotes_paths_with_spaces() {
        let unit = generate_systemd_unit(Path::new("/opt/my tools/conduit"));
        assert!(unit.contains("ExecStart=\"/opt/my tools/conduit\" daemon start --foreground"));
    }

    #[test]
    fn install_systemd_service_to_creates_parents_and_writes_unit() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("systemd/user/conduit.service");
        let bin = Path::new("/usr/bin/conduit");

        let written = install_systemd_service_to(&target, bin).unwrap();
        assert_eq!(written, target);
        let content = std::fs::read_to_string(&target).unwrap();
        assert_eq!(content, generate_systemd_unit(bin));
    }
}
