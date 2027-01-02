//! Canonical declaration resolution shared by symbol-aware queries.
//!
//! Several queries (`rename`, `references`) need to decide whether two textual
//! occurrences of a name bind to the *same* declaration. Go-to-definition alone
//! is unreliable for this: invoked on a declaration's own name it skips the
//! same-file declaration at the cursor and falls through to a usage (or an
//! unrelated same-named object). [`decl_loc`] papers over that by treating a
//! declaration-name cursor as its own canonical site and only deferring to
//! go-to-definition for genuine usages.

use crate::resolution::calls::CallSyntax;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use al_syntax::IdentifierText;
use url::Url;

use super::Position;
use super::Range;
use al_workspace::{Workspace, WorkspaceStateError};

/// A location identity: `(uri_string, line, character)`. Two positions bind to
/// the same symbol iff their [`decl_loc`] values are equal.
pub(crate) type BindKey = (String, u32, u32);

/// Use the same symbol source as the original parse. Closed indexed files
/// may have app symbols even when the document store has none for this URI.
pub(super) fn binding_source(
    workspace: &Workspace,
    uri: &Url,
) -> Option<(Arc<String>, tree_sitter::Tree)> {
    if let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) {
        let tree = recover_scopes(workspace, uri, &text, tree);
        return Some((text, tree));
    }
    let path = uri.to_file_path().ok()?;
    let (text, tree) = workspace.file_index.get_cached_parse(&path)?;
    let tree = recover_with_symbols(&text, tree, || {
        workspace.file_index.preprocessor_symbols_for(&path)
    });
    Some((text.into(), tree))
}

pub(super) fn recover_scopes(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    tree: tree_sitter::Tree,
) -> tree_sitter::Tree {
    recover_with_symbols(text, tree, || workspace.documents.preprocessor_symbols(uri))
}

/// Tree-sitter can read the block terminator after a dangling dot as the
/// member `end`, folding the next procedure into the current local scope.
/// Terminate the receiver in a private parse only. The equal-width edit
/// preserves every original range and leaves diagnostics on the cached tree.
fn recover_with_symbols(
    text: &str,
    tree: tree_sitter::Tree,
    symbols: impl FnOnce() -> Arc<[String]>,
) -> tree_sitter::Tree {
    if !tree.root_node().has_error() {
        return tree;
    }
    let mut repaired = None;
    // Skip intact procedures and batch all repairs into one incremental parse.
    al_syntax::traversal::walk_with_ancestors(tree.root_node(), |node, _| {
        match node.kind() {
            "procedure_declaration"
            | "trigger_declaration"
            | "event_procedure_declaration"
            | "object_declaration" => return node.has_error(),
            "member_suffix" => {}
            _ => return true,
        }
        let Some(member) = node.child_by_field_name("member") else {
            return false;
        };
        if member.start_position().row > node.start_position().row
            && member
                .utf8_text(text.as_bytes())
                .is_ok_and(|name| name.eq_ignore_ascii_case("end"))
            && text.as_bytes().get(node.start_byte()) == Some(&b'.')
        {
            let source = repaired.get_or_insert_with(|| text.to_owned());
            source.replace_range(node.start_byte()..node.start_byte() + 1, ";");
        }
        false
    });
    let Some(repaired) = repaired else {
        return tree;
    };
    let recovered =
        al_syntax::AlParser::parse_editor_tree(&repaired, &symbols(), Some((text, tree.clone())));
    if recovered.root_node().has_error() {
        tree
    } else {
        recovered
    }
}

/// The canonical declaration a position binds to.
///
/// When `pos` sits on a declaration's own name, that name *is* the canonical
/// declaration — an object-local identity that keeps two objects' same-named
/// `procedure Post()` declarations distinct. (Go-to-definition on a
/// declaration is unreliable: it skips the same-file decl at the cursor and can
/// fall through to an unrelated same-named procedure in another object.) For
/// every other position (a usage) we defer to go-to-definition, which resolves
/// a bare procedure call same-file-first and a qualified call to its true owner.
pub(crate) fn decl_loc(
    workspace: &Workspace,
    uri: &Url,
    pos: Position,
) -> Result<BindKey, WorkspaceStateError> {
    Ok(resolved_decl_loc(workspace, uri, pos)?
        .unwrap_or_else(|| (uri.to_string(), pos.line, pos.character)))
}

/// An ambiguous call or unresolved type cannot start a rename or reference
/// search. A type is never a declaration of its same-named parameter.
/// Retain the isolated location for other names (e.g. an unused enum value)
/// and for subscriber strings that the caller binds to their publisher.
pub(super) fn cursor_decl_loc(
    workspace: &Workspace,
    uri: &Url,
    pos: Position,
    node: tree_sitter::Node<'_>,
    text: &str,
) -> Result<Option<BindKey>, WorkspaceStateError> {
    use al_syntax::binding::{is_call, is_member_access, is_name_node, outermost_name};
    let name = outermost_name(node);
    if is_name_node(name)
        && (crate::resolution::page_actions::site(name, text.as_bytes()).is_some()
            || crate::resolution::property_fields::owner(name, text.as_bytes()).is_some()
            || is_member_access(name)
            || is_call(name)
            || crate::resolution::calls::is_recovered_call(name)
            || name.parent().is_some_and(|parent| {
                matches!(
                    parent.kind(),
                    "primary_expression"
                        | "type_reference"
                        | "qualified_name"
                        | "namespace_or_using_declaration"
                )
            }))
    {
        resolved_decl_loc(workspace, uri, pos)
    } else {
        decl_loc(workspace, uri, pos).map(Some)
    }
}

