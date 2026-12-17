//! Observability, FinOps metrics/cost tracking, and session recording for Conduit.

pub mod finops;
pub mod metrics;
pub mod recorder;

pub use finops::{compute_token_savings, TokenSavingsReport};
pub use metrics::{MetricsStore, MetricsSummary, ToolMetricRecord, ToolStats};
pub use recorder::{load_recorded_session, RecordedMessage, SessionRecorder};
