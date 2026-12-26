//! Go-to-definition query.

use std::collections::HashMap;

use al_symbols::SymbolEntry;
use al_syntax::IdentifierText;
use url::Url;

use super::{Location, Position, Range};
use crate::resolution::calls::{argument_count, select_overload, Ambiguous, ProcedureLookup};
use crate::resolution::{self, ResolvedMemberKind};
use al_workspace::{Workspace, WorkspaceStateError};

pub fn definition(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Result<Option<Vec<Location>>, WorkspaceStateError> {
    // Open buffers are authoritative, but cross-workspace callers also resolve
    // positions in indexed files that have never been opened in the editor.
    let Some((text, tree)) =
        al_source::parsing::get_or_parse(&workspace.documents, uri).or_else(|| {
            uri.to_file_path()
                .ok()
                .and_then(|path| workspace.file_index.get_cached_parse(&path))
                .map(|(text, tree)| (text.into(), tree))
        })
    else {
        return Ok(None);
    };

    let Some(node) = al_syntax::find_node_at_position(&tree, &text, position.into()) else {
        return Ok(None);
    };
    let mut file = DefinitionSource::single(&tree, &text);
    definition_at(workspace, uri, &mut file, node, position)
}

/// The tree, declarations and scopes used by a definition lookup. A batch of
/// references belongs to one immutable file snapshot. Sharing its type resolver
/// and its per-object field and procedure indexes avoids walking every
/// member once per call site.
pub(super) struct DefinitionSource<'tree> {
    pub(super) tree: &'tree tree_sitter::Tree,
    pub(super) text: &'tree str,
    resolver: al_syntax::TypeResolver<'tree>,
    by_object: Option<HashMap<usize, ObjectBindings<'tree>>>,
}

type ProcedureNames<'tree> = HashMap<String, Vec<tree_sitter::Node<'tree>>>;

#[derive(Default)]
struct ObjectBindings<'tree> {
    procedures: Option<ProcedureNames<'tree>>,
    fields: Option<HashMap<String, Range>>,
}

impl<'tree> DefinitionSource<'tree> {
    fn single(tree: &'tree tree_sitter::Tree, text: &'tree str) -> Self {
        Self {
            tree,
            text,
            resolver: al_syntax::TypeResolver::new(tree, text),
            by_object: None,
        }
    }

    pub(super) fn batch(tree: &'tree tree_sitter::Tree, text: &'tree str) -> Self {
        Self {
            by_object: Some(Default::default()),
            ..Self::single(tree, text)
        }
    }

    fn local_field(&mut self, object: tree_sitter::Node<'tree>, target: &str) -> Option<Range> {
        let Some(scopes) = &mut self.by_object else {
            return resolution::find_field_under(self.text, object, target).map(|(_, range)| range);
        };
        scopes
            .entry(object.id())
            .or_default()
            .fields
            .get_or_insert_with(|| resolution::fields::field_ranges_under(self.text, object))
            .get(&target.identifier_key())
            .copied()
    }

    fn local_procedure(
        &mut self,
        target: &str,
        at: tree_sitter::Node<'tree>,
        arguments: Option<usize>,
    ) -> Result<Option<tree_sitter::Range>, Ambiguous> {
        let source = self.text.as_bytes();
        let Some(scopes) = &mut self.by_object else {
            return find_same_file_procedure_decl(self.tree, source, target, at, arguments);
        };
        let root = procedure_scope(self.tree, at);
        let members = scopes
            .entry(root.id())
            .or_default()
            .procedures
            .get_or_insert_with(|| {
                let mut names = ProcedureNames::default();
                visit_procedure_names(root, source, |key, name| {
                    names.entry(key.identifier_key()).or_default().push(name);
                });
                names
            });
        let candidates = members
            .get(&target.identifier_key())
            .into_iter()
            .flatten()
            .copied();
        Ok(select_overload(
            candidates,
            ProcedureLookup::Call(arguments),
            false,
            |name| name.parent(),
        )?
        .map(|name| name.range()))
    }
}

