//! What the source index is missing, and why.

use std::path::{Path, PathBuf};

use super::{FileIndex, ScanError};

/// Why a source file of the project, or a whole scan, is not in the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum GapReason {
    /// The file could not be read.
    Unreadable,
    /// The file is larger than [`super::MAX_AL_FILE_BYTES`].
    TooLarge,
    /// The file is neither UTF-8 nor UTF-16 with a byte order mark.
    NotText,
    /// The file kept changing while it was read. Its previous entries stay.
    ChangedWhileRead,
    /// The project has more than [`super::MAX_WORKSPACE_FILES`] files. The
    /// index keeps the last complete scan.
    FileLimit,
    /// The project's sources are larger than
    /// [`super::MAX_WORKSPACE_SOURCE_BYTES`] together. The index keeps the
    /// last complete scan.
    SourceLimit,
    /// The project folder could not be walked. The index keeps the last
    /// complete scan.
    ScanFailed,
}

/// One source file, or the project folder, the index does not cover.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexGap {
    /// The file, or the folder or file a whole scan stopped at.
    pub path: PathBuf,
    pub reason: GapReason,
    /// The reason in words, with the path and what to do where there is
    /// something to do.
    pub message: String,
}

impl IndexGap {
    /// The gap `error` leaves. `path` is the file that was read, or the
    /// scanned root for an error that names no path of its own.
    pub fn new(path: &Path, error: &ScanError) -> Self {
        let (path, reason) = match error {
            ScanError::FileLimit { .. } => (path, GapReason::FileLimit),
            ScanError::WorkspaceTooLarge { .. } => (path, GapReason::SourceLimit),
            ScanError::FileTooLarge { path, .. } => (path.as_path(), GapReason::TooLarge),
            ScanError::NotText { path } => (path.as_path(), GapReason::NotText),
            ScanError::ChangedDuringScan { path } => (path.as_path(), GapReason::ChangedWhileRead),
            ScanError::ReadFile { path, .. }
            | ScanError::NotRegularFile { path }
            | ScanError::Utf16 { path } => (path.as_path(), GapReason::Unreadable),
            ScanError::ReadDirectory { path, .. }
            | ScanError::ReadDirectoryEntry { path, .. }
            | ScanError::InspectPath { path, .. } => (path.as_path(), GapReason::ScanFailed),
        };
        Self {
            path: path.to_path_buf(),
            reason,
            message: error.to_string(),
        }
    }
}

impl FileIndex {
    /// Everything the index is missing, the failed scan first and then the
    /// files by path. Empty when the last scan covered every source file.
    pub fn gaps(&self) -> Vec<IndexGap> {
        let failed = self
            .scan_failure
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut files: Vec<IndexGap> = self
            .file_gaps
            .iter()
            .map(|entry| entry.value().clone())
            .collect();
        files.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        failed.into_iter().chain(files).collect()
    }

    /// Whether the last scan covered every source file of the project.
    pub fn is_complete(&self) -> bool {
        self.file_gaps.is_empty()
            && self
                .scan_failure
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_none()
    }

    /// Record that the project could not be scanned, for a scan of `root`
    /// that failed. The next scan that succeeds clears it.
    pub fn record_scan_failure(&self, gap: IndexGap) {
        *self
            .scan_failure
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(gap);
    }

    /// Record that one file could not be read outside a scan. Its entries are
    /// removed, unless it was only changing while it was read. Indexing or
    /// removing the path, and the next scan, clear the record.
    pub fn record_unread_file(&self, path: &Path, error: &ScanError) {
        let gap = IndexGap {
            path: path.to_path_buf(),
            ..IndexGap::new(path, error)
        };
        if gap.reason != GapReason::ChangedWhileRead {
            self.remove_file(path);
        }
        self.file_gaps.insert(path.to_path_buf(), gap);
    }

    /// Replace the recorded gaps with those of a scan that finished.
    pub(super) fn publish_gaps(&self, skipped: &[IndexGap]) {
        self.file_gaps.clear();
        for gap in skipped {
            self.file_gaps.insert(gap.path.clone(), gap.clone());
        }
        *self
            .scan_failure
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// Whether `path` was indexed from a UTF-16 file, which the edit paths
    /// refuse: they write UTF-8.
    pub fn is_utf16(&self, path: &Path) -> bool {
        self.utf16.contains(path)
    }
}

/// The warning a result carries when it was computed on an index with `gaps`,
/// or `None` for a complete index. Names the first few files.
pub fn incomplete_index_warning(gaps: &[IndexGap]) -> Option<String> {
    const NAMED: usize = 5;
    if gaps.is_empty() {
        return None;
    }
    let mut reasons = gaps
        .iter()
        .take(NAMED)
        .map(|gap| gap.message.as_str())
        .collect::<Vec<_>>()
        .join(". ");
    if gaps.len() > NAMED {
        reasons.push_str(&format!(". {} more are not indexed", gaps.len() - NAMED));
    }
    Some(format!("The source index is incomplete: {reasons}."))
}
