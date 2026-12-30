//! An explicit source set, with the same declaration identity as Find References.
use super::{visit_occurrences, BoundOccurrence, Location, Position, SearchScope, Workspace};
use crate::queries::{
    call_context::argument_expressions,
    impact::{use_of, ImpactType},
};
use crate::resolution::{
    access_path::member_receiver,
    workspace_objects::{declared_object, unique_table_field},
};
use al_syntax::{
    binding::{ancestors, field_argument, outermost_name, section_source, table_name},
    IdentifierText,
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tree_sitter::Node;
use url::Url;

#[derive(Serialize)]
pub struct Journey {
    pub table: String,
    pub field: String,
    pub sites: Vec<Site>,
    pub dynamic_lookups: Vec<Lookup>,
    pub limits: &'static str,
}

/// File-wide leads, deliberately separate from references to the selected field.
#[derive(Serialize)]
pub struct Lookup {
    pub file: PathBuf,
    pub line: u32,
    pub column: u32,
}

#[derive(Serialize)]
pub struct Site {
    pub file: PathBuf,
    pub line: u32,
    pub column: u32,
    pub object: String,
    pub procedure: Option<String>,
    pub subscriber: bool,
    pub kind: &'static str,
}

const SELECT: &str = "Select the name of a declared table field (1-based line and UTF-16 column)";

/// The first file holds the declaration. Only explicitly supplied files are indexed.
pub fn field_journey(
    file: &Path,
    line: u32,
    column: u32,
    others: &[PathBuf],
) -> Result<Journey, String> {
    let position = Position {
        line: line.checked_sub(1).ok_or(SELECT)?,
        character: column.checked_sub(1).ok_or(SELECT)?,
    };
    let ws = Workspace::new();
    let mut files = BTreeMap::new();
    let mut selected = None;
    for path in std::iter::once(file).chain(others.iter().map(PathBuf::as_path)) {
        let path = path
            .canonicalize()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let uri = Url::from_file_path(&path).map_err(|_| "Invalid file path")?;
        if files.contains_key(&uri) {
            continue;
        }
        let source = al_source::file_index::read_source(&path)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Missing {}", path.display()))?;
        let text = source.text.trim_start_matches('\u{feff}');
        ws.documents
            .open(uri.clone(), text.to_owned())
            .map_err(|e| e.to_string())?;
        al_workspace::on_document_change(&ws, &uri, text);
        selected.get_or_insert_with(|| uri.clone());
        // Match on_document_change's index key. A canonical Windows path can
        // have a verbatim prefix that the file URL does not retain.
        let indexed_path = uri.to_file_path().map_err(|_| "Invalid file path")?;
        files.insert(uri, indexed_path);
    }
    let uri = selected.as_ref().ok_or(SELECT)?;
    let (text, tree) = al_source::parsing::get_or_parse(&ws.documents, uri).ok_or(SELECT)?;
    let node = al_syntax::find_node_at_position(&tree, &text, position.into()).ok_or(SELECT)?;
    let (object, field, start) = selected_field(&text, node, position).ok_or(SELECT)?;
    let table = unique_table(&ws, uri, &text, object, &field)?;
    let mut sites = Vec::new();
    visit_field_sites(&ws, uri, start, None, |site| {
        if let Some(row) = describe(&ws, &site, &files[site.uri]) {
            sites.push(row);
        }
    })?;
    sites.sort_by(|a, b| (&a.file, a.line, a.column).cmp(&(&b.file, b.line, b.column)));
    let mut dynamic_lookups = Vec::new();
    for (uri, path) in files {
        let (text, tree) =
            al_source::parsing::get_or_parse(&ws.documents, &uri).ok_or("Missing source")?;
        let resolver = al_syntax::TypeResolver::new(&tree, &text);
        al_syntax::walk_tree(tree.root_node(), &mut |node| {
            if let Some(pos) = record_ref_lookup(node, text.as_bytes(), &resolver) {
                dynamic_lookups.push(Lookup {
                    file: path.clone(),
                    line: pos.line + 1,
                    column: pos.character + 1,
                });
            }
        });
    }
    Ok(Journey {
        table,
        field,
        sites,
        dynamic_lookups,
        limits: "Static sites in supplied files only. RecordRef.Field lookups are file-wide leads with unknown targets. Unresolved references are omitted. Subscriber attributes do not prove execution or order.",
    })
}

/// None leaves interface navigation in charge. A selected field owns the
/// request even when its declaration is ambiguous or it has no direct writes.
pub(crate) fn field_writers(
    ws: &Workspace,
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    node: Node<'_>,
    position: Position,
) -> Option<Vec<Location>> {
    use al_syntax::binding::{is_member_access, is_reference_name};

    let (start, declaration) =
        if let Some((object, field, start)) = selected_field(text, node, position) {
            if unique_table(ws, uri, text, object, &field).is_err() {
                return Some(Vec::new());
            }
            (start, None)
        } else {
            let name = outermost_name(node);
            let bytes = text.as_bytes();
            if !is_reference_name(node, bytes)
                || !(is_member_access(name)
                    || field_argument(name, bytes).is_some()
                    || member_receiver(name, text).is_some())
            {
                return None;
            }
            let range: crate::queries::Range =
                al_syntax::ts_range_to_syntax(&name.range(), bytes).into();
            if position.line != range.start.line
                || position.character < range.start.character
                || position.character >= range.end.character
                || name.parent().is_some_and(|n| {
                    matches!(
                        n.kind(),
                        "member_call_suffix" | "scope_suffix" | "scope_call_suffix"
                    )
                })
            {
                return Some(Vec::new());
            }
            let Some(target) = record_field(ws, uri, text, tree, node, range.start) else {
                return Some(Vec::new());
            };
            (range.start, Some(target))
        };
    let mut writers = Vec::new();
    let mut found_selection = declaration.is_none();
    let result = visit_field_sites(ws, uri, start, declaration.as_ref(), |site| {
        let Some((_, _, kind)) = classified_site(ws, &site) else {
            return;
        };
        // Apply the same scope and dataitem checks to the selected use as
        // to the writers, including when the cursor is on a read.
        found_selection |= site.uri == uri && site.range.start == start;
        if matches!(kind, "assignment" | "validate" | "modifyAll") {
            writers.push(Location {
                uri: site.uri.clone(),
                range: site.range,
            });
        }
    });
    Some(if result.is_ok() && found_selection {
        writers
    } else {
        Vec::new()
    })
}

/// Resolve the receiver before starting a workspace search. Definition's
/// general name fallback can otherwise turn Missing.Code inside a table
/// into a reference to that table's own Code field.
fn record_field(
    ws: &Workspace,
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    node: Node<'_>,
    start: Position,
) -> Option<Location> {
    use crate::resolution::{
        access_target, members::MemberAccess, AccessTarget, ResolvedMemberKind,
    };
    let resolver = al_syntax::TypeResolver::new(tree, text);
    let AccessTarget::Member {
        receiver,
        name,
        via,
    } = access_target(ws, uri, text, tree, &resolver, node, start).ok()??
    else {
        return None;
    };
    if !receiver.type_name.is_identifier("Record") || receiver.type_subtype.is_none() {
        return None;
    }
    // An unresolved explicit call can fall through to a page's implicit
    // record. Its argument does not prove a field on that record.
    if matches!(via, MemberAccess::ScopedField(_))
        && field_argument(outermost_name(node), text.as_bytes())
            .and_then(|arg| arg.receiver_text(text.as_bytes()))
            .is_some()
    {
        return None;
    }
    let member = via.resolve(ws, uri, &receiver, &name, None, start).ok()??;
    let ResolvedMemberKind::Field { range: Some(range) } = member.kind else {
        return None;
    };
    let uri = member.uri.unwrap_or_else(|| uri.clone());
    let (source, parsed) = crate::queries::binding::binding_source(ws, &uri)?;
    let declaration = al_syntax::find_node_at_position(&parsed, &source, range.start.into())?;
    let (object, field, pos) = selected_field(&source, declaration, range.start)?;
    if pos != range.start || !field.is_identifier(&name) {
        return None;
    }
    unique_table(ws, &uri, &source, object, &field).ok()?;
    Some(Location { uri, range })
}

fn visit_field_sites(
    ws: &Workspace,
    uri: &Url,
    start: Position,
    declaration: Option<&Location>,
    mut emit: impl FnMut(BoundOccurrence<'_>),
) -> Result<(), String> {
    // Search from the open usage even when its table is only in the file index.
    let (target, pos) = declaration.map_or((uri, start), |loc| (&loc.uri, loc.range.start));
    let mut found_declaration = false;
    visit_occurrences(
        ws,
        uri,
        start,
        SearchScope::Workspace { scope_locals: true },
        || false,
        |site| {
            found_declaration |= site.declaration && site.uri == target && site.range.start == pos;
            emit(site);
        },
    )
    .map_err(|e| e.to_string())?;
    if !found_declaration {
        return Err(SELECT.into());
    }
    Ok(())
}

fn selected_field<'tree>(
    text: &str,
    node: Node<'tree>,
    position: Position,
) -> Option<(Node<'tree>, String, Position)> {
    let header = crate::resolution::field_header_at(text, node)?;
    let object = ancestors(node).find(|n| n.kind() == "object_declaration")?;
    if object.child_by_field_name("kind")?.kind() != "kw_table"
        || position.character >= header.range.end.character
    {
        return None;
    }
    Some((
        object,
        al_syntax::clean_identifier(header.name),
        header.range.start,
    ))
}

fn unique_table(
    ws: &Workspace,
    uri: &Url,
    text: &str,
    object: Node<'_>,
    field: &str,
) -> Result<String, String> {
    let table = table_name(object, text.as_bytes()).ok_or(SELECT)?;
    // A table and a page of the same name can share a file and index key.
    let mut paths = ws.file_index.object_paths(&table);
    paths.sort_unstable();
    paths.dedup();
    let tables = paths
        .iter()
        .flat_map(|path| ws.file_index.object_infos_in(path))
        .filter(|o| o.kind == "table" && o.name.is_identifier(&table))
        .count();
    if tables != 1 {
        return Err(format!("Ambiguous or missing table {table}"));
    }

    if !unique_table_field(ws, uri, &table, object, text, field) {
        return Err(format!("Ambiguous or missing field {field}"));
    }

    Ok(table)
}

fn classified_site<'a>(
    ws: &Workspace,
    site: &BoundOccurrence<'a>,
) -> Option<(Node<'a>, Node<'a>, &'static str)> {
    if site.literal {
        return None;
    }
    let node = site
        .tree
        .root_node()
        .descendant_for_byte_range(site.span.start_byte, site.span.end_byte)?;
    let owner = ancestors(node).find(|n| n.kind() == "object_declaration")?;
    // A scope qualifier selects a constant, even inside a value argument.
    if ancestors(node)
        .take_while(|n| n.end_byte() == node.end_byte())
        .any(|n| {
            al_syntax::binding::next_non_comment(n)
                .is_some_and(|next| matches!(next.kind(), "scope_suffix" | "scope_call_suffix"))
        })
    {
        return None;
    }
    if matches!(
        owner.child_by_field_name("kind")?.kind(),
        "kw_report" | "kw_reportextension" | "kw_query"
    ) && !known_dataitem(ws, site, node)
    {
        return None;
    }
    Some((node, owner, classify(ws, site, node)))
}

