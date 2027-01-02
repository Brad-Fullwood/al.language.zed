//! Concurrent symbol index backed by DashMap.
//!
//! Provides fast lookup by name, object kind+ID, and substring search
//! across all loaded packages.

mod caches;
mod entries;
mod errors;
mod loading;
mod query;
mod reference_identity;
mod removal;
mod stats;

#[cfg(test)]
mod test_support;

pub use errors::{PackageLoadError, PackageLoadFailure};
pub use query::SearchResults;
pub use stats::SymbolIndexMemoryStats;

use crate::events;
use crate::model::{ObjectKind, SymbolEntry};
use dashmap::DashMap;
use std::sync::Arc;
use tracing::warn;

/// Canonical case-folding for AL package and object names.
///
/// Every name-keyed map in the index uses this one helper so lookups and
/// comparisons can never disagree about non-ASCII folding (`İ`, `ß`, …).
pub(crate) fn fold_name(name: &str) -> String {
    name.to_lowercase()
}

/// Canonical identity key for a loaded package: the app GUID when the
/// manifest provides one, with the folded display name as fallback.
///
/// Two vendors can legitimately ship apps that share a display name; keying
/// package generations by this identity keeps their symbols independent.
pub(crate) fn package_identity_key(app_id: &str, name: &str) -> String {
    let app_id = app_id.trim();
    if app_id.is_empty() {
        format!("name:{}", fold_name(name))
    } else {
        format!("id:{}", app_id.to_ascii_lowercase())
    }
}

/// Immutable metadata shared by all objects in one loaded package.
/// Keep the grants tied to the actual package, including after a reload
/// or when a different publisher uses the same display name.
#[derive(Debug)]
struct IndexedPackage {
    key: String,
    friends: Vec<al_types::app_json::ModuleIdentity>,
}

impl IndexedPackage {
    fn new(key: String, grants: &[al_types::app_json::InternalsVisibleTo]) -> Arc<Self> {
        let friends = grants
            .iter()
            .filter_map(|g| al_types::app_json::ModuleIdentity::new(&g.id, &g.publisher))
            .collect();
        Arc::new(Self { key, friends })
    }
}

/// One entry in the primary `all` map: the shared symbol plus the folded
/// object name and the canonical identity of the package that contributed it.
#[derive(Debug, Clone)]
struct IndexedEntry {
    arc: Arc<SymbolEntry>,
    name_key: String,
    package: Arc<IndexedPackage>,
    // One compact classification, without retaining the archive's source index.
    availability: crate::source_availability::SourceAvailability,
}

/// A file-backed package path published under its canonical identity key,
/// with the folded display name retained for legacy name-based lookups.
#[derive(Debug, Clone)]
struct AppPathRecord {
    name_key: String,
    path: std::path::PathBuf,
    archive: Option<Arc<reference_identity::Archive>>,
}

/// Thread-safe symbol index over multiple AL packages.
#[derive(Debug)]
pub struct SymbolIndex {
    /// Objects keyed by lowercase name. Multiple objects can share a name
    /// (e.g., a Table and a Page with the same name, or objects from different packages).
    by_name: DashMap<String, Vec<Arc<SymbolEntry>>>,
    /// Lazily-built sorted unique names make relevance-ranked search
    /// deterministic without adding work to package loading.
    sorted_names: std::sync::RwLock<Option<Arc<Vec<String>>>>,
    by_kind_id: DashMap<(ObjectKind, i32), Vec<Arc<SymbolEntry>>>,
    by_kind: DashMap<ObjectKind, Vec<Arc<SymbolEntry>>>,
    by_extends: DashMap<String, Vec<Arc<SymbolEntry>>>,
    /// Entries grouped by folded package *display name*. Serves per-package
    /// search/summary queries without a full-index scan; two identity-distinct
    /// packages sharing a display name legitimately share one bucket here.
    by_package: DashMap<String, Vec<Arc<SymbolEntry>>>,
    all: DashMap<usize, IndexedEntry>,
    /// The `all` key of each indexed entry, keyed by the entry's address, so
    /// `package_key_of` finds an entry without scanning `all`.
    by_address: DashMap<usize, usize>,
    next_id: std::sync::atomic::AtomicUsize,
    /// Package paths keyed by canonical identity (`package_identity_key`).
    app_paths: DashMap<String, AppPathRecord>,
    /// Only materialised declarations, pointing back to their exact indexed owner.
    virtual_owners: DashMap<String, usize>,
    source_path_cache: DashMap<(String, ObjectKind, i32), String>,
    composed_cache: DashMap<caches::ComposedKey, Arc<crate::model::ComposedObject>>,
    /// Moved by every invalidation of `composed_cache`, after the entry
    /// writes it follows. A view composed while the counter moved was read
    /// from entries that changed, so it is returned and not stored.
    /// `mutation` moves after the invalidation, so it cannot serve here.
    composed_epoch: std::sync::atomic::AtomicU64,
    /// Monotonic counter bumped on every entry addition/removal; used to
    /// invalidate the event catalog and package summaries cheaply.
    mutation: std::sync::atomic::AtomicU64,
    /// Monotonic counter bumped when entries of a package other than the
    /// workspace are added, removed or replaced. See
    /// [`SymbolIndex::package_generation`].
    package_mutation: std::sync::atomic::AtomicU64,
    /// Cached publisher/subscriber catalog rebuilt lazily when `mutation`
    /// advances, so repeated event queries avoid a full-index scan.
    event_catalog: std::sync::RwLock<Option<events::EventCatalogCache>>,
    package_summaries: std::sync::RwLock<Option<caches::PackageSummaries>>,
}