fn resolved_decl_loc(
    workspace: &Workspace,
    uri: &Url,
    pos: Position,
) -> Result<Option<BindKey>, WorkspaceStateError> {
    if let Some(key) = enclosing_declaration_name(workspace, uri, pos) {
        return Ok(Some(key));
    }
    Ok(super::definition::binding_definition(workspace, uri, pos)?.and_then(first_location))
}

fn first_location(locations: Vec<crate::queries::Location>) -> Option<BindKey> {
    let first = locations.into_iter().next()?;
    let start = first.range.start;
    Some((first.uri.to_string(), start.line, start.character))
}

/// Per-query memo for [`decl_loc`].
///
/// `rename` and `references` run the full go-to-definition binder once per
/// candidate occurrence in every workspace file, which makes them
/// O(occurrences × definition-query) on a common identifier. Within one file,
/// two occurrences that share (enclosing declaration, syntactic role,
/// qualifier or type keyword, spelling, call syntax and arity) bind to the same
/// declaration when the overload is unambiguous. AL has no
/// new variable declarations within a procedure body, but a with block
/// changes which record fields have priority over them.
///
/// The *role* component (parent node kind + field name) keeps a declaration's
/// own name distinct from a usage that happens to be spelled the same, e.g.
/// `procedure Foo(Customer: Record Customer)`, where the parameter name and the
/// type name are both `Customer` in the same scope but bind differently.
#[derive(Default)]
pub(crate) struct DeclLocCache {
    entries: std::collections::HashMap<CacheKey, Option<BindKey>>,
}

/// URI, enclosing declaration, syntactic role, qualifier, name and call syntax.
type CacheKey = (String, usize, String, String, String, CallSyntax);

impl DeclLocCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Resolve an occurrence against the immutable file the caller is walking.
    /// Never reopen a newer revision halfway through a reference search.
    pub(super) fn bind_in<'tree>(
        &mut self,
        workspace: &Workspace,
        uri: &Url,
        file: &mut super::definition::DefinitionSource<'tree>,
        reference: &tree_sitter::Range,
    ) -> Result<BindKey, WorkspaceStateError> {
        let text = file.text;
        let tree = file.tree;
        let range: Range = al_syntax::ts_range_to_syntax(reference, text.as_bytes()).into();
        let position: Position = range.start;
        let node = tree
            .root_node()
            .descendant_for_byte_range(reference.start_byte, reference.end_byte);
        let name = node.map(al_syntax::binding::outermost_name);
        let key = (
            uri.to_string(),
            if node
                .and_then(|n| crate::resolution::property_fields::owner(n, text.as_bytes()))
                .is_some()
            {
                reference.start_byte
            } else {
                enclosing_declaration_start(node)
            },
            node.map(occurrence_role).unwrap_or_default(),
            name.and_then(|name| crate::resolution::access_path::member_receiver(name, text))
                .map(IdentifierText::identifier_key)
                .or_else(|| {
                    // A field argument is a bare name in the syntax tree.
                    // Separate it from value arguments and from the same
                    // spelling on another record in this procedure.
                    let field = al_syntax::binding::field_argument(name?, text.as_bytes())?;
                    let receiver = field.receiver_text(text.as_bytes()).unwrap_or_default();
                    // The same receiver can shadow just one method or arity.
                    // CallSyntax on the argument itself is always Other.
                    let call = al_syntax::binding::ancestors(name?)
                        .find(|n| n.kind() == "argument_list")?
                        .parent()?;
                    let method = call
                        .child_by_field_name("member")
                        .or_else(|| call.prev_named_sibling()?.named_child(0))?;
                    let method_name = al_syntax::node_text_clean(method, text.as_bytes())?;
                    Some(format!(
                        "field:{:?}:{:?}:{:?}",
                        receiver.identifier_key(),
                        method_name.identifier_key(),
                        CallSyntax::at(method)
                    ))
                })
                .or_else(|| {
                    super::definition::type_reference_at(node?, text.as_bytes())
                        .map(|reference| reference.binding_qualifier())
                })
                .unwrap_or_else(|| qualifier_before(text, reference.start_byte)),
            text.get(reference.start_byte..reference.end_byte)
                .unwrap_or_default()
                .identifier_key(),
            name.map_or(CallSyntax::Other, CallSyntax::at),
        );
        let binding = match self.entries.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let point = reference.start_point;
                let resolved = match tree.root_node().descendant_for_point_range(point, point) {
                    None => None,
                    Some(at) => match declaration_name_at(uri, text, at) {
                        Some(key) => Some(key),
                        None => {
                            super::definition::definition_at(workspace, uri, file, at, position)?
                                .and_then(first_location)
                        }
                    },
                };
                entry.insert(resolved)
            }
        };
        // In particular, two ambiguous calls do not bind to one another.
        Ok(binding
            .clone()
            .unwrap_or_else(|| (uri.to_string(), position.line, position.character)))
    }
}

