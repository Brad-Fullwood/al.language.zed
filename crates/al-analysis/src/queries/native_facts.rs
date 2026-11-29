//! Per-file facts of the native workspace rules, kept between passes.
//!
//! The native rules read every workspace file: the ID and affix checks need
//! every object, the binding pass every table, the obsolete-call rule every
//! procedure declaration. Reading them from the files on each pass copied,
//! validated and walked every file after each keystroke. The facts of a file
//! are computed once per parse of it instead: each re-index stores a new
//! `Arc` in the file index, so `Arc::ptr_eq` tells which files changed. A
//! pass after an edit recomputes the edited file's facts and compares the
//! rest by pointer.
//!
//! The rules keep their results across passes with [`memo`], keyed on the
//! versions in [`Facts`]. A version moves only when the facts it covers
//! changed, so an edit inside a procedure body leaves the object records,
//! the procedure declarations and the tables as they were, and the rules
//! read their stored results.

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use al_symbols::{ObjectKind, SymbolEntry};
use al_workspace::Workspace;

use crate::workspace_sources::{WorkspaceObjectDeclaration, WorkspaceSourceError};

type ParseEntry = Arc<(String, tree_sitter::Tree)>;

/// What the native rules read from one parsed file.
pub(crate) struct FileFacts {
    entry: ParseEntry,
    /// The validated object declarations. `None` when the file has a syntax
    /// error or no usable first declaration: the rules that read whole
    /// objects leave such a file out, as `workspace_sources::snapshot` does.
    pub objects: Option<Vec<WorkspaceObjectDeclaration>>,
    pub records: Vec<super::native_check::ObjectRecord>,
    /// The lowercase names of the procedures and events the file declares.
    pub procedure_names: Vec<String>,
    /// `(lowercase name, reason, tag)` of each procedure the file marks
    /// obsolete.
    pub obsolete_procedures: Vec<(String, Option<String>, Option<String>)>,
    /// Whether the file index holds object metadata for the file. The
    /// binding pass reads and binds only those files.
    pub indexed: bool,
    /// The tables and table extensions the file declares, for the binding
    /// pass.
    pub tables: Vec<SymbolEntry>,
    /// `tables` as JSON, to tell whether a new parse changed them.
    tables_json: String,
}

impl FileFacts {
    pub fn text(&self) -> &str {
        &self.entry.0
    }

    pub fn tree(&self) -> &tree_sitter::Tree {
        &self.entry.1
    }
}

/// The facts of every workspace file at one moment.
pub(crate) struct Facts {
    pub files: Arc<BTreeMap<PathBuf, Arc<FileFacts>>>,
    /// The first coherence error: an indexed path without a cached parse, or
    /// a workspace change during the walk. The rules that need every file
    /// report it. `files` then holds the files that could be read.
    pub error: Option<WorkspaceSourceError>,
    /// Moves when the object records of any file change.
    pub records_version: u64,
    /// Moves when the procedure declarations of any file change.
    pub obsolete_version: u64,
    /// Moves when the tables of any file change.
    pub tables_version: u64,
    /// [`al_symbols::SymbolIndex::generation`], read before the walk.
    pub symbols_generation: u64,
}

#[derive(Default)]
struct FactsState {
    files: Arc<BTreeMap<PathBuf, Arc<FileFacts>>>,
    next_version: u64,
    records_version: u64,
    obsolete_version: u64,
    tables_version: u64,
}

/// The facts and the stored rule results of one workspace, kept in the
/// native pass cache.
#[derive(Default)]
pub(crate) struct FactsCache {
    state: Mutex<FactsState>,
    memos: Mutex<HashMap<&'static str, Box<dyn Any + Send + Sync>>>,
    /// Files whose facts were computed, across threads.
    files_computed: std::sync::atomic::AtomicUsize,
}

fn cache(workspace: &Workspace) -> Arc<super::diagnostics::NativePassCache> {
    super::diagnostics::native_pass_cache(workspace)
}

/// How many files have had their facts computed in `workspace`. For tests.
#[cfg(test)]
pub(crate) fn files_computed(workspace: &Workspace) -> usize {
    cache(workspace)
        .facts
        .files_computed
        .load(std::sync::atomic::Ordering::Relaxed)
}

