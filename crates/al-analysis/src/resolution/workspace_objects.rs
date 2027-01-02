//! Finding an object, and a member of an object, in workspace AL source.
//!
//! The file index is keyed by name alone, so a table and a page sharing a name
//! resolve to whichever was indexed last. Every entry point here takes the AL
//! type keyword when the caller has one and scans `object_infos`, which is
//! keyed by path and lists every object a file declares, for the entry whose
//! kind matches.

use al_syntax::IdentifierText;
use std::path::{Path, PathBuf};

use url::Url;

use al_workspace::Workspace;

use crate::queries::{AlSymbolKind, Position, Range};

use super::calls::{select_overload, Ambiguous, ProcedureLookup};
use super::fields::find_field_under;
use super::type_text::{extract_doc_comment, extract_return_type, parse_type_expr};
use super::{ResolvedMember, ResolvedMemberKind, ResolvedType};

/// The symbol index also labels `using` directives as namespaces.
pub(crate) fn declared_namespace(symbols: &[al_syntax::SyntaxDocumentSymbol]) -> Option<&str> {
    symbols
        .iter()
        .find(|sym| {
            sym.kind == al_syntax::SyntaxSymbolKind::Namespace
                && sym
                    .detail
                    .as_deref()
                    .is_some_and(|kw| kw.eq_ignore_ascii_case("namespace"))
        })
        .map(|sym| sym.name.as_str())
}

/// A name from the declaring namespace wins over imported names. With
/// no such declaration, two different matching imports are ambiguous.
pub(crate) fn visible_namespace<'a, 'n>(
    symbols: &'a [al_syntax::SyntaxDocumentSymbol],
    available: impl IntoIterator<Item = &'n str>,
) -> Option<&'a str> {
    let current = declared_namespace(symbols);
    let mut imported: Option<&str> = None;
    let mut ambiguous = false;
    for namespace in available {
        if current.is_some_and(|ns| ns.is_identifier(namespace)) {
            return current;
        }
        if let Some(using) = symbols.iter().find(|symbol| {
            symbol.kind == al_syntax::SyntaxSymbolKind::Namespace
                && symbol
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.eq_ignore_ascii_case("using"))
                && symbol.name.is_identifier(namespace)
        }) {
            ambiguous |= imported.is_some_and(|other| !other.is_identifier(namespace));
            imported = Some(&using.name);
        }
    }
    imported.filter(|_| !ambiguous)
}

/// Resolve a short type name against both the live source and dependencies.
/// Importing a namespace alone does not prove it contains this type.
pub(crate) fn object_namespace<'a>(
    workspace: &Workspace,
    symbols: &'a [al_syntax::SyntaxDocumentSymbol],
    name: &str,
    al_type: &str,
) -> Option<&'a str> {
    let targets = named_targets(workspace, None, name, al_type);
    visible_namespace(symbols, targets.iter().map(ObjectTarget::namespace))
}

/// Both the live workspace and dependencies can export a type with the
/// same name. Filter the combined set before choosing a source or package.
/// Keep literal dots in quoted names intact before trying a qualified name.
pub(super) fn receiver_targets(
    workspace: &Workspace,
    caller: Option<&Url>,
    subtype: &str,
    keyword: &str,
) -> Vec<ObjectTarget> {
    // A quoted dotted identifier must never fall back to namespace lookup.
    if subtype.starts_with('"')
        && subtype.ends_with('"')
        && subtype.contains('.')
        && super::type_text::split_last(subtype, ".").is_none()
    {
        let mut targets = named_targets(workspace, caller, &subtype.unquote_identifier(), keyword);
        if let Some(uri) = caller {
            restrict_to_visible_namespace(workspace, uri, &mut targets);
        }
        return targets;
    }
    let mut targets = named_targets(workspace, caller, subtype, keyword);
    if targets.is_empty() && subtype.contains('.') {
        if let Some((namespace, name)) = super::type_text::split_last(subtype, ".") {
            targets = named_targets(workspace, caller, &name.unquote_identifier(), keyword);
            targets.retain(|target| target.namespace().is_identifier(namespace.trim()));
            return targets;
        }
    }
    // A package Option carries its members in the field or parameter type.
    // Its synthetic index entry is not a type. Looking it up by name here
    // would merge the values of every unrelated field called e.g. Status.
    if let Some(uri) = caller {
        restrict_to_visible_namespace(workspace, uri, &mut targets);
    }
    targets
}

/// Signature help can list members from the first indexed object. Its
/// return type is not evidence for a chain if another source declares it.
pub(crate) fn ambiguous_receiver_source(
    workspace: &Workspace,
    uri: &Url,
    ty: &ResolvedType,
) -> bool {
    let Some(subtype) = ty.type_subtype.as_deref() else {
        return false;
    };
    let targets = receiver_targets(workspace, Some(uri), subtype, &ty.type_name);
    ambiguous_sources(workspace, &targets)
}

