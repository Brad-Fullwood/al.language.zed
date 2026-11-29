//! Which file a stack frame of a replay shows for each object.
//!
//! The order follows Microsoft's AL host (`GetOrAddDocumentAsync`):
//! 1. the workspace declares the object: the workspace file,
//! 2. the snapshot zip ships the object's source: the extracted read-only copy,
//! 3. a dependency package has the source: the virtual file that go to
//!    definition opens for package objects,
//! 4. none of these: the frame has no source.
//!
//! Standard route checked: the workspace and package lookups are the existing
//! `resolve_path` callback and the al-symbols virtual file, both injected by
//! al-lsp. This module only decides the order.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use al_bc::snapshot::archive::{ObjectType, SnapshotArchive};

use crate::dap::native_dap::ResolvedSource;

/// Maps a BC object type number and id to the virtual source file of a
/// dependency package that ships source. `None` when no package has the
/// object, the package has no source, or only a generated outline exists.
/// Injected by the caller (al-lsp) because it needs the package symbols.
pub type PackageSourceResolver = Arc<dyn Fn(i32, i32) -> Option<PathBuf> + Send + Sync>;

/// The chosen file per object and the Output texts to send at launch.
pub(super) struct FrameSources {
    pub files: HashMap<(ObjectType, i32), PathBuf>,
    /// The line shift of each object whose file is a workspace file that
    /// declares several objects. The zip and package sources hold one
    /// object each, so their recorded lines are file lines.
    pub shifts: HashMap<(ObjectType, i32), i64>,
    pub notices: Vec<String>,
}

/// Every object a frame, a context or the zip can name, in a stable order.
fn objects(archive: &SnapshotArchive) -> Vec<(ObjectType, i32)> {
    let mut all = archive.source_ids();
    for ctx in archive.method_contexts() {
        all.push((ctx.id.object_type, ctx.id.number));
        all.extend(ctx.frames.iter().map(|f| (f.id.object_type, f.id.number)));
    }
    all.sort_by_key(|(t, n)| (t.as_i8(), *n));
    all.dedup();
    all
}

/// Whether the zip's source of an object is the text of the object's unit in
/// the workspace file. The zip holds the object's own compilation unit: the
/// file's header rows, then the object with its leading trivia. The unit in
/// `file` is rows `0..header_rows`, then the rows from `header_rows - shift`
/// on. Only as many rows as the zip has are compared: the objects after this
/// one in the file are not in the zip, and rows after the last one compared
/// do not move the lines of the rows before them. Line endings, a leading BOM
/// and trailing blank space do not make two sources different.
fn same_text(ran: &str, file: &str, header_rows: usize, shift: i64) -> bool {
    let norm = |s: &str| s.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let ran = norm(ran);
    let file = norm(file);
    let rows: Vec<&str> = file.trim_end().lines().collect();
    let body_start = i64::try_from(header_rows)
        .ok()
        .and_then(|h| usize::try_from(h.saturating_sub(shift)).ok())
        .unwrap_or(0)
        .max(header_rows);
    let mut unit = rows
        .iter()
        .take(header_rows)
        .chain(rows.iter().skip(body_start));
    ran.trim_end().lines().all(|r| unit.next() == Some(&r))
}

/// Pick the file for every object of the archive.
///
/// `extracted` holds the zip's own sources as written to the cache.
/// `read` reads a workspace file for the comparison with the zip's source.
pub(super) fn choose(
    archive: &SnapshotArchive,
    extracted: &HashMap<(ObjectType, i32), PathBuf>,
    workspace: &dyn Fn(i32, i32) -> Option<ResolvedSource>,
    package: &dyn Fn(i32, i32) -> Option<PathBuf>,
    read: &dyn Fn(&Path) -> Option<String>,
) -> FrameSources {
    let mut files = HashMap::new();
    let mut shifts = HashMap::new();
    let mut notices = Vec::new();
    for (t, n) in objects(archive) {
        let key = (t, n);
        let kind = i32::from(t.as_i8());
        if let Some(ResolvedSource {
            path,
            line_shift,
            header_rows,
        }) = workspace(kind, n)
        {
            if let (Some(ran), Some(now)) = (archive.source(t, n), read(&path)) {
                if !same_text(ran, &now, header_rows, line_shift) {
                    notices.push(format!(
                        "The workspace file {} differs from the code that ran for {} {n}, so line numbers can be off.\n",
                        path.display(),
                        t.name()
                    ));
                }
            }
            if line_shift != 0 {
                shifts.insert(key, line_shift);
            }
            files.insert(key, path);
        } else if let Some(path) = extracted.get(&key) {
            files.insert(key, path.clone());
        } else if let Some(path) = package(kind, n) {
            files.insert(key, path);
        } else {
            notices.push(format!("No source is available for {} {n}.\n", t.name()));
        }
    }
    FrameSources {
        files,
        shifts,
        notices,
    }
}