impl Default for SymbolIndex {
    fn default() -> Self {
        Self::new()
    }
}

/// Acquire a derived-cache read guard, discarding (never inspecting) a value
/// left behind by a panicked writer and replacing it with `T::default()`.
///
/// These locks protect only caches derived from the authoritative DashMap
/// indexes. Rebuilding or emptying them is therefore lossless; applying this
/// recovery rule to authoritative symbol state would not be safe.
pub(super) fn read_derived_cache<'a, T: Default>(
    lock: &'a std::sync::RwLock<T>,
    component: &'static str,
) -> (std::sync::RwLockReadGuard<'a, T>, bool) {
    let mut repaired = false;
    loop {
        match lock.read() {
            Ok(guard) => return (guard, repaired),
            Err(poisoned) => {
                // Drop the inaccessible read view, then acquire an exclusive
                // guard so the whole cache can be replaced.
                drop(poisoned.into_inner());
                let (guard, recovered) = write_derived_cache(lock, component);
                drop(guard);
                repaired = true;
                if !recovered {
                    // Another thread repaired the cache between our read and
                    // write attempts. Its complete replacement is authoritative.
                    continue;
                }
            }
        }
    }
}

/// Acquire a derived-cache write guard. A poisoned value is overwritten in
/// full before the poison flag is cleared.
pub(super) fn write_derived_cache<'a, T: Default>(
    lock: &'a std::sync::RwLock<T>,
    component: &'static str,
) -> (std::sync::RwLockWriteGuard<'a, T>, bool) {
    match lock.write() {
        Ok(guard) => (guard, false),
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            *guard = T::default();
            lock.clear_poison();
            warn!(
                component,
                "discarded and repaired poisoned derived symbol cache"
            );
            (guard, true)
        }
    }
}

impl SymbolIndex {
    pub fn new() -> Self {
        Self {
            by_name: DashMap::new(),
            sorted_names: std::sync::RwLock::new(None),
            by_kind_id: DashMap::new(),
            by_kind: DashMap::new(),
            by_extends: DashMap::new(),
            by_package: DashMap::new(),
            all: DashMap::new(),
            by_address: DashMap::new(),
            next_id: std::sync::atomic::AtomicUsize::new(0),
            app_paths: DashMap::new(),
            virtual_owners: DashMap::new(),
            source_path_cache: DashMap::new(),
            composed_cache: DashMap::new(),
            composed_epoch: std::sync::atomic::AtomicU64::new(0),
            mutation: std::sync::atomic::AtomicU64::new(0),
            package_mutation: std::sync::atomic::AtomicU64::new(0),
            event_catalog: std::sync::RwLock::new(None),
            package_summaries: std::sync::RwLock::new(None),
        }
    }

    /// Bump the mutation counter so lazily rebuilt derived caches (event
    /// catalog) know the entry set changed.
    fn note_mutation(&self) {
        self.mutation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// [`Self::note_mutation`] for a change that touched `entries`, which
    /// also moves the package generation when one of them is not a workspace
    /// entry.
    fn note_mutation_of<'a>(&self, mut entries: impl Iterator<Item = &'a SymbolEntry>) {
        if entries.any(|entry| !crate::source_availability::is_workspace_package(&entry.package)) {
            self.package_mutation
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        self.note_mutation();
    }

    /// The generation of the package entries: it moves when entries of a
    /// package other than the workspace are added, removed or replaced, and
    /// not when only the workspace entries change.
    ///
    /// Caches built from the package entries alone key on it, so rewriting
    /// the workspace entries on a call graph build leaves them valid.
    pub fn package_generation(&self) -> u64 {
        self.package_mutation
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// The current entry-set generation.
    ///
    /// Derived caches outside this crate key on it, so replacing or reloading
    /// a symbol package invalidates whatever they built from the old entries.
    pub fn generation(&self) -> u64 {
        self.mutation.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn len(&self) -> usize {
        self.all.len()
    }

    pub fn is_empty(&self) -> bool {
        self.all.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use crate::index::test_support::*;
    use crate::index::SymbolIndex;
    use crate::model::ObjectKind;

    /// The index folds package names with one canonical (Unicode) rule.
    /// `İSTANBUL` folds to `i̇stanbul` (i + combining dot); an ASCII-only
    /// comparison would report zero matches for that folded query.
    #[test]
    fn package_name_matching_uses_one_unicode_folding() {
        let index = SymbolIndex::new();
        let mut entry = make_entry(ObjectKind::Table, 1, "Turkish Object");
        entry.package = "İSTANBUL".to_string();
        index.add_entries(&[entry]);

        let folded = "İSTANBUL".to_lowercase();
        assert_ne!(folded, "İSTANBUL");
        assert_eq!(index.search_in_package(&folded, "").len(), 1);
        assert_eq!(index.search_in_package("İSTANBUL", "turkish").len(), 1);
    }
}
