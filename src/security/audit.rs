use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Payload fields recorded for each audited MCP tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEvent {
    pub timestamp_ms: u64,
    pub server: String,
    pub tool: String,
    pub args_summary: serde_json::Value,
    pub ok: bool,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl AuditEvent {
    /// Creates an [`AuditEvent`] stamped with the current Unix epoch time in milliseconds.
    pub fn now(
        server: impl Into<String>,
        tool: impl Into<String>,
        args_summary: serde_json::Value,
        ok: bool,
        duration_ms: u64,
        error: Option<String>,
    ) -> Self {
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        Self {
            timestamp_ms,
            server: server.into(),
            tool: tool.into(),
            args_summary,
            ok,
            duration_ms,
            error,
        }
    }
}

/// Tamper-evident hash-chained JSONL entry written by [`AuditLogger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    #[serde(flatten)]
    pub event: AuditEvent,
    pub prev_hash: String,
    pub entry_hash: String,
}

struct AuditState {
    file: File,
    last_hash: String,
}

/// Append-only JSONL audit logger with SHA-256 hash chaining (`prev_hash` + payload -> `entry_hash`).
pub struct AuditLogger {
    path: PathBuf,
    state: Mutex<AuditState>,
}

impl AuditLogger {
    /// Opens (or creates) an append-only hash-chained audit log at `path`.
    ///
    /// If `path` already contains entries, the last entry's `entry_hash` is loaded so
    /// subsequent appends continue the same hash chain.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create audit log directory {}", parent.display())
                })?;
            }
        }

        let last_hash = read_last_hash(path)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("failed to open audit log {}", path.display()))?;

        Ok(Self {
            path: path.to_path_buf(),
            state: Mutex::new(AuditState { file, last_hash }),
        })
    }

    /// Appends a new hash-chained [`AuditEntry`] for `event` and flushes it to disk.
    pub fn log(&self, event: AuditEvent) -> anyhow::Result<AuditEntry> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("audit logger mutex poisoned"))?;

        let entry_hash = compute_entry_hash(&state.last_hash, &event)?;
        let entry = AuditEntry {
            event,
            prev_hash: state.last_hash.clone(),
            entry_hash: entry_hash.clone(),
        };

        let line = serde_json::to_string(&entry).context("failed to serialize audit entry")?;
        writeln!(state.file, "{line}")
            .with_context(|| format!("failed to write audit log {}", self.path.display()))?;
        state
            .file
            .flush()
            .with_context(|| format!("failed to flush audit log {}", self.path.display()))?;

        state.last_hash = entry_hash;
        Ok(entry)
    }

    /// Returns the path of the audit log file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Verifies every hash-chain link in the JSONL audit log at `path`.
///
/// Returns the number of verified entries, or an error identifying the first invalid line.
pub fn verify_audit_chain(path: &Path) -> anyhow::Result<usize> {
    let file = File::open(path).with_context(|| {
        format!(
            "failed to open audit log {} for verification",
            path.display()
        )
    })?;
    let reader = BufReader::new(file);

    let mut expected_prev = GENESIS_HASH.to_string();
    let mut count = 0usize;

    for (idx, line_res) in reader.lines().enumerate() {
        let line_num = idx + 1;
        let line = line_res.with_context(|| format!("failed to read audit log line {line_num}"))?;
        if line.trim().is_empty() {
            continue;
        }

        let entry: AuditEntry = serde_json::from_str(&line)
            .with_context(|| format!("invalid JSON at audit log line {line_num}"))?;

        if entry.prev_hash != expected_prev {
            anyhow::bail!(
                "audit chain broken at line {line_num}: expected prev_hash '{expected_prev}', found '{}'",
                entry.prev_hash
            );
        }

        let expected_hash = compute_entry_hash(&entry.prev_hash, &entry.event)?;
        if entry.entry_hash != expected_hash {
            anyhow::bail!(
                "audit hash mismatch at line {line_num}: expected '{expected_hash}', found '{}'",
                entry.entry_hash
            );
        }

        expected_prev = entry.entry_hash;
        count += 1;
    }

    Ok(count)
}

fn read_last_hash(path: &Path) -> anyhow::Result<String> {
    if !path.exists() {
        return Ok(GENESIS_HASH.to_string());
    }
    let file = File::open(path)
        .with_context(|| format!("failed to read existing audit log {}", path.display()))?;
    let reader = BufReader::new(file);

    let mut last_non_empty: Option<(usize, String)> = None;
    for (idx, line_res) in reader.lines().enumerate() {
        let line = line_res?;
        if !line.trim().is_empty() {
            last_non_empty = Some((idx + 1, line));
        }
    }

    match last_non_empty {
        Some((line_num, line)) => {
            let entry: AuditEntry = serde_json::from_str(&line)
                .with_context(|| format!("corrupted last audit entry at line {line_num}"))?;
            Ok(entry.entry_hash)
        }
        None => Ok(GENESIS_HASH.to_string()),
    }
}

fn compute_entry_hash(prev_hash: &str, event: &AuditEvent) -> anyhow::Result<String> {
    let payload_json = serde_json::to_string(event)?;
    let mut hasher = Sha256::new();
    hasher.update(prev_hash.as_bytes());
    hasher.update(b"\n");
    hasher.update(payload_json.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn audit_logger_chains_hashes_persists_across_reopen_and_detects_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("nested/audit.jsonl");

        {
            let logger = AuditLogger::open(&log_path).unwrap();
            let e1 = logger
                .log(AuditEvent::now(
                    "github",
                    "list_issues",
                    json!({"repo": "conduit"}),
                    true,
                    12,
                    None,
                ))
                .unwrap();
            assert_eq!(e1.prev_hash, GENESIS_HASH);

            let e2 = logger
                .log(AuditEvent::now(
                    "postgres",
                    "query",
                    json!({"sql": "SELECT 1"}),
                    false,
                    45,
                    Some("permission denied".to_string()),
                ))
                .unwrap();
            assert_eq!(e2.prev_hash, e1.entry_hash);
            assert_ne!(e2.entry_hash, e1.entry_hash);
        }

        assert_eq!(verify_audit_chain(&log_path).unwrap(), 2);

        // Reopen and append a 3rd entry; chain should continue seamlessly.
        {
            let reopened = AuditLogger::open(&log_path).unwrap();
            reopened
                .log(AuditEvent::now(
                    "github",
                    "get_repo",
                    json!({"owner": "zens"}),
                    true,
                    8,
                    None,
                ))
                .unwrap();
        }
        assert_eq!(verify_audit_chain(&log_path).unwrap(), 3);

        // Tamper with line 2 payload and verify chain check fails.
        let contents = std::fs::read_to_string(&log_path).unwrap();
        let tampered = contents.replacen("SELECT 1", "DROP TABLE users", 1);
        std::fs::write(&log_path, tampered).unwrap();

        let err = verify_audit_chain(&log_path).unwrap_err();
        assert!(err.to_string().contains("line 2"));
    }
}
