//! Writing a downloaded snapshot, a profile or a test report into a folder.
//!
//! The daemon checks that the folder is inside the project, and the file name
//! is checked here. A project can ship a symbolic link at that name, so the
//! write refuses a link at the destination and any other entry there that is
//! not a regular file. [`crate::output_set`] writes several files together.

use std::path::Path;

/// Write `contents` to `path`, refusing a symbolic link at `path` and an
/// existing entry there that is not a regular file.
///
/// The bytes go to a fresh sibling (mode 0600 and `O_NOFOLLOW` on Unix) that
/// is renamed over `path`, so an existing link or file at `path` is never
/// opened.
pub async fn write_no_follow(path: &Path, contents: Vec<u8>) -> std::io::Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        refuse_existing_non_regular(&path)?;
        write_no_follow_blocking(&path, &contents)
    })
    .await
    .map_err(std::io::Error::other)?
}

fn refuse_existing_non_regular(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(symlink_refusal(path)),
        Ok(metadata) if !metadata.is_file() => Err(not_regular_refusal(path)),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn symlink_refusal(path: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "refusing to write through the symbolic link at '{}'",
            path.display()
        ),
    )
}

pub(crate) fn not_regular_refusal(path: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "refusing to write to '{}', which exists and is not a regular file",
            path.display()
        ),
    )
}

/// A write found its file or folder changed since the caller read it, so it
/// replaced nothing. [`is_changed_on_disk`] picks it out of an I/O error.
#[derive(Debug)]
pub struct ChangedOnDisk {
    pub path: std::path::PathBuf,
    pub what: &'static str,
}

impl std::fmt::Display for ChangedOnDisk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "'{}' {}, so it was not replaced",
            self.path.display(),
            self.what
        )
    }
}

impl std::error::Error for ChangedOnDisk {}

/// Whether `error` is a [`ChangedOnDisk`] refusal.
pub fn is_changed_on_disk(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<ChangedOnDisk>())
}

fn changed_on_disk(path: std::path::PathBuf, what: &'static str) -> std::io::Error {
    std::io::Error::other(ChangedOnDisk { path, what })
}

/// Distinguishes temp names of writes running at the same time in one process.
static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Write the bytes to a fresh sibling `.<name>.<pid>.<n>.tmp`, then rename it
/// over `path`. An existing regular file at `path` is replaced, so a hard link
/// to it keeps the old bytes. The rename replaces a link planted at `path`
/// after the first check instead of following it. If the temp name is already
/// taken, the call fails and leaves that entry alone.
pub(crate) fn write_no_follow_blocking(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "output path has no parent directory",
        )
    })?;
    let temp = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("out"),
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(&temp)?;
    let written = file.write_all(contents).and_then(|()| file.sync_all());
    drop(file);
    written
        .and_then(|()| std::fs::rename(&temp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temp);
        })
}

/// Who may read the folders and files an [`OutputDir`] creates on Unix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileAccess {
    /// The user alone, for captured data.
    Owner,
    /// What the umask allows, or what the replaced file had.
    Umask,
}

/// An output folder opened once, so that later writes land in that folder
/// even when a folder on its path is renamed or replaced by a link.
///
/// On Unix [`OutputDir::open`] walks from the project root one name at a
/// time with `openat(O_DIRECTORY | O_NOFOLLOW)`, so a link anywhere below the
/// root is refused, and [`OutputDir::write`] creates the temp file and
/// renames it with `openat` and `renameat` relative to the open folder.
/// Standard route checked: std has no `openat`, so the calls go through the
/// libc crate this crate already uses. On Windows the folder is checked by
/// path and written by path, as before (see `Docs/current-limitations.md`).
#[derive(Debug)]
pub struct OutputDir {
    path: std::path::PathBuf,
    access: FileAccess,
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
}

#[cfg(unix)]
fn c_name(name: &std::ffi::OsStr) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "a name holds NUL"))
}

#[cfg(unix)]
fn open_dir_at(
    parent: std::os::fd::BorrowedFd<'_>,
    name: &std::ffi::CStr,
) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // Safety: `parent` is an open folder and `name` a NUL terminated name.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Safety: `openat` returned a new descriptor that nothing else owns.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

