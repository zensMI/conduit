use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A single JSON-RPC message captured by [`SessionRecorder`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedMessage {
    pub ts_ms: u64,
    pub direction: String,
    pub payload: Value,
}

/// Append-only JSONL recorder for MCP session traffic (`"in"` and `"out"` messages).
pub struct SessionRecorder {
    path: PathBuf,
    file: Mutex<File>,
}

impl SessionRecorder {
    /// Opens (or creates) a JSONL session recording file at `path`.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!(
                        "failed to create session recording directory {}",
                        parent.display()
                    )
                })?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("failed to open session recording {}", path.display()))?;

        Ok(Self {
            path: path.to_path_buf(),
            file: Mutex::new(file),
        })
    }

    /// Records an incoming JSON-RPC message (`direction = "in"`).
    pub fn record_in(&self, val: &Value) -> anyhow::Result<()> {
        self.record("in", val)
    }

    /// Records an outgoing JSON-RPC message (`direction = "out"`).
    pub fn record_out(&self, val: &Value) -> anyhow::Result<()> {
        self.record("out", val)
    }

    /// Returns the path of the session recording file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn record(&self, direction: &str, val: &Value) -> anyhow::Result<()> {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let msg = RecordedMessage {
            ts_ms,
            direction: direction.to_string(),
            payload: val.clone(),
        };
        let line = serde_json::to_string(&msg).context("failed to serialize recorded message")?;
        let mut file = self
            .file
            .lock()
            .map_err(|_| anyhow::anyhow!("session recorder mutex poisoned"))?;
        writeln!(file, "{line}").with_context(|| {
            format!("failed to write session recording {}", self.path.display())
        })?;
        file.flush().with_context(|| {
            format!("failed to flush session recording {}", self.path.display())
        })?;
        Ok(())
    }
}

/// Loads all [`RecordedMessage`] entries from a JSONL session recording file.
pub fn load_recorded_session(path: &Path) -> anyhow::Result<Vec<RecordedMessage>> {
    let file = File::open(path)
        .with_context(|| format!("failed to open session recording {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut messages = Vec::new();

    for (idx, line_res) in reader.lines().enumerate() {
        let line_num = idx + 1;
        let line = line_res
            .with_context(|| format!("failed to read session recording line {line_num}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let msg: RecordedMessage = serde_json::from_str(&line)
            .with_context(|| format!("invalid JSON at session recording line {line_num}"))?;
        messages.push(msg);
    }

    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_recorder_roundtrips_in_and_out_jsonl_messages() {
        let dir = tempfile::tempdir().unwrap();
        let rec_path = dir.path().join("sessions/test.jsonl");

        let recorder = SessionRecorder::open(&rec_path).unwrap();
        let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let resp = json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": []}});

        recorder.record_in(&req).unwrap();
        recorder.record_out(&resp).unwrap();

        let loaded = load_recorded_session(&rec_path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].direction, "in");
        assert_eq!(loaded[0].payload, req);
        assert_eq!(loaded[1].direction, "out");
        assert_eq!(loaded[1].payload, resp);
        assert!(loaded[1].ts_ms >= loaded[0].ts_ms);
    }
}