pub(super) fn definition_at<'tree>(
    workspace: &Workspace,
    uri: &Url,
    file: &mut DefinitionSource<'tree>,
    node: tree_sitter::Node<'tree>,
    position: Position,
) -> Result<Option<Vec<Location>>, WorkspaceStateError> {
    let tree = file.tree;
    let text = file.text;
    let source = text.as_bytes();
    let Some(clean_name) = super::node_clean_name(node, source) else {
        return Ok(None);
    };
    let clean_name = clean_name.as_str();
    if resolution::calls::is_recovered_call(node) {
        return Ok(None);
    }
    // A field's own name is its declaration even when another field,
    // variable or package object has the same spelling.
    if let Some(field) = resolution::field_header_at(text, node) {
        return Ok(Some(vec![Location {
            uri: uri.clone(),
            range: field.range,
        }]));
    }
    let arguments = argument_count(node);

    if let Some(access) = resolution::access_path::access_path_at_node(node, text, position) {
        if let Some(receiver) = resolution::resolve_expression_type(
            workspace,
            uri,
            text,
            tree,
            &access.receiver,
            position,
        )? {
            if let Some(member) = resolution::resolve_member_at(
                workspace,
                uri,
                &receiver,
                &access.member,
                ProcedureLookup::Call(arguments),
                Some(position.line),
            )? {
                match member.kind {
                    ResolvedMemberKind::Variable {
                        range: Some(range), ..
                    }
                    | ResolvedMemberKind::Procedure {
                        range: Some(range), ..
                    }
                    | ResolvedMemberKind::Field { range: Some(range) }
                    | ResolvedMemberKind::EnumValue { range: Some(range) } => {
                        return Ok(Some(vec![Location {
                            uri: member.uri.unwrap_or_else(|| uri.clone()),
                            range,
                        }]));
                    }
                    _ => {
                        if let Some(entry) = find_package_entry_for_type(
                            workspace,
                            &receiver.type_name,
                            receiver.type_subtype.as_deref(),
                        ) {
                            if let Some((file_uri, range)) = super::get_or_create_virtual_file(
                                workspace,
                                &entry,
                                Some(&access.member),
                            ) {
                                return Ok(Some(vec![Location {
                                    uri: file_uri,
                                    range,
                                }]));
                            }
                        }
                    }
                }
            }
            // The receiver is a known object and the member is not one of
            // its own. The name-only stages below would jump to any
            // same-named procedure in the workspace: `Cust.Refresh()` on a
            // record landed on a page extension's `Refresh`.
            if receiver.type_subtype.is_some() && is_object_type(&receiver.type_name) {
                return Ok(None);
            }
        }
    }

    // The most common object reference in AL is a variable's declared type —
    // `Record Customer`, `Page CustomerCard`, `Codeunit Foo`. The subtype token
    // (`Customer`) is a plain unquoted identifier, so the quoted/spaced checks
    // below miss it; detect the type-subtype position explicitly and carry the
    // leading type keyword so the object resolves kind-correctly.
    // `Codeunit::Foo` and `Database::Foo` carry it before the `::`.
    // An enum value's own name in its header is that value. The object-name
    // stage below would bind `value(15; "Bank Deposits")` to a page of the
    // same name.
    if let Some((name, _)) = enum_value_header_at(node) {
        return Ok(Some(vec![Location {
            uri: uri.clone(),
            range: al_syntax::ts_range_to_syntax(&name.range(), source).into(),
        }]));
    }

    let type_subtype_kw = type_reference_subtype_keyword(node, source)
        .or_else(|| object_scope_keyword(text, node.start_byte()));
    let looks_like_object_name = node.kind() == "quoted_identifier"
        || clean_name.contains(' ')
        || is_object_modifier_target(node)
        || type_subtype_kw.is_some();
    if looks_like_object_name {
        if let Some((obj_uri, range)) = resolution::resolve_workspace_object_definition_of_type(
            workspace,
            clean_name,
            type_subtype_kw.as_deref(),
        ) {
            return Ok(Some(vec![Location {
                uri: obj_uri,
                range,
            }]));
        }
        // A pseudo-enum the loader made from an Option field is no declared
        // object. A field or variable of that name is found further down.
        let pkg_entries = workspace.symbols.get_by_name(clean_name);
        if let Some(entry) = pkg_entries
            .into_iter()
            .find(|e| !e.kind.is_extension() && !e.synthetic)
        {
            if let Some((file_uri, range)) =
                super::get_or_create_virtual_file(workspace, &entry, None)
            {
                return Ok(Some(vec![Location {
                    uri: file_uri,
                    range,
                }]));
            }
        }
    }

    let resolver = &file.resolver;
    if let Some(decl) = resolver.resolve_type(clean_name, position.into()) {
        let def_range: Range = al_syntax::ts_range_to_syntax(&decl.range, text.as_bytes()).into();
        if def_range.start != position {
            return Ok(Some(vec![Location {
                uri: uri.clone(),
                range: def_range,
            }]));
        }
    }

    // A table's own procedures and triggers reach its fields through the
    // implicit `Rec`, so a bare name matching a field of the enclosing object
    // is that field. Without this the bare use resolved through the
    // last-resort same-name scan below, which lands on whichever occurrence
    // comes first in the file, so `rename` saw the bare use and the
    // declaration as two different symbols and left the bare use behind.
    // Locals and parameters shadow a field, which is why this sits below the
    // type resolver.
    if let Some(object) = enclosing_record_object(node) {
        if let Some(def_range) = file.local_field(object, clean_name) {
            if def_range.start != position {
                return Ok(Some(vec![Location {
                    uri: uri.clone(),
                    range: def_range,
                }]));
            }
        }
    }

    let Ok(local) = file.local_procedure(clean_name, node, arguments) else {
        return Ok(None);
    };
    if let Some(decl_range) = local {
        let def_range: Range = al_syntax::ts_range_to_syntax(&decl_range, source).into();
        if def_range.start != position {
            return Ok(Some(vec![Location {
                uri: uri.clone(),
                range: def_range,
            }]));
        }
    }

    let current_path = uri.to_file_path().ok();

    let object_owner = match current_path.as_deref() {
        Some(from) => workspace.file_index.object_path_near(clean_name, from),
        None => workspace.file_index.object_path(clean_name),
    };
    if let Some(file_path) = object_owner {
        let is_current = current_path.as_ref().is_some_and(|cp| *cp == file_path);
        if !is_current {
            // The declaration named `clean_name`, not the file's first
            // object: a file can declare a table and then a codeunit.
            if let Some(obj_info) = workspace
                .file_index
                .object_info_named(&file_path, clean_name, None)
            {
                if let Some(file_text_entry) = workspace.file_index.files.get(&file_path) {
                    if let Ok(file_uri) = Url::from_file_path(&file_path) {
                        return Ok(Some(vec![Location {
                            uri: file_uri,
                            range: al_syntax::ts_range_to_syntax(
                                &obj_info.range,
                                file_text_entry.value().as_bytes(),
                            )
                            .into(),
                        }]));
                    }
                }
            }
        }
    }

    if let Some(proc_entries) = workspace.file_index.lookup_procedures(clean_name) {
        for info in &proc_entries {
            if current_path.as_ref() == Some(&info.file) {
                continue;
            }
            if let Ok(file_uri) = Url::from_file_path(&info.file) {
                return Ok(Some(vec![Location {
                    uri: file_uri,
                    range: info.selection_range.into(),
                }]));
            }
        }
    }

    let symbols = workspace.symbols.get_by_name(clean_name);
    if let Some(entry) = symbols.into_iter().find(|e| !e.kind.is_extension()) {
        if let Some((file_uri, range)) = super::get_or_create_virtual_file(workspace, &entry, None)
        {
            return Ok(Some(vec![Location {
                uri: file_uri,
                range,
            }]));
        }
    }

    // Last-resort fallback: jump to the first *other* same-named reference in
    // this file. This sits BELOW the workspace-object/procedure/package stages
    // so it can never shadow a real object lookup, and it skips
    // any reference that contains the cursor — otherwise go-to-definition on an
    // identifier with no resolvable declaration would return the cursor's own
    // usage site.
    let refs = al_syntax::find_variable_references(tree, text, clean_name);
    for r in &refs {
        let def_range: Range = al_syntax::ts_range_to_syntax(r, text.as_bytes()).into();
        if range_contains(def_range, position) {
            continue;
        }
        return Ok(Some(vec![Location {
            uri: uri.clone(),
            range: def_range,
        }]));
    }

    Ok(None)
}

