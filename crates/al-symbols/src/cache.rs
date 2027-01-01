//! Disk cache for parsed symbol packages.
//!
//! Caches the result of parsing SymbolReference.json from .app files.
//! On subsequent loads, checks the .app file's modification time against
//! the cached entry. If unchanged, deserializes from cache instead of
//! re-parsing the ZIP archive.
//!
//! Cache location: `~/.cache/al-lsp/index/`
//! Format: `[4-byte LE header_len][JSON header][JSON Vec<SymbolEntry>]` per package, keyed by .app filename hash.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tracing::debug;

use super::model::SymbolPackage;

/// Cache header stored alongside each cached package.
/// Bump whenever `SymbolEntry`'s semantics change in a way that defaults
/// can't repair — old caches are then rejected and the .app re-parsed.
/// Version 1 added the `synthetic` flag. Older caches contain
/// fabricated Option-enums that would deserialize as `synthetic: false`
/// and reappear in search results. Version 2 added `extends_app_id`, which
/// older caches would load as `None`. Version 3 added `data_item_tables`,
/// which older caches would load as empty. Version 4 reads the compiler's
/// ImplementedInterfaces list, absent from previously cached codeunits.
/// Version 5 retains array dimensions and collection type arguments on
/// variables, parameters and results, previously reduced to bare names.
/// Version 6 preserves internal method visibility, previously read as public.
/// Version 7 keeps each Option member list on its declaring field or parameter.
/// Version 8 binds enum references to their package declaration by ID.
/// Version 9 retains the module and enum IDs on cross-app members.
/// Version 10 retains protected methods, friend grants and pending enum values.
const CACHE_SCHEMA_VERSION: u32 = 10;
/// A cache serializes the already-capped (200 MB) SymbolReference payload plus
/// a small header. Refuse pathological/corrupt files before allocating them.
const MAX_CACHE_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// GC bound: cache entries untouched for this long are deleted. Entries are
/// rewritten whenever their `.app` changes, so anything this old belongs to a
/// package that is gone, moved, or truly frozen (and is cheap to re-create).
const MAX_CACHE_ENTRY_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// GC bound: total bytes the cache directory may retain after an age sweep.
const MAX_CACHE_TOTAL_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(serde::Serialize, serde::Deserialize)]
struct CacheHeader {
    /// Cache schema version; pre-versioning caches default to 0.
    #[serde(default)]
    schema_version: u32,
    mtime_secs: u64,
    /// Modification time nanoseconds component (sub-second precision).
    /// Defaults to 0 on older cache files; those files also carry an older
    /// schema version and are rejected before use.
    #[serde(default)]
    mtime_nanos: u32,
    file_size: u64,
    package_name: String,
    /// Publisher from NavxManifest.xml. Defaults to empty string on older caches.
    #[serde(default)]
    publisher: String,
    /// App ID (GUID) from NavxManifest.xml. Defaults to empty string on older caches.
    #[serde(default)]
    app_id: String,
    /// Version from NavxManifest.xml. Defaults to empty string on older caches.
    #[serde(default)]
    version: String,
    #[serde(default)]
    internals_visible_to: Vec<al_types::app_json::InternalsVisibleTo>,
}

pub struct SymbolCache {
    cache_dir: PathBuf,
}

impl SymbolCache {
    pub fn default_location() -> Self {
        let cache_dir = al_types::cache_root_or_tmp().join("index");
        Self { cache_dir }
    }

    pub fn at(cache_dir: PathBuf) -> Self {
        Self { cache_dir }
    }

