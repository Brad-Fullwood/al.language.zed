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

use al_syntax::IdentifierText;
use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use al_symbols::{ObjectKind, SymbolEntry};
use al_workspace::Workspace;

use crate::workspace_sources::{WorkspaceObjectDeclaration, WorkspaceSourceError};

type ParseEntry = Arc<(String, tree_sitter::Tree)>;

/// `(kind, lowercase name, methods)` of one object.
pub(crate) type ObjectMethods = (ObjectKind, String, Vec<al_symbols::MethodSymbol>);

/// What the native rules read from one parsed file.
pub(crate) struct FileFacts {
    entry: ParseEntry,
    /// The validated object declarations. `None` when the file has a syntax
    /// error or no usable first declaration: the rules that read whole
    /// objects leave such a file out, as `workspace_sources::snapshot` does.
    pub objects: Option<Vec<WorkspaceObjectDeclaration>>,
    pub records: Vec<super::native_check::ObjectRecord>,
    /// `(kind keyword, lowercase name)` of each base object the tree
    /// declares, also when `objects` is `None`, so an object whose file has
    /// a syntax error is still a target of its extensions.
    pub declared_objects: Vec<(String, String)>,
    /// The lowercase names of the procedures and events the file declares,
    /// also when `objects` is `None`.
    pub procedure_names: Vec<String>,
    /// `(lowercase name, reason, tag)` of each procedure the file marks
    /// obsolete, also when `objects` is `None`.
    pub obsolete_procedures: Vec<(String, Option<String>, Option<String>)>,
    /// The methods of each object the file declares, for binding a call to
    /// the current declarations of a workspace object.
    pub object_methods: Vec<ObjectMethods>,
    /// `object_methods` as JSON, to tell whether a new parse changed them.
    methods_json: String,
    /// The tables and table extensions the file declares, for the binding
    /// pass. Extracted whether or not the file index has an object row for
    /// the file yet: the row is written after the parse entry, so a value
    /// read here could be older than the entry it is stored with.
    pub tables: Vec<SymbolEntry>,
    /// `tables` as JSON, to tell whether a new parse changed them.
    tables_json: String,
}

impl FileFacts {
    pub fn text(&self) -> &str {
        &self.entry.0
    }

    /// The parse these facts were read from.
    pub(crate) fn entry(&self) -> &ParseEntry {
        &self.entry
    }

    /// [`Self::object_methods`] as JSON.
    pub(crate) fn methods_json(&self) -> &str {
        &self.methods_json
    }

    /// [`Self::tables`] as JSON.
    pub(crate) fn tables_json(&self) -> &str {
        &self.tables_json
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
    /// Moves when the procedure declarations or the methods of any file
    /// change.
    pub obsolete_version: u64,
    /// Moves when the tables of any file change.
    pub tables_version: u64,
    /// [`al_symbols::SymbolIndex::package_generation`], read before the
    /// walk. The rules read only package entries from the symbol index: its
    /// workspace entries change on a call graph build, not on an edit.
    pub package_generation: u64,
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
    let package_generation = workspace.symbols.package_generation();
    let revision = workspace.generation_revision();
    let stored = Arc::clone(
        &cache
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .files,
    );

    // The walk holds a shard of `files` at each step, and a re-index waits for
    // it to insert, so it only collects the entries. The facts are computed
    // after it, with no lock held.
    let mut missing: Option<PathBuf> = None;
    let mut pending: Vec<(PathBuf, ParseEntry)> = Vec::new();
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
        match stored.get(path) {
            Some(facts) => {
                known += 1;
                if !Arc::ptr_eq(&facts.entry, &entry) {
                    pending.push((path.clone(), entry));
                }
            }
            None => pending.push((path.clone(), entry)),
        }
    }
    // The walk stops between files once the request is cancelled. The facts
    // computed so far are each complete and stored, and the files after them
    // keep their old facts, whose parse no longer matches, so the next pass
    // computes them.
    let changed: Vec<(PathBuf, Arc<FileFacts>)> = pending
        .into_iter()
        .map_while(|(path, entry)| {
            if al_project::cancel::cancelled() {
                return None;
            }
            super::pass_rows::note(workspace, super::pass_rows::Work::Facts, 1);
            let facts = entry_facts(&path, entry, cache);
            Some((path, facts))
        })
        .collect();

