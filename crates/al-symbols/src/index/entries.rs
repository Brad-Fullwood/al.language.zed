//! Adding entries to the index and the lookup tables derived from them.

use super::{fold_name, IndexedEntry, IndexedPackage, SymbolIndex};
use super::{package_identity_key, read_derived_cache, write_derived_cache};
use crate::model::SymbolEntry;
use crate::source_availability::{self, SourceAvailability};
use al_syntax::IdentifierText;
use std::sync::Arc;

impl SymbolIndex {
    pub(super) fn add_arc(
        &self,
        arc: Arc<SymbolEntry>,
        package: Arc<IndexedPackage>,
        availability: SourceAvailability,
    ) -> Arc<SymbolEntry> {
        let name_lower = fold_name(&arc.name);
        let seq = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.all.insert(
            seq,
            IndexedEntry {
                arc: Arc::clone(&arc),
                name_key: name_lower.clone(),
                package,
                availability,
            },
        );
        self.by_address.insert(Arc::as_ptr(&arc) as usize, seq);
        self.by_name
            .entry(name_lower)
            .or_default()
            .push(Arc::clone(&arc));
        self.by_package
            .entry(fold_name(&arc.package))
            .or_default()
            .push(Arc::clone(&arc));
        // Only index entries with a real positive object id. Sentinel ids
        // (0 = "no id assigned" for builtins; -1 = synthetic-enum marker
        // emitted by table-field inline OptionMembers — see model.rs:731)
        // would otherwise all collide under (Enum, -1) / (kind, 0) and
        // pollute lookups via `by_kind_id`.
        if arc.id > 0 {
            self.by_kind_id
                .entry((arc.kind, arc.id))
                .or_default()
                .push(Arc::clone(&arc));
        }
        self.by_kind
            .entry(arc.kind)
            .or_default()
            .push(Arc::clone(&arc));
        if let Some(ref extends) = arc.extends {
            self.by_extends
                .entry(extends.identifier_key())
                .or_default()
                .push(Arc::clone(&arc));
        }
        arc
    }

    pub fn add_entries(&self, entries: &[SymbolEntry]) {
        self.add_entries_owned_with_key(entries.to_vec(), None);
    }

    /// Like `add_entries` but takes owned entries, avoiding the clone into Arc.
    pub fn add_entries_owned(&self, entries: Vec<SymbolEntry>) {
        self.add_entries_owned_with_key(entries, None);
    }

    /// Add a batch of entries under one canonical package identity. When
    /// `package_key` is `None` (direct `add_entries*` callers such as
    /// workspace registration), each entry falls back to a name-derived key.
    pub(crate) fn add_entries_owned_with_key(
        &self,
        entries: Vec<SymbolEntry>,
        package_key: Option<String>,
    ) {
        self.add_classified_entries(
            entries,
            package_key.map(|key| IndexedPackage::new(key, &[])),
            None,
        );
    }

    pub(super) fn add_classified_entries(
        &self,
        entries: Vec<SymbolEntry>,
        package: Option<Arc<IndexedPackage>>,
        availability: Option<&[SourceAvailability]>,
    ) {
        debug_assert!(availability.is_none_or(|sources| sources.len() == entries.len()));
        self.invalidate_composed_for_entries(entries.iter());
        let update_sorted_names = entries.len() <= 64
            && read_derived_cache(&self.sorted_names, "sorted_names")
                .0
                .is_some();
        let new_arcs: Vec<Arc<SymbolEntry>> = entries
            .into_iter()
            .enumerate()
            .map(|(i, entry)| {
                let source_package = package.clone().unwrap_or_else(|| {
                    IndexedPackage::new(package_identity_key("", &entry.package), &[])
                });
                let source = availability.map_or_else(
                    || source_availability::classify_with_index(&entry, None),
                    |sources| sources[i],
                );
                self.add_arc(Arc::new(entry), source_package, source)
            })
            .collect();
        self.update_sorted_names_after_add(&new_arcs, update_sorted_names);
        // A composed view read between the invalidation above and the inserts
        // was built without the new entries: invalidate again.
        self.invalidate_composed_for_entries(new_arcs.iter().map(|entry| &**entry));
        self.note_mutation_of(new_arcs.iter().map(|entry| &**entry));
    }

    pub(super) fn update_sorted_names_after_add(
        &self,
        entries: &[Arc<SymbolEntry>],
        update_in_place: bool,
    ) {
        let (mut cache, repaired) = write_derived_cache(&self.sorted_names, "sorted_names");
        if repaired || !update_in_place {
            *cache = None;
            return;
        }
        let Some(names) = cache.as_mut() else {
            return;
        };
        let names = Arc::make_mut(names);
        for entry in entries {
            let name = entry.name.identifier_key();
            if let Err(position) = names.binary_search(&name) {
                names.insert(position, name);
            }
        }
    }

    /// Helper: filter a `DashMap<K, Vec<Arc<SymbolEntry>>>` secondary index
    /// in place, removing every Arc whose pointer appears in `ptrs` and
    /// dropping any key whose Vec becomes empty as a result.
    ///
    /// New secondary indexes that follow the
    /// `DashMap<K, Vec<Arc<SymbolEntry>>>` shape MUST be passed through
    /// this helper; the contract is that no Arc reachable from any
    /// secondary index can reference an entry no longer in `self.all`.
    pub(super) fn retain_arcs_not_in<K>(
        index: &dashmap::DashMap<K, Vec<Arc<SymbolEntry>>>,
        ptrs: &std::collections::HashSet<*const SymbolEntry>,
    ) where
        K: Eq + std::hash::Hash + Clone,
    {
        index.retain(|_, vec| {
            vec.retain(|arc| !ptrs.contains(&Arc::as_ptr(arc)));
            !vec.is_empty()
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::index::test_support::*;
    use crate::index::SymbolIndex;
    use crate::model::{FieldSymbol, MethodSymbol, ObjectKind};

    #[test]
    fn index_with_methods_and_fields() {
        let index = SymbolIndex::new();
        let mut entry = make_entry(ObjectKind::Table, 50100, "My Table");
        entry.fields = vec![FieldSymbol {
            id: 1,
            name: "No.".to_string(),
            type_name: "Code".to_string(),
            properties: vec![],
        }];
        entry.methods = vec![MethodSymbol {
            name: "DoWork".to_string(),
            parameters: Vec::new(),
            return_type: Some("Boolean".to_string()),
            attributes: Vec::new(),
            is_local: false,
            is_internal: false,
            is_protected: false,
        }];
        index.add_entries(&[entry]);

        let results = index.get_by_name("My Table");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].fields.len(), 1);
        assert_eq!(results[0].methods.len(), 1);
    }

    /// Adding and removing workspace entries leaves the package generation
    /// alone, for both spellings of the workspace package. Package entries
    /// move it.
    #[test]
    fn only_package_entries_move_the_package_generation() {
        let index = SymbolIndex::new();
        let start = index.package_generation();
        for package in ["workspace", "(workspace)"] {
            let mut entry = make_entry(ObjectKind::Codeunit, 50100, "Mine");
            entry.package = package.to_string();
            index.add_entries(&[entry]);
            index.remove_workspace_entries();
        }
        assert_eq!(index.package_generation(), start);
        assert!(index.generation() > 0);

        index.add_entries(&[make_entry(ObjectKind::Table, 18, "Customer")]);
        let added = index.package_generation();
        assert!(added > start);
        index.remove_package_entries("TestPkg");
        assert!(index.package_generation() > added);
    }
}