impl OutputDir {
    /// Open `dir`, which is `root` or a folder below it, creating missing
    /// folders with mode 0700. The second value is true when `dir` itself was
    /// created. A link or a file on the path below `root` is refused. Files
    /// written here get mode 0600.
    pub fn open(root: &Path, dir: &Path) -> std::io::Result<(Self, bool)> {
        Self::open_with(root, dir, FileAccess::Owner)
    }

    /// [`open`](Self::open) for files that others read, such as the test
    /// reports a build server collects. New folders and files get the mode the
    /// umask leaves, and a replaced file keeps its mode.
    pub fn open_shared(root: &Path, dir: &Path) -> std::io::Result<Self> {
        Self::open_with(root, dir, FileAccess::Umask).map(|(dir, _)| dir)
    }

    fn open_with(root: &Path, dir: &Path, access: FileAccess) -> std::io::Result<(Self, bool)> {
        let relative = dir.strip_prefix(root).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("'{}' is not below '{}'", dir.display(), root.display()),
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            let folder_mode: libc::mode_t = match access {
                FileAccess::Owner => 0o700,
                FileAccess::Umask => 0o777,
            };
            let mut current: std::os::fd::OwnedFd = std::fs::File::open(root)?.into();
            let mut created = false;
            for component in relative.components() {
                let std::path::Component::Normal(name) = component else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("'{}' is not a plain folder path", dir.display()),
                    ));
                };
                let name = c_name(name)?;
                created = false;
                let next = match open_dir_at(current.as_fd(), &name) {
                    Ok(fd) => fd,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        use std::os::fd::AsRawFd;
                        // Safety: `current` is an open folder, `name` a NUL
                        // terminated name.
                        let made = unsafe {
                            libc::mkdirat(current.as_raw_fd(), name.as_ptr(), folder_mode)
                        };
                        if made != 0 {
                            let error = std::io::Error::last_os_error();
                            if error.kind() != std::io::ErrorKind::AlreadyExists {
                                return Err(error);
                            }
                        } else {
                            created = true;
                        }
                        open_dir_at(current.as_fd(), &name)?
                    }
                    Err(error) => {
                        return Err(std::io::Error::new(
                            error.kind(),
                            format!(
                                "'{}' is not a real folder below '{}': {error}",
                                dir.display(),
                                root.display()
                            ),
                        ))
                    }
                };
                current = next;
            }
            Ok((
                Self {
                    path: dir.to_path_buf(),
                    access,
                    fd: current,
                },
                created,
            ))
        }
        #[cfg(not(unix))]
        {
            let _ = relative;
            let existed = std::fs::symlink_metadata(dir).is_ok();
            std::fs::create_dir_all(dir)?;
            let metadata = std::fs::symlink_metadata(dir)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(not_regular_refusal(dir));
            }
            Ok((
                Self {
                    path: dir.to_path_buf(),
                    access,
                },
                !existed,
            ))
        }
    }

    /// The path the folder was opened at.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write `contents` to `name` in this folder through a fresh temp file
    /// that is renamed over `name`. A link or another entry that is not a
    /// regular file at `name` is refused. Returns the path of the file as
    /// the folder was opened.
    pub fn write(&self, name: &str, contents: &[u8]) -> std::io::Result<std::path::PathBuf> {
        let temp = self.write_temp(name, contents)?;
        self.replace(&temp, name)
            .inspect_err(|_| self.discard(&temp))?;
        Ok(self.path.join(name))
    }

    /// [`write`](Self::write) when `name` still holds `expected`, for a file
    /// that someone else may save while the caller works on what it read.
    ///
    /// The bytes at `name` are compared after the new file is complete,
    /// directly before the rename, and the folder has to be at the path it was
    /// opened at, before and after the new file is written. Otherwise the
    /// error is a [`ChangedOnDisk`] and `name` stays as it is. A save that
    /// lands between the comparison and the rename is still replaced.
    pub fn replace_if_unchanged(
        &self,
        name: &str,
        expected: &[u8],
        contents: &[u8],
    ) -> std::io::Result<std::path::PathBuf> {
        if Path::new(name).file_name() != Some(std::ffi::OsStr::new(name)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "expected one file name",
            ));
        }
        self.check_in_place()?;
        let temp = self.write_temp(name, contents)?;
        self.check_unchanged(name, expected)
            .and_then(|()| self.check_in_place())
            .and_then(|()| self.replace(&temp, name))
            .inspect_err(|_| self.discard(&temp))?;
        Ok(self.path.join(name))
    }

    /// Refuse a folder that was moved, removed or replaced at its path after
    /// it was opened.
    fn check_in_place(&self) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let opened = std::fs::File::from(self.fd.try_clone()?).metadata()?;
            let moved =
                || changed_on_disk(self.path.clone(), "is no longer the folder that was opened");
            let current = std::fs::symlink_metadata(&self.path).map_err(|_| moved())?;
            if current.file_type().is_symlink()
                || current.dev() != opened.dev()
                || current.ino() != opened.ino()
            {
                return Err(moved());
            }
        }
        Ok(())
    }

    /// Refuse when `name` no longer holds `expected`.
    fn check_unchanged(&self, name: &str, expected: &[u8]) -> std::io::Result<()> {
        use std::io::Read;
        let target = self.path.join(name);
        let file = self
            .open_existing(name)
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => {
                    changed_on_disk(target.clone(), "was removed after it was read")
                }
                _ => error,
            })?;
        let mut current = Vec::with_capacity(expected.len());
        file.take(expected.len() as u64 + 1)
            .read_to_end(&mut current)?;
        if current != expected {
            return Err(changed_on_disk(target, "changed after it was read"));
        }
        Ok(())
    }

    /// `name` in this folder opened for reading, refusing a link and anything
    /// that is not a regular file.
    fn open_existing(&self, name: &str) -> std::io::Result<std::fs::File> {
        let target = self.path.join(name);
        #[cfg(unix)]
        let file = {
            use std::os::fd::{AsRawFd, FromRawFd};
            let name = c_name(std::ffi::OsStr::new(name))?;
            // Safety: the folder is open and the name is NUL terminated.
            let fd = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let error = std::io::Error::last_os_error();
                return Err(if error.raw_os_error() == Some(libc::ELOOP) {
                    symlink_refusal(&target)
                } else {
                    error
                });
            }
            // Safety: `openat` returned a new descriptor that nothing else owns.
            unsafe { std::fs::File::from_raw_fd(fd) }
        };
        #[cfg(not(unix))]
        let file = {
            refuse_existing_non_regular(&target)?;
            std::fs::File::open(&target)?
        };
        if !file.metadata()?.is_file() {
            return Err(not_regular_refusal(&target));
        }
        Ok(file)
    }

    /// Write `contents` to a temp file beside `name`, to be moved over `name`
    /// by [`StagedFile::commit`]. The entry at `name` is checked as in
    /// [`write`](Self::write) and not changed.
    pub fn stage(self, name: &str, contents: &[u8]) -> std::io::Result<StagedFile> {
        let temp = self.write_temp(name, contents)?;
        Ok(StagedFile {
            dir: self,
            temp,
            name: name.to_string(),
        })
    }

    #[cfg(unix)]
    fn write_temp(&self, name: &str, contents: &[u8]) -> std::io::Result<String> {
        use std::io::Write;
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::fs::PermissionsExt;
        let target = self.path.join(name);
        let dir = self.fd.as_raw_fd();
        let target_name = c_name(std::ffi::OsStr::new(name))?;
        // Safety: an all zero `stat` is a valid value to be filled in.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // Safety: `dir` is open, the name is NUL terminated, `stat` is valid.
        let found = unsafe {
            libc::fstatat(
                dir,
                target_name.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if found == 0 {
            match stat.st_mode & libc::S_IFMT {
                libc::S_IFREG => {}
                libc::S_IFLNK => return Err(symlink_refusal(&target)),
                _ => return Err(not_regular_refusal(&target)),
            }
        }
        let temp = temp_name(name);
        let temp_c = c_name(std::ffi::OsStr::new(&temp))?;
        let mode: libc::c_uint = match self.access {
            FileAccess::Owner => 0o600,
            FileAccess::Umask => 0o666,
        };
        // Safety: as above. `O_EXCL` refuses any entry at the temp name.
        let fd = unsafe {
            libc::openat(
                dir,
                temp_c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Safety: `openat` returned a new descriptor that nothing else owns.
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        // `mode_t` is `u32` on Linux and `u16` on macOS.
        #[allow(clippy::useless_conversion)]
        let kept_mode = (found == 0 && self.access == FileAccess::Umask)
            .then(|| std::fs::Permissions::from_mode(u32::from(stat.st_mode & 0o777)));
        let written = kept_mode
            .map_or(Ok(()), |mode| file.set_permissions(mode))
            .and_then(|()| file.write_all(contents))
            .and_then(|()| file.sync_all());
        drop(file);
        written.inspect_err(|_| self.discard(&temp))?;
        Ok(temp)
    }

    #[cfg(not(unix))]
    fn write_temp(&self, name: &str, contents: &[u8]) -> std::io::Result<String> {
        use std::io::Write;
        refuse_existing_non_regular(&self.path.join(name))?;
        let temp = temp_name(name);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.path.join(&temp))?;
        let written = file.write_all(contents).and_then(|()| file.sync_all());
        drop(file);
        written.inspect_err(|_| self.discard(&temp))?;
        Ok(temp)
    }

    /// Rename `temp` over `name`, both in this folder.
    fn replace(&self, temp: &str, name: &str) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let dir = self.fd.as_raw_fd();
            let temp = c_name(std::ffi::OsStr::new(temp))?;
            let name = c_name(std::ffi::OsStr::new(name))?;
            // Safety: both names are NUL terminated and relative to `dir`.
            if unsafe { libc::renameat(dir, temp.as_ptr(), dir, name.as_ptr()) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        }
        #[cfg(not(unix))]
        std::fs::rename(self.path.join(temp), self.path.join(name))
    }

    /// Remove a temp file. The caller already has the error to report.
    fn discard(&self, temp: &str) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            if let Ok(temp) = c_name(std::ffi::OsStr::new(temp)) {
                // Safety: the name is NUL terminated and relative to the folder.
                unsafe { libc::unlinkat(self.fd.as_raw_fd(), temp.as_ptr(), 0) };
            }
        }
        #[cfg(not(unix))]
        let _ = std::fs::remove_file(self.path.join(temp));
    }
}