/// Whether `type_name` (`Record`, `Codeunit`, ...) is a type whose subtype
/// names an AL object with its own members.
pub(super) fn is_object_type(type_name: &str) -> bool {
    [
        "record",
        "codeunit",
        "page",
        "report",
        "query",
        "xmlport",
        "enum",
        "interface",
        "testpage",
        "testrequestpage",
    ]
    .iter()
    .any(|object_type| type_name.eq_ignore_ascii_case(object_type))
}

/// The `table` or `tableextension` declaration whose member body holds `node`,
/// when a bare name there means one of that object's own fields.
///
/// Returns `None` outside a member body (a field header names its own field,
/// and a property value is not an expression), inside a `type_reference` (the
/// subtype `Customer` in `Record Customer` is an object, not a field), and for
/// any object kind without an implicit `Rec`.
fn enclosing_record_object(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut in_member = false;
    let mut current = Some(node);
    while let Some(n) = current {
        match n.kind() {
            "type_reference" => return None,
            "procedure_declaration" | "trigger_declaration" | "event_procedure_declaration" => {
                in_member = true;
            }
            "object_declaration" => {
                if !in_member {
                    return None;
                }
                let kind = n.child_by_field_name("kind")?.kind();
                return matches!(kind, "kw_table" | "kw_tableextension").then_some(n);
            }
            _ => {}
        }
        current = n.parent();
    }
    None
}

