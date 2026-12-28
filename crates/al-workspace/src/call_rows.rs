//! The call edges of each workspace file, kept between call graph builds and
//! transaction passes.
//!
//! [`al_insight::calls::object_call_rows_with_index`] reads one object's parse
//! and index entry, project scope, symbols and the insight graph. The cache holds the
//! insight graph it resolved against and the symbol index generation it
//! read, and drops every row when either moves. Each file's rows hold the
//! parse entry they were read from, compared by pointer, and the object
//! entries of the index, compared by value: the file index writes a file's
//! parse before its object entries, so a reader can meet a new parse with
//! the old entries, and rows read from that pair do not serve the pair after
//! it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError};

use al_insight::calls::{CallRowSink, ObjectCallRows, SourceGraphError};
use al_insight::graph::InsightGraph;
use al_source::file_index::CachedObjectInfo;

use crate::Workspace;

type ParseEntry = Arc<(String, tree_sitter::Tree)>;

#[cfg(test)]
thread_local! {
    /// Set by a test to make the row walk fail at its first file to read,
    /// as a file whose parse went missing does.
    pub(crate) static FAIL_ROW_WALK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// One indexed file: its parse and its object entries, in declaration order.
pub struct IndexedFile {
    pub path: PathBuf,
    pub entry: ParseEntry,
    pub objects: Vec<CachedObjectInfo>,
}

impl IndexedFile {
    /// Whether `entry` and `objects` are this file's.
    pub fn is(&self, entry: &ParseEntry, objects: &[CachedObjectInfo]) -> bool {
        Arc::ptr_eq(&self.entry, entry) && same_objects(&self.objects, objects)
    }
}

fn same_objects(a: &[CachedObjectInfo], b: &[CachedObjectInfo]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            a.kind == b.kind && a.id == b.id && a.name == b.name && a.range == b.range
        })
}

struct FileRows {
    entry: ParseEntry,
    objects: Vec<CachedObjectInfo>,
    rows: Arc<[ObjectCallRows]>,
}

#[derive(Default)]
pub(crate) struct CallRowCache {
    insight: Option<Arc<InsightGraph>>,
    symbols_generation: u64,
    sink: Option<CallRowSink>,
    files: HashMap<PathBuf, FileRows>,
}

impl CallRowCache {
    fn heap_bytes(&self) -> usize {
        self.files
            .iter()
            .map(|(path, file)| {
                path.capacity()
                    + file
                        .rows
                        .iter()
                        .map(ObjectCallRows::heap_bytes)
                        .sum::<usize>()
            })
            .sum()
    }
}

impl Workspace {
    /// Every indexed file with objects, in path order, each with the parse
    /// and object entries the index holds for it.
    pub fn indexed_files(&self) -> Result<Vec<IndexedFile>, SourceGraphError> {
        let mut files: Vec<IndexedFile> = Vec::new();
        for (path, info) in al_insight::calls::indexed_objects(&self.file_index) {
            match files.last_mut() {
                Some(file) if file.path == path => file.objects.push(info),
                _ => {
                    let entry = self.file_index.cached_parse_entry(&path).ok_or_else(|| {
                        SourceGraphError::MissingCachedParse { path: path.clone() }
                    })?;
                    files.push(IndexedFile {
                        path,
                        entry,
                        objects: vec![info],
                    });
                }
            }
        }
        Ok(files)
    }

    /// The call rows of every indexed object, in the order
    /// [`al_insight::calls::indexed_objects`] lists them, against `insight`.
    /// Only the files whose parse or object entries changed since the last
    /// call on the same insight graph and symbol index are read.
    pub fn workspace_call_rows(
        &self,
        insight: &Arc<InsightGraph>,
    ) -> Result<Vec<Arc<[ObjectCallRows]>>, SourceGraphError> {
        self.workspace_call_rows_until(insight, &|| false)
    }

    /// [`Self::workspace_call_rows`] that returns
    /// [`SourceGraphError::Cancelled`] when `stop` answers true before a file
    /// it reads, and then keeps none of the files it read. A call graph build
    /// that other requests wait on does not stop: it calls
    /// [`Self::workspace_call_rows`].
    pub fn workspace_call_rows_until(
        &self,
        insight: &Arc<InsightGraph>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec<Arc<[ObjectCallRows]>>, SourceGraphError> {
        let files = self.indexed_files()?;
        let symbols_generation = self.symbols.generation();
        let cache = &self.call_graph_reuse.rows;
        // Look up under the lock, resolve without it: another caller does
        // not wait on this one's walk, and a cancelled walk stores nothing.
        let (mut found, sink) = {
            let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
            let current = cache
                .insight
                .as_ref()
                .is_some_and(|kept| Arc::ptr_eq(kept, insight))
                && cache.symbols_generation == symbols_generation;
            if !current {
                *cache = CallRowCache {
                    insight: Some(Arc::clone(insight)),
                    symbols_generation,
                    ..CallRowCache::default()
                };
            }
            let found: Vec<Option<Arc<[ObjectCallRows]>>> = files
                .iter()
                .map(|file| {
                    cache
                        .files
                        .get(&file.path)
                        .filter(|kept| file.is(&kept.entry, &kept.objects))
                        .map(|kept| Arc::clone(&kept.rows))
                })
                .collect();
            let sink = found.iter().any(Option::is_none).then(|| {
                cache
                    .sink
                    .take()
                    .unwrap_or_else(|| CallRowSink::new(insight))
            });
            (found, sink)
        };
        let Some(mut sink) = sink else {
            return Ok(found.into_iter().flatten().collect());
        };

        let mut read = Vec::new();
        for (file, slot) in files.iter().zip(found.iter_mut()) {
            if slot.is_some() {
                continue;
            }
            if stop() {
                return Err(SourceGraphError::Cancelled);
            }
            #[cfg(test)]
            if FAIL_ROW_WALK.get() {
                return Err(SourceGraphError::MissingCachedParse {
                    path: file.path.clone(),
                });
            }
            let rows: Arc<[ObjectCallRows]> = file
                .objects
                .iter()
                .map(|info| {
                    al_insight::calls::object_call_rows_with_index(
                        Some(&self.file_index),
                        &file.path,
                        info,
                        &file.entry,
                        &self.symbols,
                        insight,
                        &mut sink,
                    )
                })
                .collect();
            *slot = Some(Arc::clone(&rows));
            read.push((file, rows));
        }
        self.note_call_site_files(read.len());

        let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
        let current = cache
            .insight
            .as_ref()
            .is_some_and(|kept| Arc::ptr_eq(kept, insight))
            && cache.symbols_generation == symbols_generation;
        if current {
            for (file, rows) in read {
                cache.files.insert(
                    file.path.clone(),
                    FileRows {
                        entry: Arc::clone(&file.entry),
                        objects: file.objects.clone(),
                        rows,
                    },
                );
            }
            let present: std::collections::HashSet<&PathBuf> =
                files.iter().map(|file| &file.path).collect();
            cache.files.retain(|path, _| present.contains(path));
            cache.sink = Some(sink);
        }
        Ok(found.into_iter().flatten().collect())
    }

    /// Heap bytes of the kept call rows, without allocator overhead. For
    /// tests and the memory report.
    #[doc(hidden)]
    pub fn call_rows_bytes(&self) -> usize {
        self.call_graph_reuse
            .rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .heap_bytes()
    }
}
