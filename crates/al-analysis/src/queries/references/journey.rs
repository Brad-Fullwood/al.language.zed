//! An explicit source set, with the same declaration identity as Find References.
use super::{visit_occurrences, BoundOccurrence, Position, SearchScope, Workspace};
use crate::queries::{
    call_context::argument_expressions,
    impact::{use_of, ImpactType},
};
use al_syntax::{
    binding::{ancestors, section_source, table_name},
    IdentifierText,
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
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
        files.insert(uri, path);
    }
    let uri = selected.as_ref().ok_or(SELECT)?;
    let (table, field, start) = select_field(&ws, &files, uri, position)?;
    let mut sites = Vec::new();
    visit_occurrences(
        &ws,
        uri,
        start,
        SearchScope::Workspace { scope_locals: true },
        || false,
        |site| {
            if let Some(row) = describe(&ws, &site, &files[site.uri]) {
                sites.push(row);
            }
        },
    )
    .map_err(|e| e.to_string())?;
    if !sites.iter().any(|s| s.kind == "declaration") {
        return Err(SELECT.into());
    }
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

fn select_field(
    ws: &Workspace,
    files: &BTreeMap<Url, PathBuf>,
    uri: &Url,
    position: Position,
) -> Result<(String, String, Position), String> {
    let (text, tree) = al_source::parsing::get_or_parse(&ws.documents, uri).ok_or(SELECT)?;
    let node = al_syntax::find_node_at_position(&tree, &text, position.into()).ok_or(SELECT)?;
    let header = crate::resolution::field_header_at(&text, node).ok_or(SELECT)?;
    let object = ancestors(node)
        .find(|n| n.kind() == "object_declaration")
        .ok_or(SELECT)?;
    if object
        .child_by_field_name("kind")
        .is_none_or(|k| k.kind() != "kw_table")
        || position.character >= header.range.end.character
    {
        return Err(SELECT.into());
    }
    let table = table_name(object, text.as_bytes()).ok_or(SELECT)?;
    let field = al_syntax::clean_identifier(header.name);
    let tables = files
        .values()
        .flat_map(|path| ws.file_index.object_infos_in(path))
        .filter(|o| o.kind == "table" && o.name.is_identifier(&table))
        .count();
    if tables != 1 {
        return Err(format!("Ambiguous or missing table {table}"));
    }

    let declarations = al_syntax::find_variable_references_under(object, &text, &field)
        .into_iter()
        .filter_map(|r| object.descendant_for_byte_range(r.start_byte, r.end_byte))
        .filter(|&n| crate::resolution::field_header_at(&text, n).is_some())
        .count();
    if declarations != 1 {
        return Err(format!("Ambiguous or missing field {field}"));
    }

    Ok((table, field, header.range.start))
}

fn describe(ws: &Workspace, site: &BoundOccurrence<'_>, file: &Path) -> Option<Site> {
    if site.literal {
        return None;
    }
    let node = site
        .tree
        .root_node()
        .descendant_for_byte_range(site.span.start_byte, site.span.end_byte)?;
    let owner = ancestors(node).find(|n| n.kind() == "object_declaration")?;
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
        kind: classify(ws, site, node),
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
    // Impact groups Validate with assignment. Only the first argument of
    // the two-argument record method establishes a value write here.
    if let Some(args) = ancestors(node).find(|n| n.kind() == "argument_list") {
        let validate = args
            .parent()
            .and_then(|c| c.child_by_field_name("member"))
            .and_then(|m| m.utf8_text(bytes).ok())
            .is_some_and(|m| m.is_identifier("Validate"));
        if !validate || args.has_error() {
            return "unknown";
        }
        let mut cursor = args.walk();
        let mut expressions = argument_expressions(args, &mut cursor);
        let (Some(first), Some(value), None) =
            (expressions.next(), expressions.next(), expressions.next())
        else {
            return "unknown";
        };
        let Some(receiver) = al_syntax::binding::field_argument(first, bytes)
            .and_then(|argument| argument.receiver_text(bytes))
        else {
            return "unknown";
        };
        let Ok(Some(ty)) = crate::resolution::resolve_expression_type(
            ws,
            site.uri,
            site.text,
            site.tree,
            receiver,
            site.range.start,
        ) else {
            return "unknown";
        };
        if ty.type_name.is_identifier("Record") {
            if first.byte_range() == node.byte_range() {
                return "validate";
            }
            if value.byte_range().contains(&node.start_byte()) {
                return "read";
            }
        }
        return "unknown";
    }
    match use_of(site.tree.root_node(), site.text, &site.span) {
        Some(ImpactType::Write) => "assignment",
        Some(ImpactType::Read) if al_syntax::binding::in_code(node) => "read",
        _ => "unknown",
    }
}
