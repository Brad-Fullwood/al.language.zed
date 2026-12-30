//! Go-to-implementations query.
//!
//! Find direct table field writers or codeunits implementing an AL interface.

use crate::resolution::{
    type_text::split_last,
    workspace_objects::{declared_namespace, visible_namespace},
};
use al_symbols::model::ObjectKind;
use al_syntax::{IdentifierText, SyntaxDocumentSymbol};
use url::Url;

use super::{Location, Position, Range};
use al_workspace::Workspace;

/// On a table field declaration or a bound record field use, return direct writers from the indexed workspace.
/// Otherwise find all codeunits implementing the interface at `position`.
///
/// `None` means the document is not loaded or `position` is not on a name;
/// an empty `Vec` means nothing implements it. Matches the `Option` that
/// `document_symbols` and `folding_ranges` use for the same distinction.
///
/// Interface sources searched:
/// 1. Symbol index (from .app packages) — codeunits with `implements` populated.
/// 2. Workspace source files — scanned via cached parse trees for `implements_clause` nodes.
#[must_use]
pub fn find_implementations(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Option<Vec<Location>> {
    let (text, tree) = al_source::parsing::get_or_parse(&workspace.documents, uri)?;
    let node = al_syntax::find_node_at_position(&tree, &text, position.into())?;
    if let Some(mut writers) =
        super::references::journey::field_writers(workspace, uri, &text, &tree, node, position)
    {
        sort_locations(&mut writers);
        writers.dedup_by(|a, b| a.uri == b.uri && a.range == b.range);
        return Some(writers);
    }
    let interface_name = super::node_clean_name(node, text.as_bytes())?;

    let namespaces = interface_namespaces(workspace, &interface_name);
    let caller = super::source_symbols(workspace, uri, &tree, &text);
    let qualifier = interface_qualifier(node, text.as_bytes());
    let owner = qualifier
        .as_deref()
        .or_else(|| resolve_namespace(&caller, &namespaces));
    if owner.is_none() && namespaces.len() > 1 {
        return Some(Vec::new());
    }
    let mut locations: Vec<Location> = Vec::new();

    let codeunits = workspace.symbols.get_by_kind(ObjectKind::Codeunit);
    for entry in &codeunits {
        // Package symbols carry no imports. Only a local declaration can
        // disambiguate a short name shared by multiple namespaces.
        let implicit = match namespaces.as_slice() {
            [] => None,
            [only] => Some(only.as_str()),
            _ => Some(entry.namespace.as_str()),
        };
        if entry.implements.iter().any(|iface| {
            // Symbols may store literal dots in an already unquoted name.
            if iface.is_identifier(&interface_name) {
                owner.is_none_or(|want| implicit.is_some_and(|ns| ns.is_identifier(want)))
            } else {
                matches_interface(iface, &interface_name, owner, implicit)
            }
        }) {
            if let Some((file_uri, range)) =
                super::get_or_create_virtual_file(workspace, entry, None)
            {
                locations.push(Location {
                    uri: file_uri,
                    range,
                });
            }
        }
    }

    // The cursor's own file is scanned too: a file that declares the
    // interface *and* a codeunit implementing it is ordinary AL, and skipping
    // the whole file meant that codeunit was never listed. Only the
    // declaration under the cursor is excluded, by range.
    let current_path = uri.to_file_path().ok();
    let cursor_range = node.range();
    let mut file_paths: Vec<std::path::PathBuf> = workspace
        .file_index
        .files
        .iter()
        .map(|entry| entry.key().clone())
        .collect();
    file_paths.sort();
    for file_path in file_paths {
        let Some(entry) = workspace.file_index.cached_parse_entry(&file_path) else {
            continue;
        };
        let (file_text, file_tree) = (entry.0.as_str(), &entry.1);
        let skip_range = (current_path.as_ref() == Some(&file_path)).then_some(cursor_range);
        let symbols = if namespaces.len() > 1 {
            workspace.file_index.cached_symbol_entry(&file_path)
        } else {
            None
        };
        let implicit = resolve_namespace(
            symbols.as_deref().map(Vec::as_slice).unwrap_or_default(),
            &namespaces,
        );
        for range in implementing_ranges(
            file_tree,
            file_text,
            |raw| matches_interface(raw, &interface_name, owner, implicit),
            skip_range,
        ) {
            if let Ok(file_uri) = Url::from_file_path(&file_path) {
                locations.push(Location {
                    uri: file_uri,
                    range,
                });
            }
        }
    }

    sort_locations(&mut locations);
    Some(locations)
}

fn sort_locations(locations: &mut [Location]) {
    // DashMap iteration is shard order, so an unsorted result reordered the
    // picker between identical requests.
    locations.sort_by(|left, right| {
        (
            left.uri.as_str(),
            left.range.start.line,
            left.range.start.character,
        )
            .cmp(&(
                right.uri.as_str(),
                right.range.start.line,
                right.range.start.character,
            ))
    });
}

/// Walk the parsed name backwards. The raw receiver scanner stops at a
/// comment, and the first segment can be inside the implements clause.
fn interface_qualifier(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    use al_syntax::binding::{is_name_node, outermost_name};

    fn previous(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
        std::iter::successors(node.prev_sibling(), |n| n.prev_sibling())
            .find(|n| n.kind() != "comment")
    }

    let mut parts = Vec::new();
    let mut current = outermost_name(node);
    while let Some(dot) = previous(current).filter(|n| n.utf8_text(source) == Ok(".")) {
        current = previous(dot)?;
        if current.kind() == "implements_clause" {
            current = al_syntax::binding::next_non_comment(current.child(0)?)?;
        }
        if !is_name_node(current) {
            return None;
        }
        parts.push(current.utf8_text(source).ok()?);
    }
    parts.reverse();
    (!parts.is_empty()).then(|| parts.join("."))
}

/// Collect once per request. Calling object_namespace for every codeunit
/// would repeat the same index lookups throughout the workspace scan.
fn interface_namespaces(workspace: &Workspace, name: &str) -> Vec<String> {
    let index = &workspace.file_index;
    let mut namespaces: Vec<_> = index
        .object_paths(name)
        .into_iter()
        .filter(|path| {
            index
                .object_info_named(path, name, Some("interface"))
                .is_some()
        })
        .filter_map(|path| index.cached_symbol_entry(&path))
        .map(|symbols| {
            declared_namespace(&symbols)
                .unwrap_or_default()
                .identifier_key()
        })
        .collect();
    namespaces.extend(
        workspace
            .symbols
            .get_by_name(name)
            .iter()
            .filter(|entry| entry.kind == ObjectKind::Interface)
            .map(|entry| entry.namespace.identifier_key()),
    );
    namespaces.sort_unstable();
    namespaces.dedup();
    namespaces
}

fn resolve_namespace<'a>(
    symbols: &'a [SyntaxDocumentSymbol],
    namespaces: &'a [String],
) -> Option<&'a str> {
    match namespaces {
        [] => None,
        [only] => Some(only),
        [first, ..] if first.is_empty() && declared_namespace(symbols).is_none() => Some(""),
        _ => visible_namespace(symbols, namespaces.iter().map(String::as_str)),
    }
}

