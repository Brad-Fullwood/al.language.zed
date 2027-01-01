//! What a resolved receiver offers at a completion request.
//!
//! The candidates come from workspace globals, procedures and fields, from the
//! composed members of a symbol-package object, and from the CodeAnalysis
//! builtin catalog. Documentation for symbol-package procedures is parsed once
//! per symbol-index generation, because otherwise every keystroke after a `.`
//! re-read and re-parsed several thousand lines of extracted source.

use al_syntax::{binding::ObsoleteState, IdentifierText};
use std::path::{Path, PathBuf};

use al_workspace::{Workspace, WorkspaceStateError};

use crate::queries::{AlSymbolKind, Position};

use super::fields::{field_decl_nodes, field_type, parse_field_node};
use super::members::{builtin_for, builtin_methods, composed_members_for, RECORD_SYSTEM_FIELDS};
use super::type_text::{
    doc_comment_at, format_builtin_signature, format_method_signature, variable_type_detail,
};
use super::workspace_objects::visit_receiver_sources;
use super::xml_doc::format_xml_doc;
use super::ResolvedType;

/// Read attributes on this declaration once. Overloads with the same
/// name may differ on both flags.
#[derive(Default)]
pub(crate) struct ProcedureAttributes {
    pub deprecated: bool,
    is_try: bool,
}

impl ProcedureAttributes {
    pub fn read(procedure: Option<tree_sitter::Node>, source: &[u8]) -> Self {
        let mut result = Self::default();
        if let Some(node) = procedure {
            for (name, _) in al_insight::calls::procedure_attribute_nodes(node, source) {
                result.deprecated |= name.eq_ignore_ascii_case("Obsolete");
                result.is_try |= name.eq_ignore_ascii_case("TryFunction");
            }
        }
        result
    }
}

