//! Security guardrails (secret redaction, read-only enforcement, audit logging, rate limiting, tool integrity).

pub mod audit;
pub mod integrity;
pub mod policy;
pub mod redact;
pub mod sandbox;
pub mod secrets;

pub use audit::{verify_audit_chain, AuditEntry, AuditEvent, AuditLogger};
pub use integrity::{compute_tool_schema_hash, detect_schema_drift, SchemaDriftAlert};
pub use policy::PolicyEngine;
pub use redact::{redact_json, redact_secrets};