/// The name node of the enum value whose header holds `node`, with the
/// enclosing enum or enum extension declaration.
pub(super) fn enum_value_header_at(
    node: tree_sitter::Node<'_>,
) -> Option<(tree_sitter::Node<'_>, tree_sitter::Node<'_>)> {
    let value = ancestor_of_kind(node, "enum_value_declaration")?;
    let name = value.child_by_field_name("name")?;
    if node.start_byte() < name.start_byte() || name.end_byte() < node.end_byte() {
        return None;
    }
    Some((name, ancestor_of_kind(value, "object_declaration")?))
}

fn ancestor_of_kind<'tree>(
    node: tree_sitter::Node<'tree>,
    kind: &str,
) -> Option<tree_sitter::Node<'tree>> {
    let mut current = node.parent();
    while let Some(n) = current {
        if n.kind() == kind {
            return Some(n);
        }
        current = n.parent();
    }
    None
}

/// True when `position` falls inside `range` (inclusive of start, exclusive of
/// end on the same line; multi-line ranges compare by line then column).
fn range_contains(range: Range, position: Position) -> bool {
    let after_start =
        (position.line, position.character) >= (range.start.line, range.start.character);
    let before_end = (position.line, position.character) < (range.end.line, range.end.character);
    after_start && before_end
}

/// The object type before `::` of an object name that starts at `byte`:
/// `Codeunit` in `Codeunit::Foo`, `Record` in `Database::Foo`.
fn object_scope_keyword(text: &str, byte: usize) -> Option<String> {
    if !text.get(..byte)?.trim_end().ends_with("::") {
        return None;
    }
    let scope = super::binding::qualifier_before(text, byte);
    if scope.eq_ignore_ascii_case("database") {
        return Some("Record".to_string());
    }
    is_object_type(&scope).then_some(scope)
}

/// If `node` is the subtype identifier of a `type_reference` (e.g. `Customer`
/// in `Record Customer`), return the leading AL type keyword (`Record`). Used
/// to resolve a variable's declared-type reference to its object definition,
/// kind-correctly.
pub(super) fn type_reference_subtype_keyword(
    node: tree_sitter::Node,
    source: &[u8],
) -> Option<String> {
    // The subtype token nests a few levels below the `type_reference`
    // (`identifier` → `name` → `name_or_keyword` → … → `type_reference`), so
    // walk up to the enclosing type_reference rather than checking only the
    // immediate parent. Stop before crossing out of the declaration.
    let mut type_ref = None;
    let mut cur = node.parent();
    while let Some(n) = cur {
        match n.kind() {
            "type_reference" => {
                type_ref = Some(n);
                break;
            }
            "begin_end_block" | "statement_list" | "object_body" | "procedure_declaration" => {
                break;
            }
            _ => {}
        }
        cur = n.parent();
    }
    let type_ref = type_ref?;
    // The leading child is the type keyword (`kw_record`, `kw_page`, …). The
    // cursor node is a subtype only if it starts after that keyword ends.
    let kw_node = type_ref.child(0)?;
    if node.start_byte() < kw_node.end_byte() {
        return None;
    }
    let kw = kw_node.utf8_text(source).ok()?.trim().to_string();
    if kw.is_empty() {
        return None;
    }
    Some(kw)
}

pub(super) fn find_same_file_procedure_decl<'tree>(
    tree: &'tree tree_sitter::Tree,
    source: &[u8],
    target: &str,
    at: tree_sitter::Node<'tree>,
    arguments: Option<usize>,
) -> Result<Option<tree_sitter::Range>, Ambiguous> {
    Ok(select_overload(
        procedure_names_in_scope(tree, source, target, at).into_iter(),
        ProcedureLookup::Call(arguments),
        false,
        |name| name.parent(),
    )?
    .map(|name| name.range()))
}

pub(super) fn procedure_names_in_scope<'tree>(
    tree: &'tree tree_sitter::Tree,
    source: &[u8],
    target: &str,
    at: tree_sitter::Node<'tree>,
) -> Vec<tree_sitter::Node<'tree>> {
    let mut named = Vec::new();
    visit_procedure_names(procedure_scope(tree, at), source, |value, name| {
        if value.is_identifier(target) {
            named.push(name);
        }
    });
    named
}

fn procedure_scope<'tree>(
    tree: &'tree tree_sitter::Tree,
    at: tree_sitter::Node<'tree>,
) -> tree_sitter::Node<'tree> {
    // A source file may declare several objects. Only the enclosing one
    // contributes overloads to a bare call.
    al_syntax::find_ancestor(at, |n| n.kind() == "object_declaration")
        .unwrap_or_else(|| tree.root_node())
}

