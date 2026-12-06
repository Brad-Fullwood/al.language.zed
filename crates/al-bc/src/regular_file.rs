//! Opening a file the user named, as input or as a log to append to, without
//! waiting on a special file and without taking more than a size cap.
//!
//! A path can name a named pipe, a device or, on Windows, a reparse point.
//! Opening a named pipe with no other end waits until one appears, so the
//! type is checked on the open handle, after an open that does not wait
//! (`O_NONBLOCK` on Unix). The check runs on the handle, so a swap of the
//! path after the check does not change what is read.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// `FILE_FLAG_OPEN_REPARSE_POINT`: open a reparse point itself instead of its
/// target.
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
/// `FILE_ATTRIBUTE_REPARSE_POINT`.
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

fn not_regular(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("'{}' is not a regular file", path.display()),
    )
}

fn too_large(path: &Path, max_bytes: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "'{}' is larger than the limit of {max_bytes} bytes",
            path.display()
        ),
    )
}

/// Refuse a handle that is not a regular file, and on Windows a reparse point.
fn check_handle(file: &File, path: &Path) -> io::Result<std::fs::Metadata> {
    let metadata = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(not_regular(path));
        }
    }
    if !metadata.is_file() {
        return Err(not_regular(path));
    }
    Ok(metadata)
}

/// Open `path` for reading and return it with its size. The open does not
/// wait on a named pipe, the handle must be a regular file, and its size
/// must be at most `max_bytes`.
pub fn open_for_read(path: &Path, max_bytes: u64) -> io::Result<(File, u64)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Reads of a regular file are not changed by O_NONBLOCK.
        options.custom_flags(libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let size = check_handle(&file, path)?.len();
    if size > max_bytes {
        return Err(too_large(path, max_bytes));
    }
    Ok((file, size))
}

/// The bytes of `path`, opened with [`open_for_read`]. A file that grows past
/// `max_bytes` while it is read is refused as well.
pub fn read_capped(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let (file, size) = open_for_read(path, max_bytes)?;
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(too_large(path, max_bytes));
    }
    Ok(bytes)
}

/// Open `path` to append to it, creating it when missing. On Unix a new file
/// gets mode 0600, an existing one is set to 0600, a link at `path` is
/// refused (`O_NOFOLLOW`) and the open does not wait on a named pipe. On
/// Windows a reparse point at `path` is refused. Anything that is not a
/// regular file is refused on both.
pub fn open_for_append(path: &Path) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        match std::fs::symlink_metadata(path) {
            Ok(metadata)
                if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                    || !metadata.is_file() =>
            {
                return Err(not_regular(path));
            }
            _ => {}
        }
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    check_handle(&file, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_regular_file_is_read_and_a_larger_one_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zip");
        std::fs::write(&path, b"12345").unwrap();
        assert_eq!(read_capped(&path, 5).unwrap(), b"12345");
        let error = read_capped(&path, 4).unwrap_err();
        assert!(error.to_string().contains("larger than"), "{error}");
    }

    #[test]
    fn a_folder_is_not_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let error = read_capped(dir.path(), 10).unwrap_err();
        // Windows refuses to open a folder as a file before the type check.
        #[cfg(unix)]
        assert!(error.to_string().contains("not a regular file"), "{error}");
        let _ = error;
    }

    #[cfg(unix)]
    fn fifo_in(dir: &Path) -> std::path::PathBuf {
        let fifo = dir.join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        fifo
    }

    /// Both opens return at once for a pipe with no other end. A test that
    /// hangs here fails at the harness limit.
    #[cfg(unix)]
    #[test]
    fn a_named_pipe_is_refused_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = fifo_in(dir.path());
        let error = read_capped(&fifo, 10).unwrap_err();
        assert!(error.to_string().contains("not a regular file"), "{error}");
        assert!(open_for_append(&fifo).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn append_refuses_a_link_and_makes_a_private_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, b"keep").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_for_append(&link).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        let new = dir.path().join("new.log");
        open_for_append(&new).unwrap();
        let mode = std::fs::metadata(&new).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
