use std::fs::OpenOptions;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Context;
use tracing_subscriber::EnvFilter;

/// Initializes structured file-only logging to `log_file` at the requested `level`.
///
/// Parent directories are created automatically. Logs are never written to stdout
/// because stdout is reserved for JSON-RPC framing.
pub fn init_logging(log_file: &Path, level: &str) -> anyhow::Result<()> {
    if let Some(parent) = log_file.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create log directory {}", parent.display()))?;
        }
    }

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file)
        .with_context(|| format!("failed to open log file {}", log_file.display()))?;

    let filter = match std::env::var_os("RUST_LOG") {
        Some(_) => {
            EnvFilter::try_from_default_env().context("invalid RUST_LOG filter directive")?
        }
        None => {
            EnvFilter::try_new(level).with_context(|| format!("invalid log level '{level}'"))?
        }
    };

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(Mutex::new(file))
        .with_ansi(false)
        .try_init()
        .map_err(|err| anyhow::anyhow!("failed to initialize logging subscriber: {err}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_logging_creates_parent_dirs_and_writes_to_file() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("nested/state/conduit.log");

        init_logging(&log_path, "debug").unwrap();
        tracing::info!("conduit telemetry test message");

        assert!(log_path.exists());
        let contents = std::fs::read_to_string(&log_path).unwrap();
        assert!(contents.contains("conduit telemetry test message"));
    }
}