fn visit_procedure_names<'tree>(
    root: tree_sitter::Node<'tree>,
    source: &[u8],
    mut visit: impl FnMut(&str, tree_sitter::Node<'tree>),
) {
    al_syntax::traversal::walk_with_ancestors(root, |node, _| {
        match node.kind() {
            "procedure_declaration" | "trigger_declaration" | "event_procedure_declaration" => {
                if let Some(name) = node.child_by_field_name("name") {
                    if let Some(value) = al_syntax::node_text_clean(name, source) {
                        visit(&value, name);
                    }
                }
            }
            "begin_end_block" | "parameter_list" => return false,
            _ => {}
        }
        true
    });
}

/// True when `node` is the target of an `extends`/`implements` clause, e.g. the
/// `Customer` in `tableextension … extends Customer`. That target is an object
/// reference, so it must resolve to the object — not to a same-file identifier
/// match such as the `Customer` segment of a `using …;` line.
fn is_object_modifier_target(node: tree_sitter::Node) -> bool {
    let mut cur = node.parent();
    while let Some(n) = cur {
        match n.kind() {
            "object_modifier" | "implements_clause" => return true,
            // Reached the object body — we're past the header, so not a target.
            "object_body" => return false,
            _ => {}
        }
        cur = n.parent();
    }
    false
}

