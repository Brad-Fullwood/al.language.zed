//! What one language server keeps between semantic passes: the trust inputs
//! fingerprint its configuration was gated at, the probing part of that
//! fingerprint, and the analyzer list the last pass resolved.
//!
//! The settings part of the fingerprint (at most seven `stat` calls) runs on
//! every pass. The probing tree walk and the analyzer search, which reads the
//! repository's settings files and hashes its analyzer folders, run again
//! when the cache is empty, when a watched file event or a configuration
//! change cleared it, or once the entry is [`TRUST_RECHECK`] old.
//!
//! A resolved analyzer path is reused only while the file's size and
//! modification time are the ones read when it was resolved, so a copy
//! replaced on disk goes through the search and its hash check again. A clear
//! that runs while a walk or a search is under way wins: the result of that
//! walk or search is not stored.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
#[cfg(test)]
use std::sync::Arc;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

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
    /// How many times [`TrustCache::clear`] ran.
    clears: AtomicU64,
    /// The clear count when the last analyzer lookup missed, which the search
    /// that follows stores against.
    analyzer_miss_clears: AtomicU64,
    probing_walks: AtomicUsize,
    analyzer_searches: AtomicUsize,
    repository_reads: AtomicUsize,
    /// Runs after a probing walk, before its stamp is stored.
    #[cfg(test)]
    after_walk: Mutex<Option<Box<dyn Fn() + Send>>>,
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
    /// The size and modification time of each resolved path when it was
    /// stored. `None` when the file could not be read.
    stamps: Vec<Option<FileStamp>>,
    at: Instant,
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

fn file_stamp(path: &str) -> Option<FileStamp> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

/// The stamps of the paths in `result`, one per path.
fn stamps_of(result: &Result<Vec<String>, String>) -> Vec<Option<FileStamp>> {
    match result {
        Ok(paths) => paths.iter().map(|path| file_stamp(path)).collect(),
        Err(_) => Vec::new(),
    }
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
        let clears = self.clears.load(Ordering::SeqCst);
        let stamp = al_project::trust::probing_stamp(root);
        self.probing_walks.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        if let Some(hook) = lock(&self.after_walk).as_ref() {
            hook();
        }
        // A cancelled walk stopped part way and its stamp is not kept.
        if al_project::cancel::cancelled() {
            return stamp;
        }
        let mut entry = lock(&self.probing);
        // A clear during the walk may have dropped a stamp this walk read
        // before the change, so it is not stored.
        if self.clears.load(Ordering::SeqCst) != clears {
            return stamp;
        }
        *entry = Some(ProbingEntry {
            root: root.to_path_buf(),
            stamp,
            at: Instant::now(),
        });
        stamp
    }

    /// Drop the probing stamp and the resolved analyzers, so the next pass
    /// walks and searches again.
    pub(crate) fn clear(&self) {
        self.clears.fetch_add(1, Ordering::SeqCst);
        *lock(&self.probing) = None;
        *lock(&self.analyzers) = None;
    }

    /// The analyzers resolved for `key`, while that entry is younger than
    /// [`TRUST_RECHECK`] and each resolved file has the size and modification
    /// time it had when the entry was stored.
    pub(crate) fn analyzers(&self, key: &AnalyzerKey) -> Option<Result<Vec<String>, String>> {
        let found = lock(&self.analyzers)
            .as_ref()
            .filter(|entry| {
                entry.key == *key
                    && entry.at.elapsed() < TRUST_RECHECK
                    && entry.stamps.iter().all(Option::is_some)
                    && stamps_of(&entry.result) == entry.stamps
            })
            .map(|entry| entry.result.clone());
        if found.is_none() {
            self.analyzer_miss_clears
                .store(self.clears.load(Ordering::SeqCst), Ordering::SeqCst);
        }
        found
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
        let stamps = stamps_of(&result);
        let mut entry = lock(&self.analyzers);
        // A clear since the lookup missed may have been for a file this
        // search read before it changed.
        if self.clears.load(Ordering::SeqCst) != self.analyzer_miss_clears.load(Ordering::SeqCst) {
            return;
        }
        *entry = Some(AnalyzerEntry {
            key,
            result,
            stamps,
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

/// Whether any event in the batch can change what the cache holds.
/// The trust inputs read `app.json` and the debug configuration files. An
/// `.al` file counts only under a probing path: the configured ones and the
/// ones the project's settings files add, which the probing stamp walks.
pub(crate) fn events_change_trust<'a>(
    project_root: Option<&Path>,
    configured_probing: &[PathBuf],
    mut paths: impl Iterator<Item = &'a Path>,
) -> bool {
    let Some(root) = project_root else {
        return true;
    };
    let probing: Vec<_> = configured_probing
        .iter()
        .cloned()
        .chain(al_project::trust::repository_probing_paths(root))
        .map(|probing| {
            if probing.is_absolute() {
                probing
            } else {
                root.join(probing)
            }
        })
        .collect();
    paths.any(|path| {
        !path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("al"))
            || probing.iter().any(|dir| path.starts_with(dir))
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn key(root: &Path) -> AnalyzerKey {
        AnalyzerKey {
            configured: vec!["./analyzers/Rules.dll".to_string()],
            project_root: root.to_path_buf(),
            probing_paths: Vec::new(),
            toolchain: String::new(),
            fingerprint: 1,
        }
    }

    #[test]
    fn a_replaced_analyzer_file_is_resolved_again() {
        let project = tempfile::TempDir::new().unwrap();
        let dll = project.path().join("Rules.dll");
        std::fs::write(&dll, b"first").unwrap();
        let cache = TrustCache::default();
        let path = dll.to_string_lossy().into_owned();
        assert!(cache.analyzers(&key(project.path())).is_none());
        cache.store_analyzers(key(project.path()), Ok(vec![path.clone()]), false);
        assert_eq!(
            cache.analyzers(&key(project.path())),
            Some(Ok(vec![path.clone()]))
        );

        std::fs::write(&dll, b"a replacement of another size").unwrap();
        assert!(
            cache.analyzers(&key(project.path())).is_none(),
            "a replaced analyzer was reused without its hash check"
        );
    }

    #[test]
    fn a_clear_during_the_probing_walk_is_kept() {
        let project = tempfile::TempDir::new().unwrap();
        let cache = Arc::new(TrustCache::default());
        let (reached_tx, reached) = mpsc::channel();
        let (release_tx, release) = mpsc::channel::<()>();
        let release = Mutex::new(release);
        *lock(&cache.after_walk) = Some(Box::new(move || {
            reached_tx.send(()).ok();
            lock(&release).recv_timeout(Duration::from_secs(60)).ok();
        }));
        let walker = {
            let cache = Arc::clone(&cache);
            let root = project.path().to_path_buf();
            std::thread::spawn(move || cache.probing_stamp(&root))
        };
        reached.recv_timeout(Duration::from_secs(60)).unwrap();
        cache.clear();
        release_tx.send(()).unwrap();
        walker.join().unwrap();
        assert!(
            lock(&cache.probing).is_none(),
            "the walk stored a stamp read before the clear"
        );
    }

    #[test]
    fn a_clear_during_the_analyzer_search_is_kept() {
        let project = tempfile::TempDir::new().unwrap();
        let cache = TrustCache::default();
        assert!(cache.analyzers(&key(project.path())).is_none());
        cache.clear();
        cache.store_analyzers(key(project.path()), Err("none".to_string()), false);
        assert!(cache.analyzers(&key(project.path())).is_none());
    }
}
