//! An explicit source set, with the same declaration identity as Find References.
use super::{visit_occurrences, BoundOccurrence, Location, Position, SearchScope, Workspace};
use crate::queries::{
    call_context::{argument_expressions, CallContext},
    impact::{use_of, ImpactType},
};
use crate::resolution::{
    access_path::{member_receiver, Receiver},
    calls::CallSyntax,
    workspace_objects::{declared_object, unique_table_field},
    ResolvedType,
};
use al_syntax::{
    binding::{
        ancestors, field_argument, is_bare_use, is_table, outermost_name, section_source,
        table_name, with_records,
    },
    IdentifierText,
};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use tree_sitter::Node;
use url::Url;

mod dependency;
pub use dependency::Dependency;

type Files = BTreeMap<Url, (PathBuf, PathBuf)>;

#[derive(Serialize)]
pub struct Journey {
    /// As supplied, so relative export links respect symlinked directories.
    #[serde(skip)]
    pub declaration_path: PathBuf,
    pub table: String,
    pub field: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<Dependency>,
    pub sites: Vec<Site>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callers: Option<Vec<Caller>>,
    pub dynamic_lookups: Vec<Lookup>,
    pub limits: &'static str,
}

#[derive(Serialize)]
pub struct Caller {
    pub file: PathBuf,
    pub line: u32,
    pub column: u32,
    pub object: String,
    pub procedure: String,
    pub writer: Writer,
}

#[derive(Clone, Serialize)]
pub struct Writer {
    pub file: PathBuf,
    pub line: u32,
    pub column: u32,
    pub object: String,
    pub procedure: String,
    #[serde(skip)]
    arity: std::ops::RangeInclusive<usize>,
}

// A name only narrows the candidates. The resolved declaration is the key.
type Writers = HashMap<String, HashMap<(Url, u32, u32), Writer>>;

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

const SELECT: &str =
    "Select a table field declaration or an unambiguous field use (1-based line and UTF-16 column)";

/// The first file holds the selection. Only explicitly supplied files are indexed.
pub fn field_journey(
    file: &Path,
    line: u32,
    column: u32,
    others: &[PathBuf],
) -> Result<Journey, String> {
    field_journey_with_callers(file, line, column, others, false)
}

pub fn field_journey_with_callers(
    file: &Path,
    line: u32,
    column: u32,
    others: &[PathBuf],
    include_callers: bool,
) -> Result<Journey, String> {
    field_journey_in_scope(file, line, column, others, include_callers, None)
}

