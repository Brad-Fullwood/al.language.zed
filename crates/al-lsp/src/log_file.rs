//! A log file that rolls over once it grows past a cap.
//!
//! The size is checked when the file is opened and again after every
//! `check_every` bytes written. A file past the cap rolls to `<path>.old`,
//! replacing the previous generation. The roll holds a `<path>.rolling` lock, so
//! two writers past the cap roll once. The path is reopened every 256 writes, so
//! a writer does not keep writing into a file that another process renamed or
//! removed, including where std offers no file identity to compare.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A `<path>.rolling` lock older than this was left by a process that died mid-roll.
const STALE_LOCK_AGE: Duration = Duration::from_secs(60);

/// Writes between reopens of the path.
const REOPEN_EVERY_WRITES: u32 = 256;

pub struct RotatingLog {
    path: PathBuf,
    old_path: PathBuf,
    cap: u64,
    check_every: u64,
    file: File,
    since_check: u64,
    since_reopen: u32,
}

impl RotatingLog {
    /// Opens `path` for appending. A file already past `cap` rolls to `<path>.old` first.
    pub fn open(path: &Path, cap: u64, check_every: u64) -> io::Result<Self> {
        let old_path = old_path_of(path);
        if fs::metadata(path).is_ok_and(|m| m.len() > cap) {
            roll(path, &old_path, cap);
        }
        Ok(Self {
            path: path.to_path_buf(),
            old_path,
            cap,
            check_every,
            file: open_append(path)?,
            since_check: 0,
            since_reopen: 0,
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
            roll(&self.path, &self.old_path, self.cap);
        }
        self.reopen();
    }

    /// Reopens the path for appending, so a writer whose file was renamed away
    /// moves to the new file.
    fn reopen(&mut self) {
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

    /// Std exposes no stable file identity on Windows, so the lengths stand in
    /// for it. A file that another writer rolled to `.old` is longer than the
    /// fresh file at the path, so the writer reopens and does not append to
    /// `.old`. A write by another writer between the two reads only causes an
    /// extra reopen. The reopen every 256 writes covers a renamed file of the
    /// same length.
    #[cfg(not(unix))]
    fn path_names_open_file(&self, on_path: &io::Result<fs::Metadata>) -> bool {
        let by_open_file = self.file.metadata().ok().map(|m| m.len());
        let by_path = on_path.as_ref().ok().map(|m| m.len());
        by_path == by_open_file
    }
}

impl Write for RotatingLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.since_check += buf.len() as u64;
        if self.since_check >= self.check_every {
            self.since_check = 0;
            self.check();
        }
        self.since_reopen += 1;
        if self.since_reopen >= REOPEN_EVERY_WRITES {
            self.since_reopen = 0;
            self.reopen();
        }
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Rolls `path` to `old_path` when it is past `cap`. The size is checked again
/// under the lock, so a writer that read the size before another writer rolled
/// leaves the new file alone. A writer that cannot take the lock does not roll,
/// and its caller reopens the path.
fn roll(path: &Path, old_path: &Path, cap: u64) {
    let Some(_lock) = take_lock(&rolling_path_of(path)) else {
        return;
    };
    if !fs::metadata(path).is_ok_and(|m| m.len() > cap) {
        return;
    }
    if let Err(e) = fs::rename(path, old_path) {
        report(&format!(
            "cannot roll {} to {}: {e}",
            path.display(),
            old_path.display()
        ));
    }
}

/// A held `<path>.rolling` lock. Dropping it removes the file, so every exit
/// from `roll` releases the lock.
struct RollLock(PathBuf);

impl Drop for RollLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Takes the roll lock. A lock older than `STALE_LOCK_AGE` is removed first.
/// Returns `None` while another writer holds the lock.
fn take_lock(lock: &Path) -> Option<RollLock> {
    match create_lock(lock) {
        Ok(()) => Some(RollLock(lock.to_path_buf())),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && lock_is_stale(lock) => {
            let _ = fs::remove_file(lock);
            create_lock(lock)
                .ok()
                .map(|()| RollLock(lock.to_path_buf()))
        }
        Err(e) => {
            if e.kind() != io::ErrorKind::AlreadyExists {
                report(&format!("cannot lock {}: {e}", lock.display()));
            }
            None
        }
    }
}

fn create_lock(lock: &Path) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(lock)
        .map(|_| ())
}

fn lock_is_stale(lock: &Path) -> bool {
    fs::metadata(lock)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age > STALE_LOCK_AGE)
}

/// The generation kept after a roll: the log's path with `.old` appended.
fn old_path_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".old");
    PathBuf::from(name)
}

/// The roll lock: the log's path with `.rolling` appended.
fn rolling_path_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".rolling");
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
    use super::{roll, RotatingLog};
    use std::fs;
    use std::io::Write;
    use std::time::{Duration, SystemTime};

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

    #[test]
    fn two_writers_past_the_cap_roll_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("al-lsp.log");
        let old = dir.path().join("al-lsp.log.old");
        let cap = 64;
        let mut first = RotatingLog::open(&path, cap, 1).unwrap();
        let mut second = RotatingLog::open(&path, cap, 1).unwrap();
        let line = b"first writer\n";
        while fs::metadata(&path).unwrap().len() <= cap {
            first.write_all(line).unwrap();
        }
        let before_roll = fs::read(&path).unwrap();
        // This write sees the file past the cap, so it rolls the file first.
        first.write_all(line).unwrap();
        assert_eq!(
            fs::read(&old).unwrap(),
            before_roll,
            "checkpoint A: .old is not the bytes the first writer wrote before the roll"
        );
        second.write_all(b"second writer\n").unwrap();
        // The roll a second writer makes from a size it read before the first roll.
        roll(&path, &old, cap);
        assert_eq!(
            fs::read(&old).unwrap(),
            before_roll,
            "checkpoint B: a second roll replaced .old with the fresh file"
        );
        assert!(
            !dir.path().join("al-lsp.log.rolling").exists(),
            "the .rolling lock was left behind"
        );
    }

    #[test]
    fn a_writer_whose_file_was_renamed_moves_to_the_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("al-lsp.log");
        // check_every is above the bytes written, so only the 256 write reopen can move the writer.
        let mut log = RotatingLog::open(&path, 1 << 20, 1 << 20).unwrap();
        log.write_all(b"line before the rename\n").unwrap();
        fs::rename(&path, dir.path().join("rolled.log")).unwrap();
        for n in 0..300 {
            log.write_all(format!("line {n}\n").as_bytes()).unwrap();
        }
        let text = fs::read_to_string(&path).expect("no log file at the path");
        assert!(
            text.contains("line 299\n"),
            "the writer stayed on the renamed file; the path holds {text:?}"
        );
    }

    #[test]
    fn a_stale_roll_lock_does_not_block_the_roll() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("al-lsp.log");
        let old = dir.path().join("al-lsp.log.old");
        let lock = dir.path().join("al-lsp.log.rolling");
        let mut log = RotatingLog::open(&path, 64, 1).unwrap();
        log.write_all(&[b'x'; 100]).unwrap();
        // A lock left by a process that died mid-roll, 120 s ago.
        fs::File::create(&lock)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(120))
            .unwrap();
        log.write_all(b"after\n").unwrap();
        assert_eq!(
            fs::metadata(&old).expect("no .old generation").len(),
            100,
            "the stale lock stopped the roll"
        );
        assert!(!lock.exists(), "the stale lock was left behind");
    }
}
