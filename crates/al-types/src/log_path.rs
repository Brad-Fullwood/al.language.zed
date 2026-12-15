//! Where `al-lsp` writes its log. A client names the same file when a daemon
//! does not answer.

use std::path::PathBuf;

/// The directory `al-lsp` writes its log to.
///
/// `dirs::data_local_dir()` follows `XDG_DATA_HOME` on Linux.
pub fn log_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("al-lsp")
        .join("logs")
}

/// The log of every `al-lsp` process of this user, daemons included.
pub fn log_path() -> PathBuf {
    log_dir().join("al-lsp.log")
}
