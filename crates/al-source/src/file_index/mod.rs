//! Workspace .al file index.
//!
//! Scans a project directory for `.al` files, reads their content, extracts
//! object declarations, and provides fast lookup by object name or file path.
//! This is the single implementation used by both LSP (stdio) and daemon modes.

use al_syntax::IdentifierText;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use al_types::app_json::Target;
use al_types::regular_file::MAX_APP_JSON_BYTES;
use dashmap::DashMap;

mod extensions;
pub use extensions::ExtensionLocation;
mod gaps;
mod manifest;

pub use manifest::StagedManifest;

pub use gaps::{incomplete_index_warning, GapReason, IndexGap};

/// Prevents runaway memory usage if a workspace root accidentally includes a huge directory tree.
pub const MAX_WORKSPACE_FILES: usize = 10_000;

/// Real AL source files are KB-scale; a multi-megabyte `.al` is almost
/// certainly a build artifact, generated blob, or pathological input.
pub const MAX_AL_FILE_BYTES: u64 = 50 * 1024 * 1024; // 50 MiB

/// Bound the complete source snapshot staged before an atomic index refresh.
/// Reaching the cap is an explicit scan error rather than a partial index.
pub const MAX_WORKSPACE_SOURCE_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB

#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    #[error("failed to read workspace directory '{}': {source}", path.display())]
    ReadDirectory {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to read an entry in workspace directory '{}': {source}", path.display())]
    ReadDirectoryEntry {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to inspect workspace path '{}': {source}", path.display())]
    InspectPath {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "the project folder holds more than {limit} .al files, the most the source index reads; \
         open the folder of one app, or move AL files that are not part of the app into a folder \
         whose name starts with a dot, which the scan skips"
    )]
    FileLimit { limit: usize },
    #[error(
        "AL source '{}' is {size} bytes, exceeding the per-file limit of {limit} bytes",
        path.display()
    )]
    FileTooLarge {
        path: PathBuf,
        size: u64,
        limit: u64,
    },
    #[error(
        "the project folder holds at least {size} bytes of AL source, over the {limit} bytes the \
         source index reads; open the folder of one app, or move AL files that are not part of the \
         app into a folder whose name starts with a dot, which the scan skips"
    )]
    WorkspaceTooLarge { size: u64, limit: u64 },
    #[error("failed to read AL source '{}': {source}", path.display())]
    ReadFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("AL source '{}' changed while the workspace snapshot was being read", path.display())]
    ChangedDuringScan { path: PathBuf },
    #[error("workspace source '{}' is not a regular file", path.display())]
    NotRegularFile { path: PathBuf },
    #[error(
        "AL source '{}' is neither UTF-8 nor UTF-16 with a byte order mark; save it as UTF-8",
        path.display()
    )]
    NotText { path: PathBuf },
    #[error(
        "AL source '{}' is UTF-16, which is read but not edited; save it as UTF-8 first",
        path.display()
    )]
    Utf16 { path: PathBuf },
}

/// The text of one AL source file on disk, with a lone carriage return read as
/// a line feed ([`al_syntax::lone_cr_to_lf`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceText {
    pub text: String,
    /// The file is UTF-16 with a byte order mark, which the Microsoft compiler
    /// also reads. `text` is the decoded content without the mark.
    pub utf16: bool,
}

impl SourceText {
    /// Decode the bytes of an AL source file. `None` when they are neither
    /// UTF-8 nor UTF-16 with a byte order mark.
    pub fn decode(bytes: Vec<u8>) -> Option<Self> {
        let unit: fn([u8; 2]) -> u16 = match bytes.as_slice() {
            [0xff, 0xfe, ..] => u16::from_le_bytes,
            [0xfe, 0xff, ..] => u16::from_be_bytes,
            _ => {
                return String::from_utf8(bytes).ok().map(|text| Self {
                    text: al_syntax::lone_cr_to_lf(text),
                    utf16: false,
                });
            }
        };
        let (pairs, rest) = bytes[2..].as_chunks::<2>();
        if !rest.is_empty() {
            return None;
        }
        let units: Vec<u16> = pairs.iter().map(|pair| unit(*pair)).collect();
        // The UTF-32 byte order mark starts with the UTF-16 one.
        if units.first() == Some(&0) {
            return None;
        }
        String::from_utf16(&units).ok().map(|text| Self {
            text: al_syntax::lone_cr_to_lf(text),
            utf16: true,
        })
    }
}

/// Snapshot of file metadata used for change detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMetadata {
    pub modified: SystemTime,
    pub size: u64,
}

/// A source read from disk and parsed, not yet in the index.
pub struct StagedSource {
    path: PathBuf,
    source: SourceText,
    metadata: Option<FileMetadata>,
    symbols: std::sync::Arc<[String]>,
    tree: tree_sitter::Tree,
    declarations: FileDeclarations,
}

struct FileDeclarations {
    objects: Vec<CachedObjectInfo>,
    symbols: Vec<al_syntax::types::SyntaxDocumentSymbol>,
}

impl FileDeclarations {
    fn collect(tree: &tree_sitter::Tree, text: &str) -> Self {
        Self {
            objects: collect_object_declarations(tree, text),
            symbols: al_syntax::extract_document_symbols(tree, text),
        }
    }
}

impl FileMetadata {
    pub fn read(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            size: meta.len(),
        })
    }
}

#[derive(Debug, Default)]
pub struct ScanDelta {
    /// Files that were added (new) or modified (re-parsed).
    pub changed: Vec<PathBuf>,
    /// Files that were removed from disk and dropped from the index.
    pub removed: Vec<PathBuf>,
    /// Whether an object was added, removed or renamed, or a file's procedure
    /// set changed. A body-only edit leaves the object and call topology alone.
    pub topology_changed: bool,
    /// Files set aside this scan, with the reason. A file is set aside when it
    /// cannot be read, is not text, or is over [`MAX_AL_FILE_BYTES`]. Its
    /// previous entries are removed and the next scan retries it. A skipped
    /// file that was indexed is also listed in `changed`. A file that kept
    /// changing while it was read is listed here and keeps its entries.
    pub skipped: Vec<IndexGap>,
}

impl ScanDelta {
    /// Total number of files affected (added + modified + removed).
    pub fn total(&self) -> usize {
        self.changed.len() + self.removed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.removed.is_empty()
    }
}

/// Cached metadata extracted from parsing an AL file's object declaration.
///
/// Stored alongside file content so callers can read object kind/name/range
/// without re-parsing the file on every request.
#[derive(Debug, Clone)]
pub struct CachedObjectInfo {
    /// Object kind string (e.g. "table", "page", "codeunit").
    pub kind: String,
    pub id: Option<i64>,
    /// Object name with original casing.
    pub name: String,
    /// Byte range of the object declaration in the file.
    pub range: tree_sitter::Range,
    /// Captured when indexing so a type menu never reopens each source.
    pub obsolete_state: Option<al_syntax::binding::ObsoleteState>,
}

/// One owner of an object name: the declaring file, the object kind
/// (`"table"`, `"page"`, …) and the app the file belongs to. AL object names
/// are unique only within one kind *of one extension*, so a name maps to a
/// list of these: a table `Customer` and a page `Customer` are distinct
/// owners, and so are `codeunit "Install"` in an app and in its test app.
#[derive(Debug, Clone)]
pub struct ObjectEntry {
    pub kind: String,
    pub path: PathBuf,
    /// Directory of the `app.json` above `path`, when there is one.
    pub app_root: Option<PathBuf>,
}

/// Project settings used to resolve declarations in the owning app.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AppIdentity {
    id: String,
    module: Option<std::sync::Arc<al_types::app_json::ModuleIdentity>>,
    runtime: Option<(u32, u32)>,
    target: Target,
    no_implicit_with: bool,
    dependency_ids: Vec<String>,
    /// `preprocessorSymbols` from `app.json`.
    preprocessor_symbols: std::sync::Arc<[String]>,
}

impl AppIdentity {
    /// The identity `app_json` declares. A missing or unparsable file gives the
    /// default identity. `Err` when the file is refused: not a regular file, over
    /// [`MAX_APP_JSON_BYTES`], unreadable or not UTF-8. The caller then keeps the
    /// identity it already holds.
    fn read(app_json: &Path) -> Result<Self, String> {
        // Standard route checked: `al_types::regular_file` is the bounded, non-blocking
        // reader `al-project` uses for the same manifest. A plain `read_to_string` waits
        // on a FIFO and reads a file of any size whole.
        let read = al_types::regular_file::read_regular_text_file(app_json, MAX_APP_JSON_BYTES)?;
        let Some(text) = read else {
            return Ok(Self::default());
        };
        Ok(Self::parse(&text).unwrap_or_default())
    }

    fn parse(text: &str) -> Option<Self> {
        let value = serde_json::from_str::<serde_json::Value>(text).ok()?;
        value.as_object()?;
        let (app, _) = al_types::app_json::AppJson::read(&value);
        Some(Self {
            id: app.id.to_lowercase(),
            module: al_types::app_json::ModuleIdentity::new(&app.id, &app.publisher)
                .map(std::sync::Arc::new),
            runtime: app.runtime_version(),
            target: app.target,
            no_implicit_with: app
                .features
                .iter()
                .any(|feature| feature.eq_ignore_ascii_case("NoImplicitWith")),
            dependency_ids: app
                .dependencies
                .iter()
                .filter(|dependency| !dependency.id.is_empty())
                .map(|dependency| dependency.id.to_lowercase())
                .collect(),
            preprocessor_symbols: app.preprocessor_symbols.into(),
        })
    }
}