    /// Try to load a cached package for the given .app file.
    ///
    /// Returns `Some(SymbolPackage)` if the cache is valid, `None` if cache
    /// is missing, stale, or corrupt.
    pub fn load(&self, app_path: &Path) -> Option<SymbolPackage> {
        let cache_path = self.cache_path_for(app_path);
        let meta = fs::metadata(app_path).ok()?;
        let mtime = meta.modified().ok()?;
        let file_size = meta.len();

        let cache_size = fs::metadata(&cache_path).ok()?.len();
        if cache_size > MAX_CACHE_FILE_BYTES {
            tracing::warn!(
                path = %cache_path.display(),
                size = cache_size,
                limit = MAX_CACHE_FILE_BYTES,
                "symbol cache file exceeds safety limit; ignoring"
            );
            return None;
        }
        let mut cache_data = Vec::with_capacity(cache_size as usize);
        fs::File::open(&cache_path)
            .ok()?
            .take(MAX_CACHE_FILE_BYTES + 1)
            .read_to_end(&mut cache_data)
            .ok()?;
        if cache_data.len() as u64 > MAX_CACHE_FILE_BYTES {
            return None;
        }

        let (header, objects_data) = decode_cache(&cache_data)?;

        let mtime_duration = mtime.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        let mtime_secs = mtime_duration.as_secs();
        let mtime_nanos = mtime_duration.subsec_nanos();

        let mtime_matches = header.mtime_secs == mtime_secs && header.mtime_nanos == mtime_nanos;

        if header.schema_version != CACHE_SCHEMA_VERSION {
            debug!(
                app = %app_path.display(),
                cached = header.schema_version,
                current = CACHE_SCHEMA_VERSION,
                "Cache schema version mismatch — re-parsing .app"
            );
            return None;
        }

        if !mtime_matches || header.file_size != file_size {
            debug!(
                app = %app_path.display(),
                "Cache stale (mtime or size mismatch)"
            );
            return None;
        }

        // An incompatible or corrupt cache is rebuilt from the package.
        let objects: Vec<super::model::SymbolEntry> = match serde_json::from_slice(objects_data) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    path = %cache_path.display(),
                    error = %e,
                    "symbol cache: failed to deserialize SymbolEntry list — falling back to .app re-parse"
                );
                return None;
            }
        };

        let pkg = SymbolPackage {
            app_id: header.app_id.clone(),
            name: header.package_name.clone(),
            publisher: header.publisher.clone(),
            version: header.version.clone(),
            internals_visible_to: header.internals_visible_to,
            object_count: SymbolPackage::declared_object_count(&objects),
            objects,
        };

        debug!(
            name = %pkg.name,
            objects = pkg.objects.len(),
            "Loaded package from cache"
        );

        Some(pkg)
    }

    pub fn save(&self, app_path: &Path, pkg: &SymbolPackage) -> Result<(), std::io::Error> {
        let meta = fs::metadata(app_path)?;
        self.save_with_fingerprint(app_path, &meta, pkg)
    }

    /// [`save`](Self::save) with the size and mtime from `meta`, taken before
    /// the `.app` was read. A file replaced while it was being parsed then
    /// misses the cache on the next load instead of serving the old symbols.
    pub fn save_with_fingerprint(
        &self,
        app_path: &Path,
        meta: &fs::Metadata,
        pkg: &SymbolPackage,
    ) -> Result<(), std::io::Error> {
        let cache_path = self.cache_path_for(app_path);
        let mtime = meta
            .modified()?
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(std::io::Error::other)?;

        let header = CacheHeader {
            schema_version: CACHE_SCHEMA_VERSION,
            mtime_secs: mtime.as_secs(),
            mtime_nanos: mtime.subsec_nanos(),
            file_size: meta.len(),
            package_name: pkg.name.clone(),
            publisher: pkg.publisher.clone(),
            app_id: pkg.app_id.clone(),
            version: pkg.version.clone(),
            internals_visible_to: pkg.internals_visible_to.clone(),
        };

        let header_json = serde_json::to_vec(&header)?;
        let objects_json = serde_json::to_vec(&pkg.objects)?;

        // Format: [4 bytes header_len][header_json][objects_json]
        let header_len = u32::try_from(header_json.len()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "header too large")
        })?;
        let mut data = Vec::with_capacity(4 + header_json.len() + objects_json.len());
        data.extend_from_slice(&header_len.to_le_bytes());
        data.extend_from_slice(&header_json);
        data.extend_from_slice(&objects_json);

        // Cache may contain proprietary symbol data from private packages.
        // Restrict the directory to user-only read/write/execute (0o700) on
        // Unix; on other platforms fall back to the OS default since chmod
        // semantics are not portable.
        //
        // Use DirBuilder.mode() so the directory is created with 0o700 from the
        // start; `create_dir_all + set_permissions` would leave a TOCTOU window
        // where the dir exists with the umask default (typically 0o755).
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            builder.mode(0o700);
            builder.create(&self.cache_dir)?;
            // Ensure existing dirs (created earlier with default mode) are
            // tightened too. Log on failure; silently ignoring it can leave the
            // cache dir at whatever default mode the umask produced.
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = fs::set_permissions(&self.cache_dir, fs::Permissions::from_mode(0o700))
            {
                tracing::warn!(
                    path = %self.cache_dir.display(),
                    error = %e,
                    "failed to tighten cache dir permissions to 0o700 — \
                     existing entries may be world-readable"
                );
            }
        }
        #[cfg(not(unix))]
        fs::create_dir_all(&self.cache_dir)?;

        // Write to a temp file in the same directory, then atomically rename.
        // This prevents concurrent readers from seeing a partial write and
        // prevents corruption if the process is killed mid-write.
        static CACHE_WRITE_SEQUENCE: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let sequence = CACHE_WRITE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp_path =
            cache_path.with_extension(format!("tmp.{}.{}", std::process::id(), sequence));
        fs::write(&tmp_path, &data)?;
        if let Err(error) = fs::rename(&tmp_path, &cache_path) {
            // Unix atomically replaces the destination. Windows rename does
            // not, so fall back to a remove+rename; a concurrent reader may see
            // a harmless cache miss during this narrow window.
            if cache_path.exists() {
                fs::remove_file(&cache_path)?;
                fs::rename(&tmp_path, &cache_path)?;
            } else {
                let _ = fs::remove_file(&tmp_path);
                return Err(error);
            }
        }

        debug!(
            name = %pkg.name,
            objects = pkg.objects.len(),
            cache = %cache_path.display(),
            "Saved package to cache"
        );

        Ok(())
    }

    pub fn clear(&self) -> Result<(), std::io::Error> {
        if self.cache_dir.exists() {
            fs::remove_dir_all(&self.cache_dir)?;
        }
        Ok(())
    }

    /// Run [`Self::gc`] at most once per process.
    ///
    /// Package loaders call this on their initialization paths; a per-process
    /// guard keeps repeated reloads from rescanning the cache directory.
    ///
    /// **The guard is process-wide, not per cache directory.** The static
    /// `GC_RAN` flag is shared by every `SymbolCache` instance, so the first
    /// caller wins and a second cache rooted at a *different* directory is
    /// never garbage-collected in that process. That is deliberate: production
    /// uses the single [`Self::default_location`] directory, and GC is a
    /// best-effort housekeeping sweep rather than a correctness requirement.
    /// Tests (and anything that really does need a second directory swept)
    /// must call [`Self::gc`] directly.
    pub fn gc_once(&self) {
        static GC_RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if GC_RAN.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        // The callers are on the LSP `initialize` path, and the sweep is a
        // `read_dir` plus a `metadata` per entry over a directory allowed to
        // hold 4 GiB. Nothing waits on the result: a deleted entry is
        // rebuilt on demand, so a sweep that never finishes is harmless.
        let cache_dir = self.cache_dir.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("al-symbol-cache-gc".to_string())
            .spawn(move || gc_directory(&cache_dir, MAX_CACHE_ENTRY_AGE, MAX_CACHE_TOTAL_BYTES))
        {
            debug!(%error, "symbol cache GC: could not spawn the sweep, running it inline");
            self.gc(MAX_CACHE_ENTRY_AGE, MAX_CACHE_TOTAL_BYTES);
        }
    }

    /// Bounded garbage collection for the symbol cache directory.
    ///
    /// Cache entries are keyed by `.app` path hash, so packages that were
    /// removed, moved, or renamed leave orphaned files behind forever without
    /// GC. Two simple bounds keep the directory from growing without limit:
    /// entries whose mtime is older than `max_age` are deleted (`save`
    /// rewrites the entry whenever the package changes, and a reused entry is
    /// re-created cheaply after deletion), and if the surviving entries still
    /// exceed `max_total_bytes` the oldest are deleted until under the cap.
    /// All failures are logged and ignored — GC is strictly best-effort.
    pub fn gc(&self, max_age: Duration, max_total_bytes: u64) {
        gc_directory(&self.cache_dir, max_age, max_total_bytes);
    }

    fn cache_path_for(&self, app_path: &Path) -> PathBuf {
        let filename = app_path
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("unknown");
        let hash = simple_hash(app_path);
        self.cache_dir.join(format!("{filename}.{hash:016x}.cache"))
    }
}

