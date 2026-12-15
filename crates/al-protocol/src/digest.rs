//! Identifies the text an answer of the daemon was computed from.

/// The SHA-256 of a source text in hex. The daemon sends it with an edit, and
/// the process that writes the edit compares it with the file on disk.
#[must_use]
pub fn source_digest(text: &str) -> String {
    use sha2::{Digest, Sha256};

    format!("{:x}", Sha256::digest(text.as_bytes()))
}
