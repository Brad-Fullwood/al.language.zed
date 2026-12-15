//! Test-only `ProcedureSource` mock for the AL interpreter.
//!
//! The production implementation (`impl ProcedureSource for FileIndex`) lives
//! in `al-source`, which depends on this crate — so al-runtime's own unit
//! tests cannot use it without a dependency cycle. This lightweight mock
//! parses AL source on demand via `al-syntax` (a dev-dependency) and serves
//! the `ProcedureSource` lookups the dispatcher needs. It is aliased to
//! the name `Workspace` in the test modules so the original fixtures
//! (`Workspace::new()`, `ws.file_index.add_file(..)`) compile unchanged.

use al_syntax::IdentifierText;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use al_types::ProcedureSource;

/// One object a file declares: its kind (`table`, `page`, ...) and name.
struct DeclaredObject {
    kind: String,
    name: String,
}

type Parse = Arc<(String, tree_sitter::Tree)>;

#[derive(Default)]
pub struct MockFileIndex {
    /// (path, source text and tree, every object the file declares)
    entries: Mutex<Vec<(PathBuf, Parse, Vec<DeclaredObject>)>>,
}

impl MockFileIndex {
    /// Mirrors `FileIndex::add_file(&self, PathBuf, String)`: stores the source
    /// and every object it declares, in place of what `path` held, as the file
    /// index does.
    pub fn add_file(&self, path: PathBuf, content: String) {
        let mut objects = declared_objects(&content);
        if objects.is_empty() {
            objects.push(DeclaredObject {
                kind: String::new(),
                name: scrape_object_name(&content),
            });
        }
        let tree = al_syntax::AlParser::parse_quick(&content).tree;
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|(held, _, _)| *held != path);
        entries.push((path, Arc::new((content, tree)), objects));
    }

    /// The first file declaring an object named `name` that `accept` takes.
    fn find(&self, name: &str, accept: impl Fn(&DeclaredObject) -> bool) -> Option<PathBuf> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .find(|(_, _, objects)| {
                objects
                    .iter()
                    .any(|obj| obj.name.eq_ignore_ascii_case(name) && accept(obj))
            })
            .map(|(p, _, _)| p.clone())
    }
}

/// Empty/`new`-constructed stand-in for the workspace's procedure source.
#[derive(Default)]
pub struct MockSource {
    pub file_index: MockFileIndex,
}

impl MockSource {
    pub fn new() -> Self {
        Self::default()
    }
}

impl ProcedureSource for MockSource {
    fn find_by_object_name(&self, name: &str) -> Option<PathBuf> {
        self.file_index.find(name, |_| true)
    }

    fn find_object_of_kind(&self, name: &str, kinds: &[&str]) -> Option<PathBuf> {
        self.file_index.find(name, |obj| {
            kinds.iter().any(|kind| obj.kind.eq_ignore_ascii_case(kind))
        })
    }

    fn iter_paths(&self) -> Vec<PathBuf> {
        self.file_index
            .entries
            .lock()
            .unwrap()
            .iter()
            .map(|(p, _, _)| p.clone())
            .collect()
    }

    fn get_cached_parse(&self, p: &Path) -> Option<(String, tree_sitter::Tree)> {
        self.cached_parse_entry(p).map(|parse| (*parse).clone())
    }

    fn cached_parse_entry(&self, p: &Path) -> Option<Parse> {
        let entries = self.file_index.entries.lock().unwrap();
        let (_, parse, _) = entries.iter().find(|(path, _, _)| path == p)?;
        Some(Arc::clone(parse))
    }

    fn object_name(&self, p: &Path) -> Option<String> {
        self.file_index
            .entries
            .lock()
            .unwrap()
            .iter()
            .find(|(path, _, _)| path == p)
            .and_then(|(_, _, objects)| objects.first().map(|obj| obj.name.clone()))
    }
}

/// Every object declaration in `src`, in order.
fn declared_objects(src: &str) -> Vec<DeclaredObject> {
    let parsed = al_syntax::parser::AlParser::parse_quick(src);
    let root = parsed.tree.root_node();
    let mut cursor = root.walk();
    let objects = root
        .named_children(&mut cursor)
        .filter(|node| node.kind() == "object_declaration")
        .filter_map(|node| {
            let name = node
                .child_by_field_name("name")?
                .utf8_text(src.as_bytes())
                .ok()?;
            let kind = node.child_by_field_name("kind").map(|kind| kind.kind());
            Some(DeclaredObject {
                kind: kind
                    .map(|kind| kind.strip_prefix("kw_").unwrap_or(kind).to_string())
                    .unwrap_or_default(),
                name: name.unquote_identifier().into_owned(),
            })
        })
        .collect();
    objects
}

/// Extract the object name from an AL object header (e.g. `codeunit 50999 "Helper"`).
/// Good enough for the interpreter's unit-test fixtures.
fn scrape_object_name(src: &str) -> String {
    let Some(line) = src.lines().find(|l| !l.trim().is_empty()) else {
        return String::new();
    };
    if let Some(start) = line.find('"') {
        let rest = &line[start + 1..];
        if let Some(end) = rest.find('"') {
            return rest[..end].to_string();
        }
    }
    line.split_whitespace()
        .nth(2)
        .map(|s| s.unquote_identifier().into_owned())
        .unwrap_or_default()
}
