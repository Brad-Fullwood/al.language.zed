//! The files one request writes, checked before the work and replaced together
//! after it.
//!
//! The caller has already resolved each path inside the project, so every
//! folder of it that exists is spelled without links.

use std::path::{Path, PathBuf};

use crate::output_file::{not_regular_refusal, symlink_refusal, OutputDir, StagedFile};

/// One file a request writes: the parameter that named it and its resolved
/// path.
#[derive(Debug, Clone)]
pub struct OutputTarget {
    pub param: &'static str,
    pub path: PathBuf,
}

/// Why `targets` cannot all be written, found without changing anything.
///
/// Refused are an existing entry that is not a regular file, a read-only file,
/// a folder that cannot be written, two targets that are one file and a target
/// that is a folder of another.
pub fn check_targets(targets: &[OutputTarget]) -> Result<(), String> {
    for target in targets {
        check_target(&target.path)
            .map_err(|error| format!("'{}' cannot be written: {error}", target.param))?;
    }
    for (index, first) in targets.iter().enumerate() {
        for second in &targets[index + 1..] {
            if same_file(&first.path, &second.path) {
                return Err(format!(
                    "'{}' and '{}' name the same file '{}'",
                    first.param,
                    second.param,
                    second.path.display()
                ));
            }
            for (outer, inner) in [(first, second), (second, first)] {
                if spelled(&inner.path).starts_with(spelled(&outer.path)) {
                    return Err(format!(
                        "'{}' is a folder of '{}' at '{}'",
                        outer.param,
                        inner.param,
                        inner.path.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

fn check_target(path: &Path) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => return Err(symlink_refusal(path)),
        Ok(metadata) if !metadata.is_file() => return Err(not_regular_refusal(path)),
        Ok(metadata) if metadata.permissions().readonly() => {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                format!("'{}' is read-only", path.display()),
            ))
        }
        Ok(_) => {}
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
        Err(error) => return Err(error),
    }
    let Some((folder, metadata)) = path
        .ancestors()
        .skip(1)
        .find_map(|folder| Some((folder, std::fs::metadata(folder).ok()?)))
    else {
        return Err(Error::new(
            ErrorKind::NotFound,
            format!("no folder of '{}' exists", path.display()),
        ));
    };
    if !metadata.is_dir() {
        return Err(Error::new(
            ErrorKind::NotADirectory,
            format!("'{}' is not a folder", folder.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(folder.as_os_str().as_bytes())
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "a name holds NUL"))?;
        // std has no test for write access to a folder: `readonly` reads the
        // mode bits without the user they apply to.
        // Safety: `name` is NUL terminated.
        if unsafe { libc::access(name.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
            let error = Error::last_os_error();
            return Err(Error::new(
                error.kind(),
                format!("folder '{}': {error}", folder.display()),
            ));
        }
    }
    Ok(())
}

/// Whether both paths are one file, through the same spelling or a hard link.
/// std gives no file identity on Windows, where each report replaces its own
/// name and two hard links end up as two files.
fn same_file(first: &Path, second: &Path) -> bool {
    if spelled(first) == spelled(second) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(first), Ok(second)) = (
            std::fs::symlink_metadata(first),
            std::fs::symlink_metadata(second),
        ) {
            return first.dev() == second.dev() && first.ino() == second.ino();
        }
    }
    false
}

/// `path` as it is compared. Windows and macOS volumes ignore case unless
/// they were set up otherwise.
fn spelled(path: &Path) -> PathBuf {
    if cfg!(any(windows, target_os = "macos")) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

/// Complete files beside their destinations. Dropping the set removes them
/// and leaves every destination as it was.
#[derive(Debug)]
pub struct StagedSet {
    files: Vec<(OutputTarget, StagedFile)>,
}

impl StagedSet {
    /// Write each file beside its target, creating missing folders below
    /// `root`. On an error nothing at the targets has changed.
    pub fn stage(root: &Path, files: Vec<(OutputTarget, Vec<u8>)>) -> Result<Self, String> {
        let staged = files
            .into_iter()
            .map(|(target, contents)| {
                let file = stage_one(root, &target.path, &contents).map_err(|error| {
                    format!(
                        "write '{}' for '{}' failed: {error}",
                        target.path.display(),
                        target.param
                    )
                })?;
                Ok((target, file))
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Self { files: staged })
    }

    /// Move each file over its target. A move that fails ends the commit, and
    /// the error names the files that were replaced and those that were not.
    pub fn commit(self) -> Result<(), String> {
        let mut replaced = Vec::new();
        let mut files = self.files.into_iter();
        while let Some((target, file)) = files.next() {
            let shown = format!("'{}'", target.path.display());
            let Err(error) = file.commit() else {
                replaced.push(shown);
                continue;
            };
            let unchanged: Vec<String> = std::iter::once(shown.clone())
                .chain(files.map(|(target, _)| format!("'{}'", target.path.display())))
                .collect();
            let replaced = if replaced.is_empty() {
                "none".to_string()
            } else {
                replaced.join(", ")
            };
            return Err(format!(
                "replace {shown} for '{}' failed: {error}. Replaced: {replaced}. Unchanged: {}",
                target.param,
                unchanged.join(", ")
            ));
        }
        Ok(())
    }
}

fn stage_one(root: &Path, path: &Path, contents: &[u8]) -> std::io::Result<StagedFile> {
    let invalid = |message: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, message);
    let folder = path
        .parent()
        .ok_or_else(|| invalid("output path has no parent directory"))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("output file name is not valid Unicode"))?;
    OutputDir::open_shared(root, folder)?.stage(name, contents)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        (dir, root)
    }

    fn target(param: &'static str, path: PathBuf) -> OutputTarget {
        OutputTarget { param, path }
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_set_is_staged_beside_its_targets_and_replaces_them_on_commit() {
        let (_dir, root) = project();
        let old = root.join("old.xml");
        let new = root.join("reports").join("new.xml");
        std::fs::write(&old, "earlier").unwrap();
        let staged = StagedSet::stage(
            &root,
            vec![
                (target("a", old.clone()), b"A".to_vec()),
                (target("b", new.clone()), b"B".to_vec()),
            ],
        )
        .unwrap();
        assert_eq!(std::fs::read(&old).unwrap(), b"earlier");
        assert!(!new.exists());

        staged.commit().unwrap();
        assert_eq!(std::fs::read(&old).unwrap(), b"A");
        assert_eq!(std::fs::read(&new).unwrap(), b"B");
        assert_eq!(names(&root), ["old.xml", "reports"]);
        assert_eq!(names(&root.join("reports")), ["new.xml"]);
    }

    /// A request that is cancelled between the two steps drops the set.
    #[test]
    fn a_dropped_set_leaves_the_targets_and_no_temp_file() {
        let (_dir, root) = project();
        let old = root.join("old.xml");
        std::fs::write(&old, "earlier").unwrap();
        drop(StagedSet::stage(&root, vec![(target("a", old.clone()), b"A".to_vec())]).unwrap());
        assert_eq!(std::fs::read(&old).unwrap(), b"earlier");
        assert_eq!(names(&root), ["old.xml"]);
    }

    #[test]
    fn a_second_file_that_cannot_be_staged_leaves_the_first_target() {
        let (_dir, root) = project();
        let first = root.join("first.xml");
        std::fs::write(&first, "earlier").unwrap();
        std::fs::create_dir(root.join("second.xml")).unwrap();
        let error = StagedSet::stage(
            &root,
            vec![
                (target("a", first.clone()), b"A".to_vec()),
                (target("b", root.join("second.xml")), b"B".to_vec()),
            ],
        )
        .unwrap_err();
        assert!(error.contains("second.xml' for 'b' failed"), "{error}");
        assert_eq!(std::fs::read(&first).unwrap(), b"earlier");
        assert_eq!(names(&root), ["first.xml", "second.xml"]);
    }

    /// A folder appears at the second target after the staging, so its rename
    /// fails when the first file is already replaced.
    #[test]
    fn a_failed_commit_names_what_was_replaced_and_what_was_not() {
        let (_dir, root) = project();
        let paths = ["one.xml", "two.xml", "three.xml"].map(|name| root.join(name));
        std::fs::write(&paths[0], "earlier").unwrap();
        std::fs::write(&paths[2], "earlier").unwrap();
        let staged = StagedSet::stage(
            &root,
            paths
                .iter()
                .map(|path| (target("out", path.clone()), b"new".to_vec()))
                .collect(),
        )
        .unwrap();
        std::fs::create_dir(&paths[1]).unwrap();

        let error = staged.commit().unwrap_err();
        let shown = paths.each_ref().map(|path| path.display().to_string());
        assert!(
            error.ends_with(&format!(
                "Replaced: '{}'. Unchanged: '{}', '{}'",
                shown[0], shown[1], shown[2]
            )),
            "{error}"
        );
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"new");
        assert_eq!(std::fs::read(&paths[2]).unwrap(), b"earlier");
        assert_eq!(names(&root), ["one.xml", "three.xml", "two.xml"]);
    }

    /// A link planted at the target between the check and the write would
    /// send the report to the file it points at.
    #[cfg(unix)]
    #[test]
    fn a_link_planted_after_the_check_is_not_followed() {
        let (_dir, root) = project();
        let captured = root.join("captured");
        let out = root.join("results.xml");
        let targets = [target("junitOut", out.clone())];
        check_targets(&targets).unwrap();
        std::os::unix::fs::symlink(&captured, &out).unwrap();
        let [planted] = targets;
        let error = StagedSet::stage(&root, vec![(planted.clone(), b"new".to_vec())]).unwrap_err();
        assert!(error.contains("symbolic link"), "{error}");

        std::fs::remove_file(&out).unwrap();
        let staged = StagedSet::stage(&root, vec![(planted, b"new".to_vec())]).unwrap();
        std::os::unix::fs::symlink(&captured, &out).unwrap();
        staged.commit().unwrap();
        assert!(!captured.exists(), "the write followed the planted link");
        assert!(std::fs::symlink_metadata(&out).unwrap().is_file());
    }

    /// Reports are read by other users, such as a build server's, so they get
    /// the usual mode and a replaced report keeps the one it had.
    #[cfg(unix)]
    #[test]
    fn a_replaced_report_keeps_its_mode_and_a_new_one_is_like_any_file() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, root) = project();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        std::fs::write(root.join("ordinary"), "").unwrap();
        let old = root.join("old.xml");
        std::fs::write(&old, "earlier").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o640)).unwrap();
        let new = root.join("new.xml");
        StagedSet::stage(
            &root,
            vec![
                (target("a", old.clone()), b"A".to_vec()),
                (target("b", new.clone()), b"B".to_vec()),
            ],
        )
        .unwrap()
        .commit()
        .unwrap();
        assert_eq!(mode(&old), 0o640);
        assert_eq!(mode(&new), mode(&root.join("ordinary")));
    }

    #[test]
    fn a_read_only_report_is_refused() {
        let (_dir, root) = project();
        let old = root.join("old.xml");
        std::fs::write(&old, "earlier").unwrap();
        let mut permissions = std::fs::metadata(&old).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&old, permissions.clone()).unwrap();
        let error = check_targets(&[target("junitOut", old.clone())]).unwrap_err();
        assert!(error.contains("'junitOut' cannot be written"), "{error}");
        assert!(error.contains("is read-only"), "{error}");
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&old, permissions).unwrap();
    }
}