/// Transport-agnostic completion candidate returned by resolution helpers.
/// Callers in al-lsp convert this to `tower_lsp::lsp_types::CompletionItem`.
#[derive(Debug, Clone)]
pub(crate) struct CompletionCandidate {
    pub label: String,
    pub kind: CompletionCandidateKind,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    pub insert_text: Option<String>,
    pub sort_text: Option<String>,
    pub deprecated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompletionCandidateKind {
    Variable,
    Method { call_score: Option<usize> },
    Field,
    EnumMember,
}

impl CompletionCandidate {
    // Dedup keeps the first signature. Honour exact argument matches before
    // preferring a current overload on a tie, including an unfinished call.
    fn overload_order(&self) -> (std::cmp::Reverse<Option<usize>>, bool) {
        let CompletionCandidateKind::Method { call_score } = self.kind else {
            unreachable!("only method groups are ranked")
        };
        (std::cmp::Reverse(call_score), self.deprecated)
    }
}

/// `procedure name (lowercased) -> formatted XML doc` for one symbol-package
/// source file.
type ProcDocs = std::sync::Arc<std::collections::HashMap<String, String>>;

/// Documentation maps per symbol-package source file, with the symbol-index
/// generation they were built from.
///
/// `completion_items_for_receiver` runs on every `textDocument/completion`
/// request, so without this each keystroke after `Cust.` re-read the extracted
/// Customer source from disk twice and ran a full tree-sitter parse plus
/// document-symbol extraction over several thousand lines, all of it to fill
/// in the `documentation` field of the completion items. The extracted source
/// only changes when the package does, which is what the generation tracks.
static SYMBOL_PACKAGE_DOCS: std::sync::LazyLock<
    std::sync::RwLock<std::collections::HashMap<PathBuf, (u64, ProcDocs)>>,
> = std::sync::LazyLock::new(|| std::sync::RwLock::new(std::collections::HashMap::new()));

/// How many source files `SYMBOL_PACKAGE_DOCS` keeps. A package reload moves
/// the generation but leaves the paths of older package versions, so without
/// a cap the map grows for the whole session.
const MAX_SYMBOL_PACKAGE_DOC_FILES: usize = 1024;

/// Insert into a documentation cache of at most `cap` files. At the cap it
/// drops the files of other generations first, then every file.
fn insert_capped_docs(
    cache: &mut std::collections::HashMap<PathBuf, (u64, ProcDocs)>,
    path: &Path,
    generation: u64,
    docs: ProcDocs,
    cap: usize,
) {
    if !cache.contains_key(path) && cache.len() >= cap {
        cache.retain(|_, (cached_generation, _)| *cached_generation == generation);
        if cache.len() >= cap {
            cache.clear();
        }
    }
    cache.insert(path.to_path_buf(), (generation, docs));
}

/// The documentation map for one already-extracted symbol-package source file.
///
/// `symbols` are the preprocessor symbols of the package's manifest. The cache
/// keys on the package generation alone: it moves whenever a package reloads,
/// which is when the symbols can change.
fn proc_docs_for_file(path: &Path, generation: u64, symbols: &[String]) -> ProcDocs {
    {
        let cache = SYMBOL_PACKAGE_DOCS
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((cached_generation, docs)) = cache.get(path) {
            if *cached_generation == generation {
                return std::sync::Arc::clone(docs);
            }
        }
    }
    let mut map = std::collections::HashMap::new();
    if let Ok(content) = std::fs::read_to_string(path) {
        let result = al_syntax::AlParser::parse_quick_with_symbols(&content, symbols);
        let lines = al_syntax::SourceLines::new(content.as_bytes());
        for symbol in al_syntax::extract_document_symbols(&result.tree, &content) {
            let Some(children) = symbol.children else {
                continue;
            };
            for child in children {
                if !crate::queries::is_procedure_symbol(AlSymbolKind::from(child.kind)) {
                    continue;
                }
                if let Some(doc) = doc_comment_at(&lines, child.selection_range.start.line as usize)
                {
                    map.entry(child.name.identifier_key())
                        .or_insert_with(|| format_xml_doc(&doc));
                }
            }
        }
    }
    let docs: ProcDocs = std::sync::Arc::new(map);
    let mut cache = SYMBOL_PACKAGE_DOCS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    insert_capped_docs(
        &mut cache,
        path,
        generation,
        std::sync::Arc::clone(&docs),
        MAX_SYMBOL_PACKAGE_DOC_FILES,
    );
    docs
}

/// The preprocessor symbols of the package `entry` comes from, so the `#if`
/// branches of its source resolve as they do for the owning app. Empty when
/// the package has no app path or its index cannot be built.
fn manifest_symbols(
    workspace: &Workspace,
    entry: &al_symbols::SymbolEntry,
) -> std::sync::Arc<[String]> {
    let Some(app_path) = workspace.symbols.app_path_for_entry(entry) else {
        return std::sync::Arc::from(Vec::<String>::new());
    };
    match al_symbols::source_index::get_or_build(&app_path) {
        Ok(index) => index.preprocessor_symbols(),
        Err(error) => {
            tracing::warn!(
                package = %app_path.display(),
                %error,
                "symbol package docs: parsing without the manifest symbols"
            );
            std::sync::Arc::from(Vec::<String>::new())
        }
    }
}

/// Procedure documentation for a symbol-package object, one map per source
/// file the package ships for it (the same sources go-to-definition opens).
/// Empty when the package ships none, and completion then shows no
/// documentation.
fn symbol_package_proc_docs(
    workspace: &Workspace,
    object_name: &str,
    al_type: &str,
    caller: Option<&url::Url>,
) -> Vec<ProcDocs> {
    let generation = workspace.symbols.package_generation();
    super::members::package_objects(workspace, object_name, al_type, caller)
        .into_iter()
        .filter_map(|entry| {
            let path = crate::queries::virtual_file_path(workspace, &entry)?;
            let symbols = manifest_symbols(workspace, &entry);
            Some(proc_docs_for_file(&path, generation, &symbols))
        })
        .filter(|docs| !docs.is_empty())
        .collect()
}

/// The documentation for `name` in the first map that carries it.
fn proc_doc(docs: &[ProcDocs], name: &str) -> Option<String> {
    if docs.is_empty() {
        return None;
    }
    let key = name.identifier_key();
    docs.iter().find_map(|map| map.get(&key).cloned())
}

/// Resolution primitive: given a [`super::resolve_expression_type`]-resolved receiver,
/// return the transport-agnostic completion candidates available on it (workspace
/// globals + procedures + fields, composed `.app` members, builtin methods from
/// the semantic cache). The query layer (`queries::completions`) orchestrates this
/// with `resolve_expression_type` and converts the result to LSP `CompletionItem`s.
///
/// Deliberately kept here, not in `queries/`: it is a peer of
/// `resolve_expression_type`, returns the resolution-owned (already
/// transport-agnostic) [`CompletionCandidate`], and depends on six private
/// resolution helpers (`receiver_object`, `composed_members_for`,
/// `variable_type_detail`/`format_method_signature`/`format_builtin_signature`,
/// `workspace_field_items`). Moving it would force those internals to `pub(crate)`
/// and split two tightly-coupled resolution calls across the layer boundary —
/// increasing coupling, not reducing it.
#[cfg(test)]
pub(crate) fn completion_items_for_receiver(
    workspace: &Workspace,
    receiver: &ResolvedType,
) -> Result<Vec<CompletionCandidate>, WorkspaceStateError> {
    member_items(workspace, receiver, None, MemberList::Instance, |_| Some(0))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemberList {
    Fields,
    Instance,
    This,
}

impl MemberList {
    pub(crate) fn for_receiver(expr: &str) -> Self {
        if expr.trim().eq_ignore_ascii_case("this") {
            Self::This
        } else {
            Self::Instance
        }
    }
}

/// Field designators never need method documentation or compiler metadata.
pub(crate) fn field_items(
    workspace: &Workspace,
    receiver: &ResolvedType,
    caller: (&url::Url, Position),
) -> Result<Vec<CompletionCandidate>, WorkspaceStateError> {
    member_items(
        workspace,
        receiver,
        Some(caller),
        MemberList::Fields,
        |_| Some(0),
    )
}

/// Match against declarations while they are available. Re-resolving by
/// label here loses overloads and repeats the whole receiver lookup.
#[derive(Clone, Copy)]
pub(crate) enum Callable<'a> {
    Source(
        &'a al_syntax::SyntaxDocumentSymbol,
        Option<tree_sitter::Node<'a>>,
    ),
    Package(&'a al_symbols::MethodSymbol),
    Builtin(super::globals::Function<'a>),
}

pub(crate) fn member_items(
    workspace: &Workspace,
    receiver: &ResolvedType,
    caller: Option<(&url::Url, Position)>,
    list: MemberList,
    score: impl Fn(Callable<'_>) -> Option<usize>,
) -> Result<Vec<CompletionCandidate>, WorkspaceStateError> {
    let fields_only = list == MemberList::Fields;
    tracing::debug!(
        receiver = %receiver.type_name,
        receiver_subtype = ?receiver.type_subtype,
        "completion_items_for_receiver: start"
    );
    let mut items = Vec::new();
    let mut workspace_vars = 0usize;
    let mut workspace_symbols = 0usize;
    let mut workspace_fields = 0usize;
    let mut index_methods = 0usize;
    let mut index_fields = 0usize;
    let mut builtin_count = 0usize;

    if let Some(subtype) = receiver.type_subtype.as_deref() {
        visit_receiver_sources(workspace, receiver, caller, |mut source| {
            if receiver.type_name.eq_ignore_ascii_case("Record") {
                let within = source.range.start_byte..source.range.end_byte;
                let fields = workspace_field_items_where(source.text, source.tree, |node| {
                    within.contains(&node.start_byte())
                });
                workspace_fields += fields.len();
                items.extend(fields);
            }
            if fields_only {
                return;
            }
            // A variable of the current object's type, even Rec, is a
            // separate receiver. Only this. can name private members.
            source.external |= list != MemberList::This;
            let lines = al_syntax::SourceLines::new(source.text.as_bytes());
            if !source.external {
                let resolver = al_syntax::TypeResolver::new(source.tree, source.text);
                let start = source.range.start_point;
                let position = al_syntax::SyntaxPosition {
                    line: start.row as u32,
                    character: al_syntax::byte_col_to_utf16_col(
                        lines.line(start.row),
                        start.column,
                    ),
                };
                for var in resolver
                    .variables_at(position)
                    .into_iter()
                    .filter(|var| var.scope == al_syntax::VariableScope::Global)
                {
                    workspace_vars += 1;
                    items.push(CompletionCandidate {
                        detail: Some(variable_type_detail(&var)),
                        label: var.name,
                        kind: CompletionCandidateKind::Variable,
                        documentation: None,
                        insert_text: None,
                        sort_text: None,
                        deprecated: false,
                    });
                }
            }
            let start = items.len();
            for (child, declaration) in source.procedures(None, Some(&lines)) {
                workspace_symbols += 1;
                let attributes = ProcedureAttributes::read(declaration, source.text.as_bytes());
                let documentation =
                    doc_comment_at(&lines, child.selection_range.start.line as usize)
                        .map(|d| format_xml_doc(&d));
                items.push(CompletionCandidate {
                    label: child.name.clone(),
                    kind: CompletionCandidateKind::Method {
                        call_score: score(Callable::Source(child, declaration)),
                    },
                    detail: child.detail.as_ref().map(|detail| {
                        // Workspace signatures reflect the written declaration.
                        // AL supplies the implicit Boolean in compiled symbols.
                        if detail.ends_with(')') && attributes.is_try {
                            format!("{detail}: Boolean")
                        } else {
                            detail.clone()
                        }
                    }),
                    documentation,
                    insert_text: None,
                    sort_text: None,
                    deprecated: attributes.deprecated,
                });
            }
            items[start..].sort_by_key(CompletionCandidate::overload_order);
        });

        let uri = caller.map(|(uri, _)| uri);
        let pkg_docs = if fields_only {
            Vec::new()
        } else {
            symbol_package_proc_docs(workspace, subtype, &receiver.type_name, uri)
        };
        for members in composed_members_for(workspace, subtype, &receiver.type_name, caller) {
            if !fields_only {
                let start = items.len();
                for method in members.methods() {
                    index_methods += 1;
                    items.push(CompletionCandidate {
                        label: method.name.clone(),
                        kind: CompletionCandidateKind::Method {
                            call_score: score(Callable::Package(method)),
                        },
                        detail: Some(format_method_signature(
                            method.name.as_str(),
                            &method.parameters,
                            method.return_type.as_deref(),
                        )),
                        documentation: proc_doc(&pkg_docs, &method.name),
                        insert_text: None,
                        sort_text: None,
                        deprecated: method.obsolete_attribute().is_some(),
                    });
                }
                // Prefer an active overload when it fits the edit, without
                // letting a built-in shadow a procedure on the receiver.
                items[start..].sort_by_key(CompletionCandidate::overload_order);
            }
            for field in members.fields() {
                index_fields += 1;
                items.push(CompletionCandidate {
                    label: field.name.clone(),
                    kind: CompletionCandidateKind::Field,
                    detail: Some(field.type_name.clone()),
                    documentation: None,
                    insert_text: None,
                    sort_text: None,
                    deprecated: field
                        .properties
                        .iter()
                        .any(al_symbols::PropertyValue::is_pending),
                });
            }
        }
    }

    if receiver.type_name.eq_ignore_ascii_case("Record") && receiver.type_subtype.is_some() {
        for (name, type_name) in RECORD_SYSTEM_FIELDS {
            items.push(CompletionCandidate {
                label: name.to_string(),
                kind: CompletionCandidateKind::Field,
                detail: Some(type_name.to_string()),
                documentation: Some("Platform-owned system field".to_string()),
                insert_text: None,
                sort_text: None,
                deprecated: false,
            });
        }
    }

    if fields_only {
        quote_member_names(&mut items);
        return Ok(items);
    }

    if workspace_vars != 0 && receiver.type_name.eq_ignore_ascii_case("Record") {
        // A global and a field can share a name, but this.Name then
        // gives AL0275. Rec.Name still binds the field unambiguously.
        let globals: std::collections::HashSet<_> = items
            .iter()
            .filter(|item| item.kind == CompletionCandidateKind::Variable)
            .map(|item| item.label.identifier_key())
            .collect();
        let ambiguous: std::collections::HashSet<_> = items
            .iter()
            .filter(|item| item.kind == CompletionCandidateKind::Field)
            .map(|item| item.label.identifier_key())
            .filter(|name| globals.contains(name))
            .collect();
        if !ambiguous.is_empty() {
            items.retain(|item| {
                !matches!(
                    item.kind,
                    CompletionCandidateKind::Variable | CompletionCandidateKind::Field
                ) || !ambiguous.contains(&item.label.identifier_key())
            });
        }
    }

    let cache = workspace
        .semantic_cache
        .read()
        .map_err(|_| WorkspaceStateError::Poisoned {
            component: "semantic_cache",
        })?;
    if let Some(builtin) = builtin_for(&cache, receiver) {
        let start = items.len();
        let deprecated = super::globals::deprecation_check(workspace, caller.map(|(uri, _)| uri));
        for method in builtin_methods(workspace, caller.map(|(uri, _)| uri), builtin, receiver) {
            builtin_count += 1;
            items.push(CompletionCandidate {
                label: method.name.clone(),
                kind: CompletionCandidateKind::Method {
                    call_score: score(Callable::Builtin(super::globals::Function::Compiler(
                        &method,
                    ))),
                },
                detail: Some(format_builtin_signature(&method)),
                documentation: if method.documentation.is_empty() {
                    None
                } else {
                    Some(method.documentation.clone())
                },
                insert_text: None,
                sort_text: None,
                deprecated: deprecated(super::globals::Function::Compiler(&method)),
            });
        }
        items[start..].sort_by_key(CompletionCandidate::overload_order);
    }
    drop(cache);

    if builtin_count == 0 && receiver.type_name.eq_ignore_ascii_case("Record") {
        // The semantic cache carries `TableClass` only once a Microsoft AL
        // toolchain has been found and its metadata extracted. An editor
        // install usually has no toolchain, and `Customer.` then offered the
        // table's own fields and procedures but not one platform method. The
        // bundled catalog was generated from that same `TableClass` metadata,
        // so use it when the cache has nothing. Names only: a real cache
        // supplies signatures, and its entries are added first, so dedup keeps
        // them.
        for name in al_syntax::language_data::record_methods() {
            builtin_count += 1;
            items.push(CompletionCandidate {
                label: name.clone(),
                kind: CompletionCandidateKind::Method {
                    call_score: Some(0),
                },
                detail: Some("Record method".to_string()),
                documentation: None,
                insert_text: None,
                sort_text: None,
                deprecated: false,
            });
        }
    }

    tracing::debug!(
        receiver = %receiver.type_name,
        workspace_vars,
        workspace_symbols,
        workspace_fields,
        index_methods,
        index_fields,
        builtin_methods = builtin_count,
        total = items.len(),
        "completion_items_for_receiver: done"
    );
    quote_member_names(&mut items);
    Ok(items)
}

/// A member whose name is not a plain identifier (`No.`, `Loyalty Tier`)
/// has to be written quoted: inserting the label gave `Cust.No.`, which does
/// not compile. Object-name completions already quote the same way.
fn quote_member_names(items: &mut [CompletionCandidate]) {
    for item in items {
        if item.insert_text.is_some() {
            continue;
        }
        let quote = if item.kind == CompletionCandidateKind::EnumMember {
            // A value such as "begin" still needs quotes after :: (AL0107).
            crate::queries::rename::needs_quoting(&item.label)
        } else {
            crate::queries::completions::needs_quoting(&item.label)
        };
        if quote {
            item.insert_text = Some(format!("\"{}\"", item.label.replace('"', "\"\"")));
        }
    }
}

fn option_items(name: &str, values: impl IntoIterator<Item = String>) -> Vec<CompletionCandidate> {
    let mut items: Vec<_> = values
        .into_iter()
        // An omitted ordinal has no spelling. A single space is a real name.
        .filter(|value| !value.is_empty())
        .map(|value| CompletionCandidate {
            detail: Some(format!("{name}::{value}")),
            label: value,
            kind: CompletionCandidateKind::EnumMember,
            documentation: None,
            insert_text: None,
            sort_text: None,
            deprecated: false,
        })
        .collect();
    quote_member_names(&mut items);
    items
}

pub(crate) fn enum_completion_items(
    workspace: &Workspace,
    enum_type: &ResolvedType,
    caller: Option<(&url::Url, Position)>,
) -> Result<Vec<CompletionCandidate>, WorkspaceStateError> {
    // For enum access, the name might be the type_name (for system enums used directly)
    // or the type_subtype (for Enum "MyEnum" declarations)
    let enum_name = enum_type
        .type_subtype
        .as_deref()
        .unwrap_or(&enum_type.type_name);
    tracing::debug!(enum_name = %enum_name, type_name = %enum_type.type_name, "enum_completion_items: start");

    // `Action::OK` and a variable declared as `Enum "Action"` are
    // different types. Do not let composed package values hide the system
    // option, or leak system values into a declared application enum.
    if enum_type.type_subtype.is_none() {
        if al_syntax::type_resolver::option_keyword(enum_name).is_some() {
            let ty = al_emit::type_text::TypeShape::parse(enum_name);
            return Ok(option_items("Option", ty.option_members));
        }
        let cache = workspace
            .semantic_cache
            .read()
            .map_err(|_| WorkspaceStateError::Poisoned {
                component: "semantic_cache",
            })?;
        if let Some(bt) = cache
            .get_type(enum_name)
            .filter(|bt| !bt.enum_values.is_empty())
        {
            return Ok(option_items(&bt.name, bt.enum_values.iter().cloned()));
        }
    }

    let mut items = Vec::new();
    let mut workspace_values = 0usize;
    let mut index_values = 0usize;

    // Read the current file index, just like definition. An enum extension
    // is filed under its own name and can change before package composition
    // is refreshed.
    let receiver = ResolvedType {
        type_name: "Enum".into(),
        type_subtype: Some(enum_name.into()),
    };
    visit_receiver_sources(workspace, &receiver, caller, |source| {
        let lines = al_syntax::SourceLines::new(source.text.as_bytes());
        for child in source.children() {
            if AlSymbolKind::from(child.kind) != AlSymbolKind::EnumMember || child.name.is_empty() {
                continue;
            }
            let state = lines
                .node_at_position(source.tree, child.selection_range.start)
                .and_then(|node| {
                    al_syntax::binding::ancestors(node)
                        .find(|n| n.kind() == "enum_value_declaration")
                })
                .and_then(|node| ObsoleteState::on(node, source.text.as_bytes()));
            if state.is_some_and(ObsoleteState::is_unavailable) {
                continue;
            }
            workspace_values += 1;
            items.push(CompletionCandidate {
                label: child.name.clone(),
                kind: CompletionCandidateKind::EnumMember,
                detail: child.detail.clone(),
                documentation: None,
                insert_text: None,
                sort_text: None,
                deprecated: state == Some(ObsoleteState::Pending),
            });
        }
    });

    // Package composition may still contain workspace values from before
    // an edit. Use the same filtered view as member hover and completion.
    for value in composed_members_for(workspace, enum_name, "Enum", caller)
        .iter()
        .flat_map(|members| members.enum_values())
        // The compiler omits Name for gaps in published enums. A single
        // space is a real quoted identifier.
        .filter(|value| !value.name.is_empty())
    {
        index_values += 1;
        items.push(CompletionCandidate {
            label: value.name.clone(),
            kind: CompletionCandidateKind::EnumMember,
            detail: Some(format!("value({})", value.ordinal)),
            documentation: None,
            insert_text: None,
            sort_text: None,
            deprecated: value.is_obsolete,
        });
    }

    tracing::debug!(
        enum_name = %enum_name,
        workspace_values,
        index_values,
        total = items.len(),
        "enum_completion_items: done"
    );
    quote_member_names(&mut items);
    Ok(items)
}

#[cfg(test)]
fn workspace_field_items(content: &str, tree: &tree_sitter::Tree) -> Vec<CompletionCandidate> {
    workspace_field_items_where(content, tree, |_| true)
}

fn workspace_field_items_where(
    content: &str,
    tree: &tree_sitter::Tree,
    keep: impl Fn(tree_sitter::Node) -> bool,
) -> Vec<CompletionCandidate> {
    let src = content.as_bytes();
    field_decl_nodes(tree, src)
        .into_iter()
        .filter(|node| keep(*node))
        .filter_map(|node| {
            let (name_part, ty, _) = parse_field_node(node, content)?;
            let state = node
                .parent()
                .and_then(|field| ObsoleteState::on(field, src));
            if state.is_some_and(ObsoleteState::is_unavailable) {
                return None;
            }
            Some(CompletionCandidate {
                label: al_syntax::clean_identifier(name_part),
                kind: CompletionCandidateKind::Field,
                detail: Some(field_type(node, content, ty).into_owned()),
                documentation: None,
                insert_text: None,
                sort_text: None,
                deprecated: state == Some(ObsoleteState::Pending),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_symbols::MethodSymbol;

    use crate::resolution::test_support::{
        completion_items_for_receiver, enum_completion_items, enum_entry, enum_ext_entry,
        enum_value, field, table_entry, table_ext_entry, tree_of, workspace_with,
    };

    /// The documentation map is read and parsed once per generation. Deleting
    /// the file between the two calls proves the second one did not go to disk,
    /// and bumping the generation proves a package reload invalidates it.
    #[test]
    fn symbol_package_docs_are_parsed_once_per_generation() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("Cod50100.al");
        std::fs::write(
        &path,
        "codeunit 50100 \"Helper\"\n{\n    /// <summary>Posts the document.</summary>\n    procedure Post()\n    begin\n    end;\n}\n",
    )
    .expect("write");

        let first = proc_docs_for_file(&path, 7, &[]);
        assert!(first.contains_key("post"), "got {first:?}");

        std::fs::remove_file(&path).expect("remove");
        let second = proc_docs_for_file(&path, 7, &[]);
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "the second lookup re-read and re-parsed the source"
        );

        // A new package generation drops what the old one produced.
        let after_reload = proc_docs_for_file(&path, 8, &[]);
        assert!(after_reload.is_empty());
    }

    /// At the cap the files of older generations go first, then all files.
    #[test]
    fn the_package_doc_cache_stays_under_its_cap() {
        let mut cache = std::collections::HashMap::new();
        let docs = || ProcDocs::default();
        let path = |i: usize| PathBuf::from(format!("/pkg/{i}.al"));
        for i in 0..3 {
            insert_capped_docs(&mut cache, &path(i), 1, docs(), 4);
        }
        insert_capped_docs(&mut cache, &path(3), 2, docs(), 4);
        insert_capped_docs(&mut cache, &path(4), 2, docs(), 4);
        let mut kept: Vec<_> = cache.keys().cloned().collect();
        kept.sort();
        assert_eq!(kept, vec![path(3), path(4)]);
        for i in 5..7 {
            insert_capped_docs(&mut cache, &path(i), 2, docs(), 4);
        }
        insert_capped_docs(&mut cache, &path(7), 2, docs(), 4);
        assert_eq!(cache.len(), 1);
        assert!(cache.len() <= 4);
    }

    #[test]
    fn workspace_field_items_lists_fields() {
        let text = "table 1 T\n{\n    fields\n    {\n        field(1; Name; Text[50]) { }\n        field(2; \"Ørn\"; Integer) { }\n        field(50; \"Amount (LCY)\"; Decimal) { }\n    }\n}";
        let items = workspace_field_items(text, &tree_of(text));
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"Name"));
        assert!(labels.contains(&"Ørn"));
        assert!(labels.contains(&"Amount (LCY)"), "got {labels:?}");
    }

    #[test]
    fn completion_items_include_extension_added_members() {
        let ws = workspace_with(vec![
            table_entry(18, "Customer", vec![field(1, "No.", "Code")]),
            table_ext_entry(
                50100,
                "Cust Ext",
                "Customer",
                vec![field(50100, "Loyalty Points", "Integer")],
                vec![MethodSymbol {
                    name: "AddPoints".into(),
                    parameters: Vec::new(),
                    return_type: None,
                    attributes: Vec::new(),
                    is_local: false,
                    is_internal: false,
                    is_protected: false,
                }],
            ),
        ]);
        let receiver = ResolvedType {
            type_name: "Record".to_string(),
            type_subtype: Some("Customer".to_string()),
        };

        let items = completion_items_for_receiver(&ws, &receiver);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"No."), "base field present");
        assert!(
            labels.contains(&"Loyalty Points"),
            "extension field present"
        );
        assert!(labels.contains(&"AddPoints"), "extension method present");
    }

    #[test]
    fn dependency_menus_exclude_internal_and_local_methods() {
        let ws = Workspace::new();
        let bytes = include_bytes!("../../../al-emit/tests/fixtures/package/alc.app");
        ws.symbols.load_package_bytes(bytes).unwrap();
        for (kind, name, public, internal, local) in [
            ("Codeunit", "Probe Mgt.", "GetLabel", "Hidden", "OnThing"),
            ("Record", "Doc Tab.A", "P1", "P3", "OnX"),
        ] {
            let receiver = ResolvedType {
                type_name: kind.into(),
                type_subtype: Some(name.into()),
            };
            let items = completion_items_for_receiver(&ws, &receiver);
            let labels: Vec<_> = items.iter().map(|item| item.label.as_str()).collect();
            assert!(labels.contains(&public), "{name}: {labels:?}");
            assert!(!labels.contains(&internal), "{name}: {labels:?}");
            assert!(!labels.contains(&local), "{name}: {labels:?}");
        }
    }

    /// Without a Microsoft AL toolchain the semantic cache is empty, which is
    /// what an editor install and a CI runner both look like. Member
    /// completion on a Record must still offer the platform methods.
    #[test]
    fn record_completion_offers_platform_methods_with_an_empty_semantic_cache() {
        let ws = workspace_with(vec![table_entry(
            18,
            "Customer",
            vec![field(1, "No.", "Code")],
        )]);
        assert!(
            ws.semantic_cache.read().unwrap().is_empty(),
            "this test is about the no-toolchain case"
        );
        let receiver = ResolvedType {
            type_name: "Record".to_string(),
            type_subtype: Some("Customer".to_string()),
        };

        let items = completion_items_for_receiver(&ws, &receiver);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"No."), "the table's own field");
        for method in ["FindSet", "Insert", "Modify", "SetRange", "CalcFields"] {
            assert!(labels.contains(&method), "{method} missing from {labels:?}");
        }
    }

