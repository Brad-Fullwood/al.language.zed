//! Shared daemon IPC client for al-lsp thin adapters.
//!
//! Provides deterministic local-endpoint computation, JSON-RPC message types,
//! and a synchronous local-socket client with auto-start and retry logic.
//! The transport is a Unix-domain socket on Linux/macOS and a named pipe on
//! Windows.
//! Used by al-explorer and al-lsp.

pub mod client;
pub mod digest;
pub mod endpoint;
pub mod identity;
pub mod jsonrpc;
pub mod methods;
pub mod socket;

pub use client::{
    notice_sink_is_set, set_notice_sink, wait_for_endpoint_closed, DaemonClient, NoticeSink,
};
pub use digest::source_digest;
pub use identity::BuildIdentity;
pub use socket::{socket_path, socket_path_with_runtime_dir};
