//! A log file that rolls over once it grows past a cap.
//!
//! The size is checked when the file is opened and again after every
//! `check_every` bytes written. A file past the cap rolls to `<path>.old`,
//! replacing the previous generation. A path that another process renamed or
//! removed is reopened, so the writer does not keep writing into a file that is
//! no longer the log.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub struct RotatingLog {
    path: PathBuf,
    old_path: PathBuf,
    cap: u64,
    check_every: u64,
    file: File,
    since_check: u64,
}

impl RotatingLog {
    /// Opens `path` for appending. A file already past `cap` rolls to `<path>.old` first.
    pub fn open(path: &Path, cap: u64, check_every: u64) -> io::Result<Self> {
        let old_path = old_path_of(path);
        if fs::metadata(path).is_ok_and(|m| m.len() > cap) {
            if let Err(e) = fs::rename(path, &old_path) {
                report(&format!(
                    "cannot roll {} to {}: {e}",
                    path.display(),
                    old_path.display()
                ));
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            old_path,
            cap,
            check_every,
            file: open_append(path)?,
            since_check: 0,
        })
    }

    /// Rolls the file or reopens the path when needed. A failed rename or
    /// reopen keeps the current file, and the write goes on.
    fn check(&mut self) {
        let on_path = fs::metadata(&self.path);
        let past_cap = on_path.as_ref().is_ok_and(|m| m.len() > self.cap);
        if !past_cap && self.path_names_open_file(&on_path) {
            return;
        }
        if past_cap {
            if let Err(e) = fs::rename(&self.path, &self.old_path) {
                report(&format!(
                    "cannot roll {} to {}: {e}",
                    self.path.display(),
                    self.old_path.display()
                ));
                return;
            }
        }
        match open_append(&self.path) {
            Ok(file) => self.file = file,
            Err(e) => report(&format!("cannot reopen {}: {e}", self.path.display())),
        }
    }

    /// Whether the path still names the open file. A path that another process
    /// renamed away or removed does not, so the file is reopened.
    #[cfg(unix)]
    fn path_names_open_file(&self, on_path: &io::Result<fs::Metadata>) -> bool {
        use std::os::unix::fs::MetadataExt;
        let identity = |m: &fs::Metadata| (m.dev(), m.ino());
        let by_open_file = self.file.metadata().ok().as_ref().map(identity);
        let by_path = on_path.as_ref().ok().map(identity);
        by_path == by_open_file
    }

    /// Std exposes no stable file identity on Windows, so a file renamed by
    /// another process is not detected there. The size check still runs.
    #[cfg(not(unix))]
    fn path_names_open_file(&self, _on_path: &io::Result<fs::Metadata>) -> bool {
        true
    }
}

impl Write for RotatingLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.since_check += buf.len() as u64;
        if self.since_check >= self.check_every {
            self.since_check = 0;
            self.check();
        }
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// The generation kept after a roll: the log's path with `.old` appended.
fn old_path_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".old");
    PathBuf::from(name)
}

fn open_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Tracing writes through this file, so a failed roll or reopen goes to stderr.
/// A failed write to stderr has no other channel, so its error is dropped.
fn report(message: &str) {
    let _ = writeln!(io::stderr(), "al-lsp: {message}");
}

#[cfg(test)]
mod tests {
    use super::RotatingLog;
    use std::fs;
    use std::io::Write;

    #[test]
    fn a_log_past_its_cap_rotates_while_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("al-lsp.log");
        let mut log = RotatingLog::open(&path, 1024, 256).unwrap();
        let mut line = [b'x'; 64];
        line[63] = b'\n';
        for _ in 0..64 {
            log.write_all(&line).unwrap();
        }
        assert!(
            dir.path().join("al-lsp.log.old").exists(),
            "the log was not rolled to al-lsp.log.old"
        );
        let live = fs::metadata(&path).unwrap().len();
        assert!(
            live <= 1024 + 256 + 64,
            "the live log is {live} bytes after 4096 bytes were written"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_log_rotated_by_another_process_is_reopened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("al-lsp.log");
        let mut log = RotatingLog::open(&path, 1024, 256).unwrap();
        log.write_all(b"first line\n").unwrap();
        // Another process rolls the file away.
        fs::rename(&path, dir.path().join("rolled.log")).unwrap();
        let last = format!("{:>255}\n", "last");
        log.write_all(last.as_bytes()).unwrap();
        assert!(path.exists(), "no new log file at the path");
        assert_eq!(fs::read_to_string(&path).unwrap(), last);
    }
}
