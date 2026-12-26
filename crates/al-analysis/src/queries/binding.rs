//! Canonical declaration resolution shared by symbol-aware queries.
//!
//! Several queries (`rename`, `references`) need to decide whether two textual
//! occurrences of a name bind to the *same* declaration. Go-to-definition alone
//! is unreliable for this: invoked on a declaration's own name it skips the
//! same-file declaration at the cursor and falls through to a usage (or an
//! unrelated same-named object). [`decl_loc`] papers over that by treating a
//! declaration-name cursor as its own canonical site and only deferring to
//! go-to-definition for genuine usages.

use std::collections::hash_map::Entry;

use al_syntax::IdentifierText;
use url::Url;

use super::Position;
use super::Range;
use al_workspace::{Workspace, WorkspaceStateError};

/// A location identity: `(uri_string, line, character)`. Two positions bind to
/// the same symbol iff their [`decl_loc`] values are equal.
pub(crate) type BindKey = (String, u32, u32);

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

/// A call with no unique overload cannot start a rename or reference search.
/// Retain the isolated location for other names (e.g. an unused enum value)
/// and for subscriber strings that the caller binds to their publisher.
pub(super) fn cursor_decl_loc(
    workspace: &Workspace,
    uri: &Url,
    pos: Position,
    node: tree_sitter::Node<'_>,
) -> Result<Option<BindKey>, WorkspaceStateError> {
    use al_syntax::binding::{is_call, is_member_access, is_name_node, outermost_name};
    let name = outermost_name(node);
    if is_name_node(name)
        && (is_member_access(name)
            || is_call(name)
            || crate::resolution::calls::is_recovered_call(name)
            || name
                .parent()
                .is_some_and(|parent| parent.kind() == "primary_expression"))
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
    Ok(super::definition::definition(workspace, uri, pos)?.and_then(first_location))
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
/// qualifier or type keyword, spelling, argument count) bind to the same
/// declaration when the overload is unambiguous. AL has no
/// shadowing inside a procedure body — so the binder only has to run once per
/// distinct group.
///
/// The *role* component (parent node kind + field name) keeps a declaration's
/// own name distinct from a usage that happens to be spelled the same, e.g.
/// `procedure Foo(Customer: Record Customer)`, where the parameter name and the
/// type name are both `Customer` in the same scope but bind differently.
#[derive(Default)]
pub(crate) struct DeclLocCache {
    entries: std::collections::HashMap<CacheKey, Option<BindKey>>,
}

/// URI, enclosing declaration, syntactic role, qualifier, name and call arity.
type CacheKey = (String, usize, String, String, String, Option<usize>);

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
            enclosing_declaration_start(node),
            node.map(occurrence_role).unwrap_or_default(),
            name.and_then(|name| crate::resolution::access_path::member_receiver(name, text))
                .map(IdentifierText::identifier_key)
                .or_else(|| {
                    super::definition::type_reference_subtype_keyword(node?, text.as_bytes())
                        .map(|keyword| keyword.to_ascii_lowercase())
                })
                .unwrap_or_else(|| qualifier_before(text, reference.start_byte)),
            text.get(reference.start_byte..reference.end_byte)
                .unwrap_or_default()
                .identifier_key(),
            name.and_then(crate::resolution::calls::argument_count),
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
    while let Some(current) = node {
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
    for child in header.named_children(&mut header_cursor) {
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
    let (text, tree) =
        al_source::parsing::get_or_parse(&workspace.documents, uri).or_else(|| {
            uri.to_file_path()
                .ok()
                .and_then(|path| workspace.file_index.get_cached_parse(&path))
                .map(|(text, tree)| (text.into(), tree))
        })?;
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
