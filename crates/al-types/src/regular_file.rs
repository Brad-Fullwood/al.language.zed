//! Reads of files that a project or an index takes from disk.
//!
//! A path that is not a regular file, such as a FIFO, is refused without a
//! read that waits for a writer that never comes.

use std::path::Path;

/// The largest `app.json` a read accepts. The largest manifest seen in real
/// projects is about 20 KB, so 1 MiB leaves room for any project and still
/// refuses an input that would fill memory.
pub const MAX_APP_JSON_BYTES: u64 = 1_048_576;

// Windows tools write a UTF-8 BOM, which serde_json rejects.
pub fn strip_utf8_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// The text `reader` holds without a leading BOM, or `None` when it holds more
/// than `cap` bytes. Reads at most `cap + 1` bytes, so a source that never ends
/// stops there.
pub fn read_text_up_to(reader: impl std::io::Read, cap: u64) -> std::io::Result<Option<String>> {
    use std::io::Read;

    let mut text = String::new();
    reader.take(cap + 1).read_to_string(&mut text)?;
    Ok((text.len() as u64 <= cap).then(|| strip_utf8_bom(&text).to_owned()))
}

/// The text of the regular file at `path`, read up to `cap` bytes.
///
/// `Ok(None)` when nothing exists at `path`. A path that is not a regular
/// file, such as a link to `/dev/zero` or to a FIFO, is refused without a
/// read that waits or never ends. So is a file larger than `cap`.
pub fn read_regular_text_file(path: &Path, cap: u64) -> Result<Option<String>, String> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect file: {error}")),
    };
    let too_large = || format!("larger than {cap} bytes");
    if !metadata.is_file() {
        return Err("not a regular file".to_string());
    }
    if metadata.len() > cap {
        return Err(too_large());
    }
    let file = open_regular_file(path).ok_or("not a regular file")?;
    read_text_up_to(file, cap)
        .map_err(|error| format!("cannot read file: {error}"))?
        .ok_or_else(too_large)
        .map(Some)
}

/// `path` opened for reading, when it is a regular file once open.
///
/// On Unix the open does not wait. A file swapped for a FIFO after it was
/// checked opens at once and is refused here, where a plain open blocked
/// until something wrote to the FIFO.
pub fn open_regular_file(path: &Path) -> Option<std::fs::File> {
    open_checked(path).ok()
}

/// [`open_regular_file`] with the reason for a refusal.
fn open_checked(path: &Path) -> Result<std::fs::File, CappedReadFailure> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => CappedReadFailure::Missing,
        _ => CappedReadFailure::Io(error),
    })?;
    let metadata = file.metadata().map_err(CappedReadFailure::Io)?;
    if !metadata.is_file() {
        return Err(CappedReadFailure::NotRegular);
    }
    Ok(file)
}

/// Why [`read_regular_capped`] refused a file.
#[derive(Debug)]
pub enum CappedReadFailure {
    /// Nothing exists at the path.
    Missing,
    /// The path names a folder, FIFO, device or socket.
    NotRegular,
    /// The file holds more than the limit, possibly after growing while open.
    TooLarge(u64),
    Io(std::io::Error),
}

/// A refused capped read, with the operation that made it and the path.
#[derive(Debug)]
pub struct CappedReadError {
    pub operation: String,
    pub path: std::path::PathBuf,
    pub failure: CappedReadFailure,
}

impl CappedReadError {
    pub fn is_missing(&self) -> bool {
        matches!(self.failure, CappedReadFailure::Missing)
    }
}

impl std::fmt::Display for CappedReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = self.path.display();
        let operation = &self.operation;
        match &self.failure {
            CappedReadFailure::Missing => write!(f, "{operation}: {path} does not exist"),
            CappedReadFailure::NotRegular => {
                write!(f, "{operation}: {path} is not a regular file")
            }
            CappedReadFailure::TooLarge(cap) => write!(
                f,
                "{operation}: {path} is larger than the limit of {cap} bytes, so it was not read"
            ),
            CappedReadFailure::Io(error) => write!(f, "{operation}: cannot read {path}: {error}"),
        }
    }
}

impl std::error::Error for CappedReadError {}

/// The bytes of the regular file at `path`, read up to `cap` bytes.
///
/// The file is opened once without waiting and its handle checked, so a path
/// swapped for a FIFO or a device is refused. At most `cap + 1` bytes are read
/// from that handle, so a file that grows while it is read stops there and is
/// refused. `operation` names the reader in the error, such as "read snapshot".
pub fn read_regular_capped(
    path: &Path,
    cap: u64,
    operation: &str,
) -> Result<Vec<u8>, CappedReadError> {
    let refuse = |failure| CappedReadError {
        operation: operation.to_string(),
        path: path.to_path_buf(),
        failure,
    };
    let file = open_checked(path).map_err(refuse)?;
    read_capped_from(file, cap).map_err(refuse)
}