/// A procedure/event location cached at index time.
#[derive(Debug, Clone)]
pub struct CachedProcedureInfo {
    pub file: PathBuf,
    /// Selection range of the procedure name (for go-to-definition).
    pub selection_range: al_syntax::types::SyntaxRange,
}

pub struct FileIndex {
    /// File path → full text content.
    /// Public — used by the al-lsp binary for stats and by daemon dispatchers.
    pub files: DashMap<PathBuf, String>,
    /// Lowercase object name → the list of owners (one per object kind) that
    /// declare it. Keyed by name only, but multi-valued and kind-tagged so
    /// same-named objects of different kinds coexist and a removal of one can
    /// never strand another. Invariant-coupled to `path_to_object`; mutate only
    /// via the impl methods. Read via
    /// `object_path` / `object_path_of_kind` / `object_count`.
    pub objects: DashMap<String, Vec<ObjectEntry>>,
    /// File path → lowercase object names declared in the file (reverse
    /// index for O(1) cleanup). AL legally allows multiple objects per file.
    /// Invariant-coupled to `objects`.
    pub(crate) path_to_object: DashMap<PathBuf, Vec<String>>,
    /// File path → (mtime, size) snapshot taken at last index time.
    /// Used by `incremental_scan` to detect changed files.
    pub(crate) file_metadata: DashMap<PathBuf, FileMetadata>,
    /// Files whose recorded mtime was within [`RACY_WINDOW`] of the moment
    /// they were read. A rewrite of the same length inside the same timestamp
    /// tick leaves `(mtime, size)` unchanged, so `incremental_scan` re-reads
    /// these instead of trusting the metadata (git's "racy clean" rule).
    racy: dashmap::DashSet<PathBuf>,
    /// File path → cached metadata of the *first* object declaration
    /// (avoids re-parsing for workspace/symbol).
    /// Public — al-lsp's DAP path needs object_id ↔ file_path lookups.
    /// Files can declare several objects; see [`Self::object_infos`] for all
    /// of them.
    pub object_info: DashMap<PathBuf, CachedObjectInfo>,
    /// File path → cached metadata for *every* object declared in the file,
    /// in document order. `object_info` holds the first entry of this list.
    pub object_infos: DashMap<PathBuf, Vec<CachedObjectInfo>>,
    extensions: extensions::ExtensionIndex,
    /// Parsed files stored as coherent `(text, tree)` pairs. Mutate only via the
    /// implementation methods to keep this cache consistent with `files`.
    pub(crate) file_trees: DashMap<PathBuf, std::sync::Arc<(String, tree_sitter::Tree)>>,
    /// File path → cached document symbols (avoids re-extracting for cross-file queries).
    pub(crate) file_symbols: DashMap<PathBuf, std::sync::Arc<Vec<al_syntax::SyntaxDocumentSymbol>>>,
    /// Lowercase procedure/event name → location (reverse index for O(1) go-to-definition).
    pub procedures: DashMap<String, Vec<CachedProcedureInfo>>,
    /// File path → list of procedure names (for cleanup on file remove/update).
    path_to_procedures: DashMap<PathBuf, Vec<String>>,
    /// Directory → the app root above it (`None` when the directory is outside
    /// any app). Memoizes the ancestor walk done once per indexed directory.
    dir_app_root: DashMap<PathBuf, Option<PathBuf>>,
    /// App root → the identity read from its `app.json`.
    apps: DashMap<PathBuf, AppIdentity>,
    /// Source texts copied out of this index by the readers that return an
    /// owned `String`. See [`Self::text_copies`].
    text_copies: std::sync::atomic::AtomicUsize,
    /// Existing locations inspected when a procedure is published.
    #[cfg(test)]
    procedure_owner_checks: std::sync::atomic::AtomicUsize,
    /// Source files the index does not hold, with the reason.
    file_gaps: DashMap<PathBuf, IndexGap>,
    /// Why the last scan failed, when it did. The entries are those of the
    /// last scan that succeeded.
    scan_failure: std::sync::RwLock<Option<IndexGap>>,
    /// Indexed files that are UTF-16 on disk.
    utf16: dashmap::DashSet<PathBuf>,
    /// One writer per path at a time, see [`Self::lock_path`].
    path_writes: [std::sync::Mutex<()>; PATH_WRITE_STRIPES],
}

const PATH_WRITE_STRIPES: usize = 32;

/// Deterministic accounting for the text and secondary indexes owned by a
/// [`FileIndex`]. Opaque tree-sitter allocations are intentionally not guessed.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileIndexMemoryStats {
    pub source_text_bytes: usize,
    pub index_bytes: usize,
    pub cached_tree_count: usize,
    pub tracked_bytes: usize,
}

impl FileIndex {
    pub fn new() -> Self {
        Self {
            files: DashMap::new(),
            objects: DashMap::new(),
            path_to_object: DashMap::new(),
            file_metadata: DashMap::new(),
            racy: dashmap::DashSet::new(),
            object_info: DashMap::new(),
            object_infos: DashMap::new(),
            extensions: extensions::ExtensionIndex::default(),
            file_trees: DashMap::new(),
            file_symbols: DashMap::new(),
            procedures: DashMap::new(),
            path_to_procedures: DashMap::new(),
            dir_app_root: DashMap::new(),
            apps: DashMap::new(),
            text_copies: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            procedure_owner_checks: std::sync::atomic::AtomicUsize::new(0),
            file_gaps: DashMap::new(),
            scan_failure: std::sync::RwLock::new(None),
            utf16: dashmap::DashSet::new(),
            path_writes: std::array::from_fn(|_| std::sync::Mutex::new(())),
        }
    }

    /// How many source texts the readers that return an owned `String` have
    /// copied out of this index. For tests.
    #[doc(hidden)]
    pub fn text_copies(&self) -> usize {
        self.text_copies.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn count_text_copies(&self, count: usize) {
        self.text_copies
            .fetch_add(count, std::sync::atomic::Ordering::Relaxed);
    }

    /// Replace every primary and secondary index with a completely staged
    /// generation.
    ///
    /// Callers that publish this into a live workspace must hold their
    /// workspace-generation write lock so readers cannot observe the brief
    /// clear-and-move window.
    pub fn replace_with(&self, replacement: FileIndex) {
        self.files.clear();
        self.objects.clear();
        self.path_to_object.clear();
        self.file_metadata.clear();
        self.racy.clear();
        self.object_info.clear();
        self.object_infos.clear();
        self.extensions.replace_with(replacement.extensions);
        self.file_trees.clear();
        self.file_symbols.clear();
        self.procedures.clear();
        self.path_to_procedures.clear();
        self.dir_app_root.clear();
        self.apps.clear();
        self.utf16.clear();
        self.publish_gaps(&[]);

        for (key, value) in replacement.files {
            self.files.insert(key, value);
        }
        for (key, value) in replacement.objects {
            self.objects.insert(key, value);
        }
        for (key, value) in replacement.path_to_object {
            self.path_to_object.insert(key, value);
        }
        for (key, value) in replacement.file_metadata {
            self.file_metadata.insert(key, value);
        }
        for key in replacement.racy {
            self.racy.insert(key);
        }
        for (key, value) in replacement.object_info {
            self.object_info.insert(key, value);
        }
        for (key, value) in replacement.object_infos {
            self.object_infos.insert(key, value);
        }
        for (key, value) in replacement.file_trees {
            self.file_trees.insert(key, value);
        }
        for (key, value) in replacement.file_symbols {
            self.file_symbols.insert(key, value);
        }
        for (key, value) in replacement.procedures {
            self.procedures.insert(key, value);
        }
        for (key, value) in replacement.path_to_procedures {
            self.path_to_procedures.insert(key, value);
        }
        for (key, value) in replacement.dir_app_root {
            self.dir_app_root.insert(key, value);
        }
        for (key, value) in replacement.apps {
            self.apps.insert(key, value);
        }
        for key in replacement.utf16 {
            self.utf16.insert(key);
        }
        for (key, value) in replacement.file_gaps {
            self.file_gaps.insert(key, value);
        }
        if let Some(failure) = replacement
            .scan_failure
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            self.record_scan_failure(failure);
        }
    }