/// Temporary files older than this were left by a killed writer.
const MAX_TMP_FILE_AGE: Duration = Duration::from_secs(60);

fn gc_directory(cache_dir: &Path, max_age: Duration, max_total_bytes: u64) {
    let entries = match fs::read_dir(cache_dir) {
        Ok(entries) => entries,
        Err(error) => {
            debug!(%error, path = %cache_dir.display(), "symbol cache GC: cannot scan directory");
            return;
        }
    };
    let now = SystemTime::now();
    let mut survivors: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        // A temporary file left by a killed writer is swept here rather
        // than on every `save`: each save ran a full directory scan, and
        // a cold start saves once per package from a rayon pool.
        if name.contains(".tmp.") {
            let age = now
                .duration_since(meta.modified().unwrap_or(now))
                .unwrap_or(Duration::ZERO);
            if age > MAX_TMP_FILE_AGE && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
            continue;
        }
        if !name.ends_with(".cache") {
            continue;
        }
        let modified = meta.modified().unwrap_or(now);
        let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
        if age > max_age {
            if fs::remove_file(&path).is_ok() {
                removed += 1;
            }
            continue;
        }
        survivors.push((modified, meta.len(), path));
    }

    let mut total: u64 = survivors.iter().map(|(_, size, _)| size).sum();
    if total > max_total_bytes {
        // Delete oldest-first until under the size cap.
        survivors.sort_unstable_by_key(|(modified, _, _)| *modified);
        for (_, size, path) in &survivors {
            if total <= max_total_bytes {
                break;
            }
            if fs::remove_file(path).is_ok() {
                removed += 1;
                total = total.saturating_sub(*size);
            }
        }
    }
    if removed > 0 {
        debug!(
            removed,
            path = %cache_dir.display(),
            "symbol cache GC: deleted stale entries"
        );
    }
}