/// [`read_regular_capped`] for text. Bytes that are not UTF-8 are an I/O error.
/// A leading BOM stays in the text, as with `std::fs::read_to_string`.
pub fn read_regular_text_capped(
    path: &Path,
    cap: u64,
    operation: &str,
) -> Result<String, CappedReadError> {
    let bytes = read_regular_capped(path, cap, operation)?;
    String::from_utf8(bytes).map_err(|error| CappedReadError {
        operation: operation.to_string(),
        path: path.to_path_buf(),
        failure: CappedReadFailure::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
    })
}

fn read_capped_from(reader: impl std::io::Read, cap: u64) -> Result<Vec<u8>, CappedReadFailure> {
    use std::io::Read;

    let mut bytes = Vec::new();
    reader
        .take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(CappedReadFailure::Io)?;
    if bytes.len() as u64 > cap {
        return Err(CappedReadFailure::TooLarge(cap));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_text_up_to_stops_one_byte_past_the_cap() {
        use std::io::Read;

        let mut endless = std::io::repeat(b'a').take(1 << 20);
        assert_eq!(read_text_up_to(&mut endless, 1024).unwrap(), None);
        assert_eq!(endless.limit(), (1 << 20) - 1025, "bytes taken from it");

        let at_the_cap = read_text_up_to(std::io::repeat(b'a').take(1024), 1024).unwrap();
        assert_eq!(at_the_cap.map(|text| text.len()), Some(1024));
    }

    #[test]
    fn a_capped_read_takes_a_file_up_to_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("normal.json");
        std::fs::write(&path, b"0123456789").unwrap();
        assert_eq!(
            read_regular_capped(&path, 64, "read x").unwrap(),
            b"0123456789"
        );
        assert_eq!(read_regular_capped(&path, 10, "read x").unwrap().len(), 10);

        let error = read_regular_capped(&path, 9, "read settings").unwrap_err();
        assert!(
            matches!(error.failure, CappedReadFailure::TooLarge(9)),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.starts_with("read settings: "), "{message}");
        assert!(message.contains("limit of 9 bytes"), "{message}");
    }

    #[test]
    fn a_capped_read_stops_a_file_that_grows_after_it_was_opened() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("growing.json");
        std::fs::write(&path, b"12345").unwrap();
        let file = open_checked(&path).unwrap();
        let mut writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writer.write_all(&[b'x'; 64]).unwrap();
        assert!(matches!(
            read_capped_from(file, 16),
            Err(CappedReadFailure::TooLarge(16))
        ));
    }

    #[test]
    fn a_capped_read_refuses_a_missing_path_and_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let missing = read_regular_capped(&dir.path().join("none"), 8, "read x").unwrap_err();
        assert!(missing.is_missing(), "{missing:?}");
        let folder = read_regular_capped(dir.path(), 8, "read x").unwrap_err();
        assert!(
            matches!(folder.failure, CappedReadFailure::NotRegular),
            "{folder:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_capped_read_refuses_a_fifo_and_a_device_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.json");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // Safety: `name` is a NUL terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let error = read_regular_capped(&fifo, 8, "read snapshot").unwrap_err();
        assert!(
            matches!(error.failure, CappedReadFailure::NotRegular),
            "{error:?}"
        );

        let error = read_regular_capped(Path::new("/dev/zero"), 8, "read x").unwrap_err();
        assert!(
            matches!(error.failure, CappedReadFailure::NotRegular),
            "{error:?}"
        );
    }

    #[test]
    fn a_capped_text_read_keeps_a_bom_and_refuses_bytes_that_are_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.json");
        std::fs::write(&path, b"\xEF\xBB\xBF{}").unwrap();
        assert_eq!(
            read_regular_text_capped(&path, 8, "read x").unwrap(),
            "\u{feff}{}"
        );
        std::fs::write(&path, b"\xFF\xFE").unwrap();
        assert!(read_regular_text_capped(&path, 8, "read x").is_err());
    }

    #[test]
    fn read_text_up_to_drops_a_utf8_bom() {
        assert_eq!(
            read_text_up_to(&b"\xEF\xBB\xBF{}"[..], 64).unwrap(),
            Some("{}".to_string())
        );
    }
}