fn find_package_entry_for_type(
    workspace: &Workspace,
    type_name: &str,
    subtype: Option<&str>,
) -> Option<std::sync::Arc<SymbolEntry>> {
    let obj_name = subtype.or({
        if al_syntax::language_data::object_type_by_keyword(type_name).is_none() {
            Some(type_name)
        } else {
            None
        }
    })?;
    workspace
        .symbols
        .get_by_name(obj_name)
        .into_iter()
        .find(|e| !e.kind.is_extension())
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_symbols::{ObjectKind, SymbolEntry};
    use al_workspace::Workspace;

    fn definition(workspace: &Workspace, uri: &Url, position: Position) -> Option<Vec<Location>> {
        super::definition(workspace, uri, position).unwrap()
    }

    fn test_uri() -> Url {
        Url::parse("file:///test/src/Test.al").unwrap()
    }

    fn open_doc(ws: &Workspace, uri: &Url, al_code: &str) {
        ws.documents.open(uri.clone(), al_code.to_string()).unwrap();
    }

    fn make_entry(kind: ObjectKind, id: i32, name: &str) -> SymbolEntry {
        SymbolEntry {
            kind,
            id,
            name: name.to_string(),
            package: "TestPkg".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn unknown_identifier_returns_none() {
        let ws = Workspace::new();
        let uri = test_uri();
        open_doc(
            &ws,
            &uri,
            r#"codeunit 50100 "Test"
{
    procedure Foo()
    begin
        UnknownThing := 1;
    end;
}"#,
        );
        let pos = Position {
            line: 4,
            character: 8,
        };
        let result = definition(&ws, &uri, pos);
        assert!(result.is_none(), "unknown identifier should return None");
    }

    #[test]
    fn local_variable_resolved_by_type_resolver() {
        let ws = Workspace::new();
        let uri = test_uri();
        open_doc(
            &ws,
            &uri,
            r#"codeunit 50100 "Test"
{
    procedure Foo()
    var
        MyVar: Integer;
    begin
        MyVar := 42;
    end;
}"#,
        );
        let pos = Position {
            line: 6,
            character: 8,
        };
        let result = definition(&ws, &uri, pos);
        assert!(result.is_some(), "should resolve local variable");
        let locs = result.unwrap();
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].uri, uri);
        assert!(
            locs[0].range.start.line <= 4,
            "should point to declaration, got line {}",
            locs[0].range.start.line
        );
    }

    #[test]
    fn definition_returns_none_for_empty_workspace() {
        let ws = Workspace::new();
        let uri = test_uri();
        let pos = Position {
            line: 0,
            character: 0,
        };
        let result = definition(&ws, &uri, pos);
        assert!(result.is_none(), "empty workspace should return None");
    }

    #[test]
    fn symbol_index_hit_for_known_object() {
        let ws = Workspace::new();
        let uri = test_uri();

        ws.symbols
            .add_entries(&[make_entry(ObjectKind::Table, 18, "Customer")]);

        open_doc(
            &ws,
            &uri,
            r#"codeunit 50100 "Test"
{
    procedure Foo()
    var
        Cust: Record "Customer";
    begin
    end;
}"#,
        );
        let pos = Position {
            line: 4,
            character: 24,
        };
        let result = definition(&ws, &uri, pos);
        assert!(result.is_some(), "known package object should return Some");
    }

    #[test]
    fn file_index_hit_for_workspace_object() {
        let ws = Workspace::new();
        let uri = test_uri();

        let table_path = std::path::PathBuf::from("/test/src/MyTable.al");
        ws.file_index.add_file(
            table_path.clone(),
            r#"table 50100 "My Table"
{
    fields
    {
        field(1; "No."; Code[20]) { }
    }
}"#
            .to_string(),
        );

        open_doc(
            &ws,
            &uri,
            r#"codeunit 50100 "Test"
{
    procedure Foo()
    var
        Rec: Record "My Table";
    begin
    end;
}"#,
        );
        let pos = Position {
            line: 4,
            character: 24,
        };
        let result = definition(&ws, &uri, pos);
        assert!(
            result.is_some(),
            "workspace object should be found via file index"
        );
        let locs = result.unwrap();
        assert_eq!(locs[0].uri, Url::from_file_path(&table_path).unwrap());
    }

    /// The table is the second object of its file. The typed scan read only
    /// each file's first object and missed it, and the name-only fallback
    /// then answered with the first object's range, the codeunit's.
    #[test]
    fn a_record_type_resolves_to_a_table_declared_second_in_its_file() {
        let ws = Workspace::new();
        let uri = test_uri();
        let table_path = std::path::PathBuf::from("/test/src/MyTable.al");
        ws.file_index.add_file(
            table_path.clone(),
            "codeunit 50110 \"My Table Mgt\"\n{\n}\n\ntable 50100 \"My Table\"\n{\n    fields\n    {\n        field(1; \"No.\"; Code[20]) { }\n    }\n}\n"
                .to_string(),
        );
        open_doc(
            &ws,
            &uri,
            r#"codeunit 50101 "Test"
{
    procedure Foo()
    var
        Rec: Record "My Table";
    begin
    end;
}"#,
        );
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 24,
            },
        )
        .expect("the workspace table resolves");
        assert_eq!(locs[0].uri, Url::from_file_path(&table_path).unwrap());
        assert_eq!(locs[0].range.start.line, 4, "the table's declaration");
    }

    /// A quoted object name with no type keyword goes through the name-only
    /// resolver, which answered with the file's first object.
    #[test]
    fn a_quoted_object_name_resolves_to_its_own_declaration_in_a_multi_object_file() {
        let ws = Workspace::new();
        let uri = test_uri();
        let path = std::path::PathBuf::from("/test/src/Posting.al");
        ws.file_index.add_file(
            path.clone(),
            "table 50200 \"Posting Buffer\"\n{\n}\n\ncodeunit 50110 \"Posting Mgt\"\n{\n}\n"
                .to_string(),
        );
        open_doc(
            &ws,
            &uri,
            "codeunit 50101 \"Test\"\n{\n    procedure Foo()\n    begin\n        Codeunit.Run(Codeunit::\"Posting Mgt\");\n    end;\n}\n",
        );
        // Line 4: `        Codeunit.Run(Codeunit::"Posting Mgt");`, the name at 31.
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 33,
            },
        )
        .expect("the workspace codeunit resolves");
        assert_eq!(locs[0].uri, Url::from_file_path(&path).unwrap());
        assert_eq!(locs[0].range.start.line, 4, "the codeunit's declaration");
    }

    /// A bare object name reaches the file-index owner lookup, which placed
    /// the location on the file's first object.
    #[test]
    fn a_bare_object_name_resolves_to_its_own_declaration_in_a_multi_object_file() {
        let ws = Workspace::new();
        let uri = test_uri();
        let path = std::path::PathBuf::from("/test/src/Posting.al");
        ws.file_index.add_file(
            path.clone(),
            "table 50200 PostingBuffer\n{\n}\n\ncodeunit 50110 PostingMgt\n{\n}\n".to_string(),
        );
        open_doc(
            &ws,
            &uri,
            "codeunit 50101 \"Test\"\n{\n    procedure Foo()\n    begin\n        Codeunit.Run(Codeunit::PostingMgt);\n    end;\n}\n",
        );
        // Line 4: `        Codeunit.Run(Codeunit::PostingMgt);`, the name at 31.
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 33,
            },
        )
        .expect("the workspace codeunit resolves");
        assert_eq!(locs[0].uri, Url::from_file_path(&path).unwrap());
        assert_eq!(locs[0].range.start.line, 4, "the codeunit's declaration");
    }

    #[test]
    fn unquoted_record_type_resolves_to_table_not_page_or_self() {
        // `c: Record Customer` — the subtype is an unquoted single word, and a
        // same-named page is indexed last. Go-to-definition must resolve to the
        // table regardless of where in the token the cursor sits, and must
        // never return the cursor's own usage.
        let ws = Workspace::new();
        let table_path = std::path::PathBuf::from("/ws/Customer.Table.al");
        let page_path = std::path::PathBuf::from("/ws/Customer.Page.al");
        ws.file_index.add_file(
            table_path.clone(),
            "table 50100 Customer\n{\n    fields\n    {\n        field(1; \"No.\"; Code[20]) { }\n    }\n}\n".to_string(),
        );
        // Page added AFTER the table, so the name-only index would return the page.
        ws.file_index.add_file(
            page_path.clone(),
            "page 50100 Customer\n{\n    layout { }\n}\n".to_string(),
        );

        let uri = Url::parse("file:///ws/Consumer.al").unwrap();
        open_doc(
            &ws,
            &uri,
            "codeunit 50101 Consumer\n{\n    procedure Foo()\n    var\n        c: Record Customer;\n    begin\n        c.Init();\n    end;\n}\n",
        );

        let table_uri = Url::from_file_path(&table_path).unwrap();
        // Line 4: "        c: Record Customer;" → `Customer` at columns 18..26.
        for col in [18u32, 22u32] {
            let pos = Position {
                line: 4,
                character: col,
            };
            let locs = definition(&ws, &uri, pos)
                .unwrap_or_else(|| panic!("expected a definition at column {col}"));
            assert_eq!(locs.len(), 1, "one location at column {col}");
            assert_eq!(
                locs[0].uri, table_uri,
                "column {col} must resolve to the TABLE, not the page or the cursor's own usage"
            );
        }
    }

    /// A field a workspace table extension adds to a package table: the
    /// composed package members carry no location, so this landed on the
    /// package outline of the base table.
    #[test]
    fn a_field_from_a_workspace_table_extension_resolves_to_the_extension() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            package: "Base Application".to_string(),
            fields: vec![al_symbols::FieldSymbol {
                id: 1,
                name: "No.".to_string(),
                type_name: "Code[20]".to_string(),
                properties: Vec::new(),
            }],
            ..Default::default()
        }]);
        let extension = std::path::PathBuf::from("/ws/CustExt.TableExt.al");
        ws.file_index.add_file(
            extension.clone(),
            r#"tableextension 50100 "Cust Ext" extends Customer
{
    fields
    {
        field(50100; "Loyalty Tier"; Code[10]) { }
    }
}
"#
            .to_string(),
        );
        let uri = Url::parse("file:///ws/Loyalty.Codeunit.al").unwrap();
        open_doc(
            &ws,
            &uri,
            r#"codeunit 50101 Loyalty
{
    procedure SetTier(var Cust: Record Customer)
    begin
        Cust."Loyalty Tier" := 'GOLD';
    end;
}
"#,
        );

        // Line 4 is `        Cust."Loyalty Tier" := 'GOLD';`.
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 16,
            },
        )
        .expect("the extension field must resolve");
        assert_eq!(
            locs[0].uri,
            Url::from_file_path(&extension).unwrap(),
            "{locs:?}"
        );
        assert_eq!(locs[0].range.start.line, 4, "{locs:?}");
    }

    /// A record's member that the table does not have is not any same-named
    /// procedure elsewhere: `Cust.Refresh()` used to land on a page
    /// extension's `Refresh`.
    #[test]
    fn an_unknown_member_of_a_resolved_record_does_not_jump_by_name() {
        let ws = Workspace::new();
        let page_extension = std::path::PathBuf::from("/ws/CustCard.PageExt.al");
        ws.file_index.add_file(
            page_extension.clone(),
            r#"pageextension 50102 "Cust Card Ext" extends Customer
{
    procedure Refresh()
    begin
    end;
}
"#
            .to_string(),
        );
        let uri = Url::parse("file:///ws/Uses.Codeunit.al").unwrap();
        open_doc(
            &ws,
            &uri,
            r#"codeunit 50101 Uses
{
    procedure Run(var Cust: Record Customer)
    begin
        Cust.Refresh();
    end;
}
"#,
        );

        // Line 4 is `        Cust.Refresh();`.
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 14,
            },
        )
        .unwrap_or_default();
        let page_uri = Url::from_file_path(&page_extension).unwrap();
        assert!(
            locs.iter().all(|location| location.uri != page_uri),
            "{locs:?}"
        );
    }

    /// A bare field name inside the table's own procedure is an implicit `Rec`
    /// access, so it resolves to the field declaration. A local of the same
    /// name shadows the field, and the subtype of a `Record` type reference is
    /// still an object.
    #[test]
    fn a_bare_field_name_in_a_tables_own_procedure_resolves_to_the_field() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///ws/Shipment.Table.al").unwrap();
        open_doc(
            &ws,
            &uri,
            r#"table 50100 "Shipment"
{
    procedure Stamp()
    var
        Amount: Decimal;
    begin
        "Posting Date" := Today();
        Amount := 0;
    end;

    fields
    {
        field(1; "Posting Date"; Date) { }
        field(2; Amount; Decimal) { }
    }
}
"#,
        );

        // Line 6 is `        "Posting Date" := Today();`.
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 6,
                character: 14,
            },
        )
        .expect("a bare field use must resolve");
        assert_eq!(locs[0].uri, uri);
        assert_eq!(
            locs[0].range.start.line, 12,
            "must land on the field declaration, not on another use: {locs:?}"
        );

        // Line 7 is `        Amount := 0;`, and `Amount` is a local here.
        let locs = definition(
            &ws,
            &uri,
            Position {
                line: 7,
                character: 10,
            },
        )
        .expect("the local must resolve");
        assert_eq!(
            locs[0].range.start.line, 4,
            "a local shadows the field of the same name: {locs:?}"
        );
    }

    #[test]
    fn procedure_reverse_index_hit() {
        let ws = Workspace::new();
        let uri = test_uri();

        let cu_path = std::path::PathBuf::from("/test/src/Helper.al");
        ws.file_index.add_file(
            cu_path.clone(),
            r#"codeunit 50101 "Helper"
{
    procedure DoSomething()
    begin
    end;
}"#
            .to_string(),
        );

        open_doc(
            &ws,
            &uri,
            r#"codeunit 50100 "Test"
{
    procedure Foo()
    begin
        DoSomething();
    end;
}"#,
        );
        let pos = Position {
            line: 4,
            character: 8,
        };
        let result = definition(&ws, &uri, pos);
        assert!(
            result.is_some(),
            "cross-file procedure should be found via reverse index"
        );
        let locs = result.unwrap();
        assert_eq!(locs[0].uri, Url::from_file_path(&cu_path).unwrap());
    }

    #[test]
    fn find_package_entry_skips_extensions() {
        let ws = Workspace::new();
        let mut ext = make_entry(ObjectKind::TableExtension, 50100, "Customer");
        ext.extends = Some("Customer".to_string());
        let base = make_entry(ObjectKind::Table, 18, "Customer");
        ws.symbols.add_entries(&[ext, base]);

        let result = find_package_entry_for_type(&ws, "Record", Some("Customer"));
        assert!(result.is_some());
        assert_eq!(
            result.unwrap().kind,
            ObjectKind::Table,
            "should prefer base object over extension"
        );
    }

    #[test]
    fn find_package_entry_returns_none_for_unknown() {
        let ws = Workspace::new();
        let result = find_package_entry_for_type(&ws, "Record", Some("Nonexistent"));
        assert!(result.is_none());
    }

    use crate::queries::Position;

    fn open(ws: &Workspace, src: &str) -> Url {
        let uri = Url::parse("file:///tmp/def-test.al").unwrap();
        ws.documents.open(uri.clone(), src.to_string()).unwrap();
        uri
    }

    #[test]
    fn definition_jumps_to_forward_declared_procedure() {
        let src = "codeunit 50100 \"Test\"\n{\n    procedure Caller()\n    begin\n        Add(1, 2);\n    end;\n\n    procedure Add(A: Integer; B: Integer): Integer\n    begin\n        exit(A + B);\n    end;\n}\n";
        let ws = Workspace::new();
        let uri = open(&ws, src);
        let result = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 8,
            },
        )
        .expect("definition should resolve");
        let loc = result.first().expect("at least one location");
        assert_eq!(
            loc.range.start.line, 7,
            "expected declaration on line 7, got {:?}",
            loc.range
        );
    }

    #[test]
    fn definition_does_not_return_callsite_for_known_procedure() {
        let src = "codeunit 50100 \"Test\"\n{\n    procedure Caller()\n    begin\n        Helper();\n    end;\n\n    procedure Helper()\n    begin\n    end;\n}\n";
        let ws = Workspace::new();
        let uri = open(&ws, src);
        let result = definition(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 8,
            },
        )
        .expect("definition should resolve");
        let loc = &result[0];
        assert_ne!(loc.range.start.line, 4);
        assert_eq!(loc.range.start.line, 7);
    }

    #[test]
    fn find_package_entry_uses_type_name_when_not_record() {
        let ws = Workspace::new();
        ws.symbols
            .add_entries(&[make_entry(ObjectKind::Codeunit, 50100, "MyHelper")]);

        let result = find_package_entry_for_type(&ws, "MyHelper", None);
        assert!(result.is_some());
        assert_eq!(result.unwrap().name, "MyHelper");
    }
}
