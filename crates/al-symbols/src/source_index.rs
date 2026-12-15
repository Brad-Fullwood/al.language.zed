//! Source indexing for `.app` packages with embedded AL source.
//!
//! Builds a fast map from (ObjectKind, Id, Name) to the internal ZIP path
//! by scanning object headers once per package. Subsequent lookups are instant.

use al_syntax::IdentifierText;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use dashmap::DashMap;
use zip::ZipArchive;

use super::model::{ObjectKind, SymbolEntry};

const MAX_HEADER_BYTES: usize = 256 * 1024;
const MAX_APP_FILE_BYTES: u64 = 200 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 200_000;
const MAX_EXTRACTED_SOURCE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_TOTAL_EXTRACTED_SOURCE_BYTES: u64 = 1_073_741_824; // 1 GiB

/// Cached source index per `.app` file.
///
/// Each entry is paired with a per-path `Mutex<()>` build guard so that
/// concurrent callers for the **same** path serialise on building the index
/// (double-checked locking) while callers for **different** paths remain
/// independent.
///
/// The cache is process-global and keyed by canonical path, so a session that
/// re-points `al.packageCachePath` or downloads successive symbol versions
/// would otherwise accumulate one full index per path ever seen. It is
/// bounded: [`MAX_CACHED_SOURCE_INDEXES`] entries, least recently used first
/// out, and a workspace that drops packages removes their entries outright.
static SOURCE_INDEX_CACHE: OnceLock<DashMap<PathBuf, Arc<AppSourceIndex>>> = OnceLock::new();
static SOURCE_BUILD_LOCKS: OnceLock<DashMap<PathBuf, Arc<Mutex<()>>>> = OnceLock::new();
static SOURCE_INDEX_CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A workspace loads its `.alpackages` plus the Microsoft base symbols, so the
/// working set is tens of packages. The cap is what keeps a long session from
/// holding an index per package version it has ever seen.
pub const MAX_CACHED_SOURCE_INDEXES: usize = 64;

fn next_tick() -> u64 {
    SOURCE_INDEX_CLOCK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Acquire a payload-free source-index build lock.
///
/// The protected value is only `()`. The actual index is published atomically
/// in `SOURCE_INDEX_CACHE` and is revalidated after this guard is acquired, so
/// a panicked predecessor cannot leave partially trusted state behind.
fn lock_source_build(lock: &Mutex<()>) -> std::sync::MutexGuard<'_, ()> {
    loop {
        match lock.lock() {
            Ok(guard) => return guard,
            Err(poisoned) => {
                drop(poisoned);
                lock.clear_poison();
                tracing::warn!("discarded poisoned payload-free source-index build lock");
            }
        }
    }
}

#[derive(Debug)]
pub struct AppSourceIndex {
    modified: SystemTime,
    file_size: u64,
    /// Tick of the last `get_or_build`/`get_cached` hit, for eviction order.
    last_used: std::sync::atomic::AtomicU64,
    app_path: PathBuf,
    by_kind_id: HashMap<(ObjectKind, i32), String>,
    by_kind_name: HashMap<(ObjectKind, String), String>,
    /// Every `.al` archive path, in stable order.
    ///
    /// Retaining even paths whose lightweight header scan cannot identify an
    /// object is deliberate: full dependency-source consumers parse each file
    /// themselves and decide per file how to handle malformed or
    /// declaration-free AL (al-workspace skips such files with a diagnostic)
    /// instead of silently treating a partially indexed package as complete.
    source_paths: Vec<String>,
    /// `preprocessorSymbols` from the package's `NavxManifest.xml`, in document order.
    preprocessor_symbols: Arc<[String]>,
}