pub fn field_journey_in_scope(
    file: &Path,
    line: u32,
    column: u32,
    others: &[PathBuf],
    include_callers: bool,
    include_package: Option<&str>,
) -> Result<Journey, String> {
    let position = Position {
        line: line.checked_sub(1).ok_or(SELECT)?,
        character: column.checked_sub(1).ok_or(SELECT)?,
    };
    let ws = Workspace::new();
    let mut files = BTreeMap::new();
    // ReceiverSource borrows the indexed syntax tree but carries no URI.
    // Keep its identity, since different files can have identical source.
    let mut indexed = HashMap::new();
    let mut selected = None;
    for path in std::iter::once(file).chain(others.iter().map(PathBuf::as_path)) {
        let entered = path;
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
        files.insert(uri, (indexed_path, entered.to_owned()));
    }
    let uri = selected.as_ref().ok_or(SELECT)?;
    let (text, tree) = al_source::parsing::get_or_parse(&ws.documents, uri).ok_or(SELECT)?;
    let node = al_syntax::find_node_at_position(&tree, &text, position.into()).ok_or(SELECT)?;
    let mut scope = if let Some(package) = include_package {
        let spelling = selection_name(&text, node, position).ok_or(SELECT)?;
        let mut scope = dependency::Scope::load(&files[uri].0, package)?;
        scope.candidates(&ws, &mut files, &[&spelling])?;
        scope.bases(&ws, &mut files)?;
        Some(scope)
    } else {
        None
    };
    let (table, field, (uri, start)) = if let Some((object, field, start)) =
        selected_field(&text, node, position)
    {
        if scope.is_none() && !base_table(object) {
            return Err(SELECT.into());
        }
        let table = unique_table(&ws, uri, &text, object, &field, scope.is_some())?;
        (table, field, (uri.clone(), start))
    } else {
        let name = field_use_name(node, &text).ok_or(SELECT)?;
        let (spelling, target) =
            resolve_field_use(&ws, uri, &text, &tree, name, position).ok_or(SELECT)?;
        let declaration = unique_target(&ws, &target, &spelling, scope.is_some()).ok_or(SELECT)?;
        if scope.is_none() && !declaration.base {
            return Err(SELECT.into());
        }
        (declaration.table, declaration.field, target)
    };
    let declaration_path = files.get(&uri).ok_or(SELECT)?.1.to_owned();
    let mut sites = Vec::new();
    let mut writers = Writers::new();
    let mut callers = include_callers.then(Vec::new);
    visit_field_sites(&ws, &uri, start, |site| {
        if let Some(row) = describe(&ws, &site, &files[site.uri].0) {
            if include_callers && matches!(row.kind, "assignment" | "validate" | "modifyAll") {
                remember_writer(&ws, &site, &row, (&uri, start), &mut writers);
            }
            sites.push(row);
        }
    })?;
    sites.sort_by(|a, b| (&a.file, a.line, a.column).cmp(&(&b.file, b.line, b.column)));
    if !writers.is_empty() {
        if let Some(scope) = &mut scope {
            let names: Vec<_> = writers.keys().map(String::as_str).collect();
            scope.candidates(&ws, &mut files, &names)?;
        }
        for uri in files.keys() {
            let path = uri.to_file_path().map_err(|_| "Invalid file path")?;
            if let Some(entry) = ws.file_index.cached_parse_entry(&path) {
                indexed.insert(entry.1.root_node().id(), uri.clone());
            }
        }
    }
    let mut dynamic_lookups = Vec::new();
    for (uri, (path, _)) in files {
        // File-wide dynamic leads are only meaningful in explicitly supplied files.
        if path.is_relative() && writers.is_empty() {
            continue;
        }
        let (text, tree) =
            al_source::parsing::get_or_parse(&ws.documents, &uri).ok_or("Missing source")?;
        let mut ctx = CallContext::new(&ws, &uri, &text, &tree, Position::default());
        let mut incoming = callers.as_mut().filter(|_| !writers.is_empty());
        al_syntax::walk_tree(tree.root_node(), &mut |node| {
            if let Some(edges) = &mut incoming {
                if let Some(edge) = caller(&mut ctx, node, &path, &writers, &indexed) {
                    edges.push(edge);
                }
            }
            if path.is_relative() {
                return;
            }
            if let Some(pos) = record_ref_lookup(node, text.as_bytes(), &ctx.resolver) {
                dynamic_lookups.push(Lookup {
                    file: path.clone(),
                    line: pos.line + 1,
                    column: pos.character + 1,
                });
            }
        });
    }
    Ok(Journey {
        declaration_path,
        table,
        field,
        sites,
        callers,
        dynamic_lookups,
        limits: if scope.is_some() {
            "Static sites in supplied files and one dependency. package/ paths are embedded archive members. RecordRef.Field leads cover supplied files only. Unresolved references are omitted. Subscriber attributes do not prove execution or order."
        } else {
            "Static sites in supplied files only. RecordRef.Field lookups are file-wide leads with unknown targets. Unresolved references are omitted. Subscriber attributes do not prove execution or order."
        },
        package: scope.map(|s| s.info),
    })
}