/// Property filters require a single destination, including when one
/// source file declares the same object twice or packages overlap.
pub(super) fn unique_receiver(workspace: &Workspace, uri: &Url, name: &str, kind: &str) -> bool {
    let targets = receiver_targets(workspace, Some(uri), name, kind);
    targets.len() == 1 && !ambiguous_sources(workspace, &targets)
}

pub(super) fn ambiguous_sources(workspace: &Workspace, targets: &[ObjectTarget]) -> bool {
    let mut sources = targets.iter().filter_map(ObjectTarget::source);
    let Some((path, info)) = sources.next() else {
        return false;
    };
    sources.next().is_some()
        || workspace
            .file_index
            .object_infos_in(path)
            .iter()
            .filter(|o| o.kind == info.kind && o.name.is_identifier(&info.name))
            .count()
            > 1
}

/// A page extension inherits Rec and xRec from the page it actually
/// extends, including when the base is installed only as a symbol package.
pub(super) fn page_source_table(workspace: &Workspace, uri: &Url, page: &str) -> Option<String> {
    match table_binding(workspace, Some(uri), page, "Page", "SourceTable")? {
        TableBinding::Named(table) => Some(table),
        TableBinding::Absent => None,
    }
}

pub(super) enum TableBinding {
    Absent,
    Named(String),
}

/// A missing declaration or an unresolved numeric table ID does not prove
/// that the property was omitted. Keep the generic signature in that case.
pub(super) fn table_binding(
    workspace: &Workspace,
    uri: Option<&Url>,
    name: &str,
    kind: &str,
    property: &str,
) -> Option<TableBinding> {
    let mut targets = receiver_targets(workspace, uri, name, kind).into_iter();
    let target = targets.next()?;
    if kind == "Codeunit" && targets.next().is_some() {
        return None;
    }
    match target {
        ObjectTarget::Source { path, info, .. } => {
            let entry = workspace.file_index.cached_parse_entry(&path)?;
            let object = entry
                .1
                .root_node()
                .named_descendant_for_byte_range(info.range.start_byte, info.range.end_byte)?;
            let src = entry.0.as_bytes();
            match al_syntax::binding::object_property(object, src, property) {
                Some(name) => Some(TableBinding::Named(name)),
                None if al_syntax::binding::property_assignment(object, src, property)
                    .is_some() =>
                {
                    None
                }
                None => Some(TableBinding::Absent),
            }
        }
        ObjectTarget::Package(entry) => {
            if !entry
                .properties
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case(property))
            {
                return Some(TableBinding::Absent);
            }
            workspace
                .symbols
                .table_property(&entry, property)
                .map(TableBinding::Named)
        }
    }
}

