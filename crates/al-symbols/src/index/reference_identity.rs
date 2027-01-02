//! Cross-project references only. Navigation keeps its path-specific URI.
use super::{IndexedEntry, SymbolIndex};
use crate::model::{SymbolEntry, SymbolPackage};
use al_syntax::IdentifierText;
use al_types::app_json::ModuleIdentity;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};

// An mtime can be restored after replacing or rewriting an archive. Unix
// exposes both file identity and the kernel-maintained change time. On
// platforms without this check, revalidate the bytes for each search.
#[cfg(unix)]
fn change_stamp(meta: &std::fs::Metadata) -> (u64, u64, i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
}

#[derive(Debug)]
pub(super) struct Archive {
    module: ModuleIdentity,
    version: String,
    size: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    stamp: (u64, u64, i64, i64),
    digest: Mutex<Option<[u8; 32]>>,
}

impl Archive {
    pub(super) fn new(path: &Path, package: &SymbolPackage) -> Option<Arc<Self>> {
        let meta = path.metadata().ok()?;
        if !meta.is_file()
            || meta.len() > crate::app_reader::MAX_APP_FILE_SIZE
            || package.version.split('.').count() != 4
            || !package
                .version
                .split('.')
                .all(|part| part.parse::<u32>().is_ok())
        {
            return None;
        }
        Some(Arc::new(Self {
            module: ModuleIdentity::new(&package.app_id, &package.publisher)?,
            version: package.version.clone(),
            size: meta.len(),
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            stamp: change_stamp(&meta),
            digest: Mutex::new(None),
        }))
    }

    fn current(&self, meta: &std::fs::Metadata) -> bool {
        #[cfg(unix)]
        if change_stamp(meta) != self.stamp {
            return false;
        }
        meta.is_file() && meta.len() == self.size && meta.modified().ok() == Some(self.modified)
    }

    // A failed open or read must not poison this generation. Only publish
    // complete digests, after checking both the open file and its path.
    fn digest(&self, path: &Path) -> Option<[u8; 32]> {
        self.digest_with(path, |file, hash| std::io::copy(file, hash))
    }

    fn digest_with(
        &self,
        path: &Path,
        copy: impl FnOnce(&mut dyn Read, &mut Sha256) -> std::io::Result<u64>,
    ) -> Option<[u8; 32]> {
        let mut cached = self.digest.lock().ok()?;
        if !self.current(&path.metadata().ok()?) {
            return None;
        }
        #[cfg(unix)]
        if cached.is_some() {
            return *cached;
        }
        let file = std::fs::File::open(path).ok()?;
        if !self.current(&file.metadata().ok()?) {
            return None;
        }
        let mut hash = Sha256::new();
        let n = copy(&mut (&file).take(self.size + 1), &mut hash).ok()?;
        if n != self.size
            || !self.current(&file.metadata().ok()?)
            || !self.current(&path.metadata().ok()?)
        {
            return None;
        }
        let digest: [u8; 32] = hash.finalize().into();
        (*cached.get_or_insert(digest) == digest).then_some(digest)
    }
}

impl SymbolIndex {
    /// Name-based navigation fallbacks cannot establish an indexed owner.
    pub fn remember_virtual_owner(&self, uri: &str, entry: &SymbolEntry) {
        if let Some(seq) = self
            .by_address
            .get(&(std::ptr::from_ref(entry) as usize))
            .map(|seq| *seq)
        {
            self.virtual_owners.insert(uri.to_owned(), seq);
        }
    }

    fn virtual_owner(&self, uri: &str, name: &str) -> Option<IndexedEntry> {
        let seq = *self.virtual_owners.get(uri)?;
        let indexed = self.all.get(&seq)?.value().clone();
        let entry = &indexed.arc;
        if entry.synthetic || entry.id <= 0 || self.get_by_id(entry.kind, entry.id).len() != 1 {
            return None;
        }
        // The virtual range finder can fall back to the object or the
        // first overload. Neither establishes a unique member across apps.
        let matches = std::iter::once(&entry.name)
            .chain(entry.methods.iter().map(|m| &m.name))
            .chain(entry.fields.iter().map(|f| &f.name))
            .chain(entry.enum_values.iter().map(|v| &v.name))
            .filter(|candidate| candidate.is_identifier(name))
            .take(2)
            .count();
        (matches == 1).then_some(indexed)
    }

    /// The caller has already matched the declaration line and column.
    pub fn same_package_declaration(
        &self,
        uri: &str,
        other: &Self,
        candidate: &str,
        name: &str,
    ) -> bool {
        let (Some(a), Some(b)) = (
            self.virtual_owner(uri, name),
            other.virtual_owner(candidate, name),
        ) else {
            return false;
        };
        if a.package.key != b.package.key
            || a.arc.kind != b.arc.kind
            || a.arc.id != b.arc.id
            || a.arc.namespace != b.arc.namespace
            || a.arc.name != b.arc.name
        {
            return false;
        }
        let record = |index: &Self| {
            index
                .app_paths
                .get(&a.package.key)
                .map(|r| r.value().clone())
        };
        let (Some(left), Some(right)) = (record(self), record(other)) else {
            return false;
        };
        let (Some(x), Some(y)) = (left.archive, right.archive) else {
            return false;
        };
        x.module == y.module
            && x.version == y.version
            && x.size == y.size
            && x.digest(&left.path)
                .is_some_and(|hash| Some(hash) == y.digest(&right.path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::test_support::build_app;

    fn fixture() -> (tempfile::TempDir, std::path::PathBuf, Arc<Archive>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.app");
        std::fs::write(&path, build_app("Library", 50_000, "Ledger")).unwrap();
        let package = crate::app_reader::read_app_file(&path).unwrap();
        let archive = Archive::new(&path, &package).unwrap();
        (dir, path, archive)
    }

    #[test]
    fn warm_copy_rejects_equal_size_replacement_with_restored_mtime() {
        let (_dir, path, archive) = fixture();
        let original = archive.digest(&path).unwrap();
        assert_eq!(archive.digest(&path), Some(original));
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[12] ^= 1;
        let replacement = path.with_extension("replacement");
        std::fs::write(&replacement, &bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(archive.modified)
            .unwrap();
        std::fs::rename(replacement, &path).unwrap();
        assert_eq!(
            path.metadata().unwrap().modified().unwrap(),
            archive.modified
        );
        assert_ne!(archive.digest(&path), Some(original));
    }

    #[cfg(unix)]
    #[test]
    fn unchanged_archive_reuses_the_successful_read() {
        let (_dir, path, archive) = fixture();
        let original = archive.digest(&path).unwrap();
        assert_eq!(
            archive.digest_with(&path, |_, _| panic!("second archive read")),
            Some(original)
        );
    }

    #[test]
    fn transient_archive_read_failure_is_retried() {
        let (_dir, path, archive) = fixture();
        assert_eq!(
            archive.digest_with(&path, |_, _| Err(std::io::ErrorKind::Interrupted.into())),
            None
        );
        let expected: [u8; 32] = Sha256::digest(std::fs::read(&path).unwrap()).into();
        assert_eq!(archive.digest(&path), Some(expected));
    }
}