fn remember_writer(
    ws: &Workspace,
    site: &BoundOccurrence<'_>,
    row: &Site,
    target: (&Url, Position),
    writers: &mut Writers,
) -> Option<()> {
    use crate::resolution::calls::parameter_counts;
    let node = site
        .tree
        .root_node()
        .descendant_for_byte_range(site.span.start_byte, site.span.end_byte)?;
    let proc = ancestors(node).find(|n| n.kind() == "procedure_declaration")?;
    let bytes = site.text.as_bytes();
    let name = proc.child_by_field_name("name")?;
    let start = al_syntax::ts_range_to_syntax(&name.range(), bytes).start;
    let key = (site.uri.clone(), start.line, start.character);
    let procedure = al_syntax::node_text_clean(name, bytes)?;
    let writers = writers.entry(procedure.identifier_key()).or_default();
    if writers.contains_key(&key) {
        return Some(());
    }
    // Find References can accept a first-match receiver. Apply the writer
    // navigation checks before treating that site as a call target.
    let ctx = CallContext::new(ws, site.uri, site.text, site.tree, site.range.start);
    let field = outermost_name(node);
    if al_syntax::binding::is_member_access(field) || field_argument(field, bytes).is_some() {
        let (uri, pos) = record_field(&ctx, field, true)?;
        if (&uri, pos) != target {
            return None;
        }
    } else {
        unique_with(&ctx, field)?;
    }
    writers.insert(
        key,
        Writer {
            file: row.file.clone(),
            line: start.line + 1,
            column: start.character + 1,
            object: row.object.clone(),
            procedure,
            arity: parameter_counts(proc)?,
        },
    );
    Some(())
}

fn caller(
    ctx: &mut CallContext<'_>,
    node: Node<'_>,
    path: &Path,
    writers: &Writers,
    indexed: &HashMap<usize, Url>,
) -> Option<Caller> {
    let bytes = ctx.text.as_bytes();
    let member = match node.kind() {
        "member_call_suffix" | "member_suffix" => node.child_by_field_name("member")?,
        "primary_expression" => node.named_child(0)?,
        _ => return None,
    };
    if !al_syntax::binding::is_identifier_occurrence(member) {
        return None;
    }
    let syntax = CallSyntax::at(member);
    let count = syntax.argument_count()?;
    let name = al_syntax::node_text_clean(member, bytes)?;
    let writers = writers.get(&name.identifier_key())?;
    if !al_syntax::binding::in_code(member) || node.has_error() {
        return None;
    }
    let start = al_syntax::ts_range_to_syntax(&member.range(), bytes).start;
    ctx.position = start.into();
    let owner = ancestors(node).find(|n| n.kind() == "object_declaration")?;
    // Definition's final workspace-wide name fallback is unsafe for edges.
    let target: (Url, Position) = if node.kind() == "primary_expression" {
        if field_argument(member, bytes).is_some() {
            // Validate and SetRange can also be ordinary codeunit procedures.
            // Accept a value argument only on a proven non-record method.
            let args = ancestors(member).find(|n| n.kind() == "argument_list")?;
            let method = args.parent()?.child_by_field_name("member")?;
            let receiver = checked_receiver(ctx, method, indexed)?;
            if receiver.type_name.is_identifier("Record") {
                return None;
            }
            member_call(
                ctx,
                &receiver,
                &al_syntax::node_text_clean(method, bytes)?,
                CallSyntax::at(method).argument_count()?,
                indexed,
            )?;
        }
        if with_records(member).next().is_some()
            || (!syntax.is_explicit() && ctx.resolver.resolve_type(&name, start).is_some())
        {
            return None;
        }
        if is_table(owner) {
            let receiver = ResolvedType {
                type_name: "Record".into(),
                type_subtype: Some(table_name(owner, bytes)?),
            };
            member_call(ctx, &receiver, &name, count, indexed)?
        } else {
            let range = crate::queries::definition::find_same_file_procedure_decl(
                ctx.tree,
                bytes,
                &name,
                member,
                Some(count),
            )
            .ok()??;
            (
                ctx.uri.clone(),
                al_syntax::ts_range_to_syntax(&range, bytes).start.into(),
            )
        }
    } else {
        let receiver = checked_receiver(ctx, member, indexed)?;
        member_call(ctx, &receiver, &name, count, indexed)?
    };
    let writer = writers.get(&(target.0, target.1.line, target.1.character))?;
    if !writer.arity.contains(&count) {
        return None;
    }
    let proc = ancestors(node).find(|n| {
        matches!(
            n.kind(),
            "procedure_declaration" | "trigger_declaration" | "event_procedure_declaration"
        )
    })?;
    let kind = owner.child_by_field_name("kind")?.utf8_text(bytes).ok()?;
    Some(Caller {
        file: path.to_owned(),
        line: start.line + 1,
        column: start.character + 1,
        object: format!("{kind} {}", al_syntax::extract_object_name(owner, bytes)?),
        procedure: al_syntax::node_text_clean(proc.child_by_field_name("name")?, bytes)?,
        writer: writer.clone(),
    })
}