/// The facts of every workspace file, recomputing the files parsed since the
/// last call.
pub(crate) fn facts(workspace: &Workspace) -> Facts {
    let cache = cache(workspace);
    let cache = &cache.facts;
    // Read before the entries, so a change during the walk leaves a key that
    // is older than what was read and the next pass computes again.
    let symbols_generation = workspace.symbols.generation();
    let revision = workspace.generation_revision();
    let mut state = cache.state.lock().unwrap_or_else(PoisonError::into_inner);

    let mut missing: Option<PathBuf> = None;
    let mut changed: Vec<(PathBuf, Arc<FileFacts>)> = Vec::new();
    // Paths of the stored facts that are still indexed with a parse. Fewer
    // than stored means a file left the index.
    let mut known = 0usize;
    for item in workspace.file_index.files.iter() {
        let path = item.key();
        let Some(entry) = workspace.file_index.cached_parse_entry(path) else {
            if missing.as_ref().is_none_or(|earlier| path < earlier) {
                missing = Some(path.clone());
            }
            continue;
        };
        match state.files.get(path) {
            Some(stored) => {
                known += 1;
                if !Arc::ptr_eq(&stored.entry, &entry) {
                    changed.push((path.clone(), entry_facts(workspace, path, entry, cache)));
                }
            }
            None => changed.push((path.clone(), entry_facts(workspace, path, entry, cache))),
        }
    }
    let removed = known < state.files.len();

    if removed || !changed.is_empty() {
        let mut files: BTreeMap<PathBuf, Arc<FileFacts>> = if removed {
            state
                .files
                .iter()
                .filter(|(path, _)| {
                    workspace.file_index.files.contains_key(*path)
                        && workspace.file_index.cached_parse_entry(path).is_some()
                })
                .map(|(path, facts)| (path.clone(), Arc::clone(facts)))
                .collect()
        } else {
            state.files.as_ref().clone()
        };
        let (mut records, mut obsolete, mut tables) = (removed, removed, removed);
        for (path, new) in changed {
            match files.get(&path) {
                Some(old) => {
                    records |= old.records != new.records;
                    obsolete |= old.objects.is_some() != new.objects.is_some()
                        || old.procedure_names != new.procedure_names
                        || old.obsolete_procedures != new.obsolete_procedures;
                    tables |= old.indexed != new.indexed || old.tables_json != new.tables_json;
                }
                None => (records, obsolete, tables) = (true, true, true),
            }
            files.insert(path, new);
        }
        let state = &mut *state;
        state.files = Arc::new(files);
        for (moved, version) in [
            (records, &mut state.records_version),
            (obsolete, &mut state.obsolete_version),
            (tables, &mut state.tables_version),
        ] {
            if moved {
                state.next_version += 1;
                *version = state.next_version;
            }
        }
    }

    let error = match missing {
        Some(path) => Some(WorkspaceSourceError::MissingCachedParse { path }),
        None if workspace.generation_revision() != revision => {
            Some(WorkspaceSourceError::GenerationChanged)
        }
        None => None,
    };
    Facts {
        files: Arc::clone(&state.files),
        error,
        records_version: state.records_version,
        obsolete_version: state.obsolete_version,
        tables_version: state.tables_version,
        symbols_generation,
    }
}

fn entry_facts(
    workspace: &Workspace,
    path: &Path,
    entry: ParseEntry,
    cache: &FactsCache,
) -> Arc<FileFacts> {
    cache
        .files_computed
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (text, tree) = (&entry.0, &entry.1);
    let objects = match crate::workspace_sources::validate_declarations(path, text, tree) {
        Ok((objects, dropped)) => {
            for error in dropped {
                tracing::debug!(
                    path = %path.display(),
                    reason = %error,
                    "native facts: skipping one object declaration in a multi-object file"
                );
            }
            Some(objects)
        }
        Err(error) => {
            tracing::debug!(
                path = %path.display(),
                reason = %error,
                "native facts: no usable AL object declaration"
            );
            None
        }
    };
    let (records, procedure_names, obsolete_procedures) = match &objects {
        Some(objects) => (
            super::native_check::object_records(path, text, tree, objects),
            super::obsolete_usage::declared_procedure_names(tree, text),
            super::obsolescence::obsolete_procedures_in_file(path, text, tree),
        ),
        None => (Vec::new(), Vec::new(), Vec::new()),
    };
    let indexed = workspace.file_index.object_infos.contains_key(path);
    let tables: Vec<SymbolEntry> = if indexed {
        #[cfg(test)]
        super::diagnostics::tests::note_extracted();
        al_emit::extract_objects_from_tree(text, &path.to_string_lossy(), tree)
            .into_iter()
            .map(|object| object.entry)
            .filter(|entry| matches!(entry.kind, ObjectKind::Table | ObjectKind::TableExtension))
            .collect()
    } else {
        Vec::new()
    };
    let tables_json = serde_json::to_string(&tables).unwrap_or_default();
    Arc::new(FileFacts {
        entry,
        objects,
        records,
        procedure_names,
        obsolete_procedures,
        indexed,
        tables,
        tables_json,
    })
}

/// The result `compute` gives for `key`, stored under `slot` while the key
/// holds. A result computed with `store` false is returned and not kept.
pub(crate) fn memo<K, V>(
    workspace: &Workspace,
    slot: &'static str,
    key: K,
    store: bool,
    compute: impl FnOnce() -> V,
) -> Arc<V>
where
    K: PartialEq + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    let cache = cache(workspace);
    let stored = cache
        .facts
        .memos
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(slot)
        .and_then(|value| value.downcast_ref::<(K, Arc<V>)>())
        .filter(|(stored, _)| *stored == key)
        .map(|(_, value)| Arc::clone(value));
    if let Some(value) = stored {
        return value;
    }
    // Computed outside the lock: `compute` may read another slot.
    let value = Arc::new(compute());
    if store {
        cache
            .facts
            .memos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(slot, Box::new((key, Arc::clone(&value))));
    }
    value
}

/// The modification time and length of a configuration file, or `None` when
/// it cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileStamp(Option<(std::time::SystemTime, u64)>, bool);

impl FileStamp {
    /// Whether a rewrite of the file could leave the stamp as it is: the
    /// modification time is within two seconds of now, the window of coarse
    /// filesystem clocks. A result read from such a file is not stored.
    pub fn is_stable(&self) -> bool {
        self.1
    }
}

pub(crate) fn file_stamp(path: &Path) -> FileStamp {
    match std::fs::metadata(path) {
        Ok(metadata) => {
            let modified = metadata.modified().ok();
            let stable = modified.is_some_and(|modified| {
                std::time::SystemTime::now()
                    .duration_since(modified)
                    .is_ok_and(|age| age >= std::time::Duration::from_secs(2))
            });
            FileStamp(modified.map(|modified| (modified, metadata.len())), stable)
        }
        // A missing file is a stable answer: creating it changes the stamp.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => FileStamp(None, true),
        Err(_) => FileStamp(None, false),
    }
}
