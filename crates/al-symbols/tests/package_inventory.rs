//! The inventory belongs to the published generation. Opening another
//! archive must not make the first package appear to have lost its source.
use al_symbols::cache::SymbolCache;
use al_symbols::source_index::{self, MAX_CACHED_SOURCE_INDEXES};
use al_symbols::{SourceAvailability, SymbolIndex};
use std::io::{Cursor, Write};
use std::path::Path;

fn app(id: usize, source: bool) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    zip.start_file("NavxManifest.xml", options).unwrap();
    write!(zip, r#"<Package><App Id="10000000-0000-4000-8000-{id:012}" Name="Shared" Publisher="Test" Version="1.0.0.0" /></Package>"#).unwrap();
    zip.start_file("SymbolReference.json", options).unwrap();
    write!(
        zip,
        r#"{{"Tables":[{{"Id":{id},"Name":"Item {id}","Fields":[],"Methods":[]}}]}}"#
    )
    .unwrap();
    if source {
        zip.start_file(format!("src/Item{id}.Table.al"), options)
            .unwrap();
        write!(zip, r#"table {id} "Item {id}" {{ fields {{ }} }}"#).unwrap();
    }
    let mut bytes = b"NAVX".to_vec();
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&40u32.to_le_bytes());
    bytes.resize(40, 0);
    bytes.extend(zip.finish().unwrap().into_inner());
    bytes
}

fn fixture(root: &Path, id: usize) -> std::path::PathBuf {
    let path = root.join(format!("app-{id}.app"));
    std::fs::write(&path, app(id, true)).unwrap();
    path
}

#[test]
fn inventory_keeps_embedded_sources_past_the_archive_cache_limit() {
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<_> = (0..=MAX_CACHED_SOURCE_INDEXES)
        .map(|n| fixture(dir.path(), 50_000 + n))
        .collect();
    let staged = SymbolIndex::new();
    let packages = staged.load_packages(&paths).unwrap();
    assert_eq!(packages.len(), paths.len());
    assert!(source_index::cached_index_count() <= MAX_CACHED_SOURCE_INDEXES);
    let active = SymbolIndex::new();
    active.replace_with(&staged);
    assert_eq!(
        active.package_source_availability("Shared").embedded_source,
        paths.len()
    );
    for package in &packages {
        let summary = active.package_source_availability_for(&package.app_id, &package.name);
        assert_eq!(summary.embedded_source, 1);
        assert_eq!(summary.total(), 1);
    }
    for n in 0..paths.len() {
        let entries = active.get_by_name(&format!("Item {}", 50_000 + n));
        assert_eq!(entries.len(), 1);
        assert_eq!(
            active.source_availability(&entries[0]),
            SourceAvailability::EmbeddedSource
        );
    }
}

#[test]
fn inventory_follows_reload_path_changes_and_removal() {
    let dir = tempfile::tempdir().unwrap();
    let cache = SymbolCache::at(dir.path().join("cache"));
    let paths = [fixture(dir.path(), 50_001), fixture(dir.path(), 50_002)];
    let index = SymbolIndex::new();
    let loaded = index.load_packages_cached(&paths, &cache).unwrap();
    let summary = |n: usize| index.package_source_availability_for(&loaded[n].app_id, "Shared");
    assert_eq!(summary(0).embedded_source, 1);
    assert_eq!(summary(1).embedded_source, 1);
    std::fs::write(&paths[0], app(50_003, false)).unwrap();
    let (next, failures) = index.load_packages_cached_lenient(&paths, &cache);
    assert!(failures.is_empty());
    assert_eq!(summary(0).total(), 0);
    assert_eq!(summary(1).embedded_source, 1);
    assert!(index.get_by_name("Item 50001").is_empty());
    assert_eq!(index.get_by_name("Item 50002").len(), 1);
    assert_eq!(index.get_by_name("Item 50003").len(), 1);
    assert_eq!(
        index
            .package_source_availability_for(&next[0].app_id, "Shared")
            .metadata_only,
        1
    );
    index.replace_packages_cached(&paths[1..], &cache).unwrap();
    assert_eq!(index.len(), 1);
    assert_eq!(summary(1).embedded_source, 1);
    index.clear_loaded_packages();
    assert_eq!(summary(1).total(), 0);
}
