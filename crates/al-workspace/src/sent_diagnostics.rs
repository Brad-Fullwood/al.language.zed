//! What the project diagnostics pass last sent for each URI.

use std::collections::HashMap;

/// A hash of the last diagnostics list the project pass sent for each URI,
/// keyed by the URI's text.
///
/// It is the value behind [`crate::Workspace::diagnostic_publication`], so
/// every sender that holds that lock can drop a URI's entry when it sends
/// something else. The pass skips a URI only when its new list hashes to the
/// entry, which then still describes what the client shows. A sender that
/// does not hold the lock (the compile command's publish) is not seen, and the
/// client keeps what it sent until the file's diagnostics change.
#[derive(Debug, Default)]
pub struct SentDiagnostics {
    by_uri: HashMap<String, u64>,
}

impl SentDiagnostics {
    /// Whether the last list the pass sent for `uri` hashed to `payload` and
    /// nothing was sent for `uri` since.
    pub fn is_sent(&self, uri: &str, payload: u64) -> bool {
        self.by_uri.get(uri) == Some(&payload)
    }

    /// The pass sent a list that hashes to `payload` for `uri`.
    pub fn record(&mut self, uri: &str, payload: u64) {
        match self.by_uri.get_mut(uri) {
            Some(kept) => *kept = payload,
            None => {
                self.by_uri.insert(uri.to_string(), payload);
            }
        }
    }

    /// Something other than the pass was sent for `uri`.
    pub fn forget(&mut self, uri: &str) {
        self.by_uri.remove(uri);
    }

    /// The client's view of every URI is unknown, so the next pass sends
    /// every list.
    pub fn forget_all(&mut self) {
        self.by_uri.clear();
    }

    /// Heap bytes of the kept entries, without allocator overhead. For the
    /// memory report.
    pub fn heap_bytes(&self) -> usize {
        self.by_uri
            .keys()
            .map(|uri| uri.capacity() + std::mem::size_of::<(String, u64)>())
            .sum()
    }
}