/// Every file in the same app and namespace that declares this object,
/// sorted by path. Duplicate declarations must not depend on index order.
pub(crate) fn duplicate_declarations(
    workspace: &Workspace,
    path: &Path,
    name: &str,
    al_type: &str,
) -> Vec<PathBuf> {
    let app = workspace.file_index.app_root_for(path);
    let namespace_of = |file: &Path| {
        workspace
            .file_index
            .cached_symbol_entry(file)
            .and_then(|symbols| declared_namespace(&symbols).map(|ns| ns.identifier_key()))
    };
    let namespace = namespace_of(path);
    // A table and a table extension share the Record type but are different
    // objects, so the set holds only files that declare `path`'s exact kind.
    // The object itself wins over an extension of the same name in `path`.
    let Some(kind) = workspace
        .file_index
        .object_infos_in(path)
        .into_iter()
        .filter(|info| {
            info.name.is_identifier(name)
                && al_syntax::object_kind_to_al_type(&info.kind).eq_ignore_ascii_case(al_type)
        })
        .min_by_key(|info| info.kind.to_ascii_lowercase().ends_with("extension"))
        .map(|info| info.kind)
    else {
        return vec![path.to_path_buf()];
    };
    let mut paths: Vec<PathBuf> = workspace
        .file_index
        .object_paths(name)
        .into_iter()
        .filter(|other| {
            workspace.file_index.app_root_for(other) == app
                && namespace_of(other) == namespace
                && workspace
                    .file_index
                    .object_infos_in(other)
                    .iter()
                    .any(|info| {
                        info.name.is_identifier(name) && info.kind.eq_ignore_ascii_case(&kind)
                    })
        })
        .collect();
    if !paths.iter().any(|other| other == path) {
        paths.push(path.to_path_buf());
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Read the caller's live imports only for a name shared across namespaces.
fn restrict_to_visible_namespace(
    workspace: &Workspace,
    uri: &Url,
    entries: &mut Vec<ObjectTarget>,
) {
    let [first, rest @ ..] = entries.as_slice() else {
        return;
    };
    if rest
        .iter()
        .all(|entry| entry.namespace().is_identifier(first.namespace()))
    {
        return;
    }
    let symbols = al_source::parsing::get_or_parse(&workspace.documents, uri)
        .map(|(text, tree)| crate::queries::source_symbols(workspace, uri, &tree, &text))
        .or_else(|| {
            workspace
                .file_index
                .cached_symbol_entry(&uri.to_file_path().ok()?)
        });
    if let Some(symbols) = symbols {
        let owner = visible_namespace(&symbols, entries.iter().map(ObjectTarget::namespace));
        entries.retain(|entry| owner.is_some_and(|ns| ns.is_identifier(entry.namespace())));
    }
}

pub(crate) enum ObjectTarget {
    Source {
        path: PathBuf,
        info: al_source::file_index::CachedObjectInfo,
        namespace: String,
    },
    Package(std::sync::Arc<al_symbols::SymbolEntry>),
}

impl ObjectTarget {
    pub(super) fn source(&self) -> Option<(&Path, &al_source::file_index::CachedObjectInfo)> {
        match self {
            Self::Source { path, info, .. } => Some((path, info)),
            Self::Package(_) => None,
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Source { info, .. } => &info.name,
            Self::Package(entry) => &entry.name,
        }
    }

    fn namespace(&self) -> &str {
        match self {
            Self::Source { namespace, .. } => namespace,
            Self::Package(entry) => &entry.namespace,
        }
    }
}

/// Resolve a declared type once for navigation and hover. The name index
/// includes all declarations in a multi-object file. Looking through every
/// object on each click would also make the result depend on index order.
pub(crate) fn declared_object(
    workspace: &Workspace,
    uri: &Url,
    name: &str,
    keyword: &str,
    namespace: Option<&str>,
) -> Option<ObjectTarget> {
    let mut targets = named_targets(workspace, Some(uri), name, keyword);
    if let Some(namespace) = namespace {
        targets.retain(|target| target.namespace().is_identifier(namespace));
    } else {
        restrict_to_visible_namespace(workspace, uri, &mut targets);
    }
    targets.into_iter().next()
}

fn named_targets(
    workspace: &Workspace,
    caller: Option<&Url>,
    name: &str,
    keyword: &str,
) -> Vec<ObjectTarget> {
    let kind = match keyword.to_ascii_lowercase().as_str() {
        "record" => "table",
        "testpage" => "page",
        "testrequestpage" => "report",
        _ => keyword,
    };
    let index = &workspace.file_index;
    let mut targets = Vec::new();
    let mut paths = index.object_paths(name);
    paths.sort_unstable();
    paths.dedup();
    for path in paths {
        if let Some(info) = index.object_info_named(&path, name, Some(kind)) {
            let namespace = index
                .cached_symbol_entry(&path)
                .and_then(|symbols| declared_namespace(&symbols).map(str::to_owned))
                .unwrap_or_default();
            targets.push(ObjectTarget::Source {
                path,
                info,
                namespace,
            });
        }
    }
    targets.extend(
        super::members::packages_named(workspace, name, keyword)
            .into_iter()
            .filter(|entry| !entry.synthetic && !entry.kind.is_extension())
            .map(ObjectTarget::Package),
    );
    // The same code may be included in an app and its test app. Keep the
    // index's existing preference for the file in the caller's app.
    if targets.len() > 1 && matches!(targets.first(), Some(ObjectTarget::Source { .. })) {
        let from = caller.and_then(|uri| uri.to_file_path().ok());
        let preferred =
            index.object_path_where(name, from.as_deref(), |k| k.eq_ignore_ascii_case(kind));
        if let Some(at) = targets.iter().position(|target| {
            matches!(target, ObjectTarget::Source { path, .. } if Some(path) == preferred.as_ref())
        }) {
            targets.swap(0, at);
        }
    }
    targets
}

pub(crate) fn resolve_workspace_object_definition(
    workspace: &Workspace,
    name: &str,
) -> Option<(Url, Range)> {
    let path = resolve_object_path(workspace, None, name, None)?;
    let (file_source, tree) = workspace.file_index.get_cached_parse(&path)?;
    // The declaration named `name`: the file's first object is another one
    // when the file declares several.
    let range = match workspace.file_index.object_info_named(&path, name, None) {
        Some(info) => info.range,
        None => al_syntax::find_object_declaration(&tree, &file_source)?.range,
    };
    let uri = Url::from_file_path(&path).ok()?;
    // Keep transport-specific LSP types out of the analysis layer.
    Some((
        uri,
        al_syntax::ts_range_to_syntax(&range, file_source.as_bytes()).into(),
    ))
}

pub(super) fn workspace_object_type(workspace: &Workspace, path: &Path) -> Option<ResolvedType> {
    let (file_text, tree) = workspace.file_index.get_cached_parse(path)?;
    let obj = al_syntax::find_object_declaration(&tree, &file_text)?;
    Some(ResolvedType {
        type_name: al_syntax::object_kind_to_al_type(&obj.kind),
        type_subtype: Some(obj.name),
    })
}

/// The file declaring the object `name`, preferring one whose AL type matches
/// `al_type` (`Record`, `Page`, `Codeunit`, …).
///
/// Without the type, `file_index.object_path` returns whichever file was
/// indexed last, and re-indexing a file moves it to the back of the owners
/// list. A project with `table 50100 "Sales Setup"` and `page 50100 "Sales
/// Setup"`, which is the usual AL convention for a setup table and its card,
/// therefore resolved `Setup."Posting No. Series"` to the page as soon as the
/// table was edited, and offered the page's globals in place of the table's
/// fields.
pub(super) fn resolve_object_path(
    workspace: &Workspace,
    current_uri: Option<&Url>,
    name: &str,
    al_type: Option<&str>,
) -> Option<PathBuf> {
    // Any object of the current file counts, not only its first: a file can
    // declare a table and then the codeunit that refers to it.
    let declares_here = |path: &Path| {
        workspace
            .file_index
            .object_infos_in(path)
            .iter()
            .any(|info| {
                info.name.is_identifier(name)
                    && al_type.is_none_or(|al_type| {
                        al_syntax::type_resolver::object_kind_to_al_type(&info.kind)
                            .eq_ignore_ascii_case(al_type)
                    })
            })
    };

    let mut referring_path = None;
    if let Some(uri) = current_uri {
        if let Ok(current_path) = uri.to_file_path() {
            if declares_here(&current_path) {
                tracing::debug!(name = %name, source = "current_file", "resolve_object_path: matched current file");
                return Some(current_path);
            }
            referring_path = Some(current_path);
        }
    }

    if let Some(al_type) = al_type {
        let typed =
            workspace
                .file_index
                .object_path_where(name, referring_path.as_deref(), |kind| {
                    al_syntax::type_resolver::object_kind_to_al_type(kind)
                        .eq_ignore_ascii_case(al_type)
                });
        if let Some(path) = typed {
            tracing::debug!(name = %name, al_type = %al_type, path = %path.display(), "resolve_object_path: matched on AL type");
            return Some(path);
        }
    }

    let resolved = match referring_path.as_deref() {
        Some(from) => workspace.file_index.object_path_near(name, from),
        None => workspace.file_index.object_path(name),
    };
    if let Some(path) = resolved {
        tracing::debug!(name = %name, source = "workspace_index", path = %path.display(), "resolve_object_path: found in workspace index");
        return Some(path);
    }

    tracing::debug!(name = %name, "resolve_object_path: not found");
    None
}

/// Writer navigation needs a unique declaration. Ordinary member lookup
/// stops at the first base field, even if an extension repeats its name.
pub(crate) fn unique_table_field(
    workspace: &Workspace,
    uri: &Url,
    table: &str,
    object: tree_sitter::Node<'_>,
    text: &str,
    field: &str,
) -> bool {
    let mut declarations = super::fields::field_decl_nodes_under(object, text.as_bytes())
        .into_iter()
        .filter_map(|header| super::fields::parse_field_node(header, text))
        .filter(|(name, _, _)| al_syntax::clean_identifier(name).is_identifier(field));
    if declarations.next().is_none() || declarations.next().is_some() {
        return false;
    }

    let targets = receiver_targets(workspace, Some(uri), table, "Record");
    if !matches!(targets.first(), Some(ObjectTarget::Source { .. })) {
        return false;
    }
    for (path, range) in workspace_extensions_of(workspace, "Record", table, &targets) {
        let Some(entry) = workspace.file_index.cached_parse_entry(&path) else {
            return false;
        };
        let Some(extension) = entry
            .1
            .root_node()
            .named_descendant_for_byte_range(range.start_byte, range.end_byte)
            .filter(|node| node.range() == range)
        else {
            return false;
        };
        if find_field_under(&entry.0, extension, field).is_some() {
            return false;
        }
    }
    true
}

/// A member that an extension object in the workspace adds to `base`: a
/// field of a table extension, a procedure, an enum extension's value.
///
/// The composed members of a package table include the fields a workspace
/// extension adds, but carry no location, so go-to-definition on
/// `Cust."Loyalty Tier"` opened the Base Application outline of `Customer`
/// instead of the extension that declares the field.
///
/// `receiver_type` is the receiver's type keyword (`Record`, `Page`, ...):
/// only an extension of that kind counts, so a page extension of a page named
/// like the table does not answer for a field of the table. The member has to
/// be declared inside the extension object, not elsewhere in its file.
pub(super) fn workspace_extension_member(
    workspace: &Workspace,
    receiver_type: &str,
    base: &str,
    targets: &[ObjectTarget],
    member_name: &str,
    lookup: ProcedureLookup,
    caller: Option<Caller<'_>>,
) -> Result<Option<ResolvedMember>, Ambiguous> {
    for (path, object_range) in workspace_extensions_of(workspace, receiver_type, base, targets) {
        if let Some(member) =
            workspace_member(workspace, &path, member_name, lookup, caller, object_range)?
        {
            return Ok(Some(member));
        }
    }
    Ok(None)
}

/// Source, symbols and visibility for one component of a receiver, covering
/// exactly one object even when its file declares several.
pub(crate) struct ReceiverSource<'a> {
    pub text: &'a str,
    pub tree: &'a tree_sitter::Tree,
    pub range: tree_sitter::Range,
    pub external: bool,
    object: &'a al_syntax::SyntaxDocumentSymbol,
}

impl ReceiverSource<'_> {
    pub fn children(&self) -> impl Iterator<Item = &al_syntax::SyntaxDocumentSymbol> {
        self.object.children.iter().flatten()
    }

    /// Reuse each declaration for visibility, arity and attributes. Callers
    /// offering every method already have a line index for documentation.
    pub fn procedures<'a>(
        &'a self,
        name: Option<&'a str>,
        lines: Option<&'a al_syntax::SourceLines<'a>>,
    ) -> impl Iterator<
        Item = (
            &'a al_syntax::SyntaxDocumentSymbol,
            Option<tree_sitter::Node<'a>>,
        ),
    > {
        self.children().filter_map(move |child| {
            if !crate::queries::is_procedure_symbol(child.kind.into())
                || name.is_some_and(|name| !child.name.is_identifier(name))
            {
                return None;
            }
            let at = child.selection_range.start;
            let declaration = match lines {
                Some(lines) => lines.node_at_position(self.tree, at),
                None => al_syntax::find_node_at_position(self.tree, self.text, at),
            }
            .and_then(|node| al_syntax::binding::outermost_name(node).parent());
            if self.external && declaration.is_some_and(super::calls::is_local) {
                return None;
            }
            Some((child, declaration))
        })
    }
}

