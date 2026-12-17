use std::fmt;
use std::fs::OpenOptions;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::Subscriber;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

/// Supported log output formats for Conduit file logging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Text,
    Json,
}

impl LogFormat {
    /// Parses `"text"` (or empty) and `"json"` (case-insensitive).
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => anyhow::bail!("unsupported log_format '{other}'; expected 'text' or 'json'"),
        }
    }
}

/// Initializes structured file-only logging to `log_file` at the requested `level` in `"text"` format.
///
/// Parent directories are created automatically. Logs are never written to stdout
/// because stdout is reserved for JSON-RPC framing.
pub fn init_logging(log_file: &Path, level: &str) -> anyhow::Result<()> {
    init_logging_with_format(log_file, level, "text")
}

/// Initializes file-only logging to `log_file` at `level` using `"text"` or `"json"` format.
pub fn init_logging_with_format(
    log_file: &Path,
    level: &str,
    log_format: &str,
) -> anyhow::Result<()> {
    let format = LogFormat::parse(log_format)?;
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

    let filter = build_env_filter(level)?;
    let subscriber = build_subscriber(Mutex::new(file), filter, format);
    subscriber
        .try_init()
        .map_err(|err| anyhow::anyhow!("failed to initialize logging subscriber: {err}"))?;

    Ok(())
}

fn build_env_filter(level: &str) -> anyhow::Result<EnvFilter> {
    match std::env::var_os("RUST_LOG") {
        Some(_) => EnvFilter::try_from_default_env().context("invalid RUST_LOG filter directive"),
        None => EnvFilter::try_new(level).with_context(|| format!("invalid log level '{level}'")),
    }
}

fn build_subscriber<W>(
    writer: W,
    filter: EnvFilter,
    format: LogFormat,
) -> Box<dyn Subscriber + Send + Sync>
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    match format {
        LogFormat::Text => Box::new(
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(writer)
                .with_ansi(false)
                .finish(),
        ),
        LogFormat::Json => Box::new(
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(writer)
                .with_ansi(false)
                .event_format(JsonEventFormatter)
                .finish(),
        ),
    }
}

struct JsonEventFormatter;

impl<S, N> FormatEvent<S, N> for JsonEventFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> fmt::Result {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let mut fields = Map::new();
        let mut visitor = JsonFieldVisitor(&mut fields);
        event.record(&mut visitor);

        let meta = event.metadata();
        let mut root = Map::new();
        root.insert("ts_ms".to_string(), Value::from(ts_ms));
        root.insert("level".to_string(), Value::from(meta.level().as_str()));
        root.insert("target".to_string(), Value::from(meta.target()));
        if let Some(msg) = fields.remove("message") {
            root.insert("message".to_string(), msg);
        }
        if !fields.is_empty() {
            root.insert("fields".to_string(), Value::Object(fields));
        }

        let line = serde_json::to_string(&Value::Object(root)).map_err(|_| fmt::Error)?;
        writeln!(writer, "{line}")
    }
}

struct JsonFieldVisitor<'a>(&'a mut Map<String, Value>);

impl Visit for JsonFieldVisitor<'_> {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().to_string(), Value::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().to_string(), Value::from(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().to_string(), Value::from(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.0.insert(field.name().to_string(), Value::from(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_string(), Value::from(value));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.0
            .insert(field.name().to_string(), Value::from(value.to_string()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0
            .insert(field.name().to_string(), Value::from(format!("{value:?}")));
    }
}

/// Thread-safe in-memory `MakeWriter` helper used in unit tests.
#[cfg(test)]
#[derive(Clone, Default)]
struct SharedBuffer(std::sync::Arc<Mutex<Vec<u8>>>);

#[cfg(test)]
struct SharedBufferGuard(std::sync::Arc<Mutex<Vec<u8>>>);

#[cfg(test)]
impl std::io::Write for SharedBufferGuard {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("buffer mutex poisoned"))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
impl<'a> MakeWriter<'a> for SharedBuffer {
    type Writer = SharedBufferGuard;

    fn make_writer(&'a self) -> Self::Writer {
        SharedBufferGuard(std::sync::Arc::clone(&self.0))
    }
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

    #[test]
    fn json_and_text_log_formats_render_expected_lines() {
        let json_buf = SharedBuffer::default();
        let json_sub = build_subscriber(json_buf.clone(), EnvFilter::new("info"), LogFormat::Json);
        tracing::subscriber::with_default(json_sub, || {
            tracing::info!(
                server = "github",
                duration_ms = 12u64,
                "tool call completed"
            );
        });

        let raw_json = String::from_utf8(json_buf.0.lock().unwrap().clone()).unwrap();
        let parsed: Value = serde_json::from_str(raw_json.trim()).unwrap();
        assert_eq!(parsed["level"], "INFO");
        assert_eq!(parsed["message"], "tool call completed");
        assert_eq!(parsed["fields"]["server"], "github");
        assert_eq!(parsed["fields"]["duration_ms"], 12);
        assert!(parsed["ts_ms"].as_u64().is_some());

        let text_buf = SharedBuffer::default();
        let text_sub = build_subscriber(text_buf.clone(), EnvFilter::new("info"), LogFormat::Text);
        tracing::subscriber::with_default(text_sub, || {
            tracing::warn!(server = "postgres", "slow query");
        });
        let raw_text = String::from_utf8(text_buf.0.lock().unwrap().clone()).unwrap();
        assert!(raw_text.contains("WARN"));
        assert!(raw_text.contains("slow query"));
        assert!(raw_text.contains("postgres"));

        assert!(LogFormat::parse("JSON").is_ok());
        assert!(LogFormat::parse("text").is_ok());
        assert!(LogFormat::parse("xml").is_err());
    }
}