// Chain inference can use the first available signature. Require each
// intermediate source call to resolve uniquely before trusting its result.
fn checked_receiver(
    ctx: &CallContext<'_>,
    member: Node<'_>,
    indexed: &HashMap<usize, Url>,
) -> Option<ResolvedType> {
    unique_receiver(ctx, member)?;
    let chain = Receiver::before_member(member)?;
    let bytes = ctx.text.as_bytes();
    let mut cursor = chain.postfix.walk();
    for part in chain
        .postfix
        .named_children(&mut cursor)
        .take_while(|n| n.end_byte() <= chain.end)
    {
        if part.kind() == "member_call_suffix" {
            let method = part.child_by_field_name("member")?;
            let receiver = ctx.resolve_chain(Receiver::before_member(method)?).ok()??;
            member_call(
                ctx,
                &receiver,
                &al_syntax::node_text_clean(method, bytes)?,
                CallSyntax::at(method).argument_count()?,
                indexed,
            )?;
        }
    }
    ctx.resolve_chain(chain).ok()?
}

// Navigation may take the first member it finds. A call needs one visible
// overload across the base object and all extensions, including non-writers.
fn member_call(
    ctx: &CallContext<'_>,
    receiver: &crate::resolution::ResolvedType,
    name: &str,
    count: usize,
    indexed: &HashMap<usize, Url>,
) -> Option<(Url, Position)> {
    use crate::resolution::{
        calls::parameter_counts,
        workspace_objects::{duplicate_declarations, visit_receiver_sources},
    };
    let ws = ctx.workspace;
    let mut base = false;
    let mut candidate = None;
    let mut valid = true;
    visit_receiver_sources(ws, receiver, Some((ctx.uri, ctx.position)), |source| {
        let Some(uri) = indexed.get(&source.tree.root_node().id()) else {
            valid = false;
            return;
        };
        if !base {
            let Some(path) = uri.to_file_path().ok() else {
                valid = false;
                return;
            };
            let objects = ws.file_index.object_infos_in(&path);
            let Some(info) = objects.iter().find(|o| o.range == source.range) else {
                valid = false;
                return;
            };
            // Without a base, the resolver may still offer extension completions.
            base = !info.kind.ends_with("extension")
                && duplicate_declarations(ws, &path, &info.name, &receiver.type_name).len() == 1
                && objects
                    .iter()
                    .filter(|o| o.kind == info.kind && o.name.is_identifier(&info.name))
                    .count()
                    == 1;
            valid &= base;
        }
        for (proc, declaration) in source.procedures(Some(name), None) {
            let start = proc.selection_range.start;
            let arity = declaration.and_then(parameter_counts);
            match arity {
                Some(range) if range.contains(&count) => {
                    valid &= candidate.replace((uri.clone(), start.into())).is_none();
                }
                Some(_) => (),
                None => valid = false,
            }
        }
    });
    if valid {
        candidate
    } else {
        None
    }
}

/// None leaves interface navigation in charge. Once a field access is
/// recognised, an uncertain binding must not fall through to an interface.
pub(crate) fn field_writers(
    ws: &Workspace,
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    node: Node<'_>,
    position: Position,
) -> Option<Vec<Location>> {
    let (field, target) = if let Some((object, field, start)) = selected_field(text, node, position)
    {
        if unique_table(ws, uri, text, object, &field, false).is_err() {
            return Some(Vec::new());
        }
        (field, (uri.clone(), start))
    } else {
        let name = field_use_name(node, text)?;
        let Some((field, target)) = resolve_field_use(ws, uri, text, tree, name, position) else {
            return Some(Vec::new());
        };
        if unique_target(ws, &target, &field, false).is_none() {
            return Some(Vec::new());
        }
        (field, target)
    };

    Some(collect_writers(ws, uri, text, tree, &field, target))
}