    /// A loaded cache carries signatures, so its entries must survive dedup
    /// against the bare names in the bundled catalog.
    #[test]
    fn a_loaded_semantic_cache_supplies_the_record_method_signatures() {
        let ws = workspace_with(vec![table_entry(
            18,
            "Customer",
            vec![field(1, "No.", "Code")],
        )]);
        al_workspace::set_builtins(
            &ws,
            vec![al_semantic::BuiltinType {
                name: "TableClass".to_string(),
                methods: vec![al_semantic::BuiltinMethod {
                    is_static: false,
                    on_prem_only: false,
                    deprecated_since: None,
                    name: "FindSet".to_string(),
                    parameters: Vec::new(),
                    return_type: Some("Boolean".to_string()),
                    documentation: "Finds a set of records".to_string(),
                }],
                enum_values: Vec::new(),
            }],
            "17.0.0.0",
        );
        let receiver = ResolvedType {
            type_name: "Record".to_string(),
            type_subtype: Some("Customer".to_string()),
        };

        let items = completion_items_for_receiver(&ws, &receiver);
        let find_set: Vec<&CompletionCandidate> = items
            .iter()
            .filter(|item| item.label == "FindSet")
            .collect();
        assert_eq!(find_set.len(), 1, "the catalog must not be added as well");
        assert_eq!(
            find_set[0].documentation.as_deref(),
            Some("Finds a set of records"),
            "the cache entry must be the one kept"
        );
    }

