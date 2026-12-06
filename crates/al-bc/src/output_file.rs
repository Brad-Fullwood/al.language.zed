//! Writing a downloaded snapshot or profile into the output directory.
//!
//! The daemon checks that `outputDir` is inside the project, and the file name
//! the download adds to it is checked here. A project can ship a symbolic link
//! at that name, so the write refuses a link at the destination and any other
//! entry there that is not a regular file. The same approach as
//! `write_no_follow` in al-lsp's `daemon/containment.rs`, which al-bc cannot
//! depend on.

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

fn symlink_refusal(path: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "refusing to write through the symbolic link at '{}'",
            path.display()
        ),
    )
}

fn not_regular_refusal(path: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "refusing to write to '{}', which exists and is not a regular file",
            path.display()
        ),
    )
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
    /// created. A link or a file on the path below `root` is refused.
    pub fn open(root: &Path, dir: &Path) -> std::io::Result<(Self, bool)> {
        let relative = dir.strip_prefix(root).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("'{}' is not below '{}'", dir.display(), root.display()),
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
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
                        let made =
                            unsafe { libc::mkdirat(current.as_raw_fd(), name.as_ptr(), 0o700) };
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
        let target = self.path.join(name);
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::fd::{AsRawFd, FromRawFd};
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
            let temp_text = format!(
                ".{name}.{}.{}.tmp",
                std::process::id(),
                TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            );
            let temp = c_name(std::ffi::OsStr::new(&temp_text))?;
            // Safety: as above. `O_EXCL` refuses any entry at the temp name.
            let fd = unsafe {
                libc::openat(
                    dir,
                    temp.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Safety: `openat` returned a new descriptor that nothing else owns.
            let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
            let written = file.write_all(contents).and_then(|()| file.sync_all());
            drop(file);
            let renamed = written.and_then(|()| {
                // Safety: both names are NUL terminated and relative to `dir`.
                let moved =
                    unsafe { libc::renameat(dir, temp.as_ptr(), dir, target_name.as_ptr()) };
                if moved == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
            if let Err(error) = renamed {
                // Safety: as above.
                unsafe { libc::unlinkat(dir, temp.as_ptr(), 0) };
                return Err(error);
            }
            Ok(target)
        }
        #[cfg(not(unix))]
        {
            refuse_existing_non_regular(&target)?;
            write_no_follow_blocking(&target, contents)?;
            Ok(target)
        }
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
