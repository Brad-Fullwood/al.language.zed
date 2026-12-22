//! Removes the folders and files a test process leaves in the system temp dir.
//!
//! libtest ends the process with `exit`, and statics are not dropped, so a folder that
//! belongs to the whole process needs an exit handler. The handler also runs when a test
//! fails. A process ended by a signal leaves its folders behind.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

static PATHS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Remove `path`, a folder or a file, when this process exits. For tests only.
/// Does nothing on Windows.
pub fn remove_at_exit(path: &Path) {
    #[cfg(unix)]
    {
        let mut paths = PATHS.lock().unwrap_or_else(|held| held.into_inner());
        if paths.is_empty() {
            // SAFETY: `remove_all` is a plain `extern "C" fn()` with no captured state,
            // which is all `atexit` requires.
            unsafe {
                libc::atexit(remove_all);
            }
        }
        if !paths.iter().any(|known| known == path) {
            paths.push(path.to_path_buf());
        }
    }
    #[cfg(not(unix))]
    let _ = (path, &PATHS);
}

#[cfg(unix)]
extern "C" fn remove_all() {
    // `try_lock`: a test thread that is still running at exit may hold the lock.
    let Ok(paths) = PATHS.try_lock() else {
        return;
    };
    for path in paths.iter() {
        if std::fs::remove_dir_all(path).is_err() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const CHILD: &str = "AL_TYPES_REMOVE_AT_EXIT_CHILD";

    /// Runs in a child process: registers a folder and a file, then fails.
    #[test]
    fn child_registers_and_fails() {
        let Some(base) = std::env::var_os(CHILD).map(PathBuf::from) else {
            return;
        };
        let dir = base.join("dir");
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("nested/file"), b"x").unwrap();
        std::fs::write(base.join("file.json"), b"{}").unwrap();
        remove_at_exit(&dir);
        remove_at_exit(&base.join("file.json"));
        panic!("the folders go even when the test fails");
    }

    #[test]
    fn a_failing_test_process_leaves_nothing_behind() {
        let base = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "test_dirs::tests::child_registers_and_fails"])
            .env(CHILD, base.path())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(!output.status.success(), "{text}");
        assert!(text.contains("child_registers_and_fails"), "{text}");
        assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 0);
    }
}