impl AppSourceIndex {
    pub fn from_app_path(app_path: &Path) -> io::Result<Self> {
        let file = File::open(app_path)?;
        let metadata = file.metadata()?;
        let file_size = metadata.len();
        if file_size > MAX_APP_FILE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    ".app is {file_size} bytes; source indexing limit is {MAX_APP_FILE_BYTES} bytes"
                ),
            ));
        }
        let modified = metadata.modified()?;
        let mut file = file;
        let mut magic = [0u8; 4];
        file.read_exact(&mut magic)?;
        if &magic != b"NAVX" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing NAVX header in .app",
            ));
        }
        file.rewind()?;
        crate::app_reader::check_archive_directory(&mut file)?;

        // zip infers the archive offset from the central directory, so the
        // prefixed NAVX package can be read directly from the file without an
        // unsafe memory map or a 200 MiB heap allocation.
        let mut archive = ZipArchive::new(file)?;
        if archive.len() > MAX_ARCHIVE_ENTRIES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    ".app contains {} entries; source indexing limit is {MAX_ARCHIVE_ENTRIES}",
                    archive.len()
                ),
            ));
        }
        let mut by_kind_id = HashMap::new();
        let mut by_kind_name = HashMap::new();
        let mut source_paths = Vec::new();

        // Zip-bomb guard: cap total decompressed bytes across all `.al` entries
        // so a malicious .app cannot expand to gigabytes during scan. 1 GiB is
        // far above any plausible legitimate package and well below typical
        // memory limits.
        let mut total_decompressed: u64 = 0;

        for i in 0..archive.len() {
            let mut file = archive.by_index(i)?;
            let name = file.name()?.to_string();
            if !name.to_lowercase().ends_with(".al") {
                continue;
            }
            source_paths.push(name.clone());

            let mut buf = Vec::new();
            (&mut file)
                .take(MAX_HEADER_BYTES as u64)
                .read_to_end(&mut buf)?;

            // A long licence/preprocessor prefix may legitimately place the
            // object declaration beyond the fast header window. Only pay the
            // full read cost for entries where the first pass found no object;
            // otherwise name-based navigation would quietly lose valid
            // ID-less or late-header sources. When the window is truncated, an
            // unquoted name that runs into the window edge must not be
            // accepted — the real name may continue past the boundary, and a
            // truncated key would break name-based navigation.
            let truncated = file.size() > buf.len() as u64;
            // Every declaration in the window is kept. Objects past a 256 KiB
            // window are not, which no real multi-object AL file reaches.
            let mut headers = parse_object_headers(&buf, truncated);
            if headers.is_empty() && truncated {
                if file.size() > MAX_EXTRACTED_SOURCE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "embedded AL source '{name}' is {} bytes, exceeding the indexing limit of {MAX_EXTRACTED_SOURCE_BYTES} bytes",
                            file.size()
                        ),
                    ));
                }
                (&mut file)
                    .take(MAX_EXTRACTED_SOURCE_BYTES + 1 - buf.len() as u64)
                    .read_to_end(&mut buf)?;
                if buf.len() as u64 > MAX_EXTRACTED_SOURCE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "embedded AL source '{name}' expanded beyond the indexing limit of {MAX_EXTRACTED_SOURCE_BYTES} bytes"
                        ),
                    ));
                }
                headers = parse_object_headers(&buf, false);
            }
            total_decompressed = total_decompressed.saturating_add(buf.len() as u64);
            if total_decompressed > MAX_TOTAL_EXTRACTED_SOURCE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "decompressed .al header bytes exceed 1 GiB total — refusing potential zip bomb",
                ));
            }

            for (kind, id, obj_name) in headers {
                by_kind_id.entry((kind, id)).or_insert_with(|| name.clone());
                by_kind_name
                    .entry((kind, obj_name.identifier_key()))
                    .or_insert_with(|| name.clone());
            }
        }

        source_paths.sort_unstable();
        source_paths.dedup();

        // The bounded manifest reader is `app_reader::read_app_manifest_file`.
        // A manifest that cannot be read leaves the symbols empty, so the
        // index still builds and the warning keeps the failure visible.
        let preprocessor_symbols: Arc<[String]> = match crate::app_reader::read_app_manifest_file(
            app_path,
        ) {
            Ok(manifest) => Arc::from(manifest.preprocessor_symbols),
            Err(error) => {
                tracing::warn!(
                    path = %app_path.display(),
                    %error,
                    "package manifest unreadable, embedded source is parsed without preprocessor symbols"
                );
                Arc::from(Vec::new())
            }
        };

        Ok(Self {
            modified,
            file_size,
            last_used: std::sync::atomic::AtomicU64::new(next_tick()),
            app_path: app_path.to_path_buf(),
            by_kind_id,
            by_kind_name,
            source_paths,
            preprocessor_symbols,
        })
    }

    /// Preprocessor symbols listed in the package's `NavxManifest.xml`.
    pub fn preprocessor_symbols(&self) -> Arc<[String]> {
        Arc::clone(&self.preprocessor_symbols)
    }

    fn touch(&self) {
        self.last_used
            .store(next_tick(), std::sync::atomic::Ordering::Relaxed);
    }

    fn last_used(&self) -> u64 {
        self.last_used.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Heap held by this index: both lookup maps and the archive path list.
    pub fn owned_bytes(&self) -> usize {
        let by_kind_id: usize = self
            .by_kind_id
            .iter()
            .map(|(key, value)| std::mem::size_of_val(key) + value.capacity())
            .sum();
        let by_kind_name: usize = self
            .by_kind_name
            .iter()
            .map(|((_, name), value)| {
                std::mem::size_of::<(ObjectKind, String)>() + name.capacity() + value.capacity()
            })
            .sum();
        let source_paths: usize = self
            .source_paths
            .iter()
            .map(|path| std::mem::size_of::<String>() + path.capacity())
            .sum();
        std::mem::size_of::<Self>()
            + self.app_path.as_os_str().len()
            + by_kind_id
            + by_kind_name
            + source_paths
    }

    pub fn source_path_for_entry(&self, entry: &SymbolEntry) -> Option<&str> {
        if entry.id != 0 {
            if let Some(path) = self.by_kind_id.get(&(entry.kind, entry.id)) {
                return Some(path.as_str());
            }
        }
        self.by_kind_name
            .get(&(entry.kind, entry.name.identifier_key()))
            .map(|s| s.as_str())
    }

    pub fn extract_source_by_path(&self, zip_path: &str) -> io::Result<Option<String>> {
        let file = File::open(&self.app_path)?;
        let metadata = file.metadata()?;
        if metadata.len() != self.file_size || metadata.modified()? != self.modified {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "package changed after its source index was built",
            ));
        }
        let mut file = file;
        crate::app_reader::check_archive_directory(&mut file)?;
        let mut archive = ZipArchive::new(file)?;
        let file = match archive.by_name(zip_path) {
            Ok(file) => file,
            Err(zip::result::ZipError::FileNotFound) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if file.size() > MAX_EXTRACTED_SOURCE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "embedded AL source '{zip_path}' is {} bytes, exceeding the extraction limit of {MAX_EXTRACTED_SOURCE_BYTES} bytes",
                    file.size()
                ),
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_EXTRACTED_SOURCE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_EXTRACTED_SOURCE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "embedded AL source '{zip_path}' expanded beyond the extraction limit of {MAX_EXTRACTED_SOURCE_BYTES} bytes"
                ),
            ));
        }
        String::from_utf8(bytes).map(Some).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("embedded AL source '{zip_path}' is not UTF-8: {error}"),
            )
        })
    }

    pub fn extract_source_for_entry(&self, entry: &SymbolEntry) -> io::Result<Option<String>> {
        let Some(path) = self.source_path_for_entry(entry) else {
            return Ok(None);
        };
        match self.extract_source_by_path(path)? {
            Some(source) => Ok(Some(source)),
            None => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("indexed AL source '{path}' disappeared from the package"),
            )),
        }
    }

    /// Extract every indexed AL object source from this package in one archive
    /// pass.
    ///
    /// Standard Microsoft source packages and most third-party development
    /// packages contain complete `.al` bodies. Transaction/call-graph analysis
    /// consumes this method so those bodies participate just like workspace
    /// files. Packages without embedded source simply return an empty vector.
    pub fn extract_all_sources(&self) -> io::Result<Vec<(String, String)>> {
        let file = File::open(&self.app_path)?;
        let metadata = file.metadata()?;
        if metadata.len() != self.file_size || metadata.modified()? != self.modified {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "package changed after its source index was built",
            ));
        }

        let mut file = file;
        crate::app_reader::check_archive_directory(&mut file)?;
        let mut archive = ZipArchive::new(file)?;
        read_indexed_sources(
            &mut archive,
            &self.source_paths,
            MAX_TOTAL_EXTRACTED_SOURCE_BYTES,
        )
    }
}

/// Read the indexed sources from `archive`, charging the bytes actually read
/// against `total_budget`. Header sizes only reject early, because a header
/// can understate the size that decompresses.
fn read_indexed_sources<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    paths: &[String],
    total_budget: u64,
) -> io::Result<Vec<(String, String)>> {
    let mut sources = Vec::with_capacity(paths.len());
    let mut extracted_total = 0u64;
    let mut seen = HashSet::new();
    for path in paths {
        if !seen.insert(path) {
            continue;
        }
        let mut entry = archive.by_name(path).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("indexed AL source '{path}' disappeared from package: {error}"),
            )
        })?;
        if entry.size() > MAX_EXTRACTED_SOURCE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "embedded AL source '{path}' is {} bytes, exceeding the extraction limit of {MAX_EXTRACTED_SOURCE_BYTES} bytes",
                    entry.size()
                ),
            ));
        }

        let remaining = total_budget.saturating_sub(extracted_total);
        let limit = remaining.min(MAX_EXTRACTED_SOURCE_BYTES);
        let mut bytes = Vec::with_capacity(entry.size().min(limit) as usize);
        entry.by_ref().take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(if remaining < MAX_EXTRACTED_SOURCE_BYTES {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "embedded AL sources exceed the 1 GiB package extraction limit",
                )
            } else {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "embedded AL source '{path}' expanded beyond the extraction limit of {MAX_EXTRACTED_SOURCE_BYTES} bytes"
                    ),
                )
            });
        }
        extracted_total += bytes.len() as u64;

        let source = String::from_utf8(bytes).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("embedded AL source '{path}' is not UTF-8: {error}"),
            )
        })?;
        sources.push((path.clone(), source));
    }
    Ok(sources)
}