fn matches_interface(raw: &str, target: &str, owner: Option<&str>, implicit: Option<&str>) -> bool {
    let (namespace, name) =
        split_last(raw, ".").map_or((implicit, raw), |(ns, name)| (Some(ns), name));
    name.unquote_identifier().is_identifier(target)
        && match (owner, namespace) {
            (Some(want), Some(ns)) => ns.is_identifier(want),
            (None, None) => true,
            _ => false,
        }
}

/// Every object declaration in the tree whose `implements_clause` names the
/// interface, in document order.
///
/// A declaration containing `skip_range` is left out: that is the interface
/// name the cursor sits on. Returning on the first match meant a file with two
/// implementing codeunits contributed one.
fn implementing_ranges(
    tree: &tree_sitter::Tree,
    text: &str,
    matches: impl Fn(&str) -> bool,
    skip_range: Option<tree_sitter::Range>,
) -> Vec<Range> {
    let source = text.as_bytes();
    let root = tree.root_node();
    let mut ranges = Vec::new();

    for obj_idx in 0..root.child_count() {
        let Some(obj_node) = root.child(obj_idx) else {
            continue;
        };

        let is_codeunit = obj_node.kind() == "object_declaration"
            && obj_node
                .child(0)
                .and_then(|kw| kw.utf8_text(source).ok())
                .map(al_syntax::language_data::implements_interface_kind)
                .unwrap_or(false);
        if !is_codeunit {
            continue;
        }
        if skip_range.is_some_and(|skip| {
            skip.start_byte >= obj_node.start_byte() && skip.end_byte <= obj_node.end_byte()
        }) {
            continue;
        }

        if find_implements_clause_match(obj_node, source, &matches) {
            let ts_range = obj_node.range();
            ranges.push(al_syntax::ts_range_to_syntax(&ts_range, source).into());
        }
    }

    ranges
}