    let mut state = cache.state.lock().unwrap_or_else(PoisonError::into_inner);
    // Another pass may have stored facts since `stored` was read. Merging
    // into what it stored, with the removed files dropped again, keeps both.
    let removed = known < stored.len() || !Arc::ptr_eq(&state.files, &stored);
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
            // A file re-indexed since its entry was collected gets its facts
            // on the next pass.
            let current = workspace.file_index.cached_parse_entry(&path);
            if !current.is_some_and(|current| Arc::ptr_eq(&current, &new.entry)) {
                continue;
            }
            match files.get(&path) {
                Some(old) if Arc::ptr_eq(&old.entry, &new.entry) => continue,
                Some(old) => {
                    records |=
                        old.records != new.records || old.declared_objects != new.declared_objects;
                    obsolete |= old.objects.is_some() != new.objects.is_some()
                        || old.procedure_names != new.procedure_names
                        || old.obsolete_procedures != new.obsolete_procedures
                        || old.methods_json != new.methods_json;
                    tables |= old.tables_json != new.tables_json;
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
        package_generation,
    }
}

fn entry_facts(path: &Path, entry: ParseEntry, cache: &FactsCache) -> Arc<FileFacts> {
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
    let records = match &objects {
        Some(objects) => super::native_check::object_records(path, text, tree, objects),
        None => Vec::new(),
    };
    let declared_objects = al_syntax::find_object_declarations(tree, text)
        .into_iter()
        .filter_map(|info| {
            let kind = info.kind.parse::<ObjectKind>().ok()?;
            (!kind.is_extension())
                .then(|| (kind.al_keyword().to_string(), info.name.identifier_key()))
        })
        .collect();
    let procedure_names = super::obsolete_usage::declared_procedure_names(tree, text);
    let obsolete_procedures = super::obsolescence::obsolete_procedures_in_file(path, text, tree);
    #[cfg(test)]
    super::diagnostics::tests::note_extracted();
    let entries: Vec<SymbolEntry> =
        al_emit::extract_objects_from_tree(text, &path.to_string_lossy(), tree)
            .into_iter()
            .map(|object| object.entry)
            .collect();
    let object_methods: Vec<ObjectMethods> = entries
        .iter()
        .map(|entry| {
            (
                entry.kind,
                entry.name.identifier_key(),
                entry.methods.clone(),
            )
        })
        .collect();
    let methods_json = serde_json::to_string(&object_methods).unwrap_or_default();
    #[cfg(test)]
    hold::at(path);
    let tables: Vec<SymbolEntry> = entries
        .into_iter()
        .filter(|entry| matches!(entry.kind, ObjectKind::Table | ObjectKind::TableExtension))
        .collect();
    let tables_json = serde_json::to_string(&tables).unwrap_or_default();
    Arc::new(FileFacts {
        entry,
        objects,
        records,
        declared_objects,
        procedure_names,
        obsolete_procedures,
        object_methods,
        methods_json,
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

/// Holds the facts walk inside one file's extraction, for tests of what the
/// walk blocks.
#[cfg(test)]
pub(crate) mod hold {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Barrier, Mutex, PoisonError};

    struct Hold {
        path: PathBuf,
        reached: Arc<Barrier>,
        release: Arc<Barrier>,
    }

    static HOLDS: Mutex<Vec<Hold>> = Mutex::new(Vec::new());

    /// The next extraction of `path` waits on `reached`, then on `release`.
    pub(crate) fn set(path: PathBuf, reached: Arc<Barrier>, release: Arc<Barrier>) {
        HOLDS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Hold {
                path,
                reached,
                release,
            });
    }

    pub(super) fn at(path: &Path) {
        let found = {
            let mut holds = HOLDS.lock().unwrap_or_else(PoisonError::into_inner);
            holds
                .iter()
                .position(|hold| hold.path == path)
                .map(|index| holds.remove(index))
        };
        if let Some(hold) = found {
            hold.reached.wait();
            hold.release.wait();
        }
    }
}
