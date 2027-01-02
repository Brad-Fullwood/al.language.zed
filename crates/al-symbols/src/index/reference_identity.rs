//! Cross-project references only. Navigation keeps its path-specific URI.
use super::{IndexedEntry, SymbolIndex};
use crate::model::{SymbolEntry, SymbolPackage};
use al_syntax::IdentifierText;
use al_types::app_json::ModuleIdentity;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, OnceLock};

#[derive(Debug)]
pub(super) struct Archive {
    module: ModuleIdentity,
    version: String,
    size: u64,
    modified: std::time::SystemTime,
    digest: OnceLock<Option<[u8; 32]>>,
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
            digest: OnceLock::new(),
        }))
    }

    // The symbol cache stamp detects replacement but cannot prove equality
    // across paths. Stream once per generation, only for plausible copies.
    fn digest(&self, path: &Path) -> Option<[u8; 32]> {
        let meta = path.metadata().ok()?;
        if !meta.is_file() || meta.len() != self.size || meta.modified().ok()? != self.modified {
            return None;
        }
        *self.digest.get_or_init(|| {
            let file = std::fs::File::open(path).ok()?;
            let unchanged = || {
                file.metadata().is_ok_and(|m| {
                    m.is_file() && m.len() == self.size && m.modified().ok() == Some(self.modified)
                })
            };
            if !unchanged() {
                return None;
            }
            let mut hash = Sha256::new();
            let n = std::io::copy(&mut (&file).take(self.size + 1), &mut hash).ok()?;
            (n == self.size && unchanged()).then(|| hash.finalize().into())
        })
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
