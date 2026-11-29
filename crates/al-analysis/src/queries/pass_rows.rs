//! Per file results of the project passes, kept between passes, and the
//! counts of the per file work the passes do.

use std::sync::atomic::{AtomicUsize, Ordering};

use al_workspace::Workspace;

/// Files each part of the project passes read, across passes. For tests.
#[derive(Default)]
pub(crate) struct WorkCounts {
    effects: AtomicUsize,
    syntax: AtomicUsize,
    bound: AtomicUsize,
    obsolete: AtomicUsize,
    arch: AtomicUsize,
}

/// Which part of a pass read a file.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Work {
    Effects,
    Syntax,
    Bound,
    Obsolete,
    Arch,
}

impl WorkCounts {
    fn counter(&self, work: Work) -> &AtomicUsize {
        match work {
            Work::Effects => &self.effects,
            Work::Syntax => &self.syntax,
            Work::Bound => &self.bound,
            Work::Obsolete => &self.obsolete,
            Work::Arch => &self.arch,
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
}

impl std::ops::Sub for PassWork {
    type Output = PassWork;

    fn sub(self, before: PassWork) -> PassWork {
        PassWork {
            call_sites: self.call_sites - before.call_sites,
            effects: self.effects - before.effects,
            syntax: self.syntax - before.syntax,
            bound: self.bound - before.bound,
            obsolete: self.obsolete - before.obsolete,
            arch: self.arch - before.arch,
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
        effects: read(Work::Effects),
        syntax: read(Work::Syntax),
        bound: read(Work::Bound),
        obsolete: read(Work::Obsolete),
        arch: read(Work::Arch),
    }
}