/// The grammar wraps only the first name in implements_clause. Qualified
/// suffixes and subsequent comma-separated names are siblings of the clause.
/// Follow separators only, so incomplete lists retain their complete entries.
fn find_implements_clause_match(
    object: tree_sitter::Node<'_>,
    source: &[u8],
    matches: &impl Fn(&str) -> bool,
) -> bool {
    use al_syntax::binding::{is_name_node, next_non_comment};

    let mut cursor = object.walk();
    for clause in object
        .children(&mut cursor)
        .filter(|n| n.kind() == "implements_clause")
    {
        let Some(keyword) = clause.child(0) else {
            continue;
        };
        if !keyword
            .utf8_text(source)
            .is_ok_and(|kw| kw.eq_ignore_ascii_case("implements"))
        {
            continue;
        }
        let Some(first) = next_non_comment(keyword) else {
            continue;
        };
        let mut name = first.utf8_text(source).unwrap_or_default().to_owned();
        let mut tail = clause;
        while let Some(separator) = next_non_comment(tail) {
            let dot = separator.kind() == "operator" && separator.utf8_text(source) == Ok(".");
            if !dot && separator.kind() != "comma" {
                break;
            }
            if !dot {
                if matches(&name) {
                    return true;
                }
                name.clear();
            } else {
                name.push('.');
            }
            let Some(part) = next_non_comment(separator).filter(|n| is_name_node(*n)) else {
                break;
            };
            name.push_str(part.utf8_text(source).unwrap_or_default());
            tail = part;
        }
        if matches(&name) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_symbols::model::{ObjectKind, SymbolEntry};
    use al_workspace::Workspace;
    use std::path::PathBuf;

    fn make_codeunit_entry(name: &str, id: i32, implements: Vec<String>) -> SymbolEntry {
        SymbolEntry {
            kind: ObjectKind::Codeunit,
            id,
            name: name.to_string(),
            implements,
            ..Default::default()
        }
    }

    #[test]
    fn test_find_implementations_from_symbol_index() {
        let index = al_symbols::index::SymbolIndex::new();
        let entry = make_codeunit_entry("MyImpl", 50001, vec!["IFoo".to_string()]);
        index.add_entries(&[entry]);

        let codeunits = index.get_by_kind(ObjectKind::Codeunit);
        assert_eq!(codeunits.len(), 1);

        let interface_lower = "ifoo";
        let matches: Vec<_> = codeunits
            .iter()
            .filter(|e| {
                e.implements
                    .iter()
                    .any(|i| i.to_lowercase() == interface_lower)
            })
            .collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].name, "MyImpl");
    }

    #[test]
    fn test_find_implementations_case_insensitive() {
        let index = al_symbols::index::SymbolIndex::new();
        let entry = make_codeunit_entry("CaseImpl", 50002, vec!["IBar".to_string()]);
        index.add_entries(&[entry]);

        let codeunits = index.get_by_kind(ObjectKind::Codeunit);
        let interface_lower = "ibar";
        let matches: Vec<_> = codeunits
            .iter()
            .filter(|e| {
                e.implements
                    .iter()
                    .any(|i| i.to_lowercase() == interface_lower)
            })
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "Case-insensitive match should find the codeunit"
        );
    }

    #[test]
    fn test_no_implementations_for_unknown_interface() {
        let index = al_symbols::index::SymbolIndex::new();
        let entry = make_codeunit_entry("OtherImpl", 50003, vec!["IFoo".to_string()]);
        index.add_entries(&[entry]);

        let codeunits = index.get_by_kind(ObjectKind::Codeunit);
        let interface_lower = "iunknown";
        let matches: Vec<_> = codeunits
            .iter()
            .filter(|e| {
                e.implements
                    .iter()
                    .any(|i| i.to_lowercase() == interface_lower)
            })
            .collect();
        assert!(
            matches.is_empty(),
            "Should find no implementations for an unknown interface"
        );
    }

    /// A codeunit source that references an interface via an `implements` clause.
    /// The caret is placed on the interface name so `node_clean_name` yields it.
    fn impl_source(codeunit_name: &str, iface: &str) -> String {
        format!("codeunit 50100 {codeunit_name} implements {iface}\n{{\n}}\n")
    }

    fn iface_position(codeunit_name: &str) -> Position {
        // "codeunit 50100 <name> implements <iface>"
        let prefix = format!("codeunit 50100 {codeunit_name} implements ");
        Position {
            line: 0,
            character: prefix.chars().count() as u32,
        }
    }

    /// An unopened document is `None`, distinct from an open document that
    /// nothing implements, which is `Some(vec![])`.
    #[test]
    fn find_implementations_returns_none_for_unopened_document() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///nonexistent/Closed.al").unwrap();
        let result = find_implementations(
            &ws,
            &uri,
            Position {
                line: 0,
                character: 0,
            },
        );
        assert!(
            result.is_none(),
            "an unopened document must be None, not an empty list"
        );
    }

    #[test]
    fn find_implementations_finds_workspace_source_codeunit() {
        let ws = Workspace::new();

        let cur_uri = Url::parse("file:///proj/Caller.al").unwrap();
        let caller_src = impl_source("Caller", "IFoo");
        ws.documents.open(cur_uri.clone(), caller_src).unwrap();
        let impl_path = PathBuf::from("/proj/FooImpl.al");
        ws.file_index
            .add_file(impl_path.clone(), impl_source("FooImpl", "IFoo"));

        let pos = iface_position("Caller");
        let result = find_implementations(&ws, &cur_uri, pos).expect("document is open");

        assert_eq!(
            result.len(),
            1,
            "expected exactly the workspace source implementation, got {result:?}"
        );
        let found = &result[0];
        assert_eq!(
            found.uri,
            Url::from_file_path(&impl_path).unwrap(),
            "located implementation should be the FooImpl source file"
        );
        assert_eq!(found.range.start.line, 0);
    }

    #[test]
    fn find_implementations_is_case_insensitive_in_source_scan() {
        let ws = Workspace::new();

        let cur_uri = Url::parse("file:///proj/Caller.al").unwrap();
        ws.documents
            .open(cur_uri.clone(), impl_source("Caller", "IFoo"))
            .unwrap();

        let impl_path = PathBuf::from("/proj/FooImpl.al");
        ws.file_index
            .add_file(impl_path.clone(), impl_source("FooImpl", "ifoo"));

        let result = find_implementations(&ws, &cur_uri, iface_position("Caller"))
            .expect("document is open");
        assert_eq!(
            result.len(),
            1,
            "interface match must ignore ASCII case in the source scan"
        );
    }

    #[test]
    fn find_implementations_skips_the_current_file() {
        let ws = Workspace::new();

        let cur_path = PathBuf::from("/proj/Caller.al");
        let cur_uri = Url::from_file_path(&cur_path).unwrap();
        let caller_src = impl_source("Caller", "IFoo");
        ws.documents
            .open(cur_uri.clone(), caller_src.clone())
            .unwrap();
        ws.file_index.add_file(cur_path, caller_src);

        let result = find_implementations(&ws, &cur_uri, iface_position("Caller"))
            .expect("document is open");
        assert!(
            result.is_empty(),
            "the file under the caret must be skipped, got {result:?}"
        );
    }

    #[test]
    fn find_implementations_ignores_unknown_interface_in_source_scan() {
        let ws = Workspace::new();

        let cur_uri = Url::parse("file:///proj/Caller.al").unwrap();
        ws.documents
            .open(cur_uri.clone(), impl_source("Caller", "IUnknown"))
            .unwrap();

        // The only source implements IFoo, which is not the caret's interface.
        ws.file_index.add_file(
            PathBuf::from("/proj/FooImpl.al"),
            impl_source("FooImpl", "IFoo"),
        );

        let result = find_implementations(&ws, &cur_uri, iface_position("Caller"))
            .expect("document is open");
        assert!(
            result.is_empty(),
            "no source implements IUnknown, expected no locations"
        );
    }

    #[test]
    fn comments_do_not_hide_a_qualified_interface_at_the_cursor() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///proj/Caller.al").unwrap();
        let src = "namespace Demo.B;\ncodeunit 50100 Caller implements Demo.A. /* note */ IFoo {}";
        ws.documents.open(uri.clone(), src.to_owned()).unwrap();
        for ns in ["A", "B"] {
            ws.file_index.add_file(PathBuf::from(format!("/proj/{ns}.al")),
                format!("namespace Demo.{ns};\ninterface IFoo {{}}\ncodeunit 5010{} Impl{ns} implements IFoo {{}}", if ns == "A" {1} else {2}));
        }
        let found = find_implementations(
            &ws,
            &uri,
            Position {
                line: 1,
                character: 52,
            },
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].uri.as_str(), "file:///proj/A.al");
    }

    #[test]
    fn unresolved_short_name_only_matches_unqualified_implementations() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///proj/Caller.al").unwrap();
        ws.documents
            .open(uri.clone(), impl_source("Caller", "IFoo"))
            .unwrap();
        for (name, iface) in [("First", "A.IFoo"), ("Second", "B.IFoo"), ("Plain", "IFoo")] {
            ws.file_index.add_file(
                PathBuf::from(format!("/proj/{name}.al")),
                impl_source(name, iface),
            );
        }
        let found = find_implementations(&ws, &uri, iface_position("Caller")).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].uri.as_str(), "file:///proj/Plain.al");
    }

    #[test]
    fn compiler_package_implemented_interfaces_reach_navigation() {
        let ws = Workspace::new();
        let bytes = include_bytes!("../../../al-emit/tests/fixtures/package/alc.app");
        ws.symbols.load_package_bytes(bytes).unwrap();
        let uri = Url::parse("file:///proj/Caller.al").unwrap();
        ws.documents
            .open(uri.clone(), impl_source("Caller", "IDoc"))
            .unwrap();
        let found = find_implementations(&ws, &uri, iface_position("Caller")).unwrap();
        assert_eq!(found.len(), 1);
        let source = std::fs::read_to_string(found[0].uri.to_file_path().unwrap()).unwrap();
        let line = source
            .lines()
            .nth(found[0].range.start.line as usize)
            .unwrap();
        assert!(line.starts_with("codeunit 50100 \"Doc Cu\""), "{line}");
    }

    #[test]
    fn implementations_respect_local_imported_and_explicit_namespaces() {
        let ws = Workspace::new();
        let files = [
            ("A", "namespace Demo.A;\ninterface \"Job Hook\" {}\ninterface IExtra {}"),
            ("B", "namespace Demo.B;\ninterface \"Job Hook\" {}"),
            ("Local", "namespace Demo.A;\ncodeunit 50100 \"A Local\" implements \"Job Hook\" {}\ncodeunit 50101 More implements IExtra, \"Job Hook\" {}"),
            ("Other", "namespace Demo.B;\ncodeunit 50102 Other implements \"Job Hook\" {}"),
            ("Qualified", "namespace Demo.C;\ncodeunit 50103 \"Explicit A\" implements Demo.A.\"Job Hook\" {}"),
            ("Imported", "namespace Demo.D;\nusing Demo.A;\ncodeunit 50104 Imported implements \"Job Hook\" {}"),
            ("Noise", "namespace Demo.A;\n// implements \"Job Hook\"\ncodeunit 50105 Noise { var T: Label 'implements \"Job Hook\"'; }"),
            ("Ambiguous", "using Demo.A;\nusing Demo.B;\ncodeunit 50106 Both implements \"Job Hook\" {}"),
        ];
        let uri = |name: &str| Url::parse(&format!("file:///proj/{name}.al")).unwrap();
        for (name, src) in files {
            ws.documents.open(uri(name), src.to_owned()).unwrap();
            ws.file_index
                .add_file(uri(name).to_file_path().unwrap(), src.to_owned());
        }
        let locations = |file: &str, line, character| {
            find_implementations(&ws, &uri(file), Position { line, character })
                .unwrap()
                .into_iter()
                .map(|loc| {
                    (
                        loc.uri,
                        loc.range.start.line,
                        loc.range.start.character,
                        loc.range.end.line,
                        loc.range.end.character,
                    )
                })
                .collect::<Vec<_>>()
        };
        let a = vec![
            (uri("Imported"), 2, 0, 2, 48),
            (uri("Local"), 1, 0, 1, 49),
            (uri("Local"), 2, 0, 2, 52),
            (uri("Qualified"), 1, 0, 1, 59),
        ];
        assert_eq!(locations("A", 1, 12), a);
        assert_eq!(locations("B", 1, 12), vec![(uri("Other"), 1, 0, 1, 45)]);
        assert_eq!(locations("Qualified", 1, 47), a[..3]);
        assert_eq!(locations("A", 2, 12), vec![(uri("Local"), 2, 0, 2, 52)]);
        assert!(locations("Ambiguous", 2, 35).is_empty());
    }

    #[test]
    fn incomplete_list_keeps_complete_names_and_skips_comments() {
        let src = r#"codeunit 50100 First implements IOne, /* "Not Here" */ "A.B, C", {}"#;
        let tree = parse(src);
        for (name, expected) in [("IOne", 1), ("A.B, C", 1), ("Not Here", 0), ("C", 0)] {
            assert_eq!(
                find_codeunits_implementing_interface(&tree, src, name, None).len(),
                expected,
                "{name}"
            );
        }
    }

    fn find_codeunits_implementing_interface(
        tree: &tree_sitter::Tree,
        text: &str,
        name: &str,
        skip: Option<tree_sitter::Range>,
    ) -> Vec<Range> {
        implementing_ranges(
            tree,
            text,
            |raw| matches_interface(raw, name, None, None),
            skip,
        )
    }

    fn parse(src: &str) -> tree_sitter::Tree {
        al_syntax::AlParser::parse_quick(src).tree
    }

    #[test]
    fn find_codeunit_implementing_interface_matches_codeunit() {
        let src = impl_source("FooImpl", "IFoo");
        let tree = parse(&src);
        let ranges = find_codeunits_implementing_interface(&tree, &src, "ifoo", None);
        assert_eq!(
            ranges.len(),
            1,
            "codeunit declaring `implements IFoo` should match interface `ifoo`"
        );
        assert_eq!(ranges[0].start.line, 0);
    }

    #[test]
    fn find_codeunit_implementing_interface_rejects_non_codeunit() {
        // A page object is not a codeunit, so the `is_codeunit` guard must reject
        // it even though the text otherwise mentions the interface name.
        let src = "page 50100 FooPage\n{\n    Caption = 'IFoo';\n}\n";
        let tree = parse(src);
        assert!(
            find_codeunits_implementing_interface(&tree, src, "ifoo", None).is_empty(),
            "a non-codeunit object must never be reported as an implementation"
        );
    }

    #[test]
    fn find_codeunit_implementing_interface_rejects_wrong_interface() {
        let src = impl_source("FooImpl", "IFoo");
        let tree = parse(&src);
        assert!(
            find_codeunits_implementing_interface(&tree, &src, "ibar", None).is_empty(),
            "codeunit implementing IFoo must not match a search for IBar"
        );
    }

    #[test]
    fn find_implements_clause_match_handles_quoted_interface_name() {
        // Interface names with spaces are quoted in AL; matching strips the quotes.
        let src = "codeunit 50100 FooImpl implements \"My Foo\"\n{\n}\n";
        let tree = parse(src);
        assert_eq!(
            find_codeunits_implementing_interface(&tree, src, "my foo", None).len(),
            1,
            "quoted interface name `\"My Foo\"` should match `my foo`"
        );
    }

    const TWO_IMPLEMENTORS: &str = "codeunit 50100 FooImpl implements IFoo\n{\n}\n\ncodeunit 50101 BarImpl implements IFoo\n{\n}\n";

    /// Returning on the first match meant a file with two implementing
    /// codeunits contributed one.
    #[test]
    fn every_implementor_in_a_file_is_listed() {
        let tree = parse(TWO_IMPLEMENTORS);
        let ranges = find_codeunits_implementing_interface(&tree, TWO_IMPLEMENTORS, "ifoo", None);
        assert_eq!(
            ranges.iter().map(|r| r.start.line).collect::<Vec<_>>(),
            vec![0, 4]
        );
    }

    /// The scan used to skip the cursor's whole file, so a file declaring the
    /// interface alongside a codeunit implementing it never listed that
    /// codeunit. Only the declaration under the cursor is excluded.
    #[test]
    fn only_the_declaration_under_the_cursor_is_skipped() {
        let tree = parse(TWO_IMPLEMENTORS);
        let first = tree.root_node().child(0).expect("first object");
        let ranges = find_codeunits_implementing_interface(
            &tree,
            TWO_IMPLEMENTORS,
            "ifoo",
            Some(first.range()),
        );
        assert_eq!(
            ranges.iter().map(|r| r.start.line).collect::<Vec<_>>(),
            vec![4]
        );
    }
}

