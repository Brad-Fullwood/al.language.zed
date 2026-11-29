//! What one language server keeps between semantic passes: the trust inputs
//! fingerprint its configuration was gated at, the probing part of that
//! fingerprint, and the analyzer list the last pass resolved.
//!
//! The settings part of the fingerprint (at most seven `stat` calls) runs on
//! every pass. The probing tree walk and the analyzer search, which reads the
//! repository's settings files and hashes its analyzer folders, run again
//! when the cache is empty, when a watched file event or a configuration
//! change cleared it, or once the entry is [`TRUST_RECHECK`] old.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long the probing stamp and the resolved analyzers are reused.
pub(crate) const TRUST_RECHECK: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(crate) struct TrustCache {
    /// The `inputs_fingerprint` the installed configuration was gated at, 0
    /// before the first gate.
    gated: AtomicU64,
    /// The fingerprint the last pass computed.
    current: AtomicU64,
    probing: Mutex<Option<ProbingEntry>>,
    analyzers: Mutex<Option<AnalyzerEntry>>,
    probing_walks: AtomicUsize,
    analyzer_searches: AtomicUsize,
    repository_reads: AtomicUsize,
}

struct ProbingEntry {
    root: PathBuf,
    stamp: u64,
    at: Instant,
}

/// What an analyzer resolution depends on.
#[derive(PartialEq, Eq)]
pub(crate) struct AnalyzerKey {
    pub(crate) configured: Vec<String>,
    pub(crate) project_root: PathBuf,
    pub(crate) probing_paths: Vec<PathBuf>,
    /// The toolchain's analyzer paths, as `Debug` text.
    pub(crate) toolchain: String,
    pub(crate) fingerprint: u64,
}

struct AnalyzerEntry {
    key: AnalyzerKey,
    result: Result<Vec<String>, String>,
    at: Instant,
}

/// How often the cached work ran.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TrustWork {
    pub(crate) probing_walks: usize,
    pub(crate) analyzer_searches: usize,
    pub(crate) repository_reads: usize,
}

impl TrustCache {
    pub(crate) fn gated(&self) -> u64 {
        self.gated.load(Ordering::Relaxed)
    }

    /// Record the fingerprint and probing stamp a gate was read at. Call under
    /// the configuration write guard that installs the gated configuration.
    pub(crate) fn record_gate(&self, root: &Path, fingerprint: u64, probing: u64) {
        self.gated.store(fingerprint, Ordering::Relaxed);
        self.current.store(fingerprint, Ordering::Relaxed);
        self.probing_walks.fetch_add(1, Ordering::Relaxed);
        *lock(&self.probing) = Some(ProbingEntry {
            root: root.to_path_buf(),
            stamp: probing,
            at: Instant::now(),
        });
    }

    /// The trust inputs fingerprint of `root` now, with the probing part
    /// reused while it is younger than [`TRUST_RECHECK`]. Blocking.
    pub(crate) fn fingerprint(&self, root: &Path) -> u64 {
        let settings = al_project::trust::settings_stamp(root);
        let probing = self.probing_stamp(root);
        let fingerprint = al_project::trust::combine_fingerprint(settings, probing);
        if !al_project::cancel::cancelled() {
            self.current.store(fingerprint, Ordering::Relaxed);
        }
        fingerprint
    }

    /// The fingerprint the last pass computed, 0 when none ran.
    pub(crate) fn current(&self) -> u64 {
        self.current.load(Ordering::Relaxed)
    }

    fn probing_stamp(&self, root: &Path) -> u64 {
        if let Some(entry) = lock(&self.probing).as_ref() {
            if entry.root == root && entry.at.elapsed() < TRUST_RECHECK {
                return entry.stamp;
            }
        }
        let stamp = al_project::trust::probing_stamp(root);
        self.probing_walks.fetch_add(1, Ordering::Relaxed);
        // A cancelled walk stopped part way and its stamp is not kept.
        if al_project::cancel::cancelled() {
            return stamp;
        }
        *lock(&self.probing) = Some(ProbingEntry {
            root: root.to_path_buf(),
            stamp,
            at: Instant::now(),
        });
        stamp
    }

    /// Drop the probing stamp and the resolved analyzers, so the next pass
    /// walks and searches again.
    pub(crate) fn clear(&self) {
        *lock(&self.probing) = None;
        *lock(&self.analyzers) = None;
    }

    /// The analyzers resolved for `key`, while that entry is younger than
    /// [`TRUST_RECHECK`].
    pub(crate) fn analyzers(&self, key: &AnalyzerKey) -> Option<Result<Vec<String>, String>> {
        lock(&self.analyzers)
            .as_ref()
            .filter(|entry| entry.key == *key && entry.at.elapsed() < TRUST_RECHECK)
            .map(|entry| entry.result.clone())
    }

    /// Store a resolution. `read_repository` says whether it made the trust
    /// decision.
    pub(crate) fn store_analyzers(
        &self,
        key: AnalyzerKey,
        result: Result<Vec<String>, String>,
        read_repository: bool,
    ) {
        self.analyzer_searches.fetch_add(1, Ordering::Relaxed);
        if read_repository {
            self.repository_reads.fetch_add(1, Ordering::Relaxed);
        }
        *lock(&self.analyzers) = Some(AnalyzerEntry {
            key,
            result,
            at: Instant::now(),
        });
    }

    #[cfg(test)]
    pub(crate) fn work(&self) -> TrustWork {
        TrustWork {
            probing_walks: self.probing_walks.load(Ordering::Relaxed),
            analyzer_searches: self.analyzer_searches.load(Ordering::Relaxed),
            repository_reads: self.repository_reads.load(Ordering::Relaxed),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
