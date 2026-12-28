//! Reverse lookup for extensions contributed by source files. Object names
//! alone cannot answer this: each extension has its own unrelated name.
use std::path::{Path, PathBuf};

use al_syntax::IdentifierText;
use dashmap::DashMap;

use super::{CachedObjectInfo, FileIndex};

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct Target {
    kind: String,
    name: String,
}

#[derive(Clone, Debug)]
pub struct ExtensionLocation {
    pub path: PathBuf,
    pub range: tree_sitter::Range,
    /// Empty when the header must be resolved using the file's imports.
    pub namespace: String,
}

#[derive(Default)]
pub(super) struct ExtensionIndex {
    by_target: DashMap<Target, Vec<ExtensionLocation>>,
    by_file: DashMap<PathBuf, Vec<Target>>,
}

impl ExtensionIndex {
    /// Count the two directions of the index using the same payload-only
    /// estimate as FileIndex::memory_stats. No DashMap bucket overhead.
    pub(super) fn tracked_bytes(&self) -> usize {
        let key_bytes = |target: &Target| {
            std::mem::size_of_val(target) + target.name.capacity() + target.kind.capacity()
        };
        let targets = self
            .by_target
            .iter()
            .map(|entry| {
                key_bytes(entry.key())
                    + entry
                        .value()
                        .iter()
                        .map(|owner| {
                            std::mem::size_of_val(owner)
                                + owner.path.capacity()
                                + owner.namespace.capacity()
                        })
                        .sum::<usize>()
            })
            .sum::<usize>();
        let files = self
            .by_file
            .iter()
            .map(|entry| {
                entry.key().capacity() + entry.value().iter().map(key_bytes).sum::<usize>()
            })
            .sum::<usize>();
        targets + files
    }

    pub(super) fn replace_with(&self, replacement: Self) {
        self.by_target.clear();
        self.by_file.clear();
        for (key, value) in replacement.by_target {
            self.by_target.insert(key, value);
        }
        for (key, value) in replacement.by_file {
            self.by_file.insert(key, value);
        }
    }

    /// Called under the file index's existing writer lock for path. Group a
    /// file's owners before publication so re-indexing never hides them from
    /// a reader of the same target. Preserve source order within the file.
    pub(super) fn index(
        &self,
        path: &Path,
        infos: &[CachedObjectInfo],
        tree: &tree_sitter::Tree,
        text: &str,
    ) {
        let mut owners = Vec::<(Target, Vec<ExtensionLocation>)>::new();
        for info in infos.iter().filter(|i| i.kind.ends_with("extension")) {
            let Some(object) = tree
                .root_node()
                .named_descendant_for_byte_range(info.range.start_byte, info.range.end_byte)
            else {
                continue;
            };
            let Some(reference) = al_syntax::extension_target(object, text.as_bytes()) else {
                continue;
            };
            let key = Target {
                kind: info.kind.clone(),
                name: reference.name.unquote_identifier().identifier_key(),
            };
            let location = ExtensionLocation {
                path: path.to_owned(),
                range: info.range,
                namespace: reference.namespace,
            };
            if let Some((_, list)) = owners.iter_mut().find(|(target, _)| *target == key) {
                list.push(location);
            } else {
                owners.push((key, vec![location]));
            }
        }
        let previous = self
            .by_file
            .remove(path)
            .map(|(_, keys)| keys)
            .unwrap_or_default();
        let mut current = Vec::with_capacity(owners.len());
        for (key, locations) in owners {
            let mut entries = self.by_target.entry(key.clone()).or_default();
            if previous.contains(&key) {
                entries.retain(|e| e.path != path);
            }
            entries.extend(locations);
            current.push(key);
        }
        for target in previous.into_iter().filter(|t| !current.contains(t)) {
            self.forget_owner(path, target);
        }
        if !current.is_empty() {
            self.by_file.insert(path.to_owned(), current);
        }
    }

    pub(super) fn remove_file(&self, path: &Path) {
        if let Some((_, targets)) = self.by_file.remove(path) {
            for target in targets {
                self.forget_owner(path, target);
            }
        }
    }

    fn forget_owner(&self, path: &Path, target: Target) {
        self.by_target.remove_if_mut(&target, |_, entries| {
            entries.retain(|owner| owner.path != path);
            entries.is_empty()
        });
    }
}

impl FileIndex {
    /// Return only candidate extensions. The caller checks namespace visibility
    /// against the selected source or package after the index lock is released.
    pub fn extensions_of(&self, name: &str, kind: &str) -> Vec<ExtensionLocation> {
        let key = Target {
            kind: kind.to_ascii_lowercase(),
            name: name.identifier_key(),
        };
        let Some(mut entries) = self
            .extensions
            .by_target
            .get(&key)
            .map(|items| items.clone())
        else {
            return Vec::new();
        };
        entries.sort_unstable_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then(a.range.start_byte.cmp(&b.range.start_byte))
        });
        entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_changes_keep_siblings_other_files_and_kinds_separate() {
        let files = FileIndex::new();
        let first = PathBuf::from("A.al");
        let second = PathBuf::from("B.al");
        let old = "tableextension 50101 E extends Acme.Sales.\"Café.No.\" { }\n\
                   tableextension 50102 F extends \"Café.No.\" { }\n\
                   pageextension 50103 G extends \"Café.No.\" { }";
        let other = "tableextension 50104 H extends \"Café.No.\" { }";
        files.add_file(second.clone(), other.into());
        files.add_file(first.clone(), old.into());
        let find = || files.extensions_of("CAFÉ.NO.", "TableExtension");
        let hits = find();
        assert!(files.extensions.tracked_bytes() > 0);
        assert_eq!(
            hits.iter()
                .map(|e| (&e.path, e.range.start_point.row))
                .collect::<Vec<_>>(),
            [(&first, 0), (&first, 1), (&second, 0)]
        );
        assert_eq!(hits[0].namespace, "Acme.Sales");
        assert!(hits[1].namespace.is_empty());
        assert_eq!(files.extensions_of("Café.No.", "pageextension").len(), 1);
        let edit = old.replacen("Acme.Sales.\"Café.No.\"", "Other", 1);
        files.add_file(first.clone(), edit.clone());
        files.add_file(first.clone(), edit);
        assert_eq!(find().len(), 2);
        assert_eq!(files.extensions_of("Other", "tableextension").len(), 1);
        files.remove_file(&first);
        assert_eq!(find().len(), 1);
        assert!(files.extensions_of("Other", "tableextension").is_empty());
        let replacement = FileIndex::new();
        replacement.add_file(first.clone(), old.into());
        files.replace_with(replacement);
        assert_eq!(find().len(), 2);
        files.add_file(first, "codeunit 50101 C { }".into());
        assert!(find().is_empty());
        assert!(files.extensions.by_target.is_empty());
        assert!(files.extensions.by_file.is_empty());
        assert_eq!(files.extensions.tracked_bytes(), 0);
    }

    #[test]
    fn in_progress_edits_replace_offsets_and_forget_an_incomplete_header() {
        let files = FileIndex::new();
        let path = PathBuf::from("Extension.al");
        let text = "tableextension 50101 Demo extends Customer { }";
        let put = |text: &str| {
            let tree = al_syntax::AlParser::parse_editor_tree::<&str>(text, &[], None);
            files.add_file_with_tree(path.clone(), text.into(), tree);
        };
        put(text);
        put(&format!("// 🧾\n{text}"));
        let hits = files.extensions_of("customer", "tableextension");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].range.start_point.row, 1);
        put("tableextension 50101 Demo extends  { }");
        assert!(files.extensions_of("customer", "tableextension").is_empty());
    }
}