#[cfg(test)]
mod field_tests {
    use super::*;

    fn open(ws: &Workspace, name: &str, source: &str) -> Url {
        let uri = Url::parse(&format!("file:///proj/{name}.al")).unwrap();
        ws.documents.open(uri.clone(), source.to_owned()).unwrap();
        al_workspace::on_document_change(ws, &uri, source);
        uri
    }

    #[test]
    fn incomplete_property_keeps_contextual_field_declarations_visible() {
        for name in ["Code", "Value", "Type"] {
            let ws = Workspace::new();
            open(&ws, "Writer", &format!(
                "codeunit 50101 Writer {{ procedure Write(var D: Record Demo) begin D.{name} := 'A'; end; }}"
            ));
            let edit = |extra: &str| {
                let text = format!("table 50100 Demo {{\nCaption = 'Demo'\nfields {{\nfield(1; {name}; Code[20]) {{}}\n{extra}\n}} }}");
                open(&ws, "Table", &text)
            };
            let table = edit("");
            let writers = |line| {
                find_implementations(
                    &ws,
                    &table,
                    Position {
                        line,
                        character: 10,
                    },
                )
                .unwrap()
            };
            assert_eq!(writers(3).len(), 1, "{name}");
            edit(&format!("field(2; \"{name}\"; Code[20]) {{}}"));
            assert!(writers(4).is_empty(), "quoted {name}");
            assert!(writers(3).is_empty(), "{name}");
        }
    }