fn describe(ws: &Workspace, site: &BoundOccurrence<'_>, file: &Path) -> Option<Site> {
    let (node, owner, usage) = classified_site(ws, site)?;
    let bytes = site.text.as_bytes();
    let kind = owner
        .child_by_field_name("kind")
        .and_then(|k| k.utf8_text(bytes).ok())
        .unwrap_or("");
    let name = al_syntax::extract_object_name(owner, bytes).unwrap_or_default();
    let procedure =
        al_syntax::find_procedure_at(site.tree, site.text, site.range.start.into()).map(|p| p.name);
    let subscriber = ancestors(node)
        .filter(|n| n.kind() == "procedure_declaration")
        .any(|p| {
            let mut c = p.walk();
            let found = p
                .named_children(&mut c)
                .any(|n| al_syntax::event_subscriber_attribute(n, bytes).is_some());
            found
        });
    Some(Site {
        file: file.to_owned(),
        line: site.range.start.line + 1,
        column: site.range.start.character + 1,
        object: format!("{kind} {name}"),
        procedure,
        subscriber,
        kind: usage,
    })
}

// No alias or data-flow inference. Only a simple receiver declared RecordRef.
fn record_ref_lookup(
    node: tree_sitter::Node<'_>,
    bytes: &[u8],
    resolver: &al_syntax::TypeResolver<'_>,
) -> Option<Position> {
    if node.kind() != "member_call_suffix" {
        return None;
    }
    let method = node.child_by_field_name("member")?;
    if !method.utf8_text(bytes).ok()?.is_identifier("Field") {
        return None;
    }
    let receiver = node.prev_named_sibling()?;
    if receiver.kind() != "primary_expression" {
        return None;
    }
    let name = al_syntax::node_text_clean(receiver, bytes)?;
    let pos = al_syntax::ts_range_to_syntax(&method.range(), bytes).start;
    resolver
        .resolve_type(&name, pos)?
        .type_keyword()
        .is_identifier("RecordRef")
        .then(|| pos.into())
}