    #[test]
    fn enum_completion_follows_edits_to_just_the_target_extension() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            PathBuf::from("/test/Color.al"),
            "enum 51100 Color { Extensible = true; value(0; Red) { } }".into(),
        );
        let receiver = ResolvedType {
            type_name: "Enum".into(),
            type_subtype: Some("Color".into()),
        };
        let path = PathBuf::from("/test/Colors.al");
        for name in ["Blue", "Sea Green"] {
            ws.file_index.add_file(
                path.clone(),
                format!(
                    r#"enumextension 51101 Extra extends Color {{ value(51101; "{name}") {{ }} }}
enumextension 51102 Wrong extends Shape {{ value(51102; Circle) {{ }} }}"#
                ),
            );
            let items = enum_completion_items(&ws, &receiver);
            let labels: Vec<_> = items.iter().map(|item| item.label.as_str()).collect();
            assert_eq!(labels, ["Red", name]);
        }
        ws.file_index
            .add_file(path, "enumextension 51101 Extra extends Color { }".into());
        let items = enum_completion_items(&ws, &receiver);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "Red");
    }

    #[test]
    fn option_values_remain_available_without_introducing_an_enum_type() {
        let mut option = enum_entry(-1, "Priority", vec![enum_value("High", 1)]);
        option.synthetic = true;
        let ws = workspace_with(vec![option]);
        let unrelated = ResolvedType {
            type_name: "Enum".into(),
            type_subtype: Some("Priority".into()),
        };
        assert!(enum_completion_items(&ws, &unrelated).is_empty());
        let receiver = ResolvedType {
            type_name: "Option High".into(),
            type_subtype: None,
        };
        let items = enum_completion_items(&ws, &receiver);
        assert_eq!(
            items
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>(),
            ["High"]
        );
        let uri = url::Url::parse("file:///Main.al").unwrap();
        assert!(crate::resolution::workspace_objects::declared_object(
            &ws, &uri, "Priority", "Enum", None
        )
        .is_none());
    }

    #[test]
    fn unnamed_enum_ordinals_are_not_values_but_a_space_is() {
        let ws = workspace_with(vec![
            enum_entry(50000, "Phase", vec![enum_value("", 0), enum_value(" ", 1)]),
            enum_ext_entry(
                50001,
                "Extra",
                "Phase",
                vec![enum_value("", 2), enum_value("Done", 3)],
            ),
        ]);
        let items = enum_completion_items(
            &ws,
            &ResolvedType {
                type_name: "Enum".into(),
                type_subtype: Some("Phase".into()),
            },
        );
        assert_eq!(items.len(), 2);
        let space = items.iter().find(|item| item.label == " ").unwrap();
        assert_eq!(space.insert_text.as_deref(), Some(r#"" ""#));
        assert_eq!(space.detail.as_deref(), Some("value(1)"));
        assert!(items.iter().any(|item| item.label == "Done"));
    }

    #[test]
    fn enum_completion_items_include_extension_values() {
        let ws = workspace_with(vec![
            enum_entry(
                50000,
                "Color",
                vec![enum_value("Red", 0), enum_value("Green", 1)],
            ),
            enum_ext_entry(50001, "Color Ext", "Color", vec![enum_value("Blue", 2)]),
        ]);
        let enum_type = ResolvedType {
            type_name: "Enum".to_string(),
            type_subtype: Some("Color".to_string()),
        };

        let items = enum_completion_items(&ws, &enum_type);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"Red"), "base value present");
        assert!(labels.contains(&"Green"), "base value present");
        assert!(labels.contains(&"Blue"), "extension value present");
    }

    #[test]
    fn record_completions_include_all_platform_system_fields() {
        let ws = Workspace::new();
        let receiver = ResolvedType {
            type_name: "Record".to_string(),
            type_subtype: Some("Customer".to_string()),
        };

        let items = completion_items_for_receiver(&ws, &receiver);
        for (name, type_name) in RECORD_SYSTEM_FIELDS {
            let item = items
                .iter()
                .find(|item| item.label == name)
                .unwrap_or_else(|| panic!("{name} completion missing"));
            assert_eq!(item.kind, CompletionCandidateKind::Field);
            assert_eq!(item.detail.as_deref(), Some(type_name));
        }
    }

    /// `Cust.` offered `No.` and `Loyalty Tier` with no insert text, so an
    /// editor wrote `Cust.No.`, which does not compile.
    #[test]
    fn member_names_that_are_not_identifiers_insert_quoted() {
        let ws = Workspace::new();
        ws.symbols.add_entries(&[al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            package: "Base Application".to_string(),
            fields: vec![
                al_symbols::FieldSymbol {
                    id: 1,
                    name: "No.".to_string(),
                    type_name: "Code[20]".to_string(),
                    properties: Vec::new(),
                },
                al_symbols::FieldSymbol {
                    id: 2,
                    name: "Name".to_string(),
                    type_name: "Text[100]".to_string(),
                    properties: Vec::new(),
                },
            ],
            ..Default::default()
        }]);
        let receiver = ResolvedType {
            type_name: "Record".to_string(),
            type_subtype: Some("Customer".to_string()),
        };

        let items = completion_items_for_receiver(&ws, &receiver);
        let insert = |label: &str| {
            items
                .iter()
                .find(|item| item.label == label)
                .unwrap_or_else(|| panic!("{label} missing"))
                .insert_text
                .clone()
        };
        assert_eq!(insert("No.").as_deref(), Some("\"No.\""));
        assert_eq!(insert("Name"), None);
    }
}