fn decode_cache(data: &[u8]) -> Option<(CacheHeader, &[u8])> {
    if data.len() < 4 {
        return None;
    }
    let header_len = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let objects_start = 4usize.checked_add(header_len)?;
    if data.len() < objects_start {
        return None;
    }
    let header: CacheHeader = serde_json::from_slice(&data[4..objects_start]).ok()?;
    let objects_data = &data[objects_start..];
    Some((header, objects_data))
}

/// FNV-1a 64-bit hash of a path for cache file naming.
///
/// Uses a stable algorithm (FNV-1a) whose output is deterministic across Rust
/// versions, unlike `DefaultHasher` which may change with compiler upgrades.
fn simple_hash(path: &Path) -> u64 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x00000100000001b3;
    let mut hash = OFFSET;
    for &b in path.as_os_str().as_encoded_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn write_test_app(dir: &Path, name: &str, symbols: &str) -> PathBuf {
        let manifest = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><Package><App Id="test-id" Name="{}" Publisher="Test" Version="1.0.0.0" /></Package>"#,
            name
        );
        let mut data = Vec::new();
        data.extend_from_slice(b"NAVX");
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&[0u8; 32]);

        let mut zip_buf = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut zip_buf);
            let mut zip = zip::ZipWriter::new(cursor);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("NavxManifest.xml", options).unwrap();
            zip.write_all(manifest.as_bytes()).unwrap();
            zip.start_file("SymbolReference.json", options).unwrap();
            zip.write_all(symbols.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        data.extend_from_slice(&zip_buf);

        let app_path = dir.join(format!("{}.app", name));
        fs::write(&app_path, &data).unwrap();
        app_path
    }

    fn make_test_app(dir: &Path, name: &str) -> (PathBuf, SymbolPackage) {
        let symbols = r#"{"Tables":[{"Id":1,"Name":"TestTable","Fields":[{"Id":1,"Name":"No.","TypeDefinition":{"Name":"Code"}}]}]}"#;
        let app_path = write_test_app(dir, name, symbols);
        let pkg = SymbolPackage {
            internals_visible_to: Vec::new(),
            app_id: "test-id".to_string(),
            name: name.to_string(),
            publisher: "Test".to_string(),
            version: "1.0.0.0".to_string(),
            object_count: 1,
            objects: vec![SymbolEntry {
                kind: ObjectKind::Table,
                id: 1,
                name: "TestTable".to_string(),
                package: name.to_string(),
                fields: vec![FieldSymbol {
                    id: 1,
                    name: "No.".to_string(),
                    type_name: "Code".to_string(),
                    properties: vec![],
                }],
                ..Default::default()
            }],
        };

        (app_path, pkg)
    }

    #[test]
    fn cache_miss_returns_none() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let app_path = dir.path().join("nonexistent.app");

        assert!(cache.load(&app_path).is_none());
    }

    #[test]
    fn save_uses_supplied_fingerprint() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let (app_path, pkg) = make_test_app(dir.path(), "TestPkg");
        let before = fs::metadata(&app_path).unwrap();

        // The file grows while it is parsed.
        let mut file = fs::OpenOptions::new().append(true).open(&app_path).unwrap();
        file.write_all(b"newer").unwrap();
        drop(file);

        cache
            .save_with_fingerprint(&app_path, &before, &pkg)
            .unwrap();
        assert!(cache.load(&app_path).is_none());
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let (app_path, pkg) = make_test_app(dir.path(), "TestPkg");

        cache.save(&app_path, &pkg).unwrap();
        let loaded = cache.load(&app_path).unwrap();

        assert_eq!(loaded.name, "TestPkg");
        assert_eq!(loaded.objects.len(), 1);
        assert_eq!(loaded.objects[0].name, "TestTable");
        assert_eq!(loaded.objects[0].fields.len(), 1);
    }

    fn set_cached_schema(cache: &SymbolCache, path: &Path, version: u32) {
        let cache_path = cache.cache_path_for(path);
        let data = fs::read(&cache_path).unwrap();
        let (mut header, objects) = decode_cache(&data).unwrap();
        header.schema_version = version;
        let json = serde_json::to_vec(&header).unwrap();
        let mut old = (json.len() as u32).to_le_bytes().to_vec();
        old.extend(json);
        old.extend_from_slice(objects);
        fs::write(cache_path, old).unwrap();
    }

    #[test]
    fn cached_member_types_follow_the_exact_enum_package_across_reloads() {
        use crate::index::{package_identity_key, SymbolIndex};

        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let symbols = r#"{
          "Tables":[{"Id":50001,"Name":"Stock","Fields":[
            {"Id":6,"Name":"Code","TypeDefinition":{"Name":"Code"}}
          ]}],
          "TableExtensions":[{"Id":50002,"Name":"Stock Stages","TargetObject":"Stock",
            "Fields":[{"Id":3,"Name":"Stage","TypeDefinition":{
              "Name":"Enum","Subtype":{"ModuleId":"899583B211354640AC3D358959FA589E","Id":50156,"Name":"StageKind"}
            }}],
            "Methods":[{"Name":"Resolve","Parameters":[{"Name":"AllStages","TypeDefinition":{
              "Name":"List","TypeArguments":[{"Name":"Enum","Subtype":{
                "ModuleId":"899583b2-1135-4640-ac3d-358959fa589e","Id":50156,"Name":"StageKind"
              }}]
            }}],"ReturnTypeDefinition":{"Name":"Enum","Subtype":{
              "ModuleId":"899583b2-1135-4640-ac3d-358959fa589e","Id":50156,"Name":"StageKind"
            }}}]
          }]
        }"#;
        let path = write_test_app(dir.path(), "Operations", symbols);
        cache
            .save(&path, &crate::read_app_file(&path).unwrap())
            .unwrap();
        let index = SymbolIndex::new();
        index.add_entries_owned(cache.load(&path).unwrap().objects);
        let view = || {
            index
                .get_composed_cached(ObjectKind::Table, "Stock")
                .unwrap()
        };
        let load_enum = |app_id: &str, namespace: &str| {
            index.add_entries_owned_with_key(
                vec![SymbolEntry {
                    kind: ObjectKind::Enum,
                    id: 50156,
                    name: "StageKind".into(),
                    package: namespace.into(),
                    namespace: namespace.into(),
                    ..Default::default()
                }],
                Some(package_identity_key(app_id, namespace)),
            );
        };
        let owner = "899583b2-1135-4640-ac3d-358959fa589e";
        load_enum("d423947e-b868-4788-8391-abdc7afa812b", "Other");
        assert_eq!(view().all_fields[0].type_name, r#"Enum "StageKind""#);
        for namespace in ["Warehouse", "Warehouse.Receiving"] {
            load_enum(owner, namespace);
            let expected = format!(r#"Enum {namespace}."StageKind""#);
            let composed = view();
            assert_eq!(composed.all_fields[0].type_name, expected);
            assert_eq!(composed.all_fields[1].type_name, "Code");
            let method = &composed.all_methods[0];
            assert_eq!(method.return_type.as_ref(), Some(&expected));
            assert_eq!(
                method.parameters[0].type_name,
                format!("List of [{expected}]")
            );
            index.remove_package_entries(namespace);
        }
        set_cached_schema(&cache, &path, 8);
        assert!(cache.load(&path).is_none());
    }

    #[test]
    fn protected_methods_and_friend_grants_survive_a_warm_load() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let symbols = r#"{
            "InternalsVisibleToModules":[{"AppId":"c18eed3d-478c-416f-867a-7e0824179478","Name":"Carrier","Publisher":"Depot"}],
            "Namespaces":[{"Name":"Accounts","Tables":[{"Id":50131,"Name":"Routes",
                "Methods":[{"Name":"Choose","IsProtected":true},
                    {"Name":"Confirm","Attributes":[{"Name":"Obsolete","Arguments":[{"Value":"Use Choose."}]}]}]}],
                "EnumTypes":[{"Id":50132,"Name":"Status","Values":[
                    {"Name":"Current"},
                    {"Name":"Old","Ordinal":1,"Properties":[{"Name":"ObsoleteState","Value":"Pending"}]}
                ]}]}]
        }"#;
        let path = write_test_app(dir.path(), "Routes", symbols);
        let package = crate::read_app_file(&path).unwrap();
        let grant = &package.internals_visible_to[0];
        assert_eq!(grant.id, "c18eed3d-478c-416f-867a-7e0824179478");
        assert_eq!(
            (grant.name.as_str(), grant.publisher.as_str()),
            ("Carrier", "Depot")
        );
        cache.save(&path, &package).unwrap();
        let warm = cache.load(&path).unwrap();
        assert_eq!(warm.internals_visible_to, package.internals_visible_to);
        let values = &warm
            .objects
            .iter()
            .find(|entry| entry.name == "Status")
            .unwrap()
            .enum_values;
        assert!(!values[0].is_obsolete && values[1].is_obsolete);
        let methods = &warm
            .objects
            .iter()
            .find(|entry| entry.name == "Routes")
            .unwrap()
            .methods;
        assert!(methods[0].is_protected);
        assert!(methods[0].obsolete_attribute().is_none());
        assert!(methods[1].obsolete_attribute().is_some());
        assert!(!methods[0].is_internal && !methods[0].is_local && !methods[1].is_protected);
        set_cached_schema(&cache, &path, 9);
        assert!(cache.load(&path).is_none());
    }

    #[test]
    fn cache_with_lost_internal_visibility_is_rebuilt() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let symbols = r#"{"Codeunits":[{"Id":50111,"Name":"Dispatch","Methods":[
            {"Name":"Hidden","IsInternal":true},{"Name":"Public"}
        ]}]}"#;
        let path = write_test_app(dir.path(), "Dispatch", symbols);
        let mut legacy = crate::read_app_file(&path).unwrap();
        legacy.objects[0].methods[0].is_internal = false;
        cache.save(&path, &legacy).unwrap();
        set_cached_schema(&cache, &path, 5);
        assert!(cache.load(&path).is_none());

        let package = crate::read_app_file(&path).unwrap();
        cache.save(&path, &package).unwrap();
        let loaded = cache.load(&path).unwrap();
        let methods = &loaded.objects[0].methods;
        assert!(methods[0].is_internal && !methods[0].is_local);
        assert!(!methods[1].is_internal);
    }

    #[test]
    fn cache_with_erased_array_shapes_is_rebuilt() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let symbols = r#"{"Tables":[{"Id":50111,"Name":"Requests","Methods":[
            {"Name":"Codes","ReturnTypeDefinition":{"Name":"Code[20]","ArrayDimensions":[5]}}
        ]}]}"#;
        let path = write_test_app(dir.path(), "Dispatch", symbols);
        let mut legacy = crate::read_app_file(&path).unwrap();
        legacy.objects[0].methods[0].return_type = Some("Code[20]".into());
        cache.save(&path, &legacy).unwrap();

        set_cached_schema(&cache, &path, 4);
        assert!(cache.load(&path).is_none());

        let package = crate::read_app_file(&path).unwrap();
        cache.save(&path, &package).unwrap();
        let loaded = cache.load(&path).unwrap();
        assert_eq!(
            loaded.objects[0].methods[0].return_type.as_deref(),
            Some("array[5] of Code[20]")
        );
    }

    #[test]
    fn a_cached_package_counts_only_declared_objects() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let (app_path, mut pkg) = make_test_app(dir.path(), "SyntheticPkg");
        pkg.objects.push(SymbolEntry {
            kind: ObjectKind::Enum,
            id: -1,
            name: "Status".to_string(),
            package: "SyntheticPkg".to_string(),
            synthetic: true,
            ..Default::default()
        });

        cache.save(&app_path, &pkg).unwrap();
        let loaded = cache.load(&app_path).unwrap();

        assert_eq!(loaded.objects.len(), 2);
        assert_eq!(loaded.object_count, 1);
    }

    #[test]
    fn stale_cache_returns_none() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let (app_path, pkg) = make_test_app(dir.path(), "StalePkg");

        cache.save(&app_path, &pkg).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(50));
        fs::write(&app_path, b"NAVX modified content").unwrap();

        assert!(cache.load(&app_path).is_none());
    }

    #[test]
    fn clear_removes_cache() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let (app_path, pkg) = make_test_app(dir.path(), "ClearPkg");

        cache.save(&app_path, &pkg).unwrap();
        assert!(cache.load(&app_path).is_some());

        cache.clear().unwrap();
        assert!(cache.load(&app_path).is_none());
    }

    #[test]
    fn corrupt_cache_returns_none() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let (app_path, pkg) = make_test_app(dir.path(), "CorruptPkg");

        cache.save(&app_path, &pkg).unwrap();

        let cache_path = cache.cache_path_for(&app_path);
        fs::write(&cache_path, b"corrupted data").unwrap();

        assert!(cache.load(&app_path).is_none());
    }

    #[test]
    fn oversized_sparse_cache_is_rejected_without_reading_it() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let (app_path, pkg) = make_test_app(dir.path(), "HugeCachePkg");
        cache.save(&app_path, &pkg).unwrap();

        let cache_path = cache.cache_path_for(&app_path);
        fs::OpenOptions::new()
            .write(true)
            .open(&cache_path)
            .unwrap()
            .set_len(MAX_CACHE_FILE_BYTES + 1)
            .unwrap();

        assert!(cache.load(&app_path).is_none());
    }

    #[test]
    fn concurrent_saves_use_independent_temp_files() {
        let dir = TempDir::new().unwrap();
        let cache = std::sync::Arc::new(SymbolCache::at(dir.path().join("cache")));
        let (app_path, pkg) = make_test_app(dir.path(), "ConcurrentPkg");
        let pkg = std::sync::Arc::new(pkg);
        let mut threads = Vec::new();
        for _ in 0..8 {
            let cache = cache.clone();
            let app_path = app_path.clone();
            let pkg = pkg.clone();
            threads.push(std::thread::spawn(move || cache.save(&app_path, &pkg)));
        }
        for thread in threads {
            thread.join().unwrap().unwrap();
        }

        assert!(cache.load(&app_path).is_some());
        let leftovers: Vec<_> = fs::read_dir(&cache.cache_dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }

    #[test]
    fn gc_removes_aged_entries_and_enforces_size_cap() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let (old_app, old_pkg) = make_test_app(dir.path(), "OldPkg");
        let (new_app, new_pkg) = make_test_app(dir.path(), "NewPkg");
        cache.save(&old_app, &old_pkg).unwrap();
        cache.save(&new_app, &new_pkg).unwrap();

        // Age the first entry far past the cutoff.
        let old_entry = cache.cache_path_for(&old_app);
        let stale = SystemTime::now() - Duration::from_secs(90 * 24 * 60 * 60);
        let file = fs::OpenOptions::new().write(true).open(&old_entry).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(stale))
            .unwrap();
        drop(file);

        cache.gc(Duration::from_secs(30 * 24 * 60 * 60), u64::MAX);
        assert!(cache.load(&old_app).is_none(), "aged entry must be deleted");
        assert!(cache.load(&new_app).is_some(), "fresh entry must survive");

        // A zero-byte size cap forces the remaining entry out too.
        cache.gc(Duration::from_secs(30 * 24 * 60 * 60), 0);
        assert!(
            cache.load(&new_app).is_none(),
            "entries beyond the size cap must be deleted oldest-first"
        );
    }

    /// A cold start saves one entry per package from a rayon pool, and each
    /// save used to scan the whole cache directory for temporary files. The
    /// sweep belongs to the once-per-process GC instead.
    #[test]
    fn stale_temporary_files_are_swept_by_gc_not_by_every_save() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let (app, pkg) = make_test_app(dir.path(), "Pkg");
        cache.save(&app, &pkg).unwrap();

        let stale_tmp = cache.cache_dir.join("Other.app.0123.cache.tmp.1.1");
        fs::write(&stale_tmp, b"partial").unwrap();
        let long_ago = SystemTime::now() - Duration::from_secs(600);
        let file = fs::OpenOptions::new().write(true).open(&stale_tmp).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(long_ago))
            .unwrap();
        drop(file);

        cache.save(&app, &pkg).unwrap();
        assert!(
            stale_tmp.exists(),
            "save must not scan the directory for temporary files"
        );

        cache.gc(Duration::from_secs(30 * 24 * 60 * 60), u64::MAX);
        assert!(!stale_tmp.exists(), "GC must sweep stale temporary files");
        assert!(
            cache.load(&app).is_some(),
            "a live entry survives the sweep"
        );
    }

    #[test]
    fn multiple_packages_cached_independently() {
        let dir = TempDir::new().unwrap();
        let cache = SymbolCache::at(dir.path().join("cache"));
        let (app1, pkg1) = make_test_app(dir.path(), "Pkg1");
        let (app2, pkg2) = make_test_app(dir.path(), "Pkg2");

        cache.save(&app1, &pkg1).unwrap();
        cache.save(&app2, &pkg2).unwrap();

        let loaded1 = cache.load(&app1).unwrap();
        let loaded2 = cache.load(&app2).unwrap();

        assert_eq!(loaded1.name, "Pkg1");
        assert_eq!(loaded2.name, "Pkg2");
    }
}