    #[test]
    fn only_extensions_of_the_selected_table_can_conflict_with_its_field() {
        let ws = Workspace::new();
        let table = open(
            &ws,
            "Table",
            "namespace Sales;\ntable 50100 Demo { fields {\nfield(1; \"Code\"; Code[20]) {}\n} }",
        );
        open(&ws, "Writer", "namespace Sales; codeunit 50101 Writer { procedure Write(var D: Record Demo) begin D.Code := 'A'; end; }");
        let writers = || {
            find_implementations(
                &ws,
                &table,
                Position {
                    line: 2,
                    character: 10,
                },
            )
            .unwrap()
        };
        open(
            &ws,
            "Extensions",
            r#"tableextension 50102 Extra extends Sales.Demo { fields { field(50102; Other; Integer) {} } }
tableextension 50103 Unrelated extends Elsewhere { fields { field(50103; Code; Code[20]) {} } }
tableextension 50104 Foreign extends Purchasing.Demo { fields { field(50104; "Code"; Code[20]) {} } }"#,
        );
        assert_eq!(writers().len(), 1);
        for base in ["Demo", "Sales.Demo"] {
            open(&ws, "Conflict", &format!(
                "namespace Sales; tableextension 50105 Conflict extends {base} {{ fields {{ field(50105; \"Code\"; Code[20]) {{}} }} }}"
            ));
            assert!(writers().is_empty(), "{base}");
        }
        open(
            &ws,
            "Conflict",
            "namespace Sales; tableextension 50105 Conflict extends Demo {}",
        );
        assert_eq!(writers().len(), 1);
    }