/// Cheap syntax gate for editor actions. Binding still happens in the selected scope.
pub fn selection_name(text: &str, node: Node<'_>, position: Position) -> Option<String> {
    selected_field(text, node, position)
        .map(|(_, field, _)| field)
        .or_else(|| al_syntax::node_text_clean(field_use_name(node, text)?, text.as_bytes()))
}

fn field_use_name<'a>(node: Node<'a>, text: &str) -> Option<Node<'a>> {
    let name = outermost_name(node);
    let bytes = text.as_bytes();
    let bare = is_bare_use(name, bytes)
        && al_syntax::binding::in_code(name)
        && !al_syntax::binding::is_call(name)
        && (ancestors(name).any(is_table) || with_records(name).next().is_some());
    // Page sources are flat token lists. Code, Type etc. have no
    // identifier wrapper, unlike the same member in a procedure.
    if member_receiver(name, text).is_none()
        && !(al_syntax::binding::is_reference_name(node, bytes)
            && (bare
                || al_syntax::binding::is_member_access(name)
                || field_argument(name, bytes).is_some()))
    {
        return None;
    }
    Some(name)
}

fn resolve_field_use(
    ws: &Workspace,
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    name: Node<'_>,
    position: Position,
) -> Option<(String, (Url, Position))> {
    let bytes = text.as_bytes();
    let range = al_syntax::ts_range_to_syntax(&name.range(), bytes);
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
        return None;
    }
    let site = BoundOccurrence {
        uri,
        text,
        tree,
        span: name.range(),
        range: range.into(),
        declaration: false,
        literal: false,
    };
    let ctx = CallContext::new(ws, uri, text, tree, site.range.start);
    let target = record_field(&ctx, name, false)?;
    let field = al_syntax::node_text_clean(name, bytes)?;
    eligible_site(ws, &site)?;
    Some((field, target))
}

fn collect_writers(
    ws: &Workspace,
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    field: &str,
    target: (Url, Position),
) -> Vec<Location> {
    // Find References can fall back to a same-named local field and its
    // textual field-argument lookup loses overloads. Filter the same indexed
    // candidates once, binding explicit writes from the parsed receiver.
    let mut writers = Vec::new();
    let mut collect = |uri: &Url, text: &str, tree: &tree_sitter::Tree| {
        let mut ctx = CallContext::new(ws, uri, text, tree, Position::default());
        let mut file = crate::queries::definition::DefinitionSource::batch(tree, text);
        let mut binder = crate::queries::binding::DeclLocCache::new();
        for span in al_syntax::find_variable_references_under(tree.root_node(), text, field) {
            let range: crate::queries::Range =
                al_syntax::ts_range_to_syntax(&span, text.as_bytes()).into();
            let site = BoundOccurrence {
                uri,
                text,
                tree,
                span,
                range,
                declaration: false,
                literal: false,
            };
            let Some((node, _)) = eligible_site(ws, &site) else {
                continue;
            };
            let name = outermost_name(node);
            ctx.position = range.start;
            let explicit_argument = field_argument(name, text.as_bytes())
                .is_some_and(|a| a.receiver_text(text.as_bytes()).is_some());
            // Bind and classify explicit field calls together so shadowed
            // methods and invalid arities cannot count as writers.
            if !explicit_argument
                && !matches!(
                    classify(ws, &site, node),
                    "assignment" | "validate" | "modifyAll"
                )
            {
                continue;
            }
            let matches = if al_syntax::binding::is_member_access(name) || explicit_argument {
                record_field(&ctx, name, true).as_ref() == Some(&target)
            } else {
                unique_with(&ctx, name).is_some()
                    && binder.bind_in(ws, uri, &mut file, &span).is_ok_and(
                        |(file, line, character)| {
                            file == target.0.as_str() && Position { line, character } == target.1
                        },
                    )
            };
            if matches {
                writers.push(Location {
                    uri: uri.clone(),
                    range,
                });
            }
        }
    };
    collect(uri, text, tree);
    let current = uri.to_file_path().ok();
    let filter = crate::queries::identifier_prefilter(ws, field);
    let paths: Vec<_> = ws
        .file_index
        .files
        .iter()
        .map(|e| e.key().clone())
        .collect();
    for path in paths {
        if Some(&path) == current.as_ref() {
            continue;
        }
        let Some(entry) = ws.file_index.cached_parse_entry(&path) else {
            continue;
        };
        if filter
            .as_ref()
            .is_some_and(|f| !f.is_match(entry.0.as_bytes()))
        {
            continue;
        }
        if let Ok(other) = Url::from_file_path(path) {
            collect(&other, &entry.0, &entry.1);
        }
    }
    writers
}