    pub fn memory_stats(&self) -> FileIndexMemoryStats {
        let source_text_bytes = self
            .files
            .iter()
            .map(|entry| entry.value().capacity())
            .sum();
        // The secondary structures contain paths, names, vectors, and metadata.
        // Count their concrete values/keys without pretending to know DashMap
        // bucket allocation or tree-sitter tree allocation sizes.
        let index_bytes = self
            .objects
            .iter()
            .map(|entry| {
                entry.key().capacity()
                    + entry
                        .value()
                        .iter()
                        .map(|owner| {
                            owner.kind.capacity()
                                + owner.path.as_os_str().len()
                                + std::mem::size_of_val(owner)
                        })
                        .sum::<usize>()
            })
            .sum::<usize>()
            + self
                .path_to_object
                .iter()
                .map(|entry| entry.key().as_os_str().len() + entry.value().capacity())
                .sum::<usize>()
            + self
                .file_metadata
                .iter()
                .map(|entry| entry.key().as_os_str().len() + std::mem::size_of_val(entry.value()))
                .sum::<usize>()
            + self
                .object_info
                .iter()
                .map(|entry| {
                    entry.key().as_os_str().len()
                        + entry.value().kind.capacity()
                        + entry.value().name.capacity()
                        + std::mem::size_of_val(entry.value())
                })
                .sum::<usize>()
            + self
                .object_infos
                .iter()
                .map(|entry| {
                    entry.key().as_os_str().len()
                        + entry
                            .value()
                            .iter()
                            .map(|info| {
                                info.kind.capacity()
                                    + info.name.capacity()
                                    + std::mem::size_of_val(info)
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
            + self
                .file_symbols
                .iter()
                .map(|entry| {
                    entry.key().as_os_str().len()
                        + entry.value().capacity()
                            * std::mem::size_of::<al_syntax::types::SyntaxDocumentSymbol>()
                })
                .sum::<usize>()
            + self
                .procedures
                .iter()
                .map(|entry| {
                    entry.key().capacity()
                        + entry.value().len() * std::mem::size_of::<CachedProcedureInfo>()
                })
                .sum::<usize>()
            + self
                .path_to_procedures
                .iter()
                .map(|entry| {
                    entry.key().as_os_str().len()
                        + entry.value().iter().map(String::capacity).sum::<usize>()
                })
                .sum::<usize>()
            + self.extensions.tracked_bytes();
        FileIndexMemoryStats {
            source_text_bytes,
            index_bytes,
            cached_tree_count: self.file_trees.len(),
            tracked_bytes: source_text_bytes + index_bytes,
        }
    }

    pub fn lookup_procedures(&self, name: &str) -> Option<Vec<CachedProcedureInfo>> {
        self.procedures
            .get(&name.identifier_key())
            .map(|v| v.value().clone())
    }

    /// Get the cached parse tree and text for a workspace file (not an open document).
    ///
    /// Returns `(text, tree)` from the cache. Background files are always cached
    /// at index time via `add_file_with_meta`, so a miss means the file was never indexed.
    ///
    /// The `(text, tree)` pair is stored under a single `Arc` in `file_trees`,
    /// so one `get` returns a mutually-consistent pair from the same indexing
    /// pass, so a concurrent re-index cannot produce a torn read.
    pub fn get_cached_parse(&self, path: &Path) -> Option<(String, tree_sitter::Tree)> {
        let pair = self.file_trees.get(path)?.value().clone();
        self.count_text_copies(1);
        Some((pair.0.clone(), pair.1.clone()))
    }

    /// The shared `(text, tree)` entry for `path`, without copying it.
    ///
    /// Each re-index of `path` stores a new `Arc`, so `Arc::ptr_eq` on two
    /// results tells whether the file was re-indexed in between.
    pub fn cached_parse_entry(
        &self,
        path: &Path,
    ) -> Option<std::sync::Arc<(String, tree_sitter::Tree)>> {
        self.file_trees
            .get(path)
            .map(|entry| std::sync::Arc::clone(entry.value()))
    }

    /// Symbols from a single indexing pass. As with [`Self::cached_parse_entry`],
    /// readers can inspect them without holding a map lock or copying the
    /// nested scopes. A reindex replaces the entry without changing old readers.
    pub fn cached_symbol_entry(
        &self,
        path: &Path,
    ) -> Option<std::sync::Arc<Vec<al_syntax::SyntaxDocumentSymbol>>> {
        self.file_symbols
            .get(path)
            .map(|entry| std::sync::Arc::clone(entry.value()))
    }

    /// Returns the symbols extracted at index time.
    pub fn get_cached_symbols(
        &self,
        path: &Path,
    ) -> Option<Vec<al_syntax::types::SyntaxDocumentSymbol>> {
        self.cached_symbol_entry(path).as_deref().cloned()
    }

    /// Skips hidden directories, `node_modules`, `.alpackages`, and symlinks.
    /// On a re-scan, indexed files that no longer
    /// exist on disk are removed from every index (primary + secondary
    /// object-name / object-id / procedure maps).
    ///
    /// A file that cannot be read, is not text, or is over
    /// [`MAX_AL_FILE_BYTES`] is skipped and reported; the other files are
    /// indexed. A walk failure, an inspection failure, or a total over
    /// [`MAX_WORKSPACE_SOURCE_BYTES`] fails the scan before anything is
    /// published, so the previous generation stays in place. [`Self::gaps`]
    /// answers what is missing after either.
    pub fn scan(&self, root: &Path) -> Result<usize, ScanError> {
        self.scan_reporting(root).map(|(found, _)| found)
    }

    /// Like [`Self::scan`], and also returns each skipped file with its reason.
    /// The count is the number of `.al` files found, skipped files included.
    pub fn scan_reporting(&self, root: &Path) -> Result<(usize, Vec<IndexGap>), ScanError> {
        self.scan_reporting_in(root, None)
    }

    /// Like [`Self::scan_reporting`], using the caller's bounded indexing pool
    /// for independent parses. Without a pool, stay on the calling thread.
    pub fn scan_reporting_in(
        &self,
        root: &Path,
        pool: Option<&rayon::ThreadPool>,
    ) -> Result<(usize, Vec<IndexGap>), ScanError> {
        self.scan_files([root], pool, None)
            .inspect_err(|error| self.record_scan_failure(IndexGap::new(root, error)))
    }

    /// Scan only selected immediate child trees, without loose files at the root.
    /// Repeated single-root scans prune each other's entries. One walk keeps
    /// the file limit, publication order and skipped files workspace-wide.
    pub fn scan_child_trees_in(
        &self,
        root: &Path,
        pool: Option<&rayon::ThreadPool>,
        include: impl Fn(&Path) -> bool,
    ) -> Result<(usize, Vec<IndexGap>), ScanError> {
        self.scan_files([root], pool, Some(&include))
            .inspect_err(|error| self.record_scan_failure(IndexGap::new(root, error)))
    }

    /// Scan disjoint editor folders as one generation. A scan per folder
    /// would reset the file and byte limits and prune the preceding folder.
    pub fn scan_folders_in(
        &self,
        folders: &[PathBuf],
        pool: Option<&rayon::ThreadPool>,
    ) -> Result<(usize, Vec<IndexGap>), ScanError> {
        self.scan_files(folders.iter().map(PathBuf::as_path), pool, None)
            .inspect_err(|error| {
                if let Some(root) = folders.first() {
                    self.record_scan_failure(IndexGap::new(root, error));
                }
            })
    }

    fn scan_files<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a Path>,
        pool: Option<&rayon::ThreadPool>,
        children: Option<&dyn Fn(&Path) -> bool>,
    ) -> Result<(usize, Vec<IndexGap>), ScanError> {
        let mut paths = Vec::new();
        for root in roots {
            collect_selected_files(root, children, &mut paths)?;
        }
        paths.sort_unstable();
        let staged = stage_files(&paths, &self.racy)?;
        let on_disk: std::collections::HashSet<PathBuf> = paths.iter().cloned().collect();

        if let Some(pool) =
            pool.filter(|pool| pool.current_num_threads() > 1 && staged.files.len() > 1)
        {
            use rayon::prelude::*;
            // Keep the original publication order (including duplicate
            // owners). Rayon's indexed collect preserves it. Limit how many
            // trees and declaration lists are staged at once on large apps.
            let mut files = staged.files.into_iter();
            let batch_size = pool.current_num_threads() * 16;
            while files.len() > 0 {
                let batch: Vec<_> = files.by_ref().take(batch_size).collect();
                let parsed: Vec<_> = pool.install(|| {
                    batch
                        .into_par_iter()
                        .map(|(path, source, metadata)| {
                            self.stage_source(path, source, Some(metadata))
                        })
                        .collect()
                });
                for file in parsed {
                    self.add_staged(file);
                }
            }
        } else {
            for (path, source, metadata) in staged.files {
                self.add_source_with_meta(path, source, Some(metadata));
            }
        }

        // A skipped file keeps no entries from an earlier scan, as in incremental_scan.
        for gap in staged.skipped.iter().filter(|gap| drops_entries(gap)) {
            self.remove_file(&gap.path);
        }

        // Drop entries for files that disappeared from disk between scans.
        // remove_file already cleans the secondary maps (object-name,
        // object-id, procedures, file_metadata, file_trees, file_symbols).
        let indexed_paths: Vec<PathBuf> = self.files.iter().map(|e| e.key().clone()).collect();
        for path in indexed_paths {
            if !on_disk.contains(&path) {
                self.remove_file(&path);
            }
        }
        self.publish_gaps(&staged.skipped);
        Ok((paths.len(), staged.skipped))
    }

    /// Incrementally scan a directory tree for changed `.al` files.
    ///
    /// Compared to [`Self::scan`], this method:
    /// - Skips files whose mtime and size have not changed since the last scan.
    /// - Re-parses and re-indexes only changed or new files.
    /// - Removes files that were deleted from disk.
    ///
    /// Returns a [`ScanDelta`] describing what was added/changed/removed.
    /// The first call after construction behaves like a full scan (no prior
    /// metadata recorded).
    pub fn incremental_scan(&self, root: &Path) -> Result<ScanDelta, ScanError> {
        self.incremental_scan_with(root, read_stable_file)
            .inspect_err(|error| self.record_scan_failure(IndexGap::new(root, error)))
    }

    /// [`Self::incremental_scan`] with the file reader as a parameter, so a
    /// test can fail one read.
    fn incremental_scan_with(
        &self,
        root: &Path,
        read: impl Fn(&Path, &FileMetadata) -> Result<SourceText, ScanError>,
    ) -> Result<ScanDelta, ScanError> {
        let traversal = std::time::Instant::now();
        let mut delta = ScanDelta::default();
        let paths = collect_al_files(root)?;
        let on_disk: std::collections::HashSet<PathBuf> = paths.iter().cloned().collect();
        let metadata = strict_metadata_for_paths(&paths, &mut delta.skipped)?;
        let mut staged = Vec::new();

        // The owner each indexed file was parsed with is only recorded in the
        // directory memo. The loop below finds the owners on disk in a new
        // memo, so it sees an `app.json` added, removed or moved since the
        // last scan. The new memo replaces the old one only when the loop
        // succeeds: a failed scan keeps the old owners, so the next scan sees
        // the change again.
        let previous_owner: std::collections::HashMap<PathBuf, Option<PathBuf>> = self
            .file_metadata
            .iter()
            .map(|entry| (entry.key().clone(), self.app_root_for(entry.key())))
            .collect();
        let mut fresh_roots: std::collections::HashMap<PathBuf, Option<PathBuf>> =
            std::collections::HashMap::new();
        // An app whose `app.json` is gone reads as no app again.
        self.apps
            .retain(|app_root, _| app_root.join("app.json").is_file());

        // An edited `app.json` changes how every file of that app parses
        // (`preprocessorSymbols`) and how its objects rank. Reread each known
        // app and reparse the files of an app whose identity changed. The new
        // identities are written to `self.apps` only when every read below
        // succeeds: a failed scan leaves the old identity, so the next scan
        // sees the change again.
        let mut stale_apps = std::collections::HashSet::new();
        let mut fresh_apps = std::collections::HashMap::new();
        let known_apps: Vec<PathBuf> = self.apps.iter().map(|e| e.key().clone()).collect();
        for app_root in known_apps {
            let app_json = app_root.join("app.json");
            let fresh = match AppIdentity::read(&app_json) {
                Ok(fresh) => fresh,
                Err(reason) => {
                    tracing::warn!(path = %app_json.display(), %reason, "app.json refused, keeping the last identity");
                    continue;
                }
            };
            if self.apps.get(&app_root).is_some_and(|old| *old != fresh) {
                fresh_apps.insert(app_root.clone(), fresh);
                stale_apps.insert(app_root);
            }
        }

        for (path, current_meta) in &metadata {
            let owner = app_root_in(&mut fresh_roots, path);
            let owner_changed = previous_owner
                .get(path)
                .is_some_and(|previous| *previous != owner);
            let app_changed = owner_changed
                || (!stale_apps.is_empty()
                    && owner
                        .as_ref()
                        .is_some_and(|app_root| stale_apps.contains(app_root)));
            let unchanged = !app_changed
                && self
                    .file_metadata
                    .get(path)
                    .is_some_and(|prev| *prev == *current_meta);
            if unchanged && !self.racy.contains(path) {
                continue;
            }
            let (source, read_meta) = match read_settled(path, current_meta, &read) {
                Ok(read) => read,
                Err(err) => {
                    set_aside(err, &mut delta.skipped, &self.racy)?;
                    continue;
                }
            };
            if unchanged
                && self
                    .files
                    .get(path)
                    .is_some_and(|indexed| *indexed.value() == source.text)
                && read_meta == *current_meta
            {
                // Racy but the same text: settled once the tick has passed.
                if !is_racy(current_meta, SystemTime::now()) {
                    self.racy.remove(path);
                }
                continue;
            }
            staged.push((path.clone(), source, read_meta));
        }

        let traversal_us = traversal.elapsed().as_micros() as u64;
        let applying = std::time::Instant::now();
        // Discovery and every changed-file read completed successfully. Only
        // now publish the new generation and evict deleted paths.
        self.dir_app_root.clear();
        for (dir, found) in fresh_roots {
            self.dir_app_root.insert(dir, found);
        }
        for (app_root, identity) in fresh_apps {
            self.apps.insert(app_root, identity);
        }
        for (path, source, metadata) in staged {
            let before = self.topology_of(&path);
            self.add_source_with_meta(path.clone(), source, Some(metadata));
            let after = self.topology_of(&path);
            delta.topology_changed |= before != after;
            delta.changed.push(path);
        }

        // A skipped file that was indexed loses its entries. It is listed as
        // changed, and the next scan retries it.
        for gap in delta.skipped.iter().filter(|gap| drops_entries(gap)) {
            let path = &gap.path;
            if !self.files.contains_key(path) {
                continue;
            }
            let before = self.topology_of(path);
            self.remove_file(path);
            delta.topology_changed |= before != self.topology_of(path);
            delta.changed.push(path.clone());
        }

        // Only a file this index read from disk (it has recorded metadata) and
        // that is gone now is a deletion. An entry added in memory never had
        // a file, and one outside `root` was not this scan's to find.
        let deleted: Vec<PathBuf> = self
            .file_metadata
            .iter()
            .map(|entry| entry.key().clone())
            .filter(|path| path.starts_with(root) && !on_disk.contains(path))
            .collect();
        for path in deleted {
            self.remove_file(&path);
            delta.topology_changed = true;
            delta.removed.push(path);
        }
        self.publish_gaps(&delta.skipped);
        tracing::debug!(
            traversal_us,
            apply_us = applying.elapsed().as_micros() as u64,
            "incremental source scan"
        );
        Ok(delta)
    }

    /// If the file is already indexed, the old object-name mapping is
    /// removed before the new one is inserted, so no stale entries remain.
    /// Records current mtime+size so `incremental_scan` can skip this file
    /// if it hasn't changed since.
    pub fn add_file(&self, path: PathBuf, content: String) {
        self.add_file_with_meta(path, content, None);
    }

    /// Like [`Self::add_file`] for text [`read_source`] read from `path`.
    pub fn add_source(&self, path: PathBuf, source: SourceText) {
        self.add_source_with_meta(path, source, None);
    }

    fn add_source_with_meta(&self, path: PathBuf, source: SourceText, meta: Option<FileMetadata>) {
        self.set_encoding(&path, source.utf16);
        self.add_file_with_meta(path, source.text, meta);
    }

    fn set_encoding(&self, path: &Path, utf16: bool) {
        if utf16 {
            self.utf16.insert(path.to_path_buf());
        } else {
            self.utf16.remove(path);
        }
    }

    /// Like [`add_file`] but accepts pre-read metadata to avoid a redundant
    /// `stat()` when the caller already has it (e.g., `incremental_scan`).
    fn add_file_with_meta(&self, path: PathBuf, content: String, meta: Option<FileMetadata>) {
        self.record_metadata(&path, meta);
        let symbols = self.preprocessor_symbols_for(&path);
        // Indexing only needs declarations. The diagnostics pass collects
        // errors from this same tree after the editor's debounce.
        let tree = al_syntax::AlParser::parse_editor_tree(&content, &symbols, None);
        self.replace_file_entries(path, content, &tree);
    }

    /// The caller re-read the indexed source and checked that the entry
    /// still matches. A first save needs a metadata entry so the next scan
    /// notices a deletion even if the editor already indexed the exact text.
    pub fn confirm_disk_source(&self, path: &Path, meta: FileMetadata) {
        self.record_metadata(path, Some(meta));
    }

    fn record_metadata(&self, path: &Path, meta: Option<FileMetadata>) {
        let meta = meta.or_else(|| FileMetadata::read(path));
        if let Some(m) = meta {
            if is_racy(&m, SystemTime::now()) {
                self.racy.insert(path.to_path_buf());
            } else {
                self.racy.remove(path);
            }
            self.file_metadata.insert(path.to_path_buf(), m);
        }
    }

    /// Add a file to the index using a pre-parsed tree, skipping the internal parse.
    ///
    /// Used by `on_document_change` in `al_workspace` to avoid a double-parse:
    /// the caller parses once to warm the document cache, then passes the same tree here.
    ///
    /// Mappings the file no longer declares are removed.
    pub fn add_file_with_tree(&self, path: PathBuf, content: String, tree: tree_sitter::Tree) {
        // Snapshot the two entries under the same path lock used to publish
        // them. Their Arcs keep the previous generation alive while we walk
        // without blocking another writer.
        let previous = {
            let _writer = self.lock_path(&path);
            self.cached_parse_entry(&path)
                .zip(self.cached_symbol_entry(&path))
        };
        let Some((parse, symbols)) = previous else {
            return self.replace_file_entries(path, content, &tree);
        };
        let declarations = FileDeclarations {
            objects: collect_object_declarations(&tree, &content),
            symbols: al_syntax::symbols::extract_document_symbols_after_edit(
                &tree, &content, &parse.1, &parse.0, &symbols,
            ),
        };
        self.publish_declarations(path, content, &tree, declarations);
    }

    /// Parse `source`, read from `path` with `metadata` taken before the
    /// read, as [`Self::add_source`] would, without changing the index.
    /// [`Self::add_staged`] adds it later.
    pub fn stage_source(
        &self,
        path: PathBuf,
        source: SourceText,
        metadata: Option<FileMetadata>,
    ) -> StagedSource {
        let symbols = self.preprocessor_symbols_for(&path);
        let tree = al_syntax::AlParser::parse_editor_tree(&source.text, &symbols, None);
        StagedSource {
            declarations: FileDeclarations::collect(&tree, &source.text),
            path,
            source,
            metadata,
            symbols,
            tree,
        }
    }

    /// Whether the index holds `source` as the text of `path`.
    pub fn holds_source(&self, path: &Path, source: &SourceText) -> bool {
        self.utf16.contains(path) == source.utf16 && self.holds_text(path, &source.text)
    }

    /// Compare a decoded editor buffer without cloning the indexed text.
    /// An incomplete entry must still be replaced, even when its text matches.
    pub fn holds_text(&self, path: &Path, text: &str) -> bool {
        !self.file_gaps.contains_key(path)
            && self
                .files
                .get(path)
                .is_some_and(|indexed| indexed.value() == text)
    }

    /// An editor may use LF for a CRLF file. AL names and LSP positions
    /// then match, but byte offsets differ. Never reuse a tree on this
    /// comparison alone. A final newline still changes the last position.
    pub fn holds_editor_lines(&self, path: &Path, text: &str) -> bool {
        !self.file_gaps.contains_key(path)
            && self.files.get(path).is_some_and(|indexed| {
                indexed.value() == text
                    || (indexed.ends_with('\n') == text.ends_with('\n')
                        && indexed.lines().eq(text.lines()))
            })
    }

    /// Add a source [`Self::stage_source`] parsed. It is parsed again when
    /// the preprocessor symbols of its app changed since.
    pub fn add_staged(&self, staged: StagedSource) {
        let StagedSource {
            path,
            source,
            metadata,
            symbols,
            tree,
            declarations,
        } = staged;
        if self.preprocessor_symbols_for(&path) != symbols {
            self.add_source_with_meta(path, source, metadata);
            return;
        }
        self.set_encoding(&path, source.utf16);
        self.record_metadata(&path, metadata);
        self.publish_declarations(path, source.text, &tree, declarations);
    }

    /// Re-index `path`, replacing its entries rather than removing them first.
    ///
    /// Each object and procedure name the file still declares has its owner
    /// list swapped under one map-entry lock, and only the names it no longer
    /// declares are removed afterwards. Removing everything first left a
    /// window in which a request on another daemon connection found the
    /// file's objects missing while a refresh re-indexed it.
    fn replace_file_entries(&self, path: PathBuf, content: String, tree: &tree_sitter::Tree) {
        let declarations = FileDeclarations::collect(tree, &content);
        self.publish_declarations(path, content, tree, declarations);
    }

    /// Serialise writers of one path. A file's entries live in several maps
    /// and each DashMap entry lock covers one of them, so two writers of the
    /// same file (an editor change and a rescan) could interleave and leave
    /// the text of one version with the objects of the other. Paths share
    /// one of [`PATH_WRITE_STRIPES`] mutexes by hash. Readers take none.
    fn lock_path(&self, path: &Path) -> std::sync::MutexGuard<'_, ()> {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        path.hash(&mut hasher);
        let stripe = (hasher.finish() % PATH_WRITE_STRIPES as u64) as usize;
        self.path_writes[stripe]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn publish_declarations(
        &self,
        path: PathBuf,
        content: String,
        tree: &tree_sitter::Tree,
        declarations: FileDeclarations,
    ) {
        let _writer = self.lock_path(&path);
        self.file_gaps.remove(&path);
        let old_objects = self
            .path_to_object
            .get(&path)
            .map(|names| names.value().clone())
            .unwrap_or_default();
        self.index_from_result(path.clone(), content, tree, declarations);
        let new_objects = self
            .path_to_object
            .get(&path)
            .map(|names| names.value().clone())
            .unwrap_or_default();
        for name in old_objects
            .iter()
            .filter(|name| !new_objects.contains(name))
        {
            self.remove_owned_object_mapping(name, &path);
        }
    }

    /// Snapshot the per-path procedure-name list as it currently stands in
    /// the index. Used to detect topology changes between two consecutive
    /// indexings of the same file: if the post-edit set equals the pre-edit
    /// set, only the call-edge cache needs to be invalidated.
    /// The objects `path` declares, as `(kind, id, name)` in lowercase, and
    /// its procedure names: what a change must alter before cross-file graphs
    /// built from this file are out of date.
    // A private pair compared whole with `==`; a named alias would be read
    // only here.
    #[allow(clippy::type_complexity)]
    fn topology_of(&self, path: &Path) -> (Vec<(String, Option<i64>, String)>, Vec<String>) {
        let objects = self
            .object_infos
            .get(path)
            .map(|infos| {
                infos
                    .iter()
                    .map(|info| {
                        (
                            info.kind.to_ascii_lowercase(),
                            info.id,
                            info.name.identifier_key(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut procedures = self.procedures_snapshot(path);
        procedures.sort();
        (objects, procedures)
    }

    pub fn procedures_snapshot(&self, path: &Path) -> Vec<String> {
        self.path_to_procedures
            .get(path)
            .map(|v| v.value().clone())
            .unwrap_or_default()
    }

    /// Core indexing body: populate all index maps from a parsed tree.
    ///
    /// Called by both `add_file_with_meta` (after an internal parse) and
    /// `add_file_with_tree` (after a caller-supplied parse). The tree must
    /// correspond to `content`.
    ///
    /// All secondary maps must be updated together when this method changes.
    fn index_from_result(
        &self,
        path: PathBuf,
        content: String,
        tree: &tree_sitter::Tree,
        declarations: FileDeclarations,
    ) {
        // Cache the (text, tree) pair atomically under one Arc so a concurrent
        // reader can never observe a torn text/tree combination.
        self.file_trees.insert(
            path.clone(),
            std::sync::Arc::new((content.clone(), tree.clone())),
        );
        let infos = declarations.objects;
        self.extensions.index(&path, &infos, tree, &content);
        if infos.is_empty() {
            self.object_info.remove(&path);
            self.object_infos.remove(&path);
            self.path_to_object.remove(&path);
        } else {
            let app_root = self.app_root_for(&path);
            // This file's owners per name, swapped in under one entry lock
            // each: same-named owners in other files (a second app in the
            // same workspace root) survive, and a reader never sees the name
            // without this file's current owner.
            let mut by_name: Vec<(String, Vec<ObjectEntry>)> = Vec::new();
            for info in &infos {
                if info.name.is_empty() {
                    continue;
                }
                let obj_name = info.name.identifier_key();
                let entry = ObjectEntry {
                    kind: info.kind.clone(),
                    path: path.clone(),
                    app_root: app_root.clone(),
                };
                match by_name.iter_mut().find(|(name, _)| *name == obj_name) {
                    Some((_, entries)) => entries.push(entry),
                    None => by_name.push((obj_name, vec![entry])),
                }
            }
            let mut declared_names = Vec::with_capacity(by_name.len());
            for (obj_name, entries) in by_name {
                let mut owners = self.objects.entry(obj_name.clone()).or_default();
                owners.retain(|e| e.path != path);
                owners.extend(entries);
                drop(owners);
                declared_names.push(obj_name);
            }
            self.path_to_object.insert(path.clone(), declared_names);
            // `object_info` keeps its historical "the file's object" meaning:
            // the first declaration in document order.
            self.object_info
                .insert(path.clone(), infos.first().expect("non-empty").clone());
            self.object_infos.insert(path.clone(), infos);
        }

        // Index procedure/event names for O(1) go-to-definition.
        // Inline the AlSymbolKind::Function/Event predicate here to avoid an
        // upward dependency from file_index (core infrastructure) into the
        // queries module (higher-level LSP feature code).
        let doc_symbols = declarations.symbols;
        // Keep first declaration order for snapshots, and source order within
        // each overload group. Re-scanning every preceding name for each
        // declaration made an edit quadratic in the number of procedures.
        let mut by_name = std::collections::HashMap::<String, Vec<CachedProcedureInfo>>::new();
        let mut proc_names = Vec::new();
        for sym in &doc_symbols {
            if let Some(children) = &sym.children {
                for child in children {
                    let kind = child.kind;
                    let is_proc = matches!(
                        kind,
                        al_syntax::types::SyntaxSymbolKind::Function
                            | al_syntax::types::SyntaxSymbolKind::Event
                    );
                    if is_proc {
                        let proc_key = child.name.identifier_key();
                        let info = CachedProcedureInfo {
                            file: path.clone(),
                            selection_range: child.selection_range,
                        };
                        by_name
                            .entry(proc_key.clone())
                            .or_insert_with(|| {
                                proc_names.push(proc_key);
                                Vec::new()
                            })
                            .push(info);
                    }
                }
            }
        }
        if proc_names.is_empty() {
            self.remove_procedures_for_file(&path);
        } else {
            // Lock the path before any name, including for removal. Two
            // writers of a new file must not both append its declarations.
            let mut previous = self.path_to_procedures.entry(path.clone()).or_default();
            for (proc_key, infos) in &mut by_name {
                let mut entries = self.procedures.entry(proc_key.clone()).or_default();
                // A first publication cannot replace an owner. Scanning all
                // the other files here was quadratic for common names like Run.
                if !previous.is_empty() {
                    #[cfg(test)]
                    self.procedure_owner_checks
                        .fetch_add(entries.len(), std::sync::atomic::Ordering::Relaxed);
                    entries.retain(|e| e.file != path);
                }
                entries.append(infos);
            }
            for name in previous.iter() {
                if !by_name.contains_key(name) {
                    self.remove_owned_procedure(name, &path);
                }
            }
            *previous = proc_names;
        }

        self.file_symbols
            .insert(path.clone(), std::sync::Arc::new(doc_symbols));

        self.files.insert(path, content);
    }

    pub fn remove_file(&self, path: &Path) {
        let _writer = self.lock_path(path);
        self.file_gaps.remove(path);
        self.utf16.remove(path);
        self.files.remove(path);
        self.file_metadata.remove(path);
        self.racy.remove(path);
        self.file_trees.remove(path);
        self.file_symbols.remove(path);
        self.object_info.remove(path);
        self.object_infos.remove(path);
        self.extensions.remove_file(path);
        self.remove_procedures_for_file(path);
        if let Some((_, obj_names)) = self.path_to_object.remove(path) {
            for obj_name in obj_names {
                self.remove_owned_object_mapping(&obj_name, path);
            }
        }
    }

    /// Drop only the owner declared by `path`, keeping same-named owners of
    /// other kinds. A table `Foo` and a page `Foo` are separate entries
    /// under `objects["foo"]`, so removing the table's file leaves the page
    /// findable. The key is removed only when its last owner is gone.
    fn remove_owned_object_mapping(&self, obj_name: &str, path: &Path) {
        use dashmap::mapref::entry::Entry;
        if let Entry::Occupied(mut occ) = self.objects.entry(obj_name.to_string()) {
            occ.get_mut().retain(|e| e.path != path);
            if occ.get().is_empty() {
                occ.remove();
            }
        }
    }

    /// First owner of `name`, regardless of kind. For callers that don't carry
    /// a kind; kind-aware callers should use [`object_path_of_kind`].
    ///
    /// [`object_path_of_kind`]: Self::object_path_of_kind
    pub fn object_path(&self, name: &str) -> Option<PathBuf> {
        self.objects
            .get(&name.identifier_key())
            .and_then(|owners| owners.first().map(|e| e.path.clone()))
    }

    /// The owner of `name` whose kind is one of `kinds` (case-insensitive) —
    /// e.g. resolving `Enum Foo` passes `["enum", "enumextension"]` so a
    /// same-named table can never win.
    pub fn object_path_of_kind(&self, name: &str, kinds: &[&str]) -> Option<PathBuf> {
        self.objects.get(&name.identifier_key()).and_then(|owners| {
            owners
                .iter()
                .find(|e| kinds.iter().any(|k| e.kind.eq_ignore_ascii_case(k)))
                .map(|e| e.path.clone())
        })
    }

    /// Every object declared in `path`, in document order.
    pub fn object_infos_in(&self, path: &Path) -> Vec<CachedObjectInfo> {
        self.object_infos
            .get(path)
            .map(|infos| infos.value().clone())
            .or_else(|| self.object_info.get(path).map(|info| vec![info.clone()]))
            .unwrap_or_default()
    }

    /// The declaration of `name` in `path`, of `kind` when one is given.
    ///
    /// A file declaring `table 50100 "Shipment Header"` then
    /// `table 50101 "Shipment Line"` answers for either, where
    /// [`Self::object_info`] only ever describes the header.
    pub fn object_info_named(
        &self,
        path: &Path,
        name: &str,
        kind: Option<&str>,
    ) -> Option<CachedObjectInfo> {
        self.object_infos_in(path).into_iter().find(|info| {
            info.name.is_identifier(name)
                && kind.is_none_or(|expected| info.kind.eq_ignore_ascii_case(expected))
        })
    }

    /// The object declaration whose source range covers `byte_offset`.
    pub fn object_info_at_byte(&self, path: &Path, byte_offset: usize) -> Option<CachedObjectInfo> {
        self.object_infos_in(path)
            .into_iter()
            .find(|info| byte_offset >= info.range.start_byte && byte_offset < info.range.end_byte)
    }

    /// The app root of `file`: the nearest ancestor directory holding an
    /// `app.json`. Memoized per directory.
    pub fn app_root_for(&self, file: &Path) -> Option<PathBuf> {
        let start = file.parent()?;
        let (found, visited) = walk_to_app_root(start, |dir| {
            self.dir_app_root.get(dir).map(|c| c.value().clone())
        });
        for dir in visited {
            self.dir_app_root.insert(dir, found.clone());
        }
        found
    }

    /// The `preprocessorSymbols` of the app that owns `file`, empty when the
    /// file has no app or the app defines none.
    pub fn preprocessor_symbols_for(&self, file: &Path) -> std::sync::Arc<[String]> {
        self.app_root_for(file)
            .map(|root| self.app_identity(&root).preprocessor_symbols)
            .unwrap_or_default()
    }

    /// Runtime of the app owning this file. Use the watched manifest,
    /// including for a nested app or an open tab with unsaved changes.
    pub fn runtime_for(&self, file: &Path) -> Option<(u32, u32)> {
        let root = self.app_root_for(file)?;
        if let Some(app) = self.apps.get(&root) {
            return app.runtime;
        }
        self.app_identity(&root).runtime
    }

    /// Target and identity of the calling app, including a nested app
    /// whose manifest changed while its source file was open.
    pub fn package_context_for(
        &self,
        file: &Path,
    ) -> (
        Target,
        Option<std::sync::Arc<al_types::app_json::ModuleIdentity>>,
    ) {
        let Some(root) = self.app_root_for(file) else {
            return Default::default();
        };
        if let Some(app) = self.apps.get(&root) {
            return (app.target, app.module.clone());
        }
        let app = self.app_identity(&root);
        (app.target, app.module)
    }

    /// Compiler target of the nearest app. Without a manifest AL uses Cloud.
    pub fn target_for(&self, file: &Path) -> Target {
        self.package_context_for(file).0
    }

    /// Project default for bare record members. A file can override this
    /// for individual objects with `#pragma implicitwith`.
    pub fn no_implicit_with_for(&self, file: &Path) -> bool {
        let Some(root) = self.app_root_for(file) else {
            return false;
        };
        if let Some(app) = self.apps.get(&root) {
            return app.no_implicit_with;
        }
        self.app_identity(&root).no_implicit_with
    }

    fn app_identity(&self, app_root: &Path) -> AppIdentity {
        if let Some(cached) = self.apps.get(app_root) {
            return cached.value().clone();
        }
        let app_json = app_root.join("app.json");
        let identity = AppIdentity::read(&app_json).unwrap_or_else(|reason| {
            tracing::warn!(path = %app_json.display(), %reason, "app.json refused, the app gets no identity");
            AppIdentity::default()
        });
        self.apps.insert(app_root.to_path_buf(), identity.clone());
        identity
    }

    /// Rank an owner against the app that `from` belongs to: 0 for the same
    /// app, 1 for an app the referring app depends on, 2 for anything else.
    fn owner_rank(&self, owner: &ObjectEntry, from_app: Option<&PathBuf>) -> u8 {
        let Some(from_app) = from_app else {
            return 2;
        };
        let Some(owner_app) = owner.app_root.as_ref() else {
            return 2;
        };
        if owner_app == from_app {
            return 0;
        }
        let owner_id = self.app_identity(owner_app).id;
        if !owner_id.is_empty()
            && self
                .app_identity(from_app)
                .dependency_ids
                .contains(&owner_id)
        {
            return 1;
        }
        2
    }

    /// Like [`object_path`], but resolved from the perspective of `from`: an
    /// owner in the same app wins, then one in an app that app depends on,
    /// then an object before an extension of its name, then the first by path.
    ///
    /// [`object_path`]: Self::object_path
    pub fn object_path_near(&self, name: &str, from: &Path) -> Option<PathBuf> {
        self.object_path_where(name, Some(from), |_| true)
    }

    /// The owner of `name` whose kind satisfies `kind_matches`, with the app
    /// preference of [`object_path_near`] when the referring file is known.
    ///
    /// [`object_path_near`]: Self::object_path_near
    pub fn object_path_where(
        &self,
        name: &str,
        from: Option<&Path>,
        kind_matches: impl Fn(&str) -> bool,
    ) -> Option<PathBuf> {
        let from_app = from.and_then(|from| self.app_root_for(from));
        let owners = self.objects.get(&name.identifier_key())?;
        owners
            .iter()
            .filter(|e| kind_matches(&e.kind))
            .map(|e| {
                let extension = e.kind.to_ascii_lowercase().ends_with("extension");
                (self.owner_rank(e, from_app.as_ref()), extension, &e.path)
            })
            // Among owners that rank the same, an object comes before an
            // extension that shares its name, then the first path wins, so
            // index order does not pick one.
            .min()
            .map(|(_, _, path)| path.clone())
    }

    /// Every file that declares an object named `name` (all kinds).
    pub fn object_paths(&self, name: &str) -> Vec<PathBuf> {
        self.objects
            .get(&name.identifier_key())
            .map(|owners| owners.iter().map(|e| e.path.clone()).collect())
            .unwrap_or_default()
    }

    /// Total number of indexed objects across all names and kinds.
    pub fn object_count(&self) -> usize {
        self.objects.iter().map(|e| e.value().len()).sum()
    }

    fn remove_procedures_for_file(&self, path: &Path) {
        use dashmap::mapref::entry::Entry;
        if let Entry::Occupied(previous) = self.path_to_procedures.entry(path.to_path_buf()) {
            for proc_name in previous.get() {
                self.remove_owned_procedure(proc_name, path);
            }
            previous.remove();
        }
    }

    /// Drop `path`'s entries for one procedure name, and the name when no
    /// file declares it any more.
    fn remove_owned_procedure(&self, proc_name: &str, path: &Path) {
        // Retain and conditional removal must hold one shard lock.
        use dashmap::mapref::entry::Entry;
        if let Entry::Occupied(mut occ) = self.procedures.entry(proc_name.to_string()) {
            occ.get_mut().retain(|e| e.file != path);
            if occ.get().is_empty() {
                occ.remove();
            }
        }
    }

    pub fn get_content(&self, path: &Path) -> Option<String> {
        let text = self.files.get(path).map(|r| r.value().clone());
        if text.is_some() {
            self.count_text_copies(1);
        }
        text
    }

    pub fn find_by_object_name(&self, name: &str) -> Option<PathBuf> {
        self.object_path(name)
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// Extract cached metadata for *every* top-level object declaration in a
/// parsed AL file, in document order.
///
/// AL legally allows multiple objects per `.al` file;
/// `al_syntax::find_object_declaration` returns only the first, which made
/// all subsequent objects invisible to name lookup. Falls back to the
/// single-object helper for grammar variants that expose the object type
/// directly at the root.
pub fn collect_object_declarations(
    tree: &tree_sitter::Tree,
    content: &str,
) -> Vec<CachedObjectInfo> {
    al_syntax::find_object_declarations(tree, content)
        .into_iter()
        .map(|info| CachedObjectInfo {
            kind: info.kind,
            id: info.id,
            name: info.name,
            range: info.range,
            obsolete_state: tree
                .root_node()
                .descendant_for_byte_range(info.range.start_byte, info.range.end_byte)
                .and_then(|node| al_syntax::binding::ObsoleteState::on(node, content.as_bytes())),
        })
        .collect()
}

/// Read one on-disk AL source that an edit is going to write back, with the
/// same size, file-type, and concurrent-modification guarantees as a workspace
/// scan.
///
/// `Ok(None)` means the path no longer exists. This distinction is used when
/// an editor closes a buffer: a real project file must be restored from disk,
/// while a never-saved transient buffer must be removed from every index.
///
/// A UTF-16 file is refused with [`ScanError::Utf16`]: the edit paths write
/// UTF-8, and would change the file's encoding. [`read_source`] reads it.
pub fn read_source_file(path: &Path) -> Result<Option<String>, ScanError> {
    match read_source(path)? {
        Some(source) if source.utf16 => Err(ScanError::Utf16 {
            path: path.to_path_buf(),
        }),
        source => Ok(source.map(|source| source.text)),
    }
}

/// [`read_source_file`] for a caller that only reads, such as the index. It
/// also decodes UTF-16 with a byte order mark.
pub fn read_source(path: &Path) -> Result<Option<SourceText>, ScanError> {
    Ok(read_source_with_metadata(path)?.map(|(source, _)| source))
}

/// Include the metadata verified against the bytes, even if a concurrent
/// save meant reading the file again. A separate stat can see another save.
pub fn read_source_with_metadata(
    path: &Path,
) -> Result<Option<(SourceText, FileMetadata)>, ScanError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ScanError::InspectPath {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !metadata.file_type().is_file() {
        return Err(ScanError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    let expected = FileMetadata {
        modified: metadata
            .modified()
            .map_err(|source| ScanError::InspectPath {
                path: path.to_path_buf(),
                source,
            })?,
        size: metadata.len(),
    };
    if expected.size > MAX_AL_FILE_BYTES {
        return Err(ScanError::FileTooLarge {
            path: path.to_path_buf(),
            size: expected.size,
            limit: MAX_AL_FILE_BYTES,
        });
    }
    read_settled(path, &expected, read_stable_file).map(Some)
}

impl Default for FileIndex {
    fn default() -> Self {
        Self::new()
    }
}

/// How close to the moment a file is read its mtime has to be for a later
/// same-length rewrite to be able to share it. Covers coarse filesystem clocks
/// (HFS+, exFAT, SMB: one to two seconds).
const RACY_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether a file read at `read_at` with this metadata could be rewritten
/// without its `(mtime, size)` changing.
fn is_racy(metadata: &FileMetadata, read_at: SystemTime) -> bool {
    read_at
        .duration_since(metadata.modified)
        .map_or(true, |age| age < RACY_WINDOW)
}

/// A directory [`collect_al_files`] does not descend into.
fn is_skipped_directory(name: &str) -> bool {
    name.starts_with('.')
        || name.eq_ignore_ascii_case("node_modules")
        || name.eq_ignore_ascii_case(".alpackages")
}

/// Whether a scan of `root` would index `path`: an `.al` file under `root`,
/// reached without a skipped directory or a symlinked one.
///
/// For a single changed path, such as a file-watcher event, which must not
/// index a file the scan leaves out. The file itself is checked when it is
/// read: [`read_source_file`] refuses anything but a regular file.
pub fn is_scanned_path(root: &Path, path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("al"))
        && has_scanned_parent(root, path)
}

/// Only watch app settings inside the same directory tree as AL sources.
pub fn is_scanned_manifest(root: &Path, path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "app.json") && has_scanned_parent(root, path)
}

fn has_scanned_parent(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let mut directory = root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        if components.peek().is_none() {
            // The file name.
            return matches!(component, std::path::Component::Normal(_));
        }
        let std::path::Component::Normal(name) = component else {
            return false;
        };
        if is_skipped_directory(&name.to_string_lossy()) {
            return false;
        }
        directory.push(name);
        match std::fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.file_type().is_symlink() => return false,
            // A deleted file's directory may be gone too; the path is still
            // one the scan could have indexed.
            Ok(_) | Err(_) => {}
        }
    }
    false
}

/// Discover the exact AL source set used by [`FileIndex::scan`].
///
/// Returned paths preserve the caller's root identity instead of
/// canonicalizing it. This is important on platforms such as macOS where
/// lexical aliases (for example `/var` and `/private/var`) can name the same
/// directory: consumers must be able to compare discovery results with the
/// paths stored in the index.
pub fn collect_al_files(root: &Path) -> Result<Vec<PathBuf>, ScanError> {
    let mut files = Vec::new();
    collect_selected_files(root, None, &mut files)?;
    files.sort_unstable();
    Ok(files)
}

fn collect_selected_files(
    root: &Path,
    children: Option<&dyn Fn(&Path) -> bool>,
    files: &mut Vec<PathBuf>,
) -> Result<(), ScanError> {
    let mut directories = vec![root.to_path_buf()];

    while let Some(directory) = directories.pop() {
        let read_dir =
            std::fs::read_dir(&directory).map_err(|source| ScanError::ReadDirectory {
                path: directory.clone(),
                source,
            })?;
        let mut entries = read_dir
            .map(|result| {
                result.map_err(|source| ScanError::ReadDirectoryEntry {
                    path: directory.clone(),
                    source,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort_unstable_by_key(std::fs::DirEntry::path);

        let filter = children.filter(|_| directory == root);
        let mut child_directories = Vec::new();
        for entry in entries {
            let path = entry.path();
            let file_type = entry.file_type().map_err(|source| ScanError::InspectPath {
                path: path.clone(),
                source,
            })?;
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if is_skipped_directory(&entry.file_name().to_string_lossy())
                    || filter.is_some_and(|include| !include(&path))
                {
                    continue;
                }
                child_directories.push(path);
            } else if filter.is_none()
                && file_type.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("al"))
            {
                files.push(path);
                if files.len() > MAX_WORKSPACE_FILES {
                    return Err(ScanError::FileLimit {
                        limit: MAX_WORKSPACE_FILES,
                    });
                }
            }
        }
        // The stack is LIFO; reverse to retain stable lexical traversal.
        child_directories.reverse();
        directories.extend(child_directories);
    }

    Ok(())
}

fn strict_file_metadata(path: &Path) -> Result<FileMetadata, ScanError> {
    let metadata = std::fs::metadata(path).map_err(|source| ScanError::InspectPath {
        path: path.to_path_buf(),
        source,
    })?;
    let modified = metadata
        .modified()
        .map_err(|source| ScanError::InspectPath {
            path: path.to_path_buf(),
            source,
        })?;
    let size = metadata.len();
    if size > MAX_AL_FILE_BYTES {
        return Err(ScanError::FileTooLarge {
            path: path.to_path_buf(),
            size,
            limit: MAX_AL_FILE_BYTES,
        });
    }
    Ok(FileMetadata { modified, size })
}

/// Stats each path. A file over [`MAX_AL_FILE_BYTES`] is set aside in `skipped`
/// and does not count toward the workspace total. Any other failure, and a
/// total over [`MAX_WORKSPACE_SOURCE_BYTES`], fails the scan.
fn strict_metadata_for_paths(
    paths: &[PathBuf],
    skipped: &mut Vec<IndexGap>,
) -> Result<Vec<(PathBuf, FileMetadata)>, ScanError> {
    let mut total = 0u64;
    let mut result = Vec::with_capacity(paths.len());
    for path in paths {
        let metadata = match strict_file_metadata(path) {
            Ok(metadata) => metadata,
            Err(err @ ScanError::FileTooLarge { .. }) => {
                skipped.push(IndexGap::new(path, &err));
                continue;
            }
            // Deleted since the walk. The next scan drops its entries.
            Err(ScanError::InspectPath { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                continue;
            }
            Err(err) => return Err(err),
        };
        total = total
            .checked_add(metadata.size)
            .ok_or(ScanError::WorkspaceTooLarge {
                size: u64::MAX,
                limit: MAX_WORKSPACE_SOURCE_BYTES,
            })?;
        if total > MAX_WORKSPACE_SOURCE_BYTES {
            return Err(ScanError::WorkspaceTooLarge {
                size: total,
                limit: MAX_WORKSPACE_SOURCE_BYTES,
            });
        }
        result.push((path.clone(), metadata));
    }
    Ok(result)
}

/// [`FileIndex::app_root_for`] on a memo of the caller's.
fn app_root_in(
    memo: &mut std::collections::HashMap<PathBuf, Option<PathBuf>>,
    file: &Path,
) -> Option<PathBuf> {
    let start = file.parent()?;
    let (found, visited) = walk_to_app_root(start, |dir| memo.get(dir).cloned());
    for dir in visited {
        memo.insert(dir, found.clone());
    }
    found
}

/// The nearest ancestor of `start` holding an `app.json`, and the directories
/// walked to find it that the memo did not answer. `cached` reads the memo.
fn walk_to_app_root(
    start: &Path,
    cached: impl Fn(&Path) -> Option<Option<PathBuf>>,
) -> (Option<PathBuf>, Vec<PathBuf>) {
    let mut visited = Vec::new();
    for dir in start.ancestors() {
        if let Some(found) = cached(dir) {
            return (found, visited);
        }
        visited.push(dir.to_path_buf());
        if dir.join("app.json").is_file() {
            return (Some(dir.to_path_buf()), visited);
        }
    }
    (None, visited)
}

/// How often a file that changes while it is read is read again before it is
/// reported as unsettled.
const READ_ATTEMPTS: usize = 3;

/// Read `path`, again when it changed while it was read, so a save that
/// overlaps the read does not leave a gap. Returns the metadata the text was
/// read at.
fn read_settled(
    path: &Path,
    expected: &FileMetadata,
    read: impl Fn(&Path, &FileMetadata) -> Result<SourceText, ScanError>,
) -> Result<(SourceText, FileMetadata), ScanError> {
    let mut expected = expected.clone();
    for _ in 1..READ_ATTEMPTS {
        match read(path, &expected) {
            Err(ScanError::ChangedDuringScan { .. }) => expected = metadata_after_read(path)?,
            result => return result.map(|source| (source, expected)),
        }
    }
    read(path, &expected).map(|source| (source, expected))
}

fn read_stable_file(path: &Path, expected: &FileMetadata) -> Result<SourceText, ScanError> {
    read_stable_file_with(path, expected, |path: &Path| std::fs::read(path))
}

/// [`read_stable_file`] with the read itself supplied, so a test can change
/// the file between the read and the check after it.
fn read_stable_file_with(
    path: &Path,
    expected: &FileMetadata,
    read: impl Fn(&Path) -> std::io::Result<Vec<u8>>,
) -> Result<SourceText, ScanError> {
    let bytes = read(path).map_err(|source| ScanError::ReadFile {
        path: path.to_path_buf(),
        source,
    })?;
    let after = metadata_after_read(path)?;
    if &after != expected || bytes.len() as u64 != expected.size {
        return Err(ScanError::ChangedDuringScan {
            path: path.to_path_buf(),
        });
    }
    SourceText::decode(bytes).ok_or_else(|| ScanError::NotText {
        path: path.to_path_buf(),
    })
}

/// The metadata of a file that was just read. A file removed since the read
/// changed during the scan, which marks it racy instead of failing the scan.
fn metadata_after_read(path: &Path) -> Result<FileMetadata, ScanError> {
    match strict_file_metadata(path) {
        Err(ScanError::InspectPath { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Err(ScanError::ChangedDuringScan {
                path: path.to_path_buf(),
            })
        }
        other => other,
    }
}

/// The files a full scan read, and the ones it set aside.
struct Staged {
    files: Vec<(PathBuf, SourceText, FileMetadata)>,
    skipped: Vec<IndexGap>,
}

fn stage_files(paths: &[PathBuf], racy: &dashmap::DashSet<PathBuf>) -> Result<Staged, ScanError> {
    let mut staged = Staged {
        files: Vec::new(),
        skipped: Vec::new(),
    };
    for (path, metadata) in strict_metadata_for_paths(paths, &mut staged.skipped)? {
        match read_settled(&path, &metadata, read_stable_file) {
            Ok((source, metadata)) => staged.files.push((path, source, metadata)),
            Err(err) => set_aside(err, &mut staged.skipped, racy)?,
        }
    }
    Ok(staged)
}

/// Routes a failed read. An unreadable, non-text, or over-cap file is skipped
/// and reported. A file that kept changing while it was read is also marked
/// racy, so the next scan compares its content. One that is gone by then is
/// marked racy and not reported. Any other error fails the scan.
fn set_aside(
    err: ScanError,
    skipped: &mut Vec<IndexGap>,
    racy: &dashmap::DashSet<PathBuf>,
) -> Result<(), ScanError> {
    match err {
        ScanError::ChangedDuringScan { ref path } => {
            racy.insert(path.clone());
            if std::fs::symlink_metadata(path).is_ok() {
                skipped.push(IndexGap::new(path, &err));
            }
        }
        ScanError::ReadFile {
            ref path,
            ref source,
        } if source.kind() == std::io::ErrorKind::NotFound => {
            racy.insert(path.clone());
        }
        ScanError::ReadFile { ref path, .. }
        | ScanError::NotText { ref path }
        | ScanError::FileTooLarge { ref path, .. } => {
            skipped.push(IndexGap::new(path, &err));
        }
        other => return Err(other),
    }
    Ok(())
}

/// Whether a file set aside for this reason loses the entries of an earlier
/// scan. The text of a file that is being written is about to be replaced, so
/// its last settled text stays until the next scan.
fn drops_entries(gap: &IndexGap) -> bool {
    gap.reason != GapReason::ChangedWhileRead
}

/// Production `ProcedureSource` for the AL interpreter (al-runtime).
///
/// The interpreter (T1) reaches procedures through this seam rather than
/// naming the workspace hub. `al-runtime` defines the trait in `al-types`;
/// this is its real implementation over the file index.
impl al_types::ProcedureSource for FileIndex {
    fn find_by_object_name(&self, name: &str) -> Option<std::path::PathBuf> {
        FileIndex::find_by_object_name(self, name)
    }
    fn find_object_of_kind(&self, name: &str, kinds: &[&str]) -> Option<std::path::PathBuf> {
        self.object_path_of_kind(name, kinds)
    }
    fn iter_paths(&self) -> Vec<std::path::PathBuf> {
        self.files.iter().map(|e| e.key().clone()).collect()
    }
    fn get_cached_parse(&self, p: &std::path::Path) -> Option<(String, tree_sitter::Tree)> {
        FileIndex::get_cached_parse(self, p)
    }
    fn cached_parse_entry(
        &self,
        p: &std::path::Path,
    ) -> Option<std::sync::Arc<(String, tree_sitter::Tree)>> {
        FileIndex::cached_parse_entry(self, p)
    }
    fn object_name(&self, p: &std::path::Path) -> Option<String> {
        self.object_info.get(p).map(|i| i.name.clone())
    }
}

impl FileIndex {
    /// All indexed files as (path, source text, parse tree) — for
    /// whole-workspace passes such as dead-code analysis. Replaces direct
    /// access to the private `file_trees`/`files` maps from other crates.
    pub fn iter_parsed(&self) -> Vec<(std::path::PathBuf, String, tree_sitter::Tree)> {
        let parsed: Vec<_> = self
            .file_trees
            .iter()
            .map(|entry| {
                let path = entry.key().clone();
                let pair = entry.value();
                (path, pair.0.clone(), pair.1.clone())
            })
            .collect();
        self.count_text_copies(parsed.len());
        parsed
    }
}

#[cfg(test)]
mod tests;