    #[test]
    fn contextual_field_names_bind_quoted_and_unquoted_writers() {
        for name in ["Code", "Value", "Type"] {
            let ws = Workspace::new();
            let writer = open(
                &ws,
                "Writer",
                &format!(
                    r#"codeunit 50101 Writer {{
    procedure Write(var D: Record Demo)
    begin
        D.{name} := 'A';
        D."{name}" := 'B';
    end;
}}"#
                ),
            );
            for declaration in [name.to_owned(), format!("\"{name}\"")] {
                let table = open(
                    &ws,
                    "Table",
                    &format!(
                    "table 50100 Demo {{ fields {{\nfield(1; {declaration}; Code[20]) {{}}\n}} }}"
                ),
                );
                let pos = Position {
                    line: 1,
                    character: 10,
                };
                let hits = find_implementations(&ws, &table, pos).unwrap();
                assert_eq!(hits.len(), 2, "{declaration}: {hits:?}");
                for (hit, line) in hits.iter().zip([3, 4]) {
                    assert_eq!(hit.uri, writer);
                    assert_eq!(
                        hit.range.start,
                        Position {
                            line,
                            character: 10
                        }
                    );
                }
                let refs = super::super::references::references(&ws, &table, pos, true).unwrap();
                assert_eq!(refs.len(), 3, "{declaration}: {refs:?}");
                // The type token in the same header must never start a field search.
                let ty = Position {
                    line: 1,
                    character: 12 + declaration.len() as u32,
                };
                assert!(find_implementations(&ws, &table, ty)
                    .unwrap_or_default()
                    .is_empty());
            }
        }
    }

    #[test]
    fn unsaved_quoted_duplicate_blocks_both_field_declarations() {
        let ws = Workspace::new();
        open(&ws, "Writer", "codeunit 50101 Writer { procedure Write(var D: Record Demo) begin D.Code := 'A'; end; }");
        let table = open(&ws, "Table", "table 50100 Demo { fields {\nfield(1; Code; Code[20]) {}\nfield(2; \"Code\"; Code[20]) {}\n} }");
        for line in [2, 1] {
            let hits = find_implementations(
                &ws,
                &table,
                Position {
                    line,
                    character: 10,
                },
            )
            .unwrap();
            assert!(hits.is_empty(), "line {line}: {hits:?}");
        }
    }

    #[test]
    fn field_writers_use_live_buffers_and_exact_utf16_ranges() {
        let ws = Workspace::new();
        let table = open(
            &ws,
            "Table",
            r#"table 50100 "Demo Dispatch" {
    fields {
        field(1; "Route Code"; Code[10]) {}
    }
}"#,
        );
        open(
            &ws,
            "Other",
            r#"table 50101 Other {
    fields { field(1; "Route Code"; Code[10]) {} }
}"#,
        );
        let writer = open(
            &ws,
            "Writer",
            r#"codeunit 50102 Writer {
    procedure Book(var D: Record "Demo Dispatch"; O: Record Other; R: RecordRef)
    begin
        Message('🚚'); D."Route Code" := O."Route Code";
        O."Route Code" := D."Route Code";
        D.ModifyAll("Route Code", 'ROAD');
        D.Validate("Route Code");
        R.Field(1).Value := 'AIR';
        Missing."Route Code" := 'AIR';
    end;
}"#,
        );
        let subscriber = open(
            &ws,
            "Subscriber",
            r#"codeunit 50103 Subscriber {
    [EventSubscriber(ObjectType::Codeunit, Codeunit::Writer, 'OnBooked', '', false, false)]
    local procedure ApplyOverride(var D: Record "Demo Dispatch")
    begin
        D.Validate("Route Code", 'RAIL');
    end;
}"#,
        );
        let query = || {
            find_implementations(
                &ws,
                &table,
                Position {
                    line: 2,
                    character: 20,
                },
            )
            .unwrap()
            .into_iter()
            .map(|l| (l.uri, l.range))
            .collect::<Vec<_>>()
        };
        let range = |line, character| Range {
            start: Position { line, character },
            end: Position {
                line,
                character: character + 12,
            },
        };
        assert_eq!(
            query(),
            [
                (subscriber.clone(), range(4, 19)),
                (writer.clone(), range(3, 25)),
                (writer, range(5, 20)),
            ]
        );
        // Re-index an unsaved edit. None of these files exists on disk.
        open(&ws, "Writer", "codeunit 50102 Writer {}");
        assert_eq!(query(), [(subscriber, range(4, 19))]);
    }

    fn usage_hits(ws: &Workspace, uri: &Url, line: u32, character: u32) -> Vec<u32> {
        find_implementations(ws, uri, Position { line, character })
            .unwrap_or_default()
            .into_iter()
            .map(|l| l.range.start.line)
            .collect()
    }

    #[test]
    fn page_extension_rec_uses_the_extended_pages_source_table() {
        let ws = Workspace::new();
        let table = open(
            &ws,
            "Demo",
            "table 50100 Demo { fields { field(1; Hook; Integer) {} } }",
        );
        open(&ws, "Base", "page 50101 BasePage { SourceTable = Demo; }");
        let ext = open(
            &ws,
            "Ext",
            r#"pageextension 50102 Extra extends BasePage {
    trigger OnOpenPage()
    begin
        Rec.Hook := 1;
        Rec.Validate(Hook, 2);
    end;
}"#,
        );
        assert_eq!(usage_hits(&ws, &table, 0, 38), [3, 4]);
        assert_eq!(usage_hits(&ws, &ext, 3, 13), [3, 4]);
        assert_eq!(usage_hits(&ws, &ext, 4, 22), [3, 4]);
    }

    #[test]
    fn bare_table_and_with_fields_require_a_unique_binding() {
        let ws = Workspace::new();
        open(&ws, "Interface", "interface Hook {}");
        open(&ws, "Impl", "codeunit 50103 Impl implements Hook {}");
        let table = open(
            &ws,
            "Demo",
            r#"table 50100 Demo {
    fields { field(1; Hook; Integer) {} }
    procedure RunIt()
    begin
        Hook := 1;
        Message(Format(Hook));
        Validate(Hook, 2);
    end;
}"#,
        );
        open(
            &ws,
            "Other",
            "table 50101 Other { fields { field(1; Hook; Integer) {} } }",
        );
        let reader = open(
            &ws,
            "Reader",
            r#"codeunit 50102 Reader {
    procedure Bad(D: Record Demo; d: Record Other)
    begin
        with D do Hook := 2;
        with Demo do Hook := 3;
    end;
    procedure Good(D: Record Demo)
    begin
        with D do Hook := 4;
    end;
}"#,
        );
        assert_eq!(usage_hits(&ws, &table, 1, 23), [4, 6, 8]);
        assert_eq!(usage_hits(&ws, &table, 5, 24), [4, 6, 8]);
        assert_eq!(usage_hits(&ws, &table, 6, 18), [4, 6, 8]);
        assert_eq!(usage_hits(&ws, &reader, 8, 19), [4, 6, 8]);
        assert!(usage_hits(&ws, &reader, 3, 19).is_empty());
        assert!(usage_hits(&ws, &reader, 4, 22).is_empty());
    }

    #[test]
    fn extension_field_requires_one_declaration_across_the_table() {
        let ws = Workspace::new();
        open(&ws, "Base", "table 50100 Demo {}");
        let ext = open(&ws, "Extra", "tableextension 50101 Extra extends Demo { fields {\nfield(50101; Hook; Integer) {} } }");
        let reader = open(&ws, "Reader", "codeunit 50102 Reader { procedure RunIt(D: Record Demo) begin\nD.Hook := 1;\nMessage(Format(D.Hook)); end; }");
        assert_eq!(usage_hits(&ws, &ext, 1, 14), [1]);
        assert_eq!(usage_hits(&ws, &reader, 2, 18), [1]);
        open(
            &ws,
            "Second",
            "tableextension 50103 More extends Demo { fields { field(50103; Hook; Integer) {} } }",
        );
        assert!(usage_hits(&ws, &ext, 1, 14).is_empty());
        assert!(usage_hits(&ws, &reader, 2, 18).is_empty());
        open(&ws, "Second", "tableextension 50103 More extends Demo {}");
        open(
            &ws,
            "Base",
            "table 50100 Demo { fields { field(1; Hook; Integer) {} } }",
        );
        assert!(usage_hits(&ws, &ext, 1, 14).is_empty());
        assert!(usage_hits(&ws, &reader, 2, 18).is_empty());
    }

    #[test]
    fn overloaded_record_calls_bind_field_arguments_by_argument_type() {
        let ws = Workspace::new();
        let demo = open(
            &ws,
            "Demo",
            "table 50100 Demo { fields { field(1; Hook; Integer) {} } }",
        );
        let other = open(
            &ws,
            "Other",
            "table 50101 Other { fields { field(1; Hook; Integer) {} } }",
        );
        let reader = open(
            &ws,
            "Reader",
            r#"codeunit 50102 Reader {
    procedure RunIt(F: Codeunit Factory; T: Text; D: Record Demo; O: Record Other)
    begin
        D.Hook := 1;
        O.Hook := 2;
        F.Pick(T).SetRange(Hook, 1);
        F.Pick(T).Validate(Hook, 1);
        F.Pick(Missing).Validate(Hook, 1);
        F.Pick(T).ModifyAll(Hook, 2);
    end;
}"#,
        );
        let a = "procedure Pick(I: Integer): Record Demo begin end;";
        let b = "procedure Pick(T: Text): Record Other begin end;";
        let c = "procedure Pick(I: Integer): Integer begin end;";
        for (first, second) in [(c, b), (b, c), (a, b), (b, a)] {
            open(
                &ws,
                "Factory",
                &format!("codeunit 50103 Factory {{ {first} {second} }}"),
            );
            assert_eq!(usage_hits(&ws, &reader, 5, 28), [4, 6, 8]);
            assert_eq!(usage_hits(&ws, &reader, 6, 28), [4, 6, 8]);
            assert!(usage_hits(&ws, &reader, 7, 34).is_empty());
            assert_eq!(usage_hits(&ws, &demo, 0, 38), [3]);
            assert_eq!(usage_hits(&ws, &other, 0, 39), [4, 6, 8]);
        }
    }

    #[test]
    fn only_declared_unambiguous_receivers_can_read_or_write() {
        let ws = Workspace::new();
        let table = open(
            &ws,
            "Demo",
            r#"table 50100 Demo {
    fields { field(1; Hook; Integer) {} }
    procedure Bad(R: RecordRef)
    begin
        Missing.Hook := 9;
        R.Field(1).Hook := 9;
        Rec.Hook := 1;
    end;
}"#,
        );
        let reader = open(
            &ws,
            "Reader",
            r#"codeunit 50102 Reader {
    procedure Bad(D: Record Demo; d: Record Other)
    begin
        D.Hook := 3;
        Demo.Hook := 4;
    end;
    procedure Good(D: Record Demo)
    begin
        Message(Format(D.Hook));
    end;
}"#,
        );
        open(
            &ws,
            "Other",
            "table 50101 Other { fields { field(1; Hook; Integer) {} } }",
        );
        assert_eq!(usage_hits(&ws, &reader, 8, 26), [6]);
        assert_eq!(usage_hits(&ws, &table, 1, 23), [6]);
        assert!(usage_hits(&ws, &reader, 3, 11).is_empty());
        assert!(usage_hits(&ws, &reader, 4, 14).is_empty());
    }

    #[test]
    fn page_source_keywords_bind_but_custom_calls_do_not() {
        for field in ["Code", "Type", "Value", "Date"] {
            let ws = Workspace::new();
            open(
                &ws,
                "Demo",
                &format!("table 50100 Demo {{ fields {{ field(1; {field}; Integer) {{}} }} }}"),
            );
            let page = open(
                &ws,
                "Page",
                &format!(
                    r#"page 50101 DemoPage {{
    SourceTable = Demo;
    layout {{ area(Content) {{
        field(MyControl; Rec.{field}) {{}}
    }} }}
    procedure Validate(A: Integer; B: Integer; C: Integer) begin end;
    procedure RunIt()
    var
        {field}: Integer;
    begin
        Rec.{field} := 1;
        Validate({field}, 1, 2);
        Rec.Validate({field}, 1, 2);
        SetRange({field}, 1);
    end;
    procedure SetRange(A: Integer; B: Integer) begin end;
}}"#
                ),
            );
            assert_eq!(usage_hits(&ws, &page, 3, 30), [10], "{field}");
            assert!(usage_hits(&ws, &page, 11, 18).is_empty());
            assert!(usage_hits(&ws, &page, 12, 22).is_empty());
            assert!(usage_hits(&ws, &page, 13, 18).is_empty());
        }
    }

    #[test]
    fn usage_selects_only_its_record_and_follows_unsaved_edits() {
        let ws = Workspace::new();
        let source = |table: &str| {
            format!(
                r#"codeunit 50102 Reader {{
    procedure ReadIt()
    var
        D: Record {table};
    begin
        Message('🚚'); Message(D."Route Code");
        D.SetRange("Route Code", 'AIR');
    end;
}}"#
            )
        };
        let reader = open(&ws, "Reader", &source("Demo"));
        let query = |line, character| {
            find_implementations(&ws, &reader, Position { line, character })
                .unwrap_or_default()
                .into_iter()
                .map(|l| (l.uri, l.range))
                .collect::<Vec<_>>()
        };
        for (id, name) in [(50100, "Demo"), (50101, "Other")] {
            ws.file_index.add_file(
                format!("/proj/{name}.al").into(),
                format!(
                    r#"table {id} {name} {{ fields {{ field(1; "Route Code"; Code[20]) {{}} }} }}"#
                ),
            );
        }
        let writer = open(
            &ws,
            "Writer",
            r#"codeunit 50103 Writer {
    procedure WriteIt(D: Record Demo; O: Record Other)
    begin
        Message('🚚'); D."Route Code" := 'A';
        O."Route Code" := 'B';
        D.Validate("Route Code", 'C');
    end;
}"#,
        );
        let hit = |line, character| {
            (
                writer.clone(),
                Range {
                    start: Position { line, character },
                    end: Position {
                        line,
                        character: character + 12,
                    },
                },
            )
        };
        let demo = [hit(3, 25), hit(5, 19)];
        for col in [33, 39, 44] {
            assert_eq!(query(5, col), demo);
        }
        assert_eq!(query(6, 23), demo);
        for col in [31, 32, 45, 46] {
            assert!(query(5, col).is_empty(), "column {col}");
        }
        open(&ws, "Reader", &source("Other"));
        assert_eq!(query(5, 39), [hit(4, 10)]);
        open(&ws, "Writer", "codeunit 50103 Writer {}");
        assert!(query(5, 39).is_empty());
    }

    #[test]
    fn record_usage_requires_a_unique_field_even_with_a_matching_interface() {
        let ws = Workspace::new();
        let table = open(
            &ws,
            "Table",
            r#"table 50100 Demo {
    fields { field(1; Hook; Integer) {} }
    procedure CheckIt()
    begin
        Message(Format(Rec.Hook));
        Rec.Hook := 1;
    end;
}"#,
        );
        open(&ws, "Hook", "interface Hook {}");
        open(&ws, "Impl", "codeunit 50103 Impl implements Hook {}");
        let reader = open(
            &ws,
            "Reader",
            r#"codeunit 50104 Reader {
    procedure CheckIt(R: RecordRef; D: Record Demo)
    begin
        Missing.Hook := 1;
        R.Field(1).Hook := 2;
        D.Hook(); // D.Hook
        D.Hook := 3;
    end;
}"#,
        );
        let hits = |uri: &Url, line, character| {
            find_implementations(&ws, uri, Position { line, character }).unwrap_or_default()
        };
        for (line, col) in [(3, 17), (4, 20), (5, 11), (5, 24)] {
            assert!(hits(&reader, line, col).is_empty(), "line {line}");
        }
        let rec = || hits(&table, 4, 29);
        let direct = || hits(&reader, 6, 11);
        let page = open(
            &ws,
            "Page",
            r#"page 50106 DemoPage {
    SourceTable = Demo;
    trigger OnOpenPage()
    begin
        Missing.Validate(Hook, 1);
        Message(Format(Rec.Hook));
    end;
}"#,
        );
        assert!(hits(&page, 4, 26).is_empty());
        for result in [rec(), direct(), hits(&page, 5, 29)] {
            assert_eq!(result.len(), 2);
            assert_eq!(result[0].uri, reader);
            assert_eq!(result[0].range.start.line, 6);
            assert_eq!(result[1].uri, table);
            assert_eq!(result[1].range.start.line, 5);
        }
        for conflict in [
            "tableextension 50105 Extra extends Demo { fields { field(50105; Hook; Integer) {} } }",
            "table 50105 Demo { fields { field(1; Hook; Integer) {} } }",
        ] {
            open(&ws, "Conflict", conflict);
            assert!(rec().is_empty());
            assert!(direct().is_empty());
        }
    }

    #[test]
    fn unbound_or_unwritten_fields_never_fall_back_to_an_interface() {
        let ws = Workspace::new();
        let interface = open(&ws, "Hook", "interface Hook {}");
        open(&ws, "Impl", "codeunit 50103 Impl implements Hook {}");
        let query = |uri: &Url, line, character| {
            find_implementations(&ws, uri, Position { line, character }).unwrap()
        };
        assert_eq!(query(&interface, 0, 11).len(), 1);
        let table = open(
            &ws,
            "Table",
            "table 50100 Demo { fields {\nfield(1; Hook; Integer) {}\n} }",
        );
        assert!(query(&table, 1, 9).is_empty());
        open(
            &ws,
            "Writer",
            "codeunit 50102 Writer { procedure Write(var D: Record Demo) begin D.Hook := 1; end; }",
        );
        assert_eq!(query(&table, 1, 9).len(), 1);
        open(&ws, "Table", "table 50100 Demo { fields {\nfield(1; Hook; Integer) {}\nfield(2; Hook; Integer) {}\n} }");
        assert!(query(&table, 1, 9).is_empty());
        open(
            &ws,
            "Table",
            "table 50100 Demo { fields {\nfield(1; Hook; Integer) {}\n} }",
        );
        open(
            &ws,
            "Duplicate",
            "table 50101 Demo { fields { field(1; Hook; Integer) {} } }",
        );
        assert!(query(&table, 1, 9).is_empty());
    }
}