struct Declaration {
    table: String,
    field: String,
    base: bool,
}

fn base_table(object: Node<'_>) -> bool {
    object
        .child_by_field_name("kind")
        .is_some_and(|k| k.kind() == "kw_table")
}

fn unique_target(
    ws: &Workspace,
    (uri, start): &(Url, Position),
    spelling: &str,
    scoped: bool,
) -> Option<Declaration> {
    let (text, tree) = crate::queries::binding::binding_source(ws, uri)?;
    let node = al_syntax::find_node_at_position(&tree, &text, (*start).into())?;
    let (object, field, pos) = selected_field(&text, node, *start)?;
    if pos != *start || !field.is_identifier(spelling) {
        return None;
    }
    Some(Declaration {
        table: unique_table(ws, uri, &text, object, spelling, scoped).ok()?,
        field,
        base: base_table(object),
    })
}

// TypeResolver returns the first match and permits object names as a
// fallback. A writer needs one variable in the winning lexical scope.
fn unique_receiver(ctx: &CallContext<'_>, member: Node<'_>) -> Option<()> {
    let root = if let Some(chain) = Receiver::before_member(member) {
        let first = chain.postfix.named_child(0)?;
        if al_syntax::binding::next_non_comment(first).is_some_and(|n| n.kind() == "call_suffix") {
            return Some(());
        }
        first
    } else {
        section_source(member.parent()?.parent()?, ctx.text.as_bytes())?.receiver?
    };
    unique_root(ctx, root)
}

fn unique_with(ctx: &CallContext<'_>, node: Node<'_>) -> Option<()> {
    with_records(node).try_for_each(|value| unique_root(ctx, value))
}

fn unique_root(ctx: &CallContext<'_>, root: Node<'_>) -> Option<()> {
    use al_syntax::type_resolver::VariableScope::{Local, Parameter, ReturnValue};
    let name = al_syntax::node_text_clean(root, ctx.text.as_bytes())?;
    let local = |scope| matches!(scope, Local | Parameter | ReturnValue);
    let vars = ctx.resolver.variables_at(ctx.position.into());
    let mut visible = vars.iter().filter(|v| v.name.is_identifier(&name));
    let Some(first) = visible.next() else {
        // The syntax resolver only knows the extended page. resolve_receiver
        // follows its SourceTable in the workspace, even with NoImplicitWith.
        return ((name.is_identifier("Rec") || name.is_identifier("xRec"))
            && ctx
                .resolver
                .implicit_records(root)
                .iter()
                .any(|scope| matches!(scope, al_syntax::binding::RecordScope::SourceTableOf(_))))
        .then_some(());
    };
    (!visible.any(|v| local(v.scope) == local(first.scope))).then_some(())
}

