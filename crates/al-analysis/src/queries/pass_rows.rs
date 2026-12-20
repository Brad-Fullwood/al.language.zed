//! Per file results of the project passes, kept between passes, and the
//! counts of the per file work the passes do.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use al_source::file_index::CachedObjectInfo;
use al_workspace::{IndexedFile, Workspace};

type ParseEntry = Arc<(String, tree_sitter::Tree)>;

/// An `Arc` compared by pointer. Holding it keeps the pointer from being
/// reused by a later value.
#[derive(Debug)]
pub(crate) struct Same<T>(pub(crate) Arc<T>);

impl<T> PartialEq for Same<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// An `Arc` compared by pointer, and by value when the pointers differ.
///
/// The versions in `native_facts::Facts` move on every change, also one a
/// later edit takes back (an open string drops the procedures after it from
/// the parse until it closes), and the single file pass of each keystroke
/// stores the values of the states between. A result keyed on the value
/// stays valid through such an edit.
#[derive(Debug)]
pub(crate) struct Equal<T>(pub(crate) Arc<T>);

impl<T: PartialEq> PartialEq for Equal<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || *self.0 == *other.0
    }
}

/// One result per file, each kept with the parse entry and object entries it
/// was computed from, all for one value of the project wide inputs `K`.
///
/// A file's result is reused while the file index holds the same parse entry
/// (by pointer) and object entries (by value) for it and the inputs equal
/// `K`. Each user says what its results read and why `K` covers it.
pub(crate) struct PerFile<K, V> {
    inputs: Option<K>,
    files: HashMap<PathBuf, Kept<V>>,
}

struct Kept<V> {
    entry: ParseEntry,
    objects: Vec<CachedObjectInfo>,
    value: Arc<V>,
}

impl<K, V> Default for PerFile<K, V> {
    fn default() -> Self {
        Self {
            inputs: None,
            files: HashMap::new(),
        }
    }
}

/// The result of each of `files`, in order, for `inputs`: kept ones where
/// `cell` holds one for the file's parse and object entries, `compute` for
/// the others. `compute` runs without the lock, so a caller does not wait on
/// another's computation, and a failed call stores nothing. Kept results of
/// files not in `files` are dropped.
pub(crate) fn per_file<K: PartialEq, V, E>(
    cell: &Mutex<PerFile<K, V>>,
    inputs: K,
    files: &[IndexedFile],
    mut compute: impl FnMut(&IndexedFile) -> Result<V, E>,
) -> Result<Vec<Arc<V>>, E> {
    let mut found: Vec<Option<Arc<V>>> = {
        let mut kept = cell.lock().unwrap_or_else(PoisonError::into_inner);
        if kept.inputs.as_ref() != Some(&inputs) {
            kept.files.clear();
        }
        files
            .iter()
            .map(|file| {
                kept.files
                    .get(&file.path)
                    .filter(|kept| file.is(&kept.entry, &kept.objects))
                    .map(|kept| Arc::clone(&kept.value))
            })
            .collect()
    };
    let mut computed = Vec::new();
    for (file, slot) in files.iter().zip(found.iter_mut()) {
        if slot.is_none() {
            let value = Arc::new(compute(file)?);
            *slot = Some(Arc::clone(&value));
            computed.push((file, value));
        }
    }
    let mut kept = cell.lock().unwrap_or_else(PoisonError::into_inner);
    if kept.inputs.as_ref() != Some(&inputs) {
        kept.files.clear();
    }
    // Equal inputs are stored too, so the next call compares pointers.
    kept.inputs = Some(inputs);
    for (file, value) in computed {
        kept.files.insert(
            file.path.clone(),
            Kept {
                entry: Arc::clone(&file.entry),
                objects: file.objects.clone(),
                value,
            },
        );
    }
    let present: HashSet<&PathBuf> = files.iter().map(|file| &file.path).collect();
    kept.files.retain(|path, _| present.contains(path));
    Ok(found.into_iter().flatten().collect())
}

/// Files each part of the project passes read, across passes. For tests.
#[derive(Default)]
pub(crate) struct WorkCounts {
    facts: AtomicUsize,
    lens_declarations: AtomicUsize,
    lens_sites: AtomicUsize,
    effects: AtomicUsize,
    syntax: AtomicUsize,
    bound: AtomicUsize,
    obsolete: AtomicUsize,
    arch: AtomicUsize,
    references: AtomicUsize,
}

/// Which part of a pass read a file.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Work {
    Facts,
    LensDeclarations,
    LensSites,
    Effects,
    Syntax,
    Bound,
    Obsolete,
    Arch,
    References,
}

impl WorkCounts {
    fn counter(&self, work: Work) -> &AtomicUsize {
        match work {
            Work::Facts => &self.facts,
            Work::LensDeclarations => &self.lens_declarations,
            Work::LensSites => &self.lens_sites,
            Work::Effects => &self.effects,
            Work::Syntax => &self.syntax,
            Work::Bound => &self.bound,
            Work::Obsolete => &self.obsolete,
            Work::Arch => &self.arch,
            Work::References => &self.references,
        }
    }
}

/// Count `files` read by `work` in `workspace`.
pub(crate) fn note(workspace: &Workspace, work: Work, files: usize) {
    super::diagnostics::native_pass_cache(workspace)
        .work
        .counter(work)
        .fetch_add(files, Ordering::Relaxed);
}

/// Files read by each part of the project passes since `workspace` was
/// created. For tests.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PassWork {
    /// Files whose call sites were read, by the call graph builds and the
    /// transaction passes.
    pub call_sites: u64,
    /// Files whose native rule facts were computed.
    pub facts: usize,
    /// Files whose effects the transaction pass collected.
    pub effects: usize,
    /// Files whose syntax diagnostics were computed by the project pass.
    pub syntax: usize,
    /// Files bound by the binding pass.
    pub bound: usize,
    /// Files scanned for calls to obsolete procedures.
    pub obsolete: usize,
    /// Files given to the architecture rules.
    pub arch: usize,
    /// Files whose declarations the code lens counts read.
    pub lens_declarations: usize,
    /// Files whose call sites the code lens counts read.
    pub lens_sites: usize,
    /// Syntax trees walked by a reference search after its text filter.
    pub references: usize,
}

impl std::ops::Sub for PassWork {
    type Output = PassWork;

    fn sub(self, before: PassWork) -> PassWork {
        PassWork {
            call_sites: self.call_sites - before.call_sites,
            facts: self.facts - before.facts,
            effects: self.effects - before.effects,
            syntax: self.syntax - before.syntax,
            bound: self.bound - before.bound,
            obsolete: self.obsolete - before.obsolete,
            arch: self.arch - before.arch,
            lens_declarations: self.lens_declarations - before.lens_declarations,
            lens_sites: self.lens_sites - before.lens_sites,
            references: self.references - before.references,
        }
    }
}

/// The [`PassWork`] of `workspace` now. For tests.
#[doc(hidden)]
#[must_use]
pub fn pass_work(workspace: &Workspace) -> PassWork {
    let cache = super::diagnostics::native_pass_cache(workspace);
    let read = |work| cache.work.counter(work).load(Ordering::Relaxed);
    PassWork {
        call_sites: workspace.call_site_files_read(),
        facts: read(Work::Facts),
        effects: read(Work::Effects),
        syntax: read(Work::Syntax),
        bound: read(Work::Bound),
        obsolete: read(Work::Obsolete),
        arch: read(Work::Arch),
        lens_declarations: read(Work::LensDeclarations),
        lens_sites: read(Work::LensSites),
        references: read(Work::References),
    }
}