/// Use the selection point because a file can contain several declarations
/// on a line, and a symbol's full range can begin with an attribute.
fn object_symbol<'a>(
    symbols: &'a [al_syntax::SyntaxDocumentSymbol],
    text: &str,
    range: tree_sitter::Range,
) -> Option<&'a al_syntax::SyntaxDocumentSymbol> {
    symbols.iter().find(|object| {
        let row = object.selection_range.start.line as usize;
        if row < range.start_point.row || row > range.end_point.row {
            return false;
        }
        let col = al_syntax::utf16_col_to_byte_offset(
            text.lines().nth(row).unwrap_or_default(),
            object.selection_range.start.character as usize,
        );
        let point = tree_sitter::Point { row, column: col };
        point >= range.start_point && point < range.end_point
    })
}

/// Resolve the same base object, extensions and local visibility for
/// completion and signature help. Read the live index, including edits.
pub(crate) fn visit_receiver_sources(
    workspace: &Workspace,
    receiver: &ResolvedType,
    caller: Option<(&Url, Position)>,
    mut visit: impl FnMut(ReceiverSource<'_>),
) {
    let Some(subtype) = receiver.type_subtype.as_deref() else {
        return;
    };
    let targets = receiver_targets(
        workspace,
        caller.map(|(uri, _)| uri),
        subtype,
        &receiver.type_name,
    );
    let caller_path = caller.and_then(|(uri, pos)| Some((uri.to_file_path().ok()?, pos)));
    let base_path = targets
        .iter()
        .find_map(ObjectTarget::source)
        .map(|(path, info)| (path.to_owned(), info.range));
    for (path, range) in base_path.into_iter().chain(workspace_extensions_of(
        workspace,
        &receiver.type_name,
        subtype,
        &targets,
    )) {
        let Some(symbols) = workspace.file_index.cached_symbol_entry(&path) else {
            continue;
        };
        let Some(entry) = workspace.file_index.cached_parse_entry(&path) else {
            continue;
        };
        let (text, tree) = entry.as_ref();
        let Some(object) = object_symbol(&symbols, text, range) else {
            continue;
        };
        let external = caller_path.as_ref().is_none_or(|(file, position)| {
            Caller {
                path: file,
                position: Some(*position),
            }
            .outside(&path, object)
        });
        visit(ReceiverSource {
            text,
            tree,
            range,
            object,
            external,
        });
    }
}

/// AL grants protected access to the body of the matching extension.
/// This includes other variables of its target type, but excludes sibling
/// objects in the very same source file. Reuse normal extension binding
/// so a short name in another namespace cannot confer that access.
pub(super) fn caller_extends(
    workspace: &Workspace,
    targets: &[ObjectTarget],
    receiver_type: &str,
    uri: &Url,
    position: Position,
) -> bool {
    let Some(target) = targets.first() else {
        return false;
    };
    let matches = workspace_extensions_of(workspace, receiver_type, target.name(), targets);
    if matches.is_empty() {
        return false;
    }
    let Ok(path) = uri.to_file_path() else {
        return false;
    };
    let caller = Caller {
        path: &path,
        position: Some(position),
    };
    matches.into_iter().any(|(file, range)| {
        if path != file {
            return false;
        }
        let Some(symbols) = workspace.file_index.cached_symbol_entry(&file) else {
            return false;
        };
        let Some(entry) = workspace.file_index.cached_parse_entry(&file) else {
            return false;
        };
        object_symbol(&symbols, &entry.0, range)
            .is_some_and(|object| !caller.outside(&file, object))
    })
}

/// The selected object's decoded name can contain literal dots and quotes.
/// An extension with a short target name binds it using its own imports.
fn workspace_extensions_of(
    workspace: &Workspace,
    receiver_type: &str,
    base: &str,
    targets: &[ObjectTarget],
) -> Vec<(PathBuf, tree_sitter::Range)> {
    let Some(kind) = extension_keyword_for(receiver_type) else {
        return Vec::new();
    };
    let index = &workspace.file_index;
    let name = targets.first().map_or(base, ObjectTarget::name);
    let matches = index.extensions_of(name, kind);
    if matches.is_empty() {
        return Vec::new();
    }

    let selected = targets.first().map(ObjectTarget::namespace);
    let all = named_targets(workspace, None, name, receiver_type);
    // A workspace without its dependencies can still expose an extension
    // of an exact short name. An ambiguous receiver cannot pick a winner.
    let other_namespace =
        |target: &ObjectTarget| selected.is_none_or(|ns| !target.namespace().is_identifier(ns));
    let shared = all.iter().any(other_namespace);
    if shared && (selected.is_none() || targets.iter().any(other_namespace)) {
        return Vec::new();
    }
    matches
        .into_iter()
        .filter(|entry| {
            if !entry.namespace.is_empty() {
                return selected.is_some_and(|ns| entry.namespace.is_identifier(ns));
            }
            if !shared {
                return true;
            }
            let Some(symbols) = index.cached_symbol_entry(&entry.path) else {
                return false;
            };
            let ns = visible_namespace(&symbols, all.iter().map(ObjectTarget::namespace));
            selected.zip(ns).is_some_and(|(a, b)| a.is_identifier(b))
        })
        .map(|entry| (entry.path, entry.range))
        .collect()
}

/// The extension keyword for a receiver type: `Record` → `tableextension`.
fn extension_keyword_for(receiver_type: &str) -> Option<&'static str> {
    match receiver_type.to_ascii_lowercase().as_str() {
        "record" => Some("tableextension"),
        "page" | "testpage" => Some("pageextension"),
        "report" | "testrequestpage" => Some("reportextension"),
        "enum" => Some("enumextension"),
        _ => None,
    }
}