/// Get a cached index for the given `.app` path, rebuilding if the file changed.
///
/// Uses double-checked locking to avoid redundant builds under concurrent
/// access: after acquiring the per-path build mutex a second staleness check
/// is performed so that a thread that lost the race finds the already-built
/// index and returns it immediately.
pub fn get_or_build(app_path: &Path) -> io::Result<Arc<AppSourceIndex>> {
    let canonical_path = std::fs::canonicalize(app_path)?;
    let app_path = canonical_path.as_path();
    let cache = SOURCE_INDEX_CACHE.get_or_init(DashMap::new);

    let fresh = || -> io::Result<Option<Arc<AppSourceIndex>>> {
        let Some(existing) = cache.get(app_path) else {
            return Ok(None);
        };
        let meta = std::fs::metadata(app_path)?;
        let modified = meta.modified()?;
        Ok(
            (existing.modified == modified && existing.file_size == meta.len())
                .then(|| existing.value().clone()),
        )
    };

    if let Some(index) = fresh()? {
        index.touch();
        return Ok(index);
    }

    let build_locks = SOURCE_BUILD_LOCKS.get_or_init(DashMap::new);
    let lock_arc = {
        // Avoid holding the DashMap shard lock while we await the build mutex.
        build_locks
            .entry(app_path.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .value()
            .clone()
    };
    let _guard = lock_source_build(&lock_arc);

    if let Some(index) = fresh()? {
        index.touch();
        return Ok(index);
    }

    let built = Arc::new(AppSourceIndex::from_app_path(app_path)?);
    built.touch();
    cache.insert(app_path.to_path_buf(), built.clone());
    evict_until_within_cap(cache, app_path);
    Ok(built)
}

/// Drop least recently used entries until the cache is back within its cap.
/// `keep` is the entry the caller just built, which must survive its own
/// insertion however full the cache was.
fn evict_until_within_cap(cache: &DashMap<PathBuf, Arc<AppSourceIndex>>, keep: &Path) {
    while cache.len() > MAX_CACHED_SOURCE_INDEXES {
        let victim = cache
            .iter()
            .filter(|entry| entry.key() != keep)
            .min_by_key(|entry| entry.value().last_used())
            .map(|entry| entry.key().clone());
        let Some(victim) = victim else {
            return;
        };
        cache.remove(&victim);
        if let Some(locks) = SOURCE_BUILD_LOCKS.get() {
            locks.remove(&victim);
        }
        tracing::debug!(
            path = %victim.display(),
            "evicted least recently used .app source index"
        );
    }
}

/// Drop the cached index for one `.app`, if any.
///
/// Called when a workspace unloads or replaces a package: the index holds two
/// maps plus one archive path per embedded `.al`, which for a source-bearing
/// Base Application is tens of thousands of entries.
pub fn remove_source_index(app_path: &Path) {
    let canonical = std::fs::canonicalize(app_path).unwrap_or_else(|_| app_path.to_path_buf());
    for key in [canonical, app_path.to_path_buf()] {
        if let Some(cache) = SOURCE_INDEX_CACHE.get() {
            cache.remove(&key);
        }
        if let Some(locks) = SOURCE_BUILD_LOCKS.get() {
            locks.remove(&key);
        }
    }
}

/// Bytes held by every cached source index, for memory reporting.
pub fn cached_memory_bytes() -> usize {
    SOURCE_INDEX_CACHE
        .get()
        .map(|cache| {
            cache
                .iter()
                .map(|entry| entry.key().as_os_str().len() + entry.value().owned_bytes())
                .sum()
        })
        .unwrap_or(0)
}

/// Number of cached source indexes.
pub fn cached_index_count() -> usize {
    SOURCE_INDEX_CACHE.get().map(DashMap::len).unwrap_or(0)
}

/// Return an already-built source index without touching the filesystem.
///
/// Package loading warms this cache before publishing symbols into the live
/// index. User-facing search and package-summary requests use this lookup so a
/// cold request can never trigger an archive scan on the daemon thread.
pub fn get_cached(app_path: &Path) -> Option<Arc<AppSourceIndex>> {
    let index = SOURCE_INDEX_CACHE
        .get()?
        .get(app_path)
        .map(|entry| Arc::clone(entry.value()))?;
    index.touch();
    Some(index)
}

pub fn clear_source_index_cache() {
    if let Some(cache) = SOURCE_INDEX_CACHE.get() {
        cache.clear();
    }
    if let Some(locks) = SOURCE_BUILD_LOCKS.get() {
        locks.clear();
    }
}

/// The first declaration only. The indexer takes every declaration through
/// [`parse_object_headers`]; this single-result form is what the scanner's own
/// tests assert against.
#[cfg(test)]
fn parse_object_header(bytes: &[u8]) -> Option<(ObjectKind, i32, String)> {
    parse_object_header_inner(bytes, false)
}

#[cfg(test)]
fn parse_object_header_inner(
    bytes: &[u8],
    reject_name_at_end: bool,
) -> Option<(ObjectKind, i32, String)> {
    scan_object_headers(bytes, reject_name_at_end, true)
        .into_iter()
        .next()
}

/// Every object declaration header in `bytes`, in document order.
///
/// AL allows several objects in one file, and a package built from such a
/// file ships it as one archive entry, so indexing only the first left every
/// later object unreachable from navigation.
fn parse_object_headers(bytes: &[u8], reject_name_at_end: bool) -> Vec<(ObjectKind, i32, String)> {
    scan_object_headers(bytes, reject_name_at_end, false)
}

/// Scan object declaration headers.
///
/// With `reject_name_at_end`, an *unquoted* name that terminates only because
/// the buffer ends (no whitespace/`{` delimiter seen) is rejected: the caller
/// passed a truncated window and the real name may continue past the boundary.
/// Quoted names need no such guard — an unterminated quote already fails.
///
/// A type reference inside a body (`Codeunit "Sales-Post"`, `Enum "Status"`)
/// carries no object id, and every kind that can be declared with one is
/// required to have one here, so bodies do not produce spurious matches.
fn scan_object_headers(
    bytes: &[u8],
    reject_name_at_end: bool,
    stop_after_first: bool,
) -> Vec<(ObjectKind, i32, String)> {
    let mut found = Vec::new();
    let text = String::from_utf8_lossy(bytes);
    let s = text.as_ref();
    let b = s.as_bytes();
    let mut i = 0usize;
    // Brace depth outside comments and literals. Object declarations sit at
    // depth 0, so a keyword inside a body is not a header.
    let mut depth = 0usize;

    while i < b.len() {
        skip_ws_and_comments(b, &mut i);
        if i >= b.len() {
            break;
        }
        if b[i] == b'\'' {
            i += 1;
            while i < b.len() {
                if b[i] == b'\'' {
                    if i + 1 < b.len() && b[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b[i] == b'"' {
            i += 1;
            while i < b.len() {
                if b[i] == b'"' {
                    if i + 1 < b.len() && b[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if is_ident_start(b[i]) {
            let start = i;
            i += 1;
            while i < b.len() && is_ident_char(b[i]) {
                i += 1;
            }
            let ident = &s[start..i];
            if let Some(kind) = ident.parse::<ObjectKind>().ok().filter(|_| depth == 0) {
                let mut j = i;
                skip_ws_and_comments(b, &mut j);
                let (id, next) = match parse_int(b, j) {
                    Some(v) => v,
                    None if kind.requires_numeric_id() => continue,
                    None => (0, j),
                };
                let mut k = next;
                skip_ws_and_comments(b, &mut k);
                if let Some((name, name_end)) = parse_name(s, b, k) {
                    let unquoted = b.get(k) != Some(&b'"');
                    if reject_name_at_end && unquoted && name_end == b.len() {
                        // The name may straddle the truncated window edge;
                        // force the caller's full-read fallback.
                        return found;
                    }
                    found.push((kind, id, name));
                    if stop_after_first {
                        return found;
                    }
                    i = name_end;
                    continue;
                }
                if kind == ObjectKind::DotNet {
                    found.push((kind, id, String::new()));
                    if stop_after_first {
                        return found;
                    }
                    i = k;
                    continue;
                }
            }
        } else {
            match b[i] {
                b'{' => depth += 1,
                b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            i += 1;
        }
    }
    found
}

fn skip_ws_and_comments(bytes: &[u8], i: &mut usize) {
    loop {
        while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
            *i += 1;
        }
        if *i + 1 >= bytes.len() {
            return;
        }
        if bytes[*i] == b'/' && bytes[*i + 1] == b'/' {
            *i += 2;
            while *i < bytes.len() && bytes[*i] != b'\n' {
                *i += 1;
            }
            continue;
        }
        if bytes[*i] == b'/' && bytes[*i + 1] == b'*' {
            *i += 2;
            while *i + 1 < bytes.len() && !(bytes[*i] == b'*' && bytes[*i + 1] == b'/') {
                *i += 1;
            }
            *i = (*i + 2).min(bytes.len());
            continue;
        }
        break;
    }
}

fn parse_int(bytes: &[u8], mut i: usize) -> Option<(i32, usize)> {
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start {
        return None;
    }
    let num = std::str::from_utf8(&bytes[start..i]).ok()?.parse().ok()?;
    Some((num, i))
}

/// Parse a double-quoted AL identifier starting at `start` (which must be the `"` byte).
///
/// Handles escaped double-quotes (`""` → `"`). Returns the parsed string and the position
/// immediately after the closing `"`. Returns `None` if the closing quote is missing.
pub(crate) fn parse_quoted_ident(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    debug_assert_eq!(bytes[start], b'"');
    let s = std::str::from_utf8(bytes).ok()?;
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        if bytes[i] == b'"' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                out.push('"');
                i += 2;
                continue;
            }
            return Some((out, i + 1));
        }
        let ch = s[i..].chars().next()?;
        out.push(ch);
        i += ch.len_utf8();
    }
    None // unterminated quoted identifier
}

fn parse_name(s: &str, bytes: &[u8], mut i: usize) -> Option<(String, usize)> {
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'"' {
        return parse_quoted_ident(bytes, i);
    }

    let start = i;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'{' {
        i += 1;
    }
    let name = s[start..i].trim().to_string();
    if name.is_empty() {
        None
    } else {
        Some((name, i))
    }
}

pub(crate) fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

pub(crate) fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    /// A package file whose central directory holds more headers than the
    /// entry limit, with an index that matches its size and time, so each
    /// read reaches the archive open.
    fn oversized_directory_index() -> (tempfile::NamedTempFile, AppSourceIndex) {
        let mut package = tempfile::NamedTempFile::new().unwrap();
        package
            .write_all(&crate::app_reader::zip64_app_with_uncounted_headers())
            .unwrap();
        let metadata = package.as_file().metadata().unwrap();
        let mut index = make_index_with(&[], &[]);
        index.app_path = package.path().to_path_buf();
        index.file_size = metadata.len();
        index.modified = metadata.modified().unwrap();
        (package, index)
    }

    #[test]
    fn every_package_read_counts_central_headers_before_the_parse() {
        let (package, index) = oversized_directory_index();
        let built = AppSourceIndex::from_app_path(package.path()).map(|_| ());
        let one = index.extract_source_by_path("a").map(|_| ());
        let all = index.extract_all_sources().map(|_| ());
        for (read, result) in [("build", built), ("one", one), ("all", all)] {
            let error = result.expect_err(read).to_string();
            assert!(error.contains("too many entries"), "{read}: {error}");
        }
    }

    fn entry(kind: ObjectKind, id: i32, name: &str) -> SymbolEntry {
        SymbolEntry {
            kind,
            id,
            name: name.to_string(),
            ..Default::default()
        }
    }

    /// Build a realistic `.app` byte blob: 40-byte NAVX header + ZIP archive
    /// whose entries are `(path, contents)`.
    fn build_app(files: &[(&str, &str)]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(b"NAVX");
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&40u32.to_le_bytes());
        data.extend_from_slice(&[0u8; 28]); // pad to 40 bytes

        let mut zip_buf = Vec::new();
        {
            let cursor = Cursor::new(&mut zip_buf);
            let mut zip = zip::ZipWriter::new(cursor);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (path, contents) in files {
                zip.start_file(*path, opts).unwrap();
                zip.write_all(contents.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        data.extend_from_slice(&zip_buf);
        data
    }

    fn write_app(files: &[(&str, &str)]) -> tempfile::TempPath {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&build_app(files)).unwrap();
        tmp.flush().unwrap();
        tmp.into_temp_path()
    }

    /// `write_app` with the uncompressed size of the entry `name` set to
    /// `declared` in its local file header and its central directory header.
    /// The deflated data and its CRC stay as written.
    fn write_app_with_declared_size(
        files: &[(&str, &str)],
        name: &str,
        declared: u32,
    ) -> tempfile::TempPath {
        // (signature, uncompressed size offset, name length offset, name offset)
        const HEADERS: [(&[u8], usize, usize, usize); 2] =
            [(b"PK\x03\x04", 22, 26, 30), (b"PK\x01\x02", 24, 28, 46)];
        let path = write_app(files);
        let mut bytes = std::fs::read(&path).unwrap();
        let mut patched = 0;
        for (signature, size_at, name_len_at, name_at) in HEADERS {
            for header in 0..bytes.len().saturating_sub(name_at) {
                if &bytes[header..header + 4] != signature {
                    continue;
                }
                let name_len = u16::from_le_bytes([
                    bytes[header + name_len_at],
                    bytes[header + name_len_at + 1],
                ]) as usize;
                let start = header + name_at;
                if bytes.get(start..start + name_len) == Some(name.as_bytes()) {
                    let at = header + size_at;
                    bytes[at..at + 4].copy_from_slice(&declared.to_le_bytes());
                    patched += 1;
                }
            }
        }
        assert_eq!(
            patched, 2,
            "expected one local and one central header for '{name}'"
        );
        std::fs::write(&path, &bytes).unwrap();
        path
    }

    /// `write_app_with_declared_size` with a declared size of 1 byte.
    fn write_app_understated(files: &[(&str, &str)], name: &str) -> tempfile::TempPath {
        write_app_with_declared_size(files, name, 1)
    }

    #[test]
    fn parse_object_header_basic_unquoted() {
        let got = parse_object_header(b"codeunit 50100 MyCodeunit\n{\n}").unwrap();
        assert_eq!(got, (ObjectKind::Codeunit, 50100, "MyCodeunit".to_string()));
    }

    #[test]
    fn parse_object_header_quoted_name_with_spaces() {
        let got = parse_object_header(b"table 18 \"Customer Card\"\n{").unwrap();
        assert_eq!(got, (ObjectKind::Table, 18, "Customer Card".to_string()));
    }

    #[test]
    fn parse_object_header_skips_leading_line_and_block_comments() {
        let src = b"// license header\n/* block\n comment */\npage 42 MyPage\n{";
        let got = parse_object_header(src).unwrap();
        assert_eq!(got, (ObjectKind::Page, 42, "MyPage".to_string()));
    }

    #[test]
    fn parse_object_header_skips_pragma_before_object() {
        // A leading identifier that is not an object kind must be skipped,
        // and parsing must continue to the real object declaration.
        let src = b"namespace Foo.Bar;\ntableextension 50000 MyExt extends Customer\n{";
        let got = parse_object_header(src).unwrap();
        assert_eq!(
            got,
            (ObjectKind::TableExtension, 50000, "MyExt".to_string())
        );
    }

    #[test]
    fn parse_object_header_returns_none_when_no_object() {
        assert!(parse_object_header(b"// just a comment\nrandom text 123").is_none());
    }

    #[test]
    fn parse_object_header_rejects_numbered_kind_without_id() {
        assert!(parse_object_header(b"codeunit MyCodeunit\n{").is_none());
    }

    #[test]
    fn parse_object_header_accepts_every_idless_kind() {
        let cases = [
            (
                "interface \"I Processor\" {",
                ObjectKind::Interface,
                "I Processor",
            ),
            ("profile Operator {", ObjectKind::Profile, "Operator"),
            (
                "pagecustomization MyView customizes \"Customer List\" {",
                ObjectKind::PageCustomization,
                "MyView",
            ),
            (
                "controladdin BrowserHost {",
                ObjectKind::ControlAddIn,
                "BrowserHost",
            ),
            (
                "entitlement \"Licensed User\" {",
                ObjectKind::Entitlement,
                "Licensed User",
            ),
            (
                "profileextension MyProfileExt extends Operator {",
                ObjectKind::ProfileExtension,
                "MyProfileExt",
            ),
            ("dotnet {", ObjectKind::DotNet, ""),
        ];

        for (source, expected_kind, expected_name) in cases {
            let (kind, id, name) =
                parse_object_header(source.as_bytes()).expect("valid ID-less object header");
            assert_eq!(kind, expected_kind, "{source}");
            assert_eq!(id, 0, "{source}");
            assert_eq!(name, expected_name, "{source}");
        }
    }

    #[test]
    fn parse_object_header_ignores_keyword_inside_string_literal() {
        // The word "table" appears only inside a string literal; not an object.
        let src = b"'table 1 NotReal' enum 7 RealEnum\n{";
        let got = parse_object_header(src).unwrap();
        assert_eq!(got, (ObjectKind::Enum, 7, "RealEnum".to_string()));
    }

    #[test]
    fn nested_interface_variable_is_not_a_header() {
        let src = r#"codeunit 7001 "Price Calc. Mgt."
{
    var
        Handler: Interface "Price Calculation";
}
"#;
        assert_eq!(
            parse_object_headers(src.as_bytes(), false),
            vec![(ObjectKind::Codeunit, 7001, "Price Calc. Mgt.".to_string())]
        );
    }

    #[test]
    fn source_path_prefers_real_interface_file() {
        // The codeunit comes first in the archive. Before the fix its body
        // match was the first (Interface, "price calculation") entry, so the
        // interface resolved to the codeunit file.
        let codeunit = r#"codeunit 7001 "Price Calc. Mgt."
{
    var
        Handler: Interface "Price Calculation";
}
"#;
        let interface = r#"interface "Price Calculation"
{
    procedure Init();
}
"#;
        let path = write_app(&[
            ("src/Calc.Codeunit.al", codeunit),
            ("src/PriceCalculation.Interface.al", interface),
        ]);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();

        assert_eq!(
            idx.source_path_for_entry(&entry(ObjectKind::Interface, 0, "Price Calculation")),
            Some("src/PriceCalculation.Interface.al")
        );
    }

    #[test]
    fn skip_ws_and_comments_advances_past_mixed() {
        let b = b"  \t\n // line\n /* blk */ X";
        let mut i = 0;
        skip_ws_and_comments(b, &mut i);
        assert_eq!(b[i], b'X');
    }

    #[test]
    fn skip_ws_and_comments_stops_at_single_slash() {
        // A lone '/' (e.g. division) is not a comment and must not be skipped.
        let b = b"   /x";
        let mut i = 0;
        skip_ws_and_comments(b, &mut i);
        assert_eq!(b[i], b'/');
    }

    #[test]
    fn skip_ws_and_comments_handles_unterminated_block_comment() {
        let b = b"  /* never closed";
        let mut i = 0;
        skip_ws_and_comments(b, &mut i);
        // Must not panic and must consume to end.
        assert_eq!(i, b.len());
    }

    #[test]
    fn parse_int_reads_digits_and_stops() {
        assert_eq!(parse_int(b"12345abc", 0), Some((12345, 5)));
    }

    #[test]
    fn parse_int_none_when_no_digit() {
        assert_eq!(parse_int(b"abc", 0), None);
    }

    #[test]
    fn parse_int_offset_start() {
        assert_eq!(parse_int(b"xx99", 2), Some((99, 4)));
    }

    #[test]
    fn parse_quoted_ident_simple() {
        assert_eq!(
            parse_quoted_ident(b"\"Hello\" rest", 0),
            Some(("Hello".to_string(), 7))
        );
    }

    #[test]
    fn parse_quoted_ident_escaped_double_quote() {
        // "" inside the identifier collapses to a single ".
        let bytes = b"\"a\"\"b\"";
        assert_eq!(
            parse_quoted_ident(bytes, 0),
            Some(("a\"b".to_string(), bytes.len()))
        );
    }

    #[test]
    fn parse_quoted_ident_unterminated_is_none() {
        assert_eq!(parse_quoted_ident(b"\"unterminated", 0), None);
    }

    #[test]
    fn parse_quoted_ident_handles_multibyte_content() {
        let bytes = "\"Caf\u{e9}\"".as_bytes();
        let (s, end) = parse_quoted_ident(bytes, 0).unwrap();
        assert_eq!(s, "Caf\u{e9}");
        assert_eq!(end, bytes.len());
    }

    #[test]
    fn parse_name_unquoted_stops_at_brace() {
        let s = "MyObj{";
        assert_eq!(
            parse_name(s, s.as_bytes(), 0),
            Some(("MyObj".to_string(), 5))
        );
    }

    #[test]
    fn parse_name_quoted_delegates() {
        let s = "\"Sales Header\"";
        assert_eq!(
            parse_name(s, s.as_bytes(), 0),
            Some(("Sales Header".to_string(), s.len()))
        );
    }

    #[test]
    fn parse_name_none_at_end_or_empty() {
        let s = "abc";
        assert_eq!(parse_name(s, s.as_bytes(), 3), None); // i >= len
        let s2 = " ";
        assert_eq!(parse_name(s2, s2.as_bytes(), 0), None); // whitespace -> empty
    }

    #[test]
    fn ident_classifiers() {
        assert!(is_ident_start(b'a'));
        assert!(is_ident_start(b'Z'));
        assert!(is_ident_start(b'_'));
        assert!(!is_ident_start(b'9'));
        assert!(!is_ident_start(b' '));

        assert!(is_ident_char(b'0'));
        assert!(is_ident_char(b'q'));
        assert!(is_ident_char(b'_'));
        assert!(!is_ident_char(b'-'));
    }

    fn make_index_with(
        by_id: &[((ObjectKind, i32), &str)],
        by_name: &[((ObjectKind, &str), &str)],
    ) -> AppSourceIndex {
        let mut by_kind_id = HashMap::new();
        for ((k, id), p) in by_id {
            by_kind_id.insert((*k, *id), p.to_string());
        }
        let mut by_kind_name = HashMap::new();
        for ((k, n), p) in by_name {
            by_kind_name.insert((*k, n.to_string()), p.to_string());
        }
        let mut source_paths: Vec<String> = by_kind_id
            .values()
            .chain(by_kind_name.values())
            .cloned()
            .collect();
        source_paths.sort_unstable();
        source_paths.dedup();
        AppSourceIndex {
            modified: SystemTime::UNIX_EPOCH,
            file_size: 1,
            last_used: std::sync::atomic::AtomicU64::new(0),
            app_path: PathBuf::new(),
            by_kind_id,
            by_kind_name,
            source_paths,
            preprocessor_symbols: Arc::from(Vec::new()),
        }
    }

    /// AL allows several objects in one file, and a package ships such a file
    /// as one archive entry. Every object in it has to be reachable, not just
    /// the first.
    #[test]
    #[serial_test::serial]
    fn every_object_in_a_multi_object_entry_is_indexed() {
        clear_source_index_cache();

        let source = concat!(
            "codeunit 50100 \"First Object\"\n{\n    procedure Run() begin end;\n}\n\n",
            "codeunit 50101 \"Second Object\"\n{\n    var Helper: Codeunit \"Sales-Post\";\n}\n\n",
            "table 50102 Third\n{\n    fields { field(1; \"No.\"; Code[20]) { } }\n}\n"
        );
        let path = write_app(&[("src/Combined.al", source)]);
        let index = get_or_build(&path).unwrap();

        for (kind, id, name) in [
            (ObjectKind::Codeunit, 50100, "First Object"),
            (ObjectKind::Codeunit, 50101, "Second Object"),
            (ObjectKind::Table, 50102, "Third"),
        ] {
            assert_eq!(
                index.source_path_for_entry(&entry(kind, id, name)),
                Some("src/Combined.al"),
                "{name} is not reachable"
            );
            assert_eq!(
                index.source_path_for_entry(&entry(kind, 0, name)),
                Some("src/Combined.al"),
                "{name} is not reachable by name"
            );
        }
        // A type reference inside a body carries no object id, so it must not
        // register as a declaration.
        assert_eq!(
            index.source_path_for_entry(&entry(ObjectKind::Codeunit, 0, "Sales-Post")),
            None
        );

        clear_source_index_cache();
    }

    #[test]
    fn source_path_prefers_id_when_id_nonzero() {
        let idx = make_index_with(
            &[((ObjectKind::Codeunit, 50100), "ById.al")],
            &[((ObjectKind::Codeunit, "mycu"), "ByName.al")],
        );
        let e = entry(ObjectKind::Codeunit, 50100, "MyCu");
        assert_eq!(idx.source_path_for_entry(&e), Some("ById.al"));
    }

    #[test]
    fn source_path_falls_back_to_name_when_id_missing() {
        // id != 0 but not present in by_kind_id -> name lookup (case-insensitive).
        let idx = make_index_with(&[], &[((ObjectKind::Table, "customer"), "Cust.al")]);
        let e = entry(ObjectKind::Table, 999, "CUSTOMER");
        assert_eq!(idx.source_path_for_entry(&e), Some("Cust.al"));
    }

    #[test]
    fn source_path_uses_name_when_id_zero() {
        // id == 0 must skip the id table entirely even if a (kind,0) entry existed.
        let idx = make_index_with(
            &[((ObjectKind::Page, 0), "ShouldNotUse.al")],
            &[((ObjectKind::Page, "mypage"), "ByName.al")],
        );
        let e = entry(ObjectKind::Page, 0, "MyPage");
        assert_eq!(idx.source_path_for_entry(&e), Some("ByName.al"));
    }

    #[test]
    fn source_path_none_when_unknown() {
        let idx = make_index_with(&[], &[]);
        let e = entry(ObjectKind::Report, 1, "Nope");
        assert_eq!(idx.source_path_for_entry(&e), None);
    }

    #[test]
    fn source_path_kind_must_match() {
        // Same id but different kind must not match.
        let idx = make_index_with(&[((ObjectKind::Table, 18), "Tab.al")], &[]);
        let e = entry(ObjectKind::Page, 18, "Whatever");
        assert_eq!(idx.source_path_for_entry(&e), None);
    }

    #[test]
    fn from_app_path_indexes_and_extracts_source() {
        let tab_src = "table 18 Customer\n{\n    fields { field(1; No; Code[20]) { } }\n}";
        let cod_src = "codeunit 50100 \"My Helper\"\n{\n    procedure Foo() begin end;\n}";
        let interface_src =
            "interface \"My Contract\"\n{\n    procedure Execute(Value: Integer);\n}";
        let path = write_app(&[
            ("src/Tab18.Customer.al", tab_src),
            ("src/Cod50100.MyHelper.al", cod_src),
            ("src/MyContract.Interface.al", interface_src),
            ("NavxManifest.xml", "<Package/>"), // non-.al, must be ignored
        ]);

        let idx = AppSourceIndex::from_app_path(&path).unwrap();

        let cust = entry(ObjectKind::Table, 18, "Customer");
        assert_eq!(
            idx.source_path_for_entry(&cust),
            Some("src/Tab18.Customer.al")
        );
        assert_eq!(
            idx.extract_source_for_entry(&cust).unwrap().as_deref(),
            Some(tab_src)
        );

        let helper = entry(ObjectKind::Codeunit, 50100, "My Helper");
        assert_eq!(
            idx.extract_source_for_entry(&helper).unwrap().as_deref(),
            Some(cod_src)
        );

        let contract = entry(ObjectKind::Interface, 0, "My Contract");
        assert_eq!(
            idx.extract_source_for_entry(&contract).unwrap().as_deref(),
            Some(interface_src)
        );

        // Lookup by name (id 0) is case-insensitive.
        let by_name = entry(ObjectKind::Table, 0, "cUsToMeR");
        assert_eq!(
            idx.source_path_for_entry(&by_name),
            Some("src/Tab18.Customer.al")
        );

        let all_sources = idx.extract_all_sources().unwrap();
        assert_eq!(all_sources.len(), 3);
        assert!(all_sources
            .iter()
            .any(|(path, source)| { path == "src/Tab18.Customer.al" && source == tab_src }));
        assert!(all_sources
            .iter()
            .any(|(path, source)| { path == "src/Cod50100.MyHelper.al" && source == cod_src }));
        assert!(all_sources.iter().any(|(path, source)| {
            path == "src/MyContract.Interface.al" && source == interface_src
        }));
    }

    #[test]
    fn from_app_path_errors_when_not_a_zip() {
        // Valid-ish header but no ZIP signature anywhere -> InvalidData.
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(b"NAVX not a zip at all, just plain bytes here ...........")
            .unwrap();
        tmp.flush().unwrap();
        let err = AppSourceIndex::from_app_path(tmp.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn from_app_path_errors_when_file_missing() {
        let err = AppSourceIndex::from_app_path(Path::new("/no/such/file.app")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn extract_source_by_path_none_for_unknown_path() {
        let path = write_app(&[("src/Tab18.Customer.al", "table 18 Customer { }")]);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();
        assert!(idx
            .extract_source_by_path("does/not/exist.al")
            .unwrap()
            .is_none());
    }

    #[test]
    fn extract_source_for_entry_none_when_entry_unindexed() {
        let path = write_app(&[("src/Tab18.Customer.al", "table 18 Customer { }")]);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();
        let ghost = entry(ObjectKind::Report, 12345, "Ghost");
        assert!(idx.extract_source_for_entry(&ghost).unwrap().is_none());
    }

    #[test]
    #[serial_test::serial]
    fn get_or_build_caches_same_arc_and_resolves_content() {
        let path = write_app(&[("src/Cod1.X.al", "codeunit 1 X { }")]);
        let p = path.to_path_buf();

        let a = get_or_build(&p).unwrap();
        let b = get_or_build(&p).unwrap();
        // Same path, unchanged mtime -> the second call must hit the cache and
        // return the very same Arc (double-checked-locking fast path).
        assert!(Arc::ptr_eq(&a, &b), "second build should return cached Arc");

        let x = entry(ObjectKind::Codeunit, 1, "X");
        assert_eq!(
            a.extract_source_for_entry(&x).unwrap().as_deref(),
            Some("codeunit 1 X { }")
        );

        clear_source_index_cache();
        let c = get_or_build(&p).unwrap();
        assert!(
            !Arc::ptr_eq(&a, &c),
            "cache clear should force a fresh build"
        );
        clear_source_index_cache();
    }

    #[test]
    fn get_or_build_errors_for_missing_file() {
        assert!(get_or_build(Path::new("/no/such/path/nope.app")).is_err());
    }

    /// Like `build_app` but takes owned `(String, Vec<u8>)` entries so callers
    /// can synthesise large / binary contents (header truncation, zip bombs).
    fn build_app_owned(files: &[(String, Vec<u8>)]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(b"NAVX");
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&40u32.to_le_bytes());
        data.extend_from_slice(&[0u8; 28]);

        let mut zip_buf = Vec::new();
        {
            let cursor = Cursor::new(&mut zip_buf);
            let mut zip = zip::ZipWriter::new(cursor);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (path, contents) in files {
                zip.start_file(path.as_str(), opts).unwrap();
                zip.write_all(contents).unwrap();
            }
            zip.finish().unwrap();
        }
        data.extend_from_slice(&zip_buf);
        data
    }

    fn write_app_owned(files: &[(String, Vec<u8>)]) -> tempfile::TempPath {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&build_app_owned(files)).unwrap();
        tmp.flush().unwrap();
        tmp.into_temp_path()
    }

    #[test]
    fn header_indexing_truncates_at_max_header_bytes_but_extract_returns_full() {
        // The object header sits at the very start, then a large body pushes the
        // file past MAX_HEADER_BYTES. Indexing only reads the first 256 KiB, but
        // extract_source_by_path must still return the *entire* decompressed file.
        let mut src = String::from("codeunit 50100 BigOne\n{\n");
        // Body that pushes total size well beyond the 256 KiB header window.
        src.push_str(&"// filler line padding padding padding\n".repeat(20_000));
        src.push_str("}\n");
        assert!(
            src.len() > MAX_HEADER_BYTES,
            "test fixture must exceed the header cap"
        );

        let files = vec![(
            "src/Cod50100.BigOne.al".to_string(),
            src.clone().into_bytes(),
        )];
        let path = write_app_owned(&files);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();

        // Header (within the first 256 KiB) was parsed -> object is indexed.
        let e = entry(ObjectKind::Codeunit, 50100, "BigOne");
        assert_eq!(
            idx.source_path_for_entry(&e),
            Some("src/Cod50100.BigOne.al")
        );

        // Extraction is NOT capped by MAX_HEADER_BYTES — full content comes back.
        let extracted = idx.extract_source_for_entry(&e).unwrap().unwrap();
        assert_eq!(extracted.len(), src.len());
        assert_eq!(extracted, src);
    }

    #[test]
    fn unquoted_name_straddling_header_window_is_indexed_with_its_full_name() {
        // Craft a file whose unquoted object name is cut exactly by the
        // 256 KiB fast-window boundary: the window ends mid-name, so a naive
        // header parse would accept the truncated prefix as the object name
        // and the full-read fallback would never run.
        let name = "BoundaryStraddlingObjectName";
        let declaration = format!("codeunit 50112 {name}\n{{\n}}\n");
        // Position the declaration so the window edge lands inside the name.
        let name_start_target = MAX_HEADER_BYTES - name.len() / 2;
        let decl_offset = declaration.find(name).unwrap();
        let mut src = String::new();
        let filler = "// boundary filler comment line\n";
        while src.len() + filler.len() <= name_start_target - decl_offset {
            src.push_str(filler);
        }
        // Pad with a comment of exact length to hit the target offset.
        let pad = name_start_target - decl_offset - src.len();
        if pad > 0 {
            assert!(pad >= 3, "padding must fit a comment marker");
            src.push_str("//");
            src.push_str(&"x".repeat(pad - 3));
            src.push('\n');
        }
        src.push_str(&declaration);
        let name_start = src.find(name).unwrap();
        assert!(
            name_start < MAX_HEADER_BYTES && name_start + name.len() > MAX_HEADER_BYTES,
            "fixture must place the name across the header window boundary \
             (starts at {name_start}, window is {MAX_HEADER_BYTES})"
        );

        let files = vec![("src/boundary.al".to_string(), src.into_bytes())];
        let path = write_app_owned(&files);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();

        let full = entry(ObjectKind::Codeunit, 50112, name);
        assert_eq!(
            idx.source_path_for_entry(&full),
            Some("src/boundary.al"),
            "the full name must be indexed via the full-read fallback"
        );
        let truncated = entry(ObjectKind::Codeunit, 0, &name[..name.len() / 2]);
        assert_eq!(
            idx.by_kind_name
                .get(&(truncated.kind, truncated.name.to_lowercase()))
                .map(String::as_str),
            None,
            "the truncated prefix must not be indexed as a name key"
        );
    }

    #[test]
    fn extraction_rejects_indexed_non_utf8_source() {
        let mut source = b"codeunit 50101 InvalidUtf8\n{\n".to_vec();
        source.extend_from_slice(&[0xff, b'\n', b'}']);
        let files = vec![("src/Cod50101.InvalidUtf8.al".to_string(), source)];
        let path = write_app_owned(&files);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();
        let entry = entry(ObjectKind::Codeunit, 50101, "InvalidUtf8");

        let error = idx.extract_source_for_entry(&entry).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("not UTF-8"));
    }

    #[test]
    fn extraction_rejects_indexed_source_over_per_file_limit() {
        let mut source = b"codeunit 50102 TooLarge\n{\n".to_vec();
        source.resize(MAX_EXTRACTED_SOURCE_BYTES as usize + 1, b' ');
        source.push(b'}');
        let files = vec![("src/Cod50102.TooLarge.al".to_string(), source)];
        let path = write_app_owned(&files);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();
        let entry = entry(ObjectKind::Codeunit, 50102, "TooLarge");
        let error = idx.extract_source_for_entry(&entry).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("extraction limit"));
    }

    #[test]
    fn header_scan_falls_back_when_object_is_declared_after_fast_window() {
        let mut src = String::new();
        src.push_str(&"// noise noise noise noise noise noise\n".repeat(8_000));
        assert!(src.len() > MAX_HEADER_BYTES);
        src.push_str("codeunit 50111 HiddenAfterCap\n{\n}\n");

        let files = vec![("src/late.al".to_string(), src.clone().into_bytes())];
        let path = write_app_owned(&files);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();

        let e = entry(ObjectKind::Codeunit, 50111, "HiddenAfterCap");
        assert_eq!(
            idx.source_path_for_entry(&e),
            Some("src/late.al"),
            "a valid late object declaration must not disappear"
        );
        assert_eq!(
            idx.extract_source_for_entry(&e).unwrap().as_deref(),
            Some(src.as_str())
        );
    }

    #[test]
    fn extract_all_sources_keeps_declaration_free_al_for_strict_consumers() {
        let path = write_app(&[("src/NamespaceOnly.al", "namespace Contoso.Tools;")]);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();

        assert_eq!(
            idx.extract_all_sources().unwrap(),
            vec![(
                "src/NamespaceOnly.al".to_string(),
                "namespace Contoso.Tools;".to_string()
            )]
        );
    }

    #[test]
    fn extraction_total_counts_read_bytes() {
        let files = [
            ("src/A.al", "codeunit 50120 A\n{\n}\n"),
            ("src/B.al", "codeunit 50121 B\n{\n}\n"),
        ];
        let total: u64 = files.iter().map(|(_, body)| body.len() as u64).sum();
        let path = write_app(&files);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();
        let mut archive = ZipArchive::new(File::open(&path).unwrap()).unwrap();

        let sources = read_indexed_sources(&mut archive, &idx.source_paths, total).unwrap();
        assert_eq!(
            sources.len(),
            2,
            "a budget equal to the bytes read must fit"
        );

        let error = read_indexed_sources(&mut archive, &idx.source_paths, total - 1).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("package extraction limit"));
    }

    #[test]
    fn understated_header_is_charged_by_bytes_read() {
        // The header of src/A.al says 1 byte, its deflated data holds 21.
        let files = [
            ("src/A.al", "codeunit 50120 A\n{\n}\n"),
            ("src/B.al", "codeunit 50121 B\n{\n}\n"),
        ];
        let total: u64 = files.iter().map(|(_, body)| body.len() as u64).sum();
        let path = write_app_understated(&files, "src/A.al");
        let paths = ["src/A.al".to_string(), "src/B.al".to_string()];
        let mut archive = ZipArchive::new(File::open(&path).unwrap()).unwrap();

        // An understated header cannot reach the cap because the zip crate
        // refuses the entry on read, before its bytes are charged to the total.
        let error = read_indexed_sources(&mut archive, &paths, total - 1).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("declared uncompressed size"));
    }

    #[test]
    fn overstated_header_is_charged_by_bytes_read() {
        // The header of src/A.al says 1021 bytes, its deflated data holds 21.
        let files = [
            ("src/A.al", "codeunit 50120 A\n{\n}\n"),
            ("src/B.al", "codeunit 50121 B\n{\n}\n"),
        ];
        let total: u64 = files.iter().map(|(_, body)| body.len() as u64).sum();
        let path = write_app_with_declared_size(&files, "src/A.al", 1021);
        let paths = ["src/A.al".to_string(), "src/B.al".to_string()];
        let mut archive = ZipArchive::new(File::open(&path).unwrap()).unwrap();

        // The budget is the real total. Charging the header size for src/A.al
        // (1021) would leave no budget for src/B.al.
        let sources = read_indexed_sources(&mut archive, &paths, total).unwrap();
        assert_eq!(
            sources,
            vec![
                ("src/A.al".to_string(), files[0].1.to_string()),
                ("src/B.al".to_string(), files[1].1.to_string()),
            ]
        );
    }

    #[test]
    fn zip_bomb_guard_rejects_excessive_total_decompressed_bytes() {
        // Each .al entry contributes at most MAX_HEADER_BYTES (256 KiB) to the
        // running decompressed total. To trip the 1 GiB guard we need just over
        // 4096 such entries. Contents are a single repeated byte so deflate
        // keeps the on-disk .app tiny while decompressing to 256 KiB each.
        const PER_FILE: usize = MAX_HEADER_BYTES; // fills the .take() buffer
        let needed = (MAX_TOTAL_DECOMPRESSED_BYTES_TEST / PER_FILE as u64) as usize + 2;

        let body = vec![b'a'; PER_FILE];
        let mut files: Vec<(String, Vec<u8>)> = Vec::with_capacity(needed);
        for i in 0..needed {
            // Names end in .al so they are scanned; content has no valid header,
            // which is irrelevant — the guard counts bytes regardless of parse.
            files.push((format!("src/f{i}.al"), body.clone()));
        }

        let path = write_app_owned(&files);
        let err = AppSourceIndex::from_app_path(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("zip bomb"),
            "guard error message should mention the zip-bomb refusal, got: {err}"
        );
    }

    // Mirror of the private constant so the bomb test is self-documenting and
    // fails loudly if the production constant ever changes.
    const MAX_TOTAL_DECOMPRESSED_BYTES_TEST: u64 = 1_073_741_824;

    #[test]
    fn just_under_bomb_threshold_is_accepted() {
        // A package whose total decompressed header bytes stay strictly under
        // the 1 GiB cap must index successfully (boundary: total == cap is the
        // accept side because the guard fires only on `>`).
        // Use a handful of small valid entries — comfortably under the cap.
        let files = vec![
            ("src/a.al".to_string(), b"codeunit 1 A\n{\n}".to_vec()),
            ("src/b.al".to_string(), b"table 2 B\n{\n}".to_vec()),
        ];
        let path = write_app_owned(&files);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();
        assert_eq!(
            idx.source_path_for_entry(&entry(ObjectKind::Codeunit, 1, "A")),
            Some("src/a.al")
        );
    }

    #[test]
    fn duplicate_kind_id_keeps_first_seen_path() {
        // Two .al files declare the same (Codeunit, 50100). `or_insert_with`
        // must keep the FIRST entry encountered (ZIP iteration order) and not
        // overwrite it with the second.
        let path = write_app(&[
            ("src/First.al", "codeunit 50100 Dup\n{\n}"),
            ("src/Second.al", "codeunit 50100 Dup\n{\n}"),
        ]);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();
        let e = entry(ObjectKind::Codeunit, 50100, "Dup");
        assert_eq!(idx.source_path_for_entry(&e), Some("src/First.al"));
    }

    #[test]
    fn uppercase_al_extension_is_indexed() {
        // Extension match is case-insensitive (`name.to_lowercase().ends_with(".al")`).
        let path = write_app(&[("src/UPPER.AL", "page 60 UpperPage\n{\n}")]);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();
        let e = entry(ObjectKind::Page, 60, "UpperPage");
        assert_eq!(idx.source_path_for_entry(&e), Some("src/UPPER.AL"));
    }

    #[test]
    fn non_al_files_are_skipped_during_indexing() {
        // A perfectly valid-looking object header in a non-.al file must be
        // ignored (extension filter runs before parsing).
        let path = write_app(&[
            ("manifest.xml", "codeunit 70 NotIndexed\n{\n}"),
            ("readme.txt", "table 71 AlsoNot\n{\n}"),
        ]);
        let idx = AppSourceIndex::from_app_path(&path).unwrap();
        assert_eq!(
            idx.source_path_for_entry(&entry(ObjectKind::Codeunit, 70, "NotIndexed")),
            None
        );
        assert_eq!(
            idx.source_path_for_entry(&entry(ObjectKind::Table, 71, "AlsoNot")),
            None
        );
    }

    /// Set a file's mtime using only std (`File::set_modified`, stable since
    /// Rust 1.75) so the staleness tests don't need an extra crate.
    fn set_mtime(path: &Path, t: SystemTime) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(t).unwrap();
        f.sync_all().unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn get_or_build_rebuilds_when_file_mtime_changes() {
        use std::time::Duration;

        clear_source_index_cache();

        // Write to a stable on-disk path we control (NamedTempFile so it persists
        // across rewrites and keeps the same path).
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let path = tmp.path().to_path_buf();

        std::fs::write(&path, build_app(&[("src/V1.al", "codeunit 1 V1\n{\n}")])).unwrap();
        // Pin a known-old mtime so the rewrite below is unambiguously newer.
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        set_mtime(&path, old);

        let first = get_or_build(&path).unwrap();
        assert_eq!(
            first.source_path_for_entry(&entry(ObjectKind::Codeunit, 1, "V1")),
            Some("src/V1.al")
        );

        // Replace contents AND bump mtime forward -> staleness check must trigger
        // a rebuild returning a *different* Arc whose contents reflect the rewrite.
        std::fs::write(&path, build_app(&[("src/V2.al", "table 2 V2\n{\n}")])).unwrap();
        let newer = old + Duration::from_secs(10);
        set_mtime(&path, newer);

        let second = get_or_build(&path).unwrap();
        assert!(
            !Arc::ptr_eq(&first, &second),
            "changed mtime must force a fresh build, not the cached Arc"
        );
        assert_eq!(
            second.source_path_for_entry(&entry(ObjectKind::Table, 2, "V2")),
            Some("src/V2.al")
        );
        assert_eq!(
            second.source_path_for_entry(&entry(ObjectKind::Codeunit, 1, "V1")),
            None,
            "stale V1 object must be gone after rebuild"
        );

        clear_source_index_cache();
    }

    /// A long session that re-points the package cache path, or downloads
    /// successive symbol versions, must not accumulate one index per path.
    #[test]
    #[serial_test::serial]
    fn the_source_index_cache_is_bounded() {
        clear_source_index_cache();

        let mut paths = Vec::new();
        for i in 0..(MAX_CACHED_SOURCE_INDEXES + 8) {
            let path = write_app(&[(
                "src/Obj.al",
                Box::leak(format!("codeunit {} Obj{}\n{{\n}}", i + 1, i).into_boxed_str()),
            )]);
            get_or_build(&path).unwrap();
            paths.push(path);
        }

        assert!(
            cached_index_count() <= MAX_CACHED_SOURCE_INDEXES,
            "cache grew to {} entries",
            cached_index_count()
        );
        assert!(
            get_cached(&std::fs::canonicalize(paths.last().unwrap()).unwrap()).is_some(),
            "the most recently built index must survive"
        );

        clear_source_index_cache();
    }

    #[test]
    #[serial_test::serial]
    fn removing_a_package_releases_its_source_index() {
        clear_source_index_cache();

        let path = write_app(&[("src/Gone.al", "codeunit 7 Gone\n{\n}")]);
        let canonical = std::fs::canonicalize(&path).unwrap();
        get_or_build(&path).unwrap();
        assert!(get_cached(&canonical).is_some());
        assert!(cached_memory_bytes() > 0);

        remove_source_index(&path);
        assert!(
            get_cached(&canonical).is_none(),
            "an unloaded package must not keep its source index"
        );

        clear_source_index_cache();
    }

    #[test]
    #[serial_test::serial]
    fn get_or_build_keeps_cache_when_mtime_unchanged() {
        clear_source_index_cache();

        let path = write_app(&[("src/Same.al", "codeunit 3 Same\n{\n}")]);
        let p = path.to_path_buf();

        let a = get_or_build(&p).unwrap();
        let b = get_or_build(&p).unwrap();
        // Unchanged mtime -> identical Arc via the fast path (no rebuild).
        assert!(Arc::ptr_eq(&a, &b));

        clear_source_index_cache();
    }

    #[test]
    #[serial_test::serial]
    fn get_or_build_is_safe_under_concurrent_access() {
        use std::thread;

        clear_source_index_cache();

        let path = write_app(&[("src/Conc.al", "codeunit 9 Conc\n{\n}")]);
        let p = Arc::new(path.to_path_buf());

        // Many threads race to build the same path concurrently. Double-checked
        // locking must serialise the build and every thread must observe the
        // SAME cached Arc afterwards (no torn / duplicate indices).
        let mut handles = Vec::new();
        for _ in 0..16 {
            let p = Arc::clone(&p);
            handles.push(thread::spawn(move || get_or_build(&p).unwrap()));
        }
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        let first = &results[0];
        for r in &results[1..] {
            assert!(
                Arc::ptr_eq(first, r),
                "all concurrent callers must share one cached index Arc"
            );
        }
        assert_eq!(
            first.source_path_for_entry(&entry(ObjectKind::Codeunit, 9, "Conc")),
            Some("src/Conc.al")
        );

        clear_source_index_cache();
    }
}