fn temp_name(name: &str) -> String {
    format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

/// A complete file beside its destination. Dropping it removes the temp file
/// and leaves the destination as it was.
#[derive(Debug)]
pub struct StagedFile {
    dir: OutputDir,
    temp: String,
    name: String,
}

impl StagedFile {
    /// Move the file over its destination. The rename replaces a link planted
    /// there after the staging instead of following it.
    pub fn commit(self) -> std::io::Result<()> {
        // The drop that follows finds no temp file after a rename that worked.
        self.dir.check_in_place()?;
        self.dir.replace(&self.temp, &self.name)
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        self.dir.discard(&self.temp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_output_dir_is_created_private_and_written() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let dir = root.join("a").join("b");
        let (out, created) = OutputDir::open(&root, &dir).unwrap();
        assert!(created);
        let written = out.write("x.zip", b"zip").unwrap();
        assert_eq!(written, dir.join("x.zip"));
        assert_eq!(std::fs::read(&written).unwrap(), b"zip");
        let (_, created) = OutputDir::open(&root, &dir).unwrap();
        assert!(!created);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[test]
    fn a_file_that_still_holds_what_was_read_is_replaced() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        std::fs::write(root.join("de-DE.xlf"), b"read").unwrap();
        let out = OutputDir::open_shared(&root, &root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                root.join("de-DE.xlf"),
                std::fs::Permissions::from_mode(0o640),
            )
            .unwrap();
        }
        out.replace_if_unchanged("de-DE.xlf", b"read", b"merged")
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(root.join("de-DE.xlf"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o640
            );
        }
        assert_eq!(std::fs::read(root.join("de-DE.xlf")).unwrap(), b"merged");
    }

    #[test]
    fn a_file_saved_after_it_was_read_is_not_replaced() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        std::fs::write(root.join("de-DE.xlf"), b"read").unwrap();
        let out = OutputDir::open_shared(&root, &root).unwrap();
        std::fs::write(root.join("de-DE.xlf"), b"saved by the translator").unwrap();
        let error = out
            .replace_if_unchanged("de-DE.xlf", b"read", b"merged")
            .unwrap_err();
        assert!(is_changed_on_disk(&error), "{error}");
        assert_eq!(
            std::fs::read(root.join("de-DE.xlf")).unwrap(),
            b"saved by the translator"
        );
        std::fs::remove_file(root.join("de-DE.xlf")).unwrap();
        let error = out
            .replace_if_unchanged("de-DE.xlf", b"read", b"merged")
            .unwrap_err();
        assert!(is_changed_on_disk(&error), "{error}");
        assert!(!root.join("de-DE.xlf").exists());
        let leftovers = std::fs::read_dir(&root).unwrap().count();
        assert_eq!(leftovers, 0, "the temp file is removed");
    }

    #[cfg(unix)]
    #[test]
    fn a_moved_folder_aborts_a_staged_file_commit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let folder = root.join("out");
        let staged = OutputDir::open_shared(&root, &folder)
            .unwrap()
            .stage("report.xml", b"new")
            .unwrap();
        std::fs::rename(&folder, root.join("moved")).unwrap();
        std::fs::create_dir(&folder).unwrap();
        assert!(is_changed_on_disk(&staged.commit().unwrap_err()));
        for path in [folder, root.join("moved")] {
            assert_eq!(std::fs::read_dir(path).unwrap().count(), 0);
        }
    }

    /// The folder is moved after it was opened and a link to another folder
    /// takes its place. The write stops instead of landing in either.
    #[cfg(unix)]
    #[test]
    fn a_parent_changed_after_the_open_aborts_a_checked_write() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = root.join("Translations");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("de-DE.xlf"), b"read").unwrap();
        std::fs::write(outside.path().join("de-DE.xlf"), b"read").unwrap();
        let out = OutputDir::open_shared(&root, &dir).unwrap();
        std::fs::rename(&dir, root.join("Moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &dir).unwrap();

        let error = out
            .replace_if_unchanged("de-DE.xlf", b"read", b"merged")
            .unwrap_err();
        assert!(is_changed_on_disk(&error), "{error}");
        assert_eq!(
            std::fs::read(root.join("Moved/de-DE.xlf")).unwrap(),
            b"read"
        );
        assert_eq!(
            std::fs::read(outside.path().join("de-DE.xlf")).unwrap(),
            b"read"
        );
    }

    /// A folder on the path is replaced by a link to a folder outside the
    /// root after the open. The write still lands in the folder that was
    /// opened.
    #[cfg(unix)]
    #[test]
    fn a_parent_replaced_after_the_open_is_not_followed() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("snaps")).unwrap();
        let dir = root.join("out").join("snaps");
        let (out, _) = OutputDir::open(&root, &dir).unwrap();
        std::fs::rename(root.join("out"), root.join("moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("out")).unwrap();
        out.write("x.zip", b"zip").unwrap();
        assert!(!outside.path().join("snaps").join("x.zip").exists());
        assert_eq!(
            std::fs::read(root.join("moved").join("snaps").join("x.zip")).unwrap(),
            b"zip"
        );
    }

    /// A link on the path at the time of the open is refused.
    #[cfg(unix)]
    #[test]
    fn a_link_on_the_path_is_refused_by_the_open() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("snaps")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("out")).unwrap();
        assert!(OutputDir::open(&root, &root.join("out").join("snaps")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_at_the_written_name_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let (out, _) = OutputDir::open(&root, &root).unwrap();
        let outside = root.join("outside");
        std::fs::write(&outside, b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("x.zip")).unwrap();
        assert!(out.write("x.zip", b"new").is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn existing_file_is_replaced_not_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, b"old bytes").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        write_no_follow(&a, b"new".to_vec()).await.unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), b"new");
        assert_eq!(std::fs::read(&b).unwrap(), b"old bytes");
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 2, "no temp file is left: {left:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_at_the_target_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, b"keep").unwrap();
        let link = dir.path().join("out.zip");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let error = write_no_follow(&link, b"new".to_vec()).await.unwrap_err();
        assert!(error.to_string().contains("symbolic link"), "{error}");
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
    }
}