fn classify(
    ws: &Workspace,
    site: &BoundOccurrence<'_>,
    node: tree_sitter::Node<'_>,
) -> &'static str {
    if site.declaration {
        return "declaration";
    }
    let bytes = site.text.as_bytes();
    if let Some(section) = ancestors(node).find(|n| n.kind() == "object_section") {
        if section_source(section, bytes)
            .is_some_and(|s| s.member.byte_range() == node.byte_range())
        {
            return "read";
        }
    }
    if let Some(args) = ancestors(node).find(|n| n.kind() == "argument_list") {
        return argument_kind(ws, site, node, args).unwrap_or("unknown");
    }
    match use_of(site.tree.root_node(), site.text, &site.span) {
        Some(ImpactType::Write) => "assignment",
        Some(ImpactType::Read) if al_syntax::binding::in_code(node) => "read",
        _ => "unknown",
    }
}

// The syntax resolver exposes a dataitem's short table name. Check the
// original qualified header before accepting that match in an offline set.
fn known_dataitem(ws: &Workspace, site: &BoundOccurrence<'_>, node: Node<'_>) -> bool {
    let bytes = site.text.as_bytes();
    let name = outermost_name(node);
    let receiver = member_receiver(name, site.text).or_else(|| {
        field_argument(name, bytes)?;
        let args = ancestors(name).find(|n| n.kind() == "argument_list")?;
        member_receiver(args.parent()?.child_by_field_name("member")?, site.text)
    });
    // A report trigger can use a dataitem through with, outside its section.
    let receiver = receiver.or_else(|| {
        al_syntax::binding::with_records(name)
            .next()?
            .utf8_text(bytes)
            .ok()
    });
    let anchor = if let Some(expr) = receiver {
        let resolver = al_syntax::TypeResolver::new(site.tree, site.text);
        let Some(decl) = resolver.resolve_type(
            &al_syntax::clean_identifier(expr.trim()),
            site.range.start.into(),
        ) else {
            return false;
        };
        let Some(anchor) = site
            .tree
            .root_node()
            .descendant_for_byte_range(decl.range.start_byte, decl.range.end_byte)
        else {
            return false;
        };
        // Only a dataitem alias is declared in its section header. A trigger
        // local has its own type, already checked by the member resolver.
        if !anchor
            .parent()
            .is_some_and(|n| n.kind() == "parenthesized_block")
        {
            return true;
        }
        anchor
    } else {
        node
    };
    for section in ancestors(anchor).filter(|n| n.kind() == "object_section") {
        if !section
            .child(0)
            .and_then(|n| n.utf8_text(bytes).ok())
            .is_some_and(|s| s.is_identifier("dataitem"))
        {
            continue;
        }
        let mut cursor = section.walk();
        let Some(head) = section
            .named_children(&mut cursor)
            .find(|n| n.kind() == "parenthesized_block")
        else {
            return false;
        };
        let mut c = head.walk();
        let mut parts: Vec<_> = head
            .named_children(&mut c)
            .filter(|n| !n.is_extra())
            .skip(2)
            .collect();
        let Some(table) = parts
            .pop()
            .and_then(|n| al_syntax::node_text_clean(n, bytes))
        else {
            return false;
        };
        if parts.is_empty() {
            return true;
        }
        if parts.pop().and_then(|n| n.utf8_text(bytes).ok()) != Some(".") {
            return false;
        }
        let ns: String = parts
            .iter()
            .filter_map(|n| n.utf8_text(bytes).ok())
            .collect();
        return declared_object(ws, site.uri, &table, "Record", Some(&ns)).is_some();
    }
    true
}

