//! Native Business Central debug client.
//!
//! Communicates directly with BC via REST API (publish) and SignalR (debug session),
//! eliminating the dependency on Microsoft's EditorServices.Host binary.
//!
//! Protocol (reverse-engineered from EditorServices.Host):
//! 1. REST: POST /v2.0/{env}/dev/apps — publish .app package
//! 2. SignalR: Connect to debug hub for breakpoints, stepping, variables
//!
//! SignalR methods (from EditorServices.Protocol.dll):
//!   OpenConnectionAsync, Attach, ConfigurationDoneAsync, ContinueAsync,
//!   AddBreakpointAsync, RemoveBreakpointAsync, UpdateBreakpointAsync,
//!   GetVariablesAsync, ExpandGlobalsAsync, ExpandNodeAsync,
//!   GetWatchNodeAsync (the full list: HubBasedDebuggerService.cs:34-79)
//!
//! Split into submodules along natural seams (was a single ~3,371-line file):
//! `session_config` (DAP-args parsing + `BcDebugConfig`), `events` (`BcEvent` /
//! `BreakLocation` + wire-to-event conversion), `rest` (`publish_app` /
//! `get_metadata`), `wire` (SignalR message shape, negotiate, handshake), and
//! `session` (`BcDebugSession` + its `invoke()` loop and test doubles).

pub mod automation;
mod events;
pub(crate) mod position;
mod rest;
mod session;
mod session_config;
pub mod snapshot_capture;
pub mod snapshot_debugger;
#[cfg(test)]
pub(crate) mod test_fixtures;
mod version;
mod wire;

pub use events::{BcEvent, BreakLocation};
pub use position::{object_header_rows, object_line_shift};
pub use rest::{get_metadata, get_web_endpoint, publish_app};
pub use session::hub::{split_debug_context, HubConnection, HubError, HubMessage};
pub use session::BcDebugSession;
pub use session_config::{BcDebugConfig, BreakOnError, BreakOnRecordWrite};

#[cfg(test)]
pub(crate) use session::fake;
