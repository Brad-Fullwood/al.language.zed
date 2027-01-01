//! LSP / daemon transport layer.
//!
//! Lives in the `al-lsp` crate, whose binary entry point is
//! `crates/al-lsp/src/bin/al-lsp.rs`.
//!
//! `al_analysis::queries::*` returns transport-agnostic types; this module is the
//! only place in the crate that imports `tower_lsp::lsp_types::*` (the
//! transport-boundary coding rule).

mod cancel;
mod commands;
mod completions;
pub mod daemon;
pub mod dap_mode;
pub mod definition;
pub mod diagnostics;
mod field_journey;
mod first_check;
pub mod formatting;
pub mod handlers;
pub mod hover;
pub mod lsp;
pub mod mcp;
#[cfg(test)]
mod scratch_config;
mod trust_cache;
pub mod workspace;

pub use first_check::check_task_cli;
pub(crate) use lsp::WorkspaceInitState;
pub use lsp::{run_lsp, AlLsp, AlServer};