fn argument_kind(
    ws: &Workspace,
    site: &BoundOccurrence<'_>,
    node: Node<'_>,
    args: Node<'_>,
) -> Option<&'static str> {
    if args.has_error() {
        return None;
    }
    let bytes = site.text.as_bytes();
    let call = args.parent()?;
    let explicit = call.child_by_field_name("member");
    let method = explicit.or_else(|| call.prev_named_sibling())?;
    let name = al_syntax::node_text_clean(method, bytes)?;
    let pos = al_syntax::ts_range_to_syntax(&method.range(), bytes).start;
    // A source procedure may have var parameters or shadow the standard method.
    if crate::queries::definition::definition(ws, site.uri, pos.into())
        .ok()?
        .is_some()
    {
        return None;
    }
    let mut cursor = args.walk();
    let mut expressions = argument_expressions(args, &mut cursor);
    let first = expressions.next()?;
    if explicit.is_none() && (name.is_identifier("Format") || name.is_identifier("Abs")) {
        return Some("read");
    }
    let validate = name.is_identifier("Validate");
    if !validate && !name.is_identifier("ModifyAll") {
        return None;
    }
    let value = expressions.next()?;
    if !validate {
        expressions.next();
    }
    if expressions.next().is_some() {
        return None;
    }
    if let Some(member) = explicit {
        let receiver = member_receiver(member, site.text)?;
        let ty = crate::resolution::resolve_expression_type(
            ws,
            site.uri,
            site.text,
            site.tree,
            receiver,
            site.range.start,
        )
        .ok()??;
        if !ty.type_name.is_identifier("Record") {
            return None;
        }
    } else if !ancestors(node).any(al_syntax::binding::is_table) {
        return None;
    }
    if first.byte_range() == node.byte_range() {
        return Some(if validate { "validate" } else { "modifyAll" });
    }
    value
        .byte_range()
        .contains(&node.start_byte())
        .then_some("read")
}