/// Start byte of the procedure/trigger that contains `node`, or of the object
/// for object-level positions.
fn enclosing_declaration_start(mut node: Option<tree_sitter::Node>) -> usize {
    let occurrence = node.map_or(usize::MAX, |n| n.start_byte());
    while let Some(current) = node {
        // Flat section heads have no grammar fields to distinguish the
        // declaration from its source, e.g. column(Amount; Amount).
        if current.kind() == "parenthesized_block"
            && current
                .parent()
                .is_some_and(|p| p.kind() == "object_section")
        {
            return occurrence;
        }
        // Only the body is in the new record scope. The expression in
        // "with Entry do" is still evaluated against the outer bindings.
        if current.kind() == "with_statement"
            && current
                .child_by_field_name("value")
                .is_some_and(|value| value.end_byte() <= occurrence)
        {
            return current.start_byte();
        }
        if matches!(
            current.kind(),
            "procedure_declaration"
                | "trigger_declaration"
                | "event_procedure_declaration"
                | "object_declaration"
        ) {
            return current.start_byte();
        }
        node = current.parent();
    }
    usize::MAX
}

/// The node kind, parent kind and field name distinguish a declaration from a use.
fn occurrence_role(node: tree_sitter::Node) -> String {
    let Some(parent) = node.parent() else {
        return node.kind().to_string();
    };
    let mut cursor = parent.walk();
    let mut field = "";
    if cursor.goto_first_child() {
        loop {
            if cursor.node().id() == node.id() {
                field = cursor.field_name().unwrap_or("");
                break;
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    format!("{}/{}/{}", parent.kind(), field, node.kind())
}

/// Lower-cased receiver of a `Receiver.Member` or `Receiver::Member`
/// occurrence starting at `byte`, or the empty string when the occurrence is unqualified.
pub(super) fn qualifier_before(text: &str, byte: usize) -> String {
    let Some(before) = text.get(..byte) else {
        return String::new();
    };
    let before = before.trim_end();
    let Some(before) = before
        .strip_suffix('.')
        .or_else(|| before.strip_suffix("::"))
    else {
        return String::new();
    };
    let before = before.trim_end();
    if let Some(stripped) = before.strip_suffix('"') {
        return match stripped.rfind('"') {
            Some(open) => stripped[open + 1..].identifier_key(),
            None => String::new(),
        };
    }
    let start = before
        .char_indices()
        .rev()
        .find(|&(_, c)| !(c.is_alphanumeric() || c == '_'))
        .map_or(0, |(index, c)| index + c.len_utf8());
    before[start..].identifier_key()
}

/// The name after a `procedure` keyword. In a file that lost its object line,
/// or around a broken header, it parses as loose tokens and still names a
/// declaration: it binds to itself, since a same-named procedure elsewhere
/// belongs to another object.
pub(crate) fn procedure_keyword_name<'tree>(
    node: tree_sitter::Node<'tree>,
    source: &[u8],
) -> Option<tree_sitter::Node<'tree>> {
    let node = al_syntax::binding::outermost_name(node);
    if !matches!(
        node.kind(),
        "identifier" | "quoted_identifier" | "name" | "name_or_keyword"
    ) {
        return None;
    }
    let keyword = node.prev_sibling()?;
    if !keyword
        .utf8_text(source)
        .is_ok_and(|word| word.eq_ignore_ascii_case("procedure"))
    {
        return None;
    }
    Some(node)
}

/// The declaration `key` names and the same member of every other file that
/// declares the same object. A duplicate object is a compile error, and the
/// user fixing it needs the uses under both declarations.
pub(crate) fn duplicate_member_keys(workspace: &Workspace, key: &BindKey) -> Vec<BindKey> {
    let mut keys = vec![key.clone()];
    let Some(path) = Url::parse(&key.0)
        .ok()
        .and_then(|uri| uri.to_file_path().ok())
    else {
        return keys;
    };
    let Some(symbols) = workspace.file_index.cached_symbol_entry(&path) else {
        return keys;
    };
    let at_key = |child: &al_syntax::SyntaxDocumentSymbol| {
        child.selection_range.start.line == key.1 && child.selection_range.start.character == key.2
    };
    let Some((object, member)) = symbols.iter().find_map(|object| {
        let member = object.children.as_deref()?.iter().find(|child| {
            at_key(child) && super::is_procedure_symbol(super::AlSymbolKind::from(child.kind))
        })?;
        Some((object, member))
    }) else {
        return keys;
    };
    // A table and a page may share a name in one file, so the object is the
    // one whose declaration holds the member.
    let holds = |info: &al_source::file_index::CachedObjectInfo, line: u32| {
        (info.range.start_point.row..=info.range.end_point.row).contains(&(line as usize))
    };
    let Some(info) = workspace
        .file_index
        .object_infos_in(&path)
        .into_iter()
        .find(|info| info.name.is_identifier(&object.name) && holds(info, key.1))
    else {
        return keys;
    };
    let al_type = al_syntax::object_kind_to_al_type(&info.kind);
    for other in crate::resolution::workspace_objects::duplicate_declarations(
        workspace,
        &path,
        &object.name,
        &al_type,
    ) {
        if other == path {
            continue;
        }
        let (Some(symbols), Ok(uri)) = (
            workspace.file_index.cached_symbol_entry(&other),
            Url::from_file_path(&other),
        ) else {
            continue;
        };
        let twins = workspace.file_index.object_infos_in(&other);
        for twin in symbols
            .iter()
            .filter(|twin| {
                twin.name.is_identifier(&object.name)
                    && twins.iter().any(|twin_info| {
                        twin_info.name.is_identifier(&object.name)
                            && twin_info.kind.eq_ignore_ascii_case(&info.kind)
                            && holds(twin_info, twin.selection_range.start.line)
                    })
            })
            .flat_map(|twin| twin.children.as_deref().unwrap_or_default())
            .filter(|child| {
                child.kind == member.kind
                    && child.name.is_identifier(&member.name)
                    && child.detail == member.detail
            })
        {
            let start = twin.selection_range.start;
            keys.push((uri.to_string(), start.line, start.character));
        }
    }
    keys
}

/// The name token in an `object_section`'s parenthesized header.
///
/// The header spells the name either first (`key(PK; "No.")`,
/// `action(Post)`, `field(Name; Rec.Name)` on a page) or after a leading id
/// (`field(2; "Posting Date"; Date)`, `value(0; Open)`), so a leading integer
/// and its separator are skipped and the next identifier is the name.
fn section_header_name(section: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut cursor = section.walk();
    let header = section
        .children(&mut cursor)
        .find(|n| n.kind() == "parenthesized_block")?;
    let mut header_cursor = header.walk();
    let mut seen_id = false;
    for child in header
        .named_children(&mut header_cursor)
        .filter(|n| !n.is_extra())
    {
        match child.kind() {
            "integer" if !seen_id => seen_id = true,
            "semicolon" | "comma" if seen_id => {}
            "identifier" | "quoted_identifier" => return Some(child),
            "name" | "name_or_keyword" => return Some(child),
            _ => return None,
        }
    }
    None
}

/// If `pos` falls on the *name* of a declaration (procedure, trigger, field, or
/// variable), return that name's location as a `BindKey`. The name of an object
/// gives the start of the object, which is where go-to-definition places an
/// object. Returns `None` when
/// `pos` is inside a declaration but not on its name (i.e. a usage in the body),
/// so the caller falls back to go-to-definition.
pub(crate) fn enclosing_declaration_name(
    workspace: &Workspace,
    uri: &Url,
    pos: Position,
) -> Option<BindKey> {
    let (text, tree) = binding_source(workspace, uri)?;
    let node = al_syntax::find_node_at_position(&tree, &text, pos.into())?;
    declaration_name_at(uri, &text, node)
}

fn declaration_name_at(uri: &Url, text: &str, node: tree_sitter::Node<'_>) -> Option<BindKey> {
    if let Some(name) = procedure_keyword_name(node, text.as_bytes()) {
        let range: Range = al_syntax::ts_range_to_syntax(&name.range(), text.as_bytes()).into();
        return Some((uri.to_string(), range.start.line, range.start.character));
    }
    let mut cur = Some(node);
    while let Some(n) = cur {
        match n.kind() {
            // A table field, table key, enum value, page field, action or
            // group is not a `field_declaration`: it parses as an
            // `object_section` whose header is a `parenthesized_block`
            // (`field(2; "Posting Date"; Date) { }`). Without this arm a cursor
            // on such a name is not recognized as a declaration site, so
            // `decl_loc` defers to go-to-definition, which resolves the
            // declaration to one of its own uses and makes the two disagree.
            "object_section" => {
                // An extension anchor occupies the usual declaration slot.
                if matches!(
                    crate::resolution::page_actions::site(node, text.as_bytes()),
                    Some(crate::resolution::page_actions::Site::Target(_) | crate::resolution::page_actions::Site::Invalid)
                ) {
                    return None;
                }
                let name = section_header_name(n)?;
                if node.start_byte() >= name.start_byte() && node.end_byte() <= name.end_byte() {
                    let range: Range =
                        al_syntax::ts_range_to_syntax(&name.range(), text.as_bytes()).into();
                    return Some((uri.to_string(), range.start.line, range.start.character));
                }
                return None;
            }
            "procedure_declaration"
            | "trigger_declaration"
            | "event_procedure_declaration"
            | "field_declaration"
            // The actual `Name: Type` unit is `regular_variable_declaration`
            // (both local `var` sections and object-level ones wrap it); the
            // `variable_declaration` container above it has no `name` field.
            | "regular_variable_declaration"
            | "label_declaration"
            | "parameter" => {
                // A `regular_variable_declaration` can declare several names on
                // one line (`Total, Status: Integer` — the `name` field is
                // `multiple`), each a distinct variable. Return whichever name
                // token the cursor sits within, so the 2nd+ name is still
                // recognized as its own canonical declaration site. Only treat
                // this as a declaration site when the cursor is on a name;
                // otherwise it is a body usage.
                //
                // A named return value is a variable of its procedure:
                // `procedure Sum() Total: Decimal`.
                let mut names = n.walk();
                let return_value = n.child_by_field_name("return_var");
                for name in n
                    .children_by_field_name("name", &mut names)
                    .chain(return_value)
                {
                    if node.start_byte() >= name.start_byte()
                        && node.end_byte() <= name.end_byte()
                    {
                        let range: Range =
                            al_syntax::ts_range_to_syntax(&name.range(), text.as_bytes()).into();
                        return Some((uri.to_string(), range.start.line, range.start.character));
                    }
                }
                return None;
            }
            // Go-to-definition finds a bare object name by the type keyword
            // before it, and a declaration has none.
            "object_declaration" => {
                let name = n.child_by_field_name("name")?;
                if node.start_byte() < name.start_byte() || node.end_byte() > name.end_byte() {
                    return None;
                }
                let range: Range =
                    al_syntax::ts_range_to_syntax(&n.range(), text.as_bytes()).into();
                return Some((uri.to_string(), range.start.line, range.start.character));
            }
            _ => {}
        }
        cur = n.parent();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receiver_scan_handles_nbsp() {
        // NBSP and section sign are two bytes each. The scan must step over
        // the whole character, not `index + 1`, or the slice panics.
        let nbsp = "x\u{a0}Cust.Name";
        assert_eq!(qualifier_before(nbsp, nbsp.find("Name").unwrap()), "cust");
        let section = "x\u{a7}Cust.Name";
        assert_eq!(
            qualifier_before(section, section.find("Name").unwrap()),
            "cust"
        );
    }

    fn decl_loc(workspace: &Workspace, uri: &Url, position: Position) -> BindKey {
        super::decl_loc(workspace, uri, position).unwrap()
    }

    #[test]
    fn dangling_member_uses_the_symbols_of_the_parsed_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("app.json"),
            r#"{"id":"00000000-0000-0000-0000-000000000012","name":"Test","publisher":"Test","version":"1.0.0.0","preprocessorSymbols":["FEATURE"]}"#,
        )
        .unwrap();
        let path = directory.path().join("Caller.al");
        let uri = Url::from_file_path(&path).unwrap();
        // Both dots change, forcing the incremental parse across the directive.
        let source = r#"codeunit 50103 Caller
{
    procedure First()
    begin
        S.
    end;
    procedure Other()
    var
#if FEATURE
        Selected: Integer;
#else
        Selected: Text;
#endif
    begin
        Selected := 1;
        S.
    end;
    procedure Last() begin end;
}"#;
        let workspace = Workspace::new();
        workspace
            .file_index
            .add_file(path.clone(), source.to_owned());
        assert_eq!(
            &*workspace.file_index.preprocessor_symbols_for(&path),
            ["FEATURE"]
        );
        assert!(workspace.documents.preprocessor_symbols(&uri).is_empty());
        let check = |line| {
            let usage = Position {
                line: 14,
                character: 10,
            };
            let decl = Position { line, character: 8 };
            let locations = crate::queries::definition::definition(&workspace, &uri, usage)
                .unwrap()
                .unwrap();
            assert_eq!(locations.len(), 1);
            assert_eq!(locations[0].range.start, decl);
            assert_eq!(
                enclosing_declaration_name(&workspace, &uri, decl),
                Some((uri.to_string(), line, 8))
            );
        };
        check(9);
        // An open buffer with an empty symbol set overrides the indexed app.
        workspace
            .documents
            .open(uri.clone(), source.to_owned())
            .unwrap();
        check(11);
    }

    #[test]
    fn dangling_member_keeps_adjacent_locals_separate() {
        use crate::queries::{definition::definition, references::references, rename::rename};

        let uri = Url::parse("file:///test/adjacent.al").unwrap();
        let source = r#"codeunit 50103 Caller
{
    procedure Test()
    var
        S: Record Data;
        "Old Value": Integer;
    begin
        "Old Value" := 1;
        S."Old Value" := 2;
        S.
    end;
    procedure Other()
    var
        "Old Value": Integer;
        TakenHere: Integer;
    begin
        /*😀*/ "Old Value" := 5;
    end;
}"#;
        let workspace = Workspace::new();
        let range = |line, character| Range {
            start: Position { line, character },
            end: Position {
                line,
                character: character + 11,
            },
        };
        for text in [source.to_owned(), source.replace("S.\n", "S.Init();\n")] {
            workspace.documents.open(uri.clone(), text).unwrap();
            for [decl, usage] in [[range(5, 8), range(7, 8)], [range(13, 8), range(16, 15)]] {
                let locations = definition(&workspace, &uri, usage.start).unwrap().unwrap();
                assert_eq!(locations.len(), 1);
                assert_eq!(locations[0].range, decl);
                for cursor in [decl.start, usage.start] {
                    let refs = references(&workspace, &uri, cursor, true).unwrap();
                    assert_eq!(
                        refs.iter().map(|r| r.range).collect::<Vec<_>>(),
                        [decl, usage]
                    );
                    let change = rename(&workspace, &uri, cursor, "Fresh").unwrap().unwrap();
                    assert_eq!(change.changes.len(), 1);
                    let (file, edits) = &change.changes[0];
                    assert_eq!(file, &uri);
                    assert_eq!(
                        edits.iter().map(|e| e.range).collect::<Vec<_>>(),
                        [decl, usage]
                    );
                }
            }
            assert!(rename(&workspace, &uri, range(7, 8).start, "TakenHere")
                .unwrap()
                .is_some());
            assert!(matches!(
                rename(&workspace, &uri, range(16, 15).start, "TakenHere"),
                Err(crate::queries::rename::RenameError::Collision { .. })
            ));
        }
    }

    #[test]
    fn var_parameter_and_receiver_uses_share_one_binding() {
        let uri = Url::parse("file:///test/parameter_binding.al").unwrap();
        let source = r#"codeunit 50100 "Refs"
{
    procedure Process(var Staging: Record Customer)
    begin
        if Staging.FindSet() then
            Staging.Modify();
    end;
}"#;
        let workspace = Workspace::new();
        workspace
            .documents
            .open(uri.clone(), source.to_string())
            .unwrap();
        let declaration = decl_loc(
            &workspace,
            &uri,
            Position {
                line: 2,
                character: 26,
            },
        );
        let first_use = decl_loc(
            &workspace,
            &uri,
            Position {
                line: 4,
                character: 11,
            },
        );
        let second_use = decl_loc(
            &workspace,
            &uri,
            Position {
                line: 5,
                character: 12,
            },
        );

        assert_eq!(first_use, declaration);
        assert_eq!(second_use, declaration);
    }

    /// The memo must not merge two occurrences that only *look* alike: a
    /// parameter named after its own type binds to the parameter, the type
    /// reference binds to the table.
    // The Microsoft compiler accepts a value and a method sharing a name.
    // In particular, the bare read and the explicit zero-argument call have
    // the same arity and scope but must never share a cached declaration.
    fn check_call_binding(header: &str, local: &str, args: &str, parameters: &str) {
        use crate::queries::{code_lens, definition, hover, references, rename};
        let src = format!(
            r#"codeunit 50100 CheckOrder
{{
    procedure Check{header}
    {local}
    begin
        if Allowed then
            if Allowed /* 📦 */ ({args}) = 10 then
                Message('Yes');
    end;
    local procedure Allowed({parameters}): Integer begin exit(10); end;
    procedure ReadAmount(): Integer begin exit(Allowed({args})); end;
}}"#
        );
        let uri = Url::parse("file:///test/CheckOrder.al").unwrap();
        let ws = Workspace::new();
        crate::queries::transaction_lint::tests::open_and_index(&ws, &uri, &src);
        let at = |line: u32| Position {
            line,
            character: src
                .lines()
                .nth(line as usize)
                .unwrap()
                .find("Allowed")
                .unwrap() as u32
                + 1,
        };
        for (use_at, decl, expected) in [
            (5, if local.is_empty() { 2 } else { 3 }, "Allowed: Boolean"),
            (6, 9, "procedure Allowed("),
        ] {
            let pos = at(use_at);
            let locations = definition::definition(&ws, &uri, pos).unwrap().unwrap();
            assert_eq!(locations[0].range.start.line, decl, "{src}");
            let details = hover::hover_native(&ws, &uri, pos).unwrap().unwrap();
            assert!(details.contents.contains(expected), "{}", details.contents);
            let mut hits: Vec<_> = references::references(&ws, &uri, pos, true)
                .unwrap()
                .into_iter()
                .map(|r| r.range.start.line)
                .collect();
            hits.sort_unstable();
            let want = if use_at == 5 {
                vec![decl, 5]
            } else {
                vec![6, 9, 10]
            };
            assert_eq!(hits, want, "{src}");
            for start in [pos, at(decl)] {
                let edit = rename::rename(&ws, &uri, start, "CanPost")
                    .unwrap()
                    .unwrap();
                assert_eq!(edit.changes.len(), 1);
                let mut lines: Vec<_> = edit.changes[0]
                    .1
                    .iter()
                    .map(|e| e.range.start.line)
                    .collect();
                lines.sort_unstable();
                assert_eq!(lines, want, "{src}");
            }
        }
        let lenses = code_lens::code_lens(&ws, &uri).unwrap();
        assert!(lenses
            .iter()
            .any(|lens| lens.range.start.line == 9
                && lens.kind == code_lens::CodeLensKind::Reference(2)));
    }

    #[test]
    fn local_and_explicit_zero_argument_call_have_distinct_bindings() {
        check_call_binding("()", "var Allowed: Boolean;", "", "");
    }

    #[test]
    fn parameter_and_explicit_call_have_distinct_bindings() {
        check_call_binding("(Allowed: Boolean)", "", "10", "Amount: Integer");
    }

    #[test]
    fn named_return_and_explicit_call_have_distinct_bindings() {
        check_call_binding("() Allowed: Boolean;", "", "10", "Amount: Integer");
    }

    #[test]
    fn implicit_and_explicit_table_calls_bind_to_the_method_before_its_namesake_field() {
        let src = r#"table 50101 Example {
    fields { field(1; Ready; Boolean) {} }
    procedure Check()
    begin
        if Ready = 10 then
            if Ready() = 10 then
                Message('Yes');
    end;
    procedure Ready(): Integer begin exit(10); end;
}"#;
        let uri = Url::parse("file:///test/Example.al").unwrap();
        let ws = Workspace::new();
        crate::queries::transaction_lint::tests::open_and_index(&ws, &uri, src);
        let key = |line, character| decl_loc(&ws, &uri, Position { line, character });
        assert_eq!(key(4, 12), key(8, 15));
        assert_eq!(key(5, 16), key(8, 15));
        assert_ne!(key(1, 23), key(8, 15));
    }

    #[test]
    fn decl_loc_cache_keeps_same_spelled_declaration_and_type_apart() {
        let uri = Url::parse("file:///test/binder_cache.al").unwrap();
        let source = r#"codeunit 50100 "Cache"
{
    procedure Process(Customer: Record Customer)
    begin
        Customer.Get('10000');
    end;
}"#;
        let workspace = Workspace::new();
        workspace
            .documents
            .open(uri.clone(), source.to_string())
            .unwrap();
        let (text, tree) = al_source::parsing::get_or_parse(&workspace.documents, &uri).unwrap();

        let refs = al_syntax::find_variable_references(&tree, &text, "Customer");
        assert!(
            refs.len() >= 3,
            "expected parameter name, type name and usage: {refs:?}"
        );

        let mut cache = super::DeclLocCache::new();
        let mut file = crate::queries::definition::DefinitionSource::batch(&tree, &text);
        let cached: Vec<BindKey> = refs
            .iter()
            .map(|r| cache.bind_in(&workspace, &uri, &mut file, r).unwrap())
            .collect();
        let uncached: Vec<BindKey> = refs
            .iter()
            .map(|r| {
                let range: Range = al_syntax::ts_range_to_syntax(r, text.as_bytes()).into();
                super::decl_loc(&workspace, &uri, range.start).unwrap()
            })
            .collect();

        assert_eq!(
            cached, uncached,
            "memoized binder must agree with the uncached binder"
        );
    }

    #[test]
    fn batch_bindings_match_individual_queries_across_scopes_and_overloads() {
        let uri = Url::parse("file:///test/batch.al").unwrap();
        let source = r#"codeunit 50100 First
{
    procedure Post() begin end;
    procedure Post(Value: Integer) begin end;
    procedure "Über ""quote"""() begin end;
    procedure Check()
    var Value: Integer;
    begin
        Value := 1;
        Post();
        Post(Value);
        "Über ""quote"""();
    end;
}
codeunit 50101 Second
{
    procedure Post(Value: Integer) begin end;
    procedure Post(Value: Text) begin end;
    procedure Check(Value: Integer)
    var Target: Codeunit First;
    begin
        Target.Post();
        Target.Post(Value);
        Post(Value);
        Post(Value);
    end;
}"#;
        let workspace = Workspace::new();
        crate::queries::transaction_lint::tests::open_and_index(&workspace, &uri, source);
        let (text, tree) = al_source::parsing::get_or_parse(&workspace.documents, &uri).unwrap();
        let mut cache = super::DeclLocCache::new();
        let mut file = crate::queries::definition::DefinitionSource::batch(&tree, &text);
        for name in ["Value", "Post", "Über \"quote\"", "Target", "Check"] {
            let refs = al_syntax::find_variable_references(&tree, &text, name);
            assert!(refs.len() >= 2, "missing occurrences of {name}");
            for occurrence in &refs {
                let position: Range =
                    al_syntax::ts_range_to_syntax(occurrence, text.as_bytes()).into();
                let expected = decl_loc(&workspace, &uri, position.start);
                assert_eq!(
                    cache
                        .bind_in(&workspace, &uri, &mut file, occurrence)
                        .unwrap(),
                    expected,
                    "{name} at {:?}",
                    position.start,
                );
            }
        }
    }

    #[test]
    fn nested_columns_keep_their_names_distinct_from_each_source_table() {
        let workspace = Workspace::new();
        let report = Url::parse("file:///test/report.al").unwrap();
        let first = Url::parse("file:///test/header.al").unwrap();
        let second = Url::parse("file:///test/line.al").unwrap();
        use crate::queries::transaction_lint::tests::open_and_index;
        open_and_index(
            &workspace,
            &first,
            r#"namespace Demo;
table 50100 Header { fields { field(1; Amount; Decimal) {} } }"#,
        );
        open_and_index(
            &workspace,
            &second,
            r#"namespace Demo;
table 50101 Line { fields { field(1; Amount; Integer) {} } }"#,
        );
        let source = r#"report 50102 Breakdown
{
    dataset
    {
        dataitem(H; Demo.Header)
        {
            column(Amount; Amount) { }
            dataitem(L; Demo.Line)
            {
                column(LineAmount; /* source */ Amount) { }
            }
            column(HeaderAmount; Amount) { }
        }
    }
}"#;
        open_and_index(&workspace, &report, source);
        let (text, tree) = al_source::parsing::get_or_parse(&workspace.documents, &report).unwrap();
        let mut file = crate::queries::definition::DefinitionSource::batch(&tree, &text);
        let mut cache = super::DeclLocCache::new();
        let mut targets = Vec::new();
        for span in al_syntax::find_variable_references(&tree, &text, "Amount") {
            let range: crate::queries::Range =
                al_syntax::ts_range_to_syntax(&span, text.as_bytes()).into();
            let key = cache
                .bind_in(&workspace, &report, &mut file, &span)
                .unwrap();
            assert_eq!(key, decl_loc(&workspace, &report, range.start), "{span:?}");
            targets.push((span.start_byte, key.0));
        }
        targets.sort();
        assert_eq!(
            targets
                .iter()
                .map(|(_, url)| url.as_str())
                .collect::<Vec<_>>(),
            [
                report.as_str(),
                first.as_str(),
                second.as_str(),
                first.as_str()
            ]
        );
    }

    #[test]
    fn batch_field_bindings_are_object_local_and_respect_parameter_shadowing() {
        let uri = Url::parse("file:///test/implicit-fields.al").unwrap();
        let source = r#"table 50102 Items
{
    fields { field(1; "Qty. (Base)"; Decimal) { } field(2; Units; Integer) { } }
    procedure Update() begin Units := 3; "Qty. (Base)" := Units; end;
    procedure Shadow(Units: Integer) begin Units := 4; end;
}
table 50103 Orders
{
    fields { field(1; Units; Integer) { } }
    procedure Update() begin Units := 5; end;
}"#;
        let workspace = Workspace::new();
        crate::queries::transaction_lint::tests::open_and_index(&workspace, &uri, source);
        let (text, tree) = al_source::parsing::get_or_parse(&workspace.documents, &uri).unwrap();
        let mut cache = super::DeclLocCache::new();
        let mut file = crate::queries::definition::DefinitionSource::batch(&tree, &text);
        let mut uses = vec![];
        for name in ["Units", "Qty. (Base)"] {
            for span in al_syntax::find_variable_references(&tree, &text, name) {
                let range: Range = al_syntax::ts_range_to_syntax(&span, text.as_bytes()).into();
                let key = cache.bind_in(&workspace, &uri, &mut file, &span).unwrap();
                assert_eq!(
                    key,
                    decl_loc(&workspace, &uri, range.start),
                    "{name}: {range:?}"
                );
                if matches!(range.start.line, 3 | 4 | 9) {
                    uses.push((range.start.line, key.1));
                }
            }
        }
        assert!(uses.contains(&(3, 2)), "{uses:?}");
        assert!(uses.contains(&(4, 4)), "{uses:?}");
        assert!(uses.contains(&(9, 8)), "{uses:?}");
    }

    /// Repeated occurrences in the same scope resolve identically whether or
    /// not the memo is used.
    #[test]
    fn decl_loc_cache_matches_the_uncached_binder_for_repeated_uses() {
        let uri = Url::parse("file:///test/binder_repeat.al").unwrap();
        let source = r#"codeunit 50100 "Repeat"
{
    procedure Run()
    var
        Total: Integer;
    begin
        Total := 1;
        Total := Total + 1;
        Total := Total + Total;
    end;
}"#;
        let workspace = Workspace::new();
        workspace
            .documents
            .open(uri.clone(), source.to_string())
            .unwrap();
        let (text, tree) = al_source::parsing::get_or_parse(&workspace.documents, &uri).unwrap();

        let refs = al_syntax::find_variable_references(&tree, &text, "Total");
        let mut cache = super::DeclLocCache::new();
        let mut file = crate::queries::definition::DefinitionSource::batch(&tree, &text);
        for r in &refs {
            let range: Range = al_syntax::ts_range_to_syntax(r, text.as_bytes()).into();
            assert_eq!(
                cache.bind_in(&workspace, &uri, &mut file, r).unwrap(),
                super::decl_loc(&workspace, &uri, range.start).unwrap()
            );
        }
    }
}

#[cfg(test)]
mod navigation_tests;
