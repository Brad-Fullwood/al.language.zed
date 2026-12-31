//! The caches derived from the entries: composed objects, the event catalog,
//! source paths and package availability.

use super::{fold_name, package_identity_key, IndexedPackage, SymbolIndex};
use super::{read_derived_cache, write_derived_cache};
use crate::events;
use crate::model::{ObjectKind, SymbolEntry};
use crate::source_availability::{self, SourceAvailability, SourceAvailabilitySummary};
use al_syntax::IdentifierText;
use std::sync::Arc;

#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct ComposedKey {
    kind: ObjectKind,
    pub(super) name: String,
    // An unqualified lookup composes the preferred base. A resolved
    // lookup must keep the exact indexed declaration, even within one app.
    base: Option<usize>,
}

#[derive(Debug)]
pub(super) struct PackageSummaries {
    generation: u64,
    by_identity: std::collections::HashMap<String, SourceAvailabilitySummary>,
}

impl SymbolIndex {
    /// Shared, lazily rebuilt event catalog for the current entry generation.
    pub(crate) fn event_catalog(&self) -> Arc<events::EventCatalog> {
        let generation = self.mutation.load(std::sync::atomic::Ordering::Acquire);
        {
            let (cache, _) = read_derived_cache(&self.event_catalog, "event_catalog");
            if let Some(cached) = cache.as_ref() {
                if cached.generation == generation {
                    return Arc::clone(&cached.catalog);
                }
            }
        }
        let catalog = Arc::new(events::build_event_catalog(self));
        let (mut cache, _) = write_derived_cache(&self.event_catalog, "event_catalog");
        // A concurrent builder may have stored its own catalog; either is a
        // complete snapshot, so last-write-wins is safe.
        *cache = Some(events::EventCatalogCache {
            generation,
            catalog: Arc::clone(&catalog),
        });
        catalog
    }

    pub fn get_events(&self, query: &str) -> crate::events::EventResults {
        crate::events::get_events(self, query)
    }

    /// Get a composed view with caching. Returns Arc for zero-copy sharing.
    ///
    /// Cached results are returned on repeat calls. Use [`SymbolIndex::invalidate_composed`]
    /// when workspace files change to clear stale entries.
    pub fn get_composed_cached(
        &self,
        kind: crate::model::ObjectKind,
        name: &str,
    ) -> Option<Arc<crate::model::ComposedObject>> {
        let key = ComposedKey {
            kind,
            name: name.identifier_key(),
            base: None,
        };
        if let Some(cached) = self.composed_cache.get(&key) {
            return Some(Arc::clone(cached.value()));
        }
        let epoch = self.composed_epoch();
        let composed = Arc::new(crate::composition::get_composed(self, kind, name)?);
        Some(self.store_composed(key, composed, epoch))
    }

    /// Compose an exact base. Name and package alone can match declarations
    /// from different namespaces. The cached view holds the base Arc, so its
    /// address cannot be reused while the view is cached.
    pub fn get_composed_for_entry(
        &self,
        entry: &Arc<SymbolEntry>,
    ) -> Option<Arc<crate::model::ComposedObject>> {
        let epoch = self.composed_epoch();
        let address = Arc::as_ptr(entry) as usize;
        if !self.by_address.contains_key(&address) {
            return crate::composition::get_composed_for_base(self, Arc::clone(entry))
                .map(Arc::new);
        }
        let key = ComposedKey {
            kind: entry.kind,
            name: entry.name.identifier_key(),
            base: Some(address),
        };
        if let Some(cached) = self.composed_cache.get(&key) {
            return Some(Arc::clone(cached.value()));
        }
        let composed = Arc::new(crate::composition::get_composed_for_base(
            self,
            Arc::clone(entry),
        )?);
        Some(self.store_composed(key, composed, epoch))
    }