fn record_field(ctx: &CallContext<'_>, node: Node<'_>, writing: bool) -> Option<(Url, Position)> {
    use crate::resolution::{
        access_target, members::MemberAccess, AccessTarget, ResolvedMemberKind,
    };
    let (ws, uri, text, start) = (ctx.workspace, ctx.uri, ctx.text, ctx.position);
    let bytes = text.as_bytes();
    let explicit = if field_argument(node, bytes).is_some() {
        let args = ancestors(node).find(|n| n.kind() == "argument_list")?;
        let call = args.parent()?;
        let member = call.child_by_field_name("member");
        let method = member.or_else(|| call.prev_named_sibling())?;
        let pos = al_syntax::ts_range_to_syntax(&method.range(), bytes).start;
        let method_name = al_syntax::node_text_clean(method, bytes)?;
        // Field-argument syntax alone also matches user procedures. Offline
        // workspaces can lack builtin signatures for the common record calls.
        let count = argument_expressions(args, &mut args.walk()).count();
        let compatible = if method_name.is_identifier("Validate") {
            count == 2 || (!writing && count == 1)
        } else if method_name.is_identifier("ModifyAll") {
            (2..=3).contains(&count)
        } else {
            !writing && (!method_name.is_identifier("SetRange") || (1..=3).contains(&count))
        };
        if !compatible
            || args.has_error()
            || (member.is_none()
                && crate::queries::definition::binding_definition(ws, uri, pos.into())
                    .ok()?
                    .is_some())
        {
            return None;
        }
        member
    } else {
        None
    };
    if explicit.is_none() && is_bare_use(node, bytes) {
        // The normal binder already handles local shadowing and a table's
        // own implicit fields. Check the with receivers before trusting it.
        unique_with(ctx, node)?;
        let locations = crate::queries::definition::binding_definition(ws, uri, start).ok()??;
        let [loc] = locations.as_slice() else {
            return None;
        };
        return Some((loc.uri.clone(), loc.range.start));
    }
    let (receiver, via) = if let Some(method) = explicit {
        unique_receiver(ctx, method)?;
        let receiver = ctx.resolve_chain(Receiver::before_member(method)?).ok()??;
        if crate::queries::signature::shadows_record_method(
            ws,
            uri,
            start,
            &receiver,
            &al_syntax::node_text_clean(method, bytes)?,
            CallSyntax::at(method).argument_count(),
        ) {
            return None;
        }
        (receiver, MemberAccess::RecordField)
    } else {
        unique_receiver(ctx, node)?;
        let AccessTarget::Member { receiver, via, .. } =
            access_target(ws, uri, text, ctx.tree, &ctx.resolver, node, start).ok()??
        else {
            return None;
        };
        (receiver, via)
    };
    if !receiver.type_name.is_identifier("Record") || receiver.type_subtype.is_none() {
        return None;
    }
    let name = al_syntax::node_text_clean(node, bytes)?;
    let member = via.resolve(ws, uri, &receiver, &name, None, start).ok()??;
    let ResolvedMemberKind::Field { range: Some(range) } = member.kind else {
        return None;
    };
    Some((member.uri.unwrap_or_else(|| uri.clone()), range.start))
}