/// The document and, when known, UTF-16 position of the member access.
#[derive(Clone, Copy)]
pub(super) struct Caller<'a> {
    pub(super) path: &'a Path,
    pub(super) position: Option<Position>,
}

impl Caller<'_> {
    fn outside(&self, path: &Path, object: &al_syntax::SyntaxDocumentSymbol) -> bool {
        self.path != path
            || self.position.is_some_and(|position| {
                let start = object.range.start;
                let end = object.range.end;
                !((start.line, start.character)..(end.line, end.character))
                    .contains(&(position.line, position.character))
            })
    }
}

pub(super) fn workspace_member(
    workspace: &Workspace,
    path: &Path,
    member_name: &str,
    lookup: ProcedureLookup,
    caller: Option<Caller<'_>>,
    range: tree_sitter::Range,
) -> Result<Option<ResolvedMember>, Ambiguous> {
    let Some(entry) = workspace.file_index.cached_parse_entry(path) else {
        return Ok(None);
    };
    let (content, tree) = entry.as_ref();
    let Some(symbols) = workspace.file_index.cached_symbol_entry(path) else {
        return Ok(None);
    };

    let Some(symbol) = object_symbol(&symbols, content, range) else {
        return Ok(None);
    };
    let children = symbol.children.as_deref().unwrap_or_default();
    let mut named = children
        .iter()
        .filter(|child| child.name.is_identifier(member_name));
    let procedures = named
        .clone()
        .filter(|child| crate::queries::is_procedure_symbol(AlSymbolKind::from(child.kind)));
    let from_another_object = caller.is_some_and(|caller| caller.outside(path, symbol));
    if let Some(child) = select_overload(procedures, lookup, from_another_object, |child| {
        let name = al_syntax::find_node_at_position(tree, content, child.selection_range.start)?;
        al_syntax::binding::outermost_name(name).parent()
    })? {
        return Ok(Some(ResolvedMember {
            name: child.name.clone(),
            type_info: child
                .detail
                .as_deref()
                .and_then(extract_return_type)
                .map(parse_type_expr),
            uri: Url::from_file_path(path).ok(),
            kind: ResolvedMemberKind::Procedure {
                range: Some(child.selection_range.into()),
                signature: format!(
                    "{}{}",
                    child.name,
                    child.detail.as_deref().unwrap_or_default()
                ),
                documentation: extract_doc_comment(
                    content,
                    child.selection_range.start.line as usize,
                ),
            },
        }));
    }
    if let Some(child) =
        named.find(|child| AlSymbolKind::from(child.kind) == AlSymbolKind::EnumMember)
    {
        return Ok(Some(ResolvedMember {
            name: child.name.clone(),
            type_info: Some(ResolvedType {
                type_name: "Enum".to_string(),
                type_subtype: Some(symbol.name.clone()),
            }),
            uri: Url::from_file_path(path).ok(),
            kind: ResolvedMemberKind::EnumValue {
                range: Some(child.selection_range.into()),
            },
        }));
    }

    // A record receiver (including WITH) binds the field even when
    // the table also declares a global with the same name.
    let field = tree
        .root_node()
        .named_descendant_for_byte_range(range.start_byte, range.end_byte)
        .filter(|node| node.range() == range)
        .and_then(|object| find_field_under(content, object, member_name))
        .map(|(field_type, field_range)| ResolvedMember {
            name: member_name.to_string(),
            type_info: Some(field_type),
            uri: Url::from_file_path(path).ok(),
            kind: ResolvedMemberKind::Field {
                range: Some(field_range),
            },
        });

    if let Some(field) = field {
        tracing::debug!(member = %member_name, "workspace_member: found field");
        return Ok(Some(field));
    }

    let resolver = al_syntax::TypeResolver::new(tree, content);
    for var in resolver.variables_at(symbol.selection_range.start) {
        if var.scope == al_syntax::VariableScope::Global && var.name.is_identifier(member_name) {
            tracing::debug!(
                member = %member_name,
                found = "variable",
                name = %var.name,
                type_name = %var.type_name,
                "workspace_member: found global variable"
            );
            return Ok(Some(ResolvedMember {
                name: var.name.clone(),
                type_info: Some(parse_type_expr(&super::type_text::variable_type_detail(
                    &var,
                ))),
                uri: Url::from_file_path(path).ok(),
                kind: ResolvedMemberKind::Variable {
                    range: Some(
                        // Direct conversion — see object_path_to_uri_and_range above
                        // for rationale.
                        al_syntax::ts_range_to_syntax(&var.range, content.as_bytes()).into(),
                    ),
                    scope: "global variable",
                },
            }));
        }
    }

    tracing::debug!(member = %member_name, path = %path.display(), "workspace_member: nothing found");
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_extension_and_its_caller_resolve_shared_package_names_in_their_own_scopes() {
        use crate::resolution::test_support::{resolve_member, table_entry, workspace_with};
        let mut first = table_entry(50111, "Ledger", vec![]);
        let mut second = table_entry(50112, "Ledger", vec![]);
        first.namespace = "Sales.Core".into();
        second.namespace = "Purchases.Core".into();
        let ws = workspace_with(vec![first, second]);
        let caller = Url::parse("file:///proj/Client.al").unwrap();
        let add = |name: &str, text: &str| {
            ws.file_index
                .add_file(PathBuf::from("/proj").join(name), text.to_string());
        };
        add(
            "Client.al",
            "namespace Jobs; using Sales.Core; codeunit 50110 Client {}",
        );
        add("Sales.al", "namespace Addons; using Sales.Core; tableextension 50113 SalesMore extends Ledger { procedure PrintEntry() begin end; }");
        add("Purchases.al", "namespace Addons; using Sales.Core; tableextension 50114 PurchaseMore extends Purchases.Core.Ledger { procedure ReturnEntry() begin end; }");
        add("Missing.al", "namespace Addons; tableextension 50115 MissingMore extends Missing.Core.Ledger { procedure BadEntry() begin end; }");
        let check = |ty: &str, expected: &[&str]| {
            let receiver = parse_type_expr(ty);
            let mut names = Vec::new();
            visit_receiver_sources(
                &ws,
                &receiver,
                Some((&caller, Position::default())),
                |source| {
                    names.extend(source.procedures(None, None).map(|(p, _)| p.name.clone()));
                },
            );
            assert_eq!(names, expected, "{ty}");
            for name in ["PrintEntry", "ReturnEntry", "BadEntry"] {
                assert_eq!(
                    resolve_member(&ws, &caller, &receiver, name).is_some(),
                    expected.contains(&name),
                    "{ty}.{name}"
                );
            }
        };
        check("Record Ledger", &["PrintEntry"]);
        check("Record Purchases.Core.Ledger", &["ReturnEntry"]);
        check("Record Missing.Core.Ledger", &[]);
        add(
            "Client.al",
            "namespace Jobs; using Sales.Core; using Purchases.Core; codeunit 50110 Client {}",
        );
        check("Record Ledger", &[]);
        check("Record Sales.Core.Ledger", &["PrintEntry"]);
    }

    /// A page extension of page "Customer" and a table extension of table
    /// "Customer" both add a `Refresh`; which one answers depends on the
    /// receiver, and a codeunit in the extension's file does not count.
    #[test]
    fn an_extension_member_comes_from_an_extension_of_the_receiver_s_kind() {
        let ws = Workspace::new();
        let page_path = std::path::PathBuf::from("/proj/CustCard.PageExt.al");
        ws.file_index.add_file(
            page_path.clone(),
            r#"pageextension 50102 "Cust Card Ext" extends Customer
{
    procedure Refresh()
    begin
    end;
}
"#
            .to_string(),
        );
        let table_path = std::path::PathBuf::from("/proj/Cust.TableExt.al");
        ws.file_index.add_file(
            table_path.clone(),
            r#"tableextension 50100 "Cust Ext" extends Customer
{
}

codeunit 50103 Helper
{
    procedure Recalculate()
    begin
    end;
}
"#
            .to_string(),
        );

        let from_page = workspace_extension_member(
            &ws,
            "Page",
            "Customer",
            &[],
            "Refresh",
            ProcedureLookup::ByName,
            None,
        )
        .unwrap()
        .expect("the page extension declares Refresh");
        assert_eq!(from_page.uri, Url::from_file_path(&page_path).ok());
        assert!(
            workspace_extension_member(
                &ws,
                "Record",
                "Customer",
                &[],
                "Refresh",
                ProcedureLookup::ByName,
                None
            )
            .unwrap()
            .is_none(),
            "a record receiver is not answered by a page extension"
        );
        assert!(
            workspace_extension_member(
                &ws,
                "Record",
                "Customer",
                &[],
                "Recalculate",
                ProcedureLookup::ByName,
                None
            )
            .unwrap()
            .is_none(),
            "a codeunit sharing the table extension's file is not the extension"
        );
        assert!(workspace_extension_member(
            &ws,
            "Codeunit",
            "Customer",
            &[],
            "Refresh",
            ProcedureLookup::ByName,
            None
        )
        .unwrap()
        .is_none());
    }

    /// The referring file declares the object itself, as its second object.
    /// Only the file's first object was compared, so the reference went to a
    /// same-named object elsewhere in the workspace.
    #[test]
    fn resolve_object_path_prefers_the_current_file_s_second_object() {
        let ws = Workspace::new();
        let elsewhere = std::path::PathBuf::from("/other/Helper.al");
        let current = std::path::PathBuf::from("/proj/Posting.al");
        ws.file_index
            .add_file(elsewhere, "codeunit 60100 Helper\n{\n}\n".to_string());
        ws.file_index.add_file(
            current.clone(),
            "table 50200 \"Posting Buffer\"\n{\n}\n\ncodeunit 50100 Helper\n{\n}\n".to_string(),
        );
        let uri = Url::from_file_path(&current).unwrap();

        assert_eq!(
            resolve_object_path(&ws, Some(&uri), "Helper", Some("Codeunit")),
            Some(current.clone())
        );
        assert_eq!(
            resolve_object_path(&ws, Some(&uri), "Helper", None),
            Some(current)
        );
    }

    /// A setup table and its card share a name, which is the usual AL
    /// convention. `object_path` returns whichever file was indexed last, so
    /// editing the table used to make `Setup.Field` resolve to the page.
    #[test]
    fn resolve_object_path_prefers_the_receiver_s_own_al_type() {
        let ws = Workspace::new();
        let table_path = std::path::PathBuf::from("/proj/Tab50100.al");
        let page_path = std::path::PathBuf::from("/proj/Pag50100.al");
        ws.file_index.add_file(
        table_path.clone(),
        "table 50100 \"Sales Setup\"\n{\n    fields\n    {\n        field(1; \"Posting No. Series\"; Code[20]) { }\n    }\n}"
            .to_string(),
    );
        ws.file_index.add_file(
            page_path.clone(),
            "page 50100 \"Sales Setup\"\n{\n    SourceTable = \"Sales Setup\";\n}".to_string(),
        );
        // Re-index the table: it moves to the back of the owners list, which is
        // exactly what used to flip the result.
        ws.file_index.add_file(
        table_path.clone(),
        "table 50100 \"Sales Setup\"\n{\n    fields\n    {\n        field(1; \"Posting No. Series\"; Code[20]) { }\n    }\n}"
            .to_string(),
    );

        assert_eq!(
            resolve_object_path(&ws, None, "Sales Setup", Some("Record")),
            Some(table_path)
        );
        assert_eq!(
            resolve_object_path(&ws, None, "Sales Setup", Some("Page")),
            Some(page_path)
        );
    }
}
