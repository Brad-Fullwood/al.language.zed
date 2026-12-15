//! Procedure-source abstraction for the AL interpreter.

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A read-only source of AL procedures, keyed by file path and object name.
pub trait ProcedureSource {
    /// Path of the file declaring the object named `name` (case-insensitive),
    /// of any kind. A table and its card page often share a name, so a caller
    /// that knows the kind uses [`find_object_of_kind`](Self::find_object_of_kind).
    fn find_by_object_name(&self, name: &str) -> Option<PathBuf>;
    /// Path of the file declaring the object named `name` whose kind is one of
    /// `kinds` (AL keywords such as `table`, case-insensitive).
    fn find_object_of_kind(&self, name: &str, kinds: &[&str]) -> Option<PathBuf>;
    /// Every indexed file path (used when a call has no explicit receiver).
    fn iter_paths(&self) -> Vec<PathBuf>;
    /// Cached `(source_text, parse_tree)` for `p`, if it has been indexed.
    fn get_cached_parse(&self, p: &Path) -> Option<(String, tree_sitter::Tree)>;
    /// The same pair shared. `Arc::ptr_eq` on two results is true only when
    /// they come from one parse, so it tells whether `p` changed in between.
    /// The default copies the pair on each call, so every result looks changed.
    fn cached_parse_entry(&self, p: &Path) -> Option<Arc<(String, tree_sitter::Tree)>> {
        self.get_cached_parse(p).map(Arc::new)
    }
    /// Object name (original casing) declared in `p`, if known.
    fn object_name(&self, p: &Path) -> Option<String>;
}
