//! Background daemon mode (Unix socket IPC, Streamable HTTP server, stdio bridge, and systemd service) for Conduit.

pub mod client;
pub mod http_server;
pub mod platform_services;
pub mod server;
pub mod service;
pub mod web_ui;

pub use client::{attach_stdio, bridge_streams};
pub use http_server::{handle_jsonrpc_message, HttpServer, MetricsProvider};
pub use server::DaemonServer;
pub use service::{generate_systemd_unit, install_systemd_service};