fn visit_field_sites(
    ws: &Workspace,
    uri: &Url,
    start: Position,
    mut emit: impl FnMut(BoundOccurrence<'_>),
) -> Result<(), String> {
    let mut found_declaration = false;
    visit_occurrences(
        ws,
        uri,
        start,
        SearchScope::Workspace { scope_locals: true },
        || false,
        super::workspace_only,
        |site| {
            found_declaration |= site.declaration && site.uri == uri && site.range.start == start;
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
    if !is_table(object) || position.character >= header.range.end.character {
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
    scoped: bool,
) -> Result<String, String> {
    let table = table_name(object, text.as_bytes()).ok_or(SELECT)?;
    // A table and a page of the same name can share a file and index key.
    let mut paths = ws.file_index.object_paths(&table);
    paths.sort_unstable();
    paths.dedup();
    let qualifier = al_syntax::extension_target(object, text.as_bytes())
        .map(|target| target.namespace)
        .filter(|ns| !ns.is_empty() && scoped);
    if scoped && paths.len() > 1 {
        use crate::resolution::{workspace_objects::declared_namespace, ObjectTarget};
        let Some(ObjectTarget::Source { namespace, .. }) =
            declared_object(ws, uri, &table, "Record", qualifier.as_deref())
        else {
            return Err(format!("Ambiguous or missing table {table}"));
        };
        paths.retain(|path| {
            ws.file_index
                .cached_symbol_entry(path)
                .is_some_and(|symbols| {
                    declared_namespace(&symbols)
                        .unwrap_or_default()
                        .is_identifier(&namespace)
                })
        });
    }
    let tables = paths
        .iter()
        .flat_map(|path| ws.file_index.object_infos_in(path))
        .filter(|o| o.kind == "table" && o.name.is_identifier(&table))
        .count();
    if tables != 1 {
        return Err(format!("Ambiguous or missing table {table}"));
    }

    let unique = if object
        .child_by_field_name("kind")
        .is_some_and(|k| k.kind() == "kw_tableextension")
    {
        unique_extension_field(ws, uri, &table, object, field, qualifier.as_deref()).is_some()
    } else {
        unique_table_field(ws, uri, &table, object, text, field)
    };
    if !unique {
        return Err(format!("Ambiguous or missing field {field}"));
    }

    Ok(table)
}

/// The base-table check rejects every extension match. Here exactly one
/// extension must own the field, and the base table must not declare it.
fn unique_extension_field(
    ws: &Workspace,
    uri: &Url,
    table: &str,
    object: Node<'_>,
    field: &str,
    qualifier: Option<&str>,
) -> Option<()> {
    use crate::resolution::{find_field_under, ObjectTarget};
    let ObjectTarget::Source {
        path,
        info,
        namespace,
    } = declared_object(ws, uri, table, "Record", qualifier)?
    else {
        return None;
    };
    let base = ws.file_index.cached_parse_entry(&path)?;
    let root = base
        .1
        .root_node()
        .named_descendant_for_byte_range(info.range.start_byte, info.range.end_byte)?;
    if root.range() != info.range || find_field_under(&base.0, root, field).is_some() {
        return None;
    }
    let own = uri.to_file_path().ok()?;
    let mut found = false;
    for ext in ws.file_index.extensions_of(table, "tableextension") {
        if !ext.namespace.is_empty() && !ext.namespace.is_identifier(&namespace) {
            continue;
        }
        let entry = ws.file_index.cached_parse_entry(&ext.path)?;
        let root = entry
            .1
            .root_node()
            .named_descendant_for_byte_range(ext.range.start_byte, ext.range.end_byte)?;
        if root.range() != ext.range {
            return None;
        }
        if ext.path == own && ext.range == object.range() {
            let count = al_syntax::find_variable_references_under(root, &entry.0, field)
                .into_iter()
                .filter_map(|span| root.descendant_for_byte_range(span.start_byte, span.end_byte))
                .filter(|&node| crate::resolution::field_header_at(&entry.0, node).is_some())
                .count();
            if count != 1 {
                return None;
            }
            found = true;
        } else if find_field_under(&entry.0, root, field).is_some() {
            return None;
        }
    }
    found.then_some(())
}

fn eligible_site<'a>(ws: &Workspace, site: &BoundOccurrence<'a>) -> Option<(Node<'a>, Node<'a>)> {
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
    Some((node, owner))
}

fn describe(ws: &Workspace, site: &BoundOccurrence<'_>, file: &Path) -> Option<Site> {
    let (node, owner) = eligible_site(ws, site)?;
    let usage = classify(ws, site, node);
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
    let name = al_syntax::binding::outermost_name(node);
    let receiver = member_receiver(name, site.text).or_else(|| {
        al_syntax::binding::field_argument(name, bytes)?;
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
    if explicit.is_none()
        && crate::queries::definition::definition(ws, site.uri, pos.into())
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
        let ctx = CallContext::new(ws, site.uri, site.text, site.tree, site.range.start);
        let ty = ctx.resolve_chain(Receiver::before_member(member)?).ok()??;
        if !ty.type_name.is_identifier("Record")
            || crate::queries::signature::shadows_record_method(
                ws,
                site.uri,
                site.range.start,
                &ty,
                &name,
                CallSyntax::at(member).argument_count(),
            )
        {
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
