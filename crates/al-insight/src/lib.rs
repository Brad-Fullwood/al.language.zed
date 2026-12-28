//! Insight engine: graph-based analysis of AL object relationships.
//!
//! Builds a directed graph from the symbol index representing:
//! - Object-level relationships (extends, implements)
//! - Procedure-level call relationships
//! - Event publisher/subscriber chains
//!
//! Used by `al trace`, `al callgraph`, `al subscribers`, and `al intercept` queries.

pub use al_symbols::events::attr_names;

/// Stringly-typed node-kind tags emitted by `CallGraph::node_info` and matched
/// by `search.rs`. Centralised so a typo at either end is caught by the
/// compiler (the alternative — `match node_type { "even" => ... }` — would
/// silently fall through). Not AL language surface; these are internal
/// graph-node discriminants.
pub mod node_kind {
    pub const EVENT: &str = "event";
    pub const PROCEDURE: &str = "procedure";
    pub const SUBSCRIBER: &str = "subscriber";
    pub const OBJECT: &str = "object";
}

pub mod analysis;
pub mod calls;
pub mod discovery;
pub mod graph;
pub mod index;
pub mod search;