    /// The invalidation count a composition reads before it reads entries.
    fn composed_epoch(&self) -> u64 {
        self.composed_epoch
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Called by every invalidation before it removes views, and after the
    /// entry writes it follows.
    fn move_composed_epoch(&self) {
        self.composed_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Store `composed` under `key` unless an invalidation ran since `epoch`
    /// was read, and return the stored view or `composed`.
    ///
    /// The epoch is compared under the shard lock of `key`. An invalidation
    /// moves the epoch before its `retain` or `clear` takes that lock, so a
    /// view stored before the move is removed by it, and a view composed
    /// before the move is not stored after it.
    fn store_composed(
        &self,
        key: ComposedKey,
        composed: Arc<crate::model::ComposedObject>,
        epoch: u64,
    ) -> Arc<crate::model::ComposedObject> {
        #[cfg(test)]
        tests::after_compose();
        match self.composed_cache.entry(key) {
            dashmap::mapref::entry::Entry::Occupied(stored) => Arc::clone(stored.get()),
            dashmap::mapref::entry::Entry::Vacant(slot) => {
                if self.composed_epoch() == epoch {
                    slot.insert(Arc::clone(&composed));
                }
                composed
            }
        }
    }

    /// Invalidate cached composed views for a given object name.
    ///
    /// Removes the name's view and every exact base view of that name.
    ///
    /// Call when a workspace file defining or extending this object changes.
    pub fn invalidate_composed(&self, name: &str) {
        self.move_composed_epoch();
        let lower = name.identifier_key();
        self.composed_cache.retain(|key, _| key.name != lower);
    }

    pub fn invalidate_all_composed(&self) {
        self.clear_composed();
    }

    pub(super) fn clear_composed(&self) {
        self.move_composed_epoch();
        self.composed_cache.clear();
    }

    pub fn is_composed_cache_empty(&self) -> bool {
        self.composed_cache.is_empty()
    }

    pub(super) fn invalidate_composed_for_entries<'a>(
        &self,
        entries: impl Iterator<Item = &'a SymbolEntry>,
    ) {
        // Moved even when nothing is stored: a composition may be running.
        self.move_composed_epoch();
        if self.composed_cache.is_empty() {
            return;
        }
        let mut affected = std::collections::HashSet::new();
        let mut enums_added = false;
        for entry in entries {
            affected.insert(entry.name.identifier_key());
            if let Some(base) = entry.extends.as_deref() {
                affected.insert(base.to_lowercase());
            }
            enums_added |= entry.kind == ObjectKind::Enum && !entry.synthetic;
        }
        if !affected.is_empty() {
            self.composed_cache.retain(|key, view| {
                // A later package batch may supply the enum used by a field
                // of an already composed, differently named table.
                !affected.contains(&key.name)
                    && !(enums_added
                        && std::iter::once(&view.base)
                            .chain(&view.extensions)
                            .any(|entry| !entry.external_types.is_empty()))
            });
        }
    }

    pub fn cache_source_path(&self, package: String, kind: ObjectKind, id: i32, path: String) {
        self.source_path_cache
            .insert((fold_name(&package), kind, id), path);
    }

    pub fn get_cached_source_path(
        &self,
        package: &str,
        kind: ObjectKind,
        id: i32,
    ) -> Option<String> {
        self.source_path_cache
            .get(&(fold_name(package), kind, id))
            .map(|s| s.value().clone())
    }

    /// Report what kind of source navigation is genuinely available for an
    /// indexed object. Source indexes are cached per package path, so repeated
    /// calls do not rescan archives.
    pub fn source_availability(&self, entry: &SymbolEntry) -> SourceAvailability {
        let seq = self
            .by_address
            .get(&(std::ptr::from_ref(entry) as usize))
            .map(|idx| *idx);
        if let Some(indexed) = seq.and_then(|seq| self.all.get(&seq)) {
            if std::ptr::eq(indexed.arc.as_ref(), entry) {
                return indexed.availability;
            }
        }
        let app_path = self.app_path_for_entry(entry);
        source_availability::classify(entry, app_path.as_deref())
    }

    /// Count source representations for every object in one package.
    /// Synthetic Option enums are not objects and are left out.
    ///
    /// Every package with this display name is counted. Each entry is
    /// classified against the `.app` of the package it was indexed from, so
    /// two same-named packages each answer from their own archive.
    pub fn package_source_availability(&self, package: &str) -> SourceAvailabilitySummary {
        let mut summary = SourceAvailabilitySummary::default();
        let entries = self
            .by_package
            .get(&fold_name(package))
            .map(|entries| entries.value().clone())
            .unwrap_or_default();
        for symbol in entries.iter().filter(|symbol| !symbol.synthetic) {
            summary.record(self.source_availability(symbol));
        }
        summary
    }

    /// Source availability for the one package with this identity (app id,
    /// display name when the id is empty).
    ///
    /// [`Self::package_source_availability`] pools every package that shares
    /// a display name, so two apps named `System` reported the same counts.
    /// A package whose identity is not indexed reports all zeros.
    pub fn package_source_availability_for(
        &self,
        app_id: &str,
        name: &str,
    ) -> SourceAvailabilitySummary {
        let identity = package_identity_key(app_id, name);
        let generation = self.mutation.load(std::sync::atomic::Ordering::Acquire);
        {
            let (cache, _) = read_derived_cache(&self.package_summaries, "package_summaries");
            if let Some(cached) = cache.as_ref().filter(|c| c.generation == generation) {
                return cached
                    .by_identity
                    .get(&identity)
                    .copied()
                    .unwrap_or_default();
            }
        }
        // The packages command asks once per app. Summarise all identities
        // together and reuse the result until the symbol set changes.
        let mut by_identity = std::collections::HashMap::<String, SourceAvailabilitySummary>::new();
        for entry in self.all.iter() {
            let indexed = entry.value();
            if !indexed.arc.synthetic {
                let summary = match by_identity.get_mut(&indexed.package.key) {
                    Some(summary) => summary,
                    None => by_identity.entry(indexed.package.key.clone()).or_default(),
                };
                summary.record(indexed.availability);
            }
        }
        let result = by_identity.get(&identity).copied().unwrap_or_default();
        let (mut cache, _) = write_derived_cache(&self.package_summaries, "package_summaries");
        if generation == self.mutation.load(std::sync::atomic::Ordering::Acquire) {
            *cache = Some(PackageSummaries {
                generation,
                by_identity,
            });
        }
        result
    }

    pub fn is_package_indexed(&self, package: &str) -> bool {
        let name_key = fold_name(package);
        self.app_paths
            .iter()
            .any(|record| record.value().name_key == name_key)
    }

    /// Resolve a package's `.app` path by display name.
    ///
    /// Paths are stored under canonical identity keys (app GUID + name
    /// fallback), so two same-named packages keep independent records; a
    /// name-only lookup over an ambiguous name returns the record with the
    /// smallest identity key for determinism.
    pub fn app_path(&self, package_name: &str) -> Option<std::path::PathBuf> {
        let name_key = fold_name(package_name);
        self.app_paths
            .iter()
            .filter(|record| record.value().name_key == name_key)
            .min_by(|a, b| a.key().cmp(b.key()))
            .map(|record| record.value().path.clone())
    }

    /// The `.app` paths of the packages whose virtual source files are
    /// written under `dir_name`, the folder that
    /// [`crate::virtual_file::package_dir_name`] gives for a display name.
    /// Same-named packages share a folder, so this can return several paths.
    pub fn app_paths_in_package_dir(&self, dir_name: &str) -> Vec<std::path::PathBuf> {
        let folded = fold_name(dir_name);
        let mut paths: Vec<_> = self
            .app_paths
            .iter()
            .filter(|record| {
                fold_name(&crate::virtual_file::package_dir_name(
                    &record.value().name_key,
                )) == folded
            })
            .map(|record| record.value().path.clone())
            .collect();
        paths.sort_unstable();
        paths.dedup();
        paths
    }

    /// Resolve the `.app` path of the package `entry` was indexed from.
    ///
    /// [`Self::app_path`] looks a package up by display name and picks one of
    /// several same-named packages, so an entry of one version or publisher of
    /// `Base Application` would open the other's source. This finds the
    /// indexed record holding `entry` and reads the path stored under its
    /// package identity. An entry the index does not hold falls back to the
    /// name lookup.
    pub fn app_path_for_entry(&self, entry: &SymbolEntry) -> Option<std::path::PathBuf> {
        match self.package_key_of(entry) {
            Some(key) => self
                .app_paths
                .get(&key)
                .map(|record| record.value().path.clone()),
            None => self.app_path(&entry.package),
        }
    }

    /// The package identity key (`id:<guid>` or `name:<name>`) of the indexed
    /// record holding `entry`, found by address.
    pub(crate) fn package_key_of(&self, entry: &SymbolEntry) -> Option<String> {
        self.package_of(entry).map(|p| p.key.clone())
    }

    /// A grant applies only to entries from the declaring package.
    pub fn internals_visible_to(
        &self,
        entry: &SymbolEntry,
        caller: &al_types::app_json::ModuleIdentity,
    ) -> bool {
        self.package_of(entry)
            .is_some_and(|p| p.friends.contains(caller))
    }

    fn package_of(&self, entry: &SymbolEntry) -> Option<Arc<IndexedPackage>> {
        let seq = *self.by_address.get(&(std::ptr::from_ref(entry) as usize))?;
        self.all
            .get(&seq)
            .filter(|indexed| std::ptr::eq(indexed.arc.as_ref(), entry))
            .map(|indexed| Arc::clone(&indexed.package))
    }

    /// Return every file-backed package path currently published in the index.
    ///
    /// Package paths remain authoritative even when `SymbolReference.json`
    /// contains no object entries. Deriving this list from [`Self::all_entries`]
    /// would make an empty-symbol package (which may still contain embedded AL
    /// source) invisible to dependency-source and call-graph construction.
    pub fn loaded_package_paths(&self) -> Vec<std::path::PathBuf> {
        let mut paths: Vec<_> = self
            .app_paths
            .iter()
            .map(|entry| entry.value().path.clone())
            .collect();
        paths.sort_unstable();
        paths.dedup();
        paths
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::test_support::*;
    use crate::index::SymbolIndex;
    use crate::model::ObjectKind;

    thread_local! {
        static AFTER_COMPOSE: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
            std::cell::RefCell::new(None);
    }

    /// Runs the hook a test set on this thread, between a composition and
    /// its store.
    pub(super) fn after_compose() {
        AFTER_COMPOSE.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook();
            }
        });
    }

    /// A table extension added while another thread composes the table
    /// from the entries before it: the old view is returned to that thread
    /// and not stored, so the next reader sees the extension's field.
    #[test]
    fn a_view_composed_before_an_entry_change_is_not_stored() {
        let index = Arc::new(SymbolIndex::new());
        let mut table = make_entry(ObjectKind::Table, 18, "Customer");
        table.fields.push(crate::model::FieldSymbol {
            id: 1,
            name: "No.".into(),
            type_name: String::new(),
            properties: Vec::new(),
        });
        index.add_entries(&[table]);

        let composed = Arc::new(std::sync::Barrier::new(2));
        let changed = Arc::new(std::sync::Barrier::new(2));
        let reader = {
            let index = Arc::clone(&index);
            let composed = Arc::clone(&composed);
            let changed = Arc::clone(&changed);
            std::thread::spawn(move || {
                AFTER_COMPOSE.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || {
                        composed.wait();
                        changed.wait();
                    }));
                });
                index
                    .get_composed_cached(ObjectKind::Table, "Customer")
                    .unwrap()
                    .all_fields
                    .len()
            })
        };
        composed.wait();
        let mut extension = make_extension(
            ObjectKind::TableExtension,
            50100,
            "Customer Ext",
            "Customer",
        );
        extension.fields.push(crate::model::FieldSymbol {
            id: 50100,
            name: "Extra".into(),
            type_name: String::new(),
            properties: Vec::new(),
        });
        index.add_entries(&[extension]);
        changed.wait();
        assert_eq!(
            reader.join().unwrap(),
            1,
            "the reader composed before the add"
        );

        let fields: Vec<String> = index
            .get_composed_cached(ObjectKind::Table, "Customer")
            .unwrap()
            .all_fields
            .iter()
            .map(|field| field.name.clone())
            .collect();
        assert!(fields.contains(&"Extra".to_string()), "{fields:?}");
    }

    #[test]
    fn poisoned_derived_caches_are_discarded_and_rebuilt_from_symbol_indexes() {
        let index = Arc::new(SymbolIndex::new());
        index.add_entries(&[
            make_entry(ObjectKind::Table, 1, "Alpha"),
            make_entry(ObjectKind::Page, 2, "Beta"),
        ]);
        assert_eq!(index.search("alpha", 10).len(), 1);

        let poison_target = Arc::clone(&index);
        let _ = std::thread::spawn(move || {
            let mut names = poison_target.sorted_names.write().unwrap();
            *names = Some(Arc::new(vec!["corrupt".to_string()]));
            panic!("poison derived symbol caches for test");
        })
        .join();

        let search = index.search("alpha", 10);
        assert_eq!(search.len(), 1);
        assert_eq!(search[0].name, "Alpha");

        assert!(!index.sorted_names.is_poisoned());
    }

    #[test]
    fn friend_grants_follow_the_package_that_declares_an_entry() {
        use al_types::app_json::{InternalsVisibleTo, ModuleIdentity};
        let index = SymbolIndex::new();
        let partner = "C18EED3D-478C-416F-867A-7E0824179478";
        let caller = ModuleIdentity::new(partner, "depot").unwrap();
        let other_publisher = ModuleIdentity::new(partner, "Vendor").unwrap();
        let other_id =
            ModuleIdentity::new("521f3999-b5d7-4e29-8a7e-7c3a111ac8a6", "Depot").unwrap();
        assert!(ModuleIdentity::new("", "Depot").is_none());
        assert!(ModuleIdentity::new(partner, "").is_none());
        let load = |id, grant| {
            let access = InternalsVisibleTo {
                id: partner.to_ascii_lowercase(),
                publisher: "Depot".into(),
                name: "Original partner name".into(),
            };
            index.index_loaded_package(
                crate::model::SymbolPackage {
                    app_id: format!("11111111-1111-1111-1111-{id:012}"),
                    name: "Transit".into(),
                    publisher: "Distribution".into(),
                    version: "1.0.0.0".into(),
                    internals_visible_to: if grant { vec![access] } else { vec![] },
                    objects: vec![SymbolEntry {
                        package: "Transit".into(),
                        ..make_entry(ObjectKind::Table, id, "Route")
                    }],
                    object_count: 1,
                },
                None,
                false,
            );
        };
        load(1, true);
        load(2, false);
        let entries = index.get_by_name("Route");
        assert_eq!(entries.len(), 2);
        for entry in &entries {
            assert_eq!(index.internals_visible_to(entry, &caller), entry.id == 1);
            assert!(!index.internals_visible_to(entry, &other_publisher));
            assert!(!index.internals_visible_to(entry, &other_id));
        }
        load(1, false);
        let current = index.get_by_name("Route");
        assert_eq!(current.len(), 2);
        for entry in entries.iter().chain(&current) {
            assert!(!index.internals_visible_to(entry, &caller));
        }
    }

    #[test]
    fn app_path_for_entry_uses_package_key() {
        let index = SymbolIndex::new();
        let package = |app_id: &str, id: i32| crate::model::SymbolPackage {
            internals_visible_to: Vec::new(),
            app_id: app_id.to_string(),
            name: "Base Application".to_string(),
            publisher: "Microsoft".to_string(),
            version: "1.0.0.0".to_string(),
            objects: vec![SymbolEntry {
                package: "Base Application".to_string(),
                ..make_entry(ObjectKind::Table, id, "Thing")
            }],
            object_count: 1,
        };
        let first = std::path::PathBuf::from("/packages/first.app");
        let second = std::path::PathBuf::from("/packages/second.app");
        index.index_loaded_package(
            package("11111111-1111-1111-1111-111111111111", 1),
            Some(&first),
            false,
        );
        index.index_loaded_package(
            package("22222222-2222-2222-2222-222222222222", 2),
            Some(&second),
            false,
        );

        let entries = index.get_by_name("Thing");
        assert_eq!(entries.len(), 2);
        for entry in entries {
            let expected = if entry.id == 1 { &first } else { &second };
            assert_eq!(index.app_path_for_entry(&entry).as_ref(), Some(expected));
        }
    }

    /// Two packages named `Base Application` hold a table `Thing` with the
    /// same id. Only the second `.app` embeds its source. Each entry reports
    /// the source of its own package, where a display name lookup gave both
    /// entries the first package's answer.
    #[test]
    fn source_availability_follows_each_entrys_package() {
        use std::io::Write;
        let app_bytes = |source: Option<&str>| {
            let mut data = Vec::new();
            data.extend_from_slice(b"NAVX");
            data.extend_from_slice(&1u32.to_le_bytes());
            data.extend_from_slice(&40u32.to_le_bytes());
            data.extend_from_slice(&[0u8; 28]);
            let mut zip_buf = Vec::new();
            {
                let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_buf));
                let opts = zip::write::SimpleFileOptions::default();
                zip.start_file("NavxManifest.xml", opts).unwrap();
                zip.write_all(b"<Package />").unwrap();
                if let Some(source) = source {
                    zip.start_file("src/Thing.Table.al", opts).unwrap();
                    zip.write_all(source.as_bytes()).unwrap();
                }
                zip.finish().unwrap();
            }
            data.extend_from_slice(&zip_buf);
            data
        };
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let without_source = root.join("a.app");
        let with_source = root.join("b.app");
        std::fs::write(&without_source, app_bytes(None)).unwrap();
        std::fs::write(&with_source, app_bytes(Some("table 50100 Thing\n{\n}\n"))).unwrap();
        crate::source_index::get_or_build(&without_source).unwrap();
        crate::source_index::get_or_build(&with_source).unwrap();

        let index = SymbolIndex::new();
        let package = |app_id: &str| crate::model::SymbolPackage {
            internals_visible_to: Vec::new(),
            app_id: app_id.to_string(),
            name: "Base Application".to_string(),
            publisher: "Microsoft".to_string(),
            version: "1.0.0.0".to_string(),
            objects: vec![SymbolEntry {
                package: "Base Application".to_string(),
                ..make_entry(ObjectKind::Table, 50100, "Thing")
            }],
            object_count: 1,
        };
        // The identity key of the first package sorts first, so the name
        // lookup picks the package without source.
        index.index_loaded_package(
            package("11111111-1111-1111-1111-111111111111"),
            Some(&without_source),
            false,
        );
        index.index_loaded_package(
            package("22222222-2222-2222-2222-222222222222"),
            Some(&with_source),
            false,
        );

        let mut found = index
            .get_by_name("Thing")
            .iter()
            .map(|entry| {
                (
                    index.app_path_for_entry(entry).unwrap(),
                    index.source_availability(entry),
                )
            })
            .collect::<Vec<_>>();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            found,
            vec![
                (without_source, SourceAvailability::MetadataOnly),
                (with_source, SourceAvailability::EmbeddedSource),
            ]
        );
        let summary = index.package_source_availability("Base Application");
        assert_eq!(summary.embedded_source, 1);
        assert_eq!(summary.metadata_only, 1);
    }

    /// `package_key_of` answers from the address map for an indexed entry,
    /// and not for a removed entry or one the index never held.
    #[test]
    fn package_key_of_follows_add_and_remove() {
        let index = SymbolIndex::new();
        index.add_entries_owned_with_key(
            vec![make_entry(ObjectKind::Table, 1, "Kept")],
            Some("id:aaaa".to_string()),
        );
        index.add_entries_owned_with_key(
            vec![SymbolEntry {
                package: "Gone".to_string(),
                ..make_entry(ObjectKind::Table, 2, "Dropped")
            }],
            Some("id:bbbb".to_string()),
        );
        let kept = index.get_by_name("Kept").remove(0);
        let dropped = index.get_by_name("Dropped").remove(0);
        assert_eq!(index.package_key_of(&kept).as_deref(), Some("id:aaaa"));
        assert_eq!(index.package_key_of(&dropped).as_deref(), Some("id:bbbb"));

        index.remove_package_entries("Gone");
        assert_eq!(index.package_key_of(&dropped), None);
        assert_eq!(index.package_key_of(&kept).as_deref(), Some("id:aaaa"));
        let copy = (*kept).clone();
        assert_eq!(index.package_key_of(&copy), None);
    }

    #[test]
    fn adding_extension_invalidates_cached_composition() {
        let index = SymbolIndex::new();
        index.add_entries(&[make_entry(ObjectKind::Table, 18, "Customer")]);
        let before = index
            .get_composed_cached(ObjectKind::Table, "Customer")
            .unwrap();
        assert!(before.extensions.is_empty());

        index.add_entries(&[make_extension(
            ObjectKind::TableExtension,
            50_100,
            "Customer Ext",
            "Customer",
        )]);

        let after = index
            .get_composed_cached(ObjectKind::Table, "Customer")
            .unwrap();
        assert!(!Arc::ptr_eq(&before, &after));
        assert_eq!(after.extensions.len(), 1);
    }

    #[test]
    fn composition_keeps_same_named_bases_in_one_package_separate() {
        let index = SymbolIndex::new();
        let mut first = make_entry(ObjectKind::Table, 50102, "NewLog");
        first.namespace = "Demo".into();
        let mut second = make_entry(ObjectKind::Table, 50106, "NewLog");
        second.namespace = "Other".into();
        index.add_entries_owned(vec![first, second]);
        let a = index.get_by_id(ObjectKind::Table, 50102).pop().unwrap();
        let b = index.get_by_id(ObjectKind::Table, 50106).pop().unwrap();
        for (left, right) in [(&a, &b), (&b, &a)] {
            let before = index.get_composed_for_entry(left).unwrap();
            let other = index.get_composed_for_entry(right).unwrap();
            let after = index.get_composed_for_entry(left).unwrap();
            assert!(Arc::ptr_eq(&before.base, left));
            assert!(Arc::ptr_eq(&other.base, right));
            assert!(Arc::ptr_eq(&before, &after));
            index.invalidate_composed("NEWLOG");
            assert!(index.is_composed_cache_empty());
        }
    }

    #[test]
    fn per_package_composed_views_drop_with_their_name() {
        let index = SymbolIndex::new();
        let package = |app_id: &str| crate::model::SymbolPackage {
            internals_visible_to: Vec::new(),
            app_id: app_id.to_string(),
            name: "Base Application".to_string(),
            publisher: "Microsoft".to_string(),
            version: "1.0.0.0".to_string(),
            objects: vec![SymbolEntry {
                package: "Base Application".to_string(),
                ..make_entry(ObjectKind::Table, 1, "Setup")
            }],
            object_count: 1,
        };
        let first = std::path::PathBuf::from("/packages/first.app");
        let second = std::path::PathBuf::from("/packages/second.app");
        index.index_loaded_package(
            package("11111111-1111-1111-1111-111111111111"),
            Some(&first),
            false,
        );
        index.index_loaded_package(
            package("22222222-2222-2222-2222-222222222222"),
            Some(&second),
            false,
        );

        for entry in index.get_by_name("Setup") {
            assert!(index.get_composed_for_entry(&entry).is_some());
        }
        assert_eq!(index.composed_cache.len(), 2);

        index.invalidate_composed("SETUP");
        assert!(index.is_composed_cache_empty());

        for entry in index.get_by_name("Setup") {
            assert!(index.get_composed_for_entry(&entry).is_some());
        }
        index.add_entries(&[make_extension(
            ObjectKind::TableExtension,
            50_100,
            "Setup Ext",
            "Setup",
        )]);
        assert!(index.is_composed_cache_empty());
    }
}
