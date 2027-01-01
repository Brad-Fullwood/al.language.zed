//! Code completion query.

use url::Url;

use super::argument_completions::Scope;
use super::Position;
use crate::resolution;
use al_workspace::Workspace;

#[derive(Debug, Clone, serde::Serialize)]
pub struct CompletionEntry {
    pub label: String,
    pub kind: CompletionKind,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    #[serde(rename = "insertText")]
    pub insert_text: Option<String>,
    #[serde(rename = "sortText")]
    pub sort_text: Option<String>,
    /// This choice still compiles, with a warning on use.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub deprecated: bool,
}

/// Completion item kinds (transport-agnostic).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    Keyword,
    Snippet,
    Field,
    Property,
    Method,
    Function,
    Variable,
    Class,
    Module,
    Enum,
    EnumMember,
    Value,
    Text,
    Struct,
    Reference,
}

impl serde::Serialize for CompletionKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let n: u32 = match self {
            Self::Text => 1,
            Self::Method => 2,
            Self::Function => 3,
            Self::Field => 5,
            Self::Variable => 6,
            Self::Class => 7,
            Self::Module => 9,
            Self::Property => 10,
            Self::Value => 12,
            Self::Enum => 13,
            Self::Keyword => 14,
            Self::Snippet => 15,
            Self::Reference => 18,
            Self::EnumMember => 20,
            Self::Struct => 22,
        };
        serializer.serialize_u32(n)
    }
}

use al_syntax::context::{detect_context, CompletionContext};

/// Why a completions query failed.
///
/// `completions_native` can only hit workspace state; `completions_full` adds
/// the CodeAnalysis bridge, so the pair differs by one variant rather than by
/// error type.
#[derive(Debug, thiserror::Error)]
pub enum CompletionError {
    #[error(transparent)]
    WorkspaceState(#[from] al_workspace::WorkspaceStateError),
    #[error("semantic completion bridge failed: {0}")]
    Bridge(#[from] al_semantic::SemanticError),
}

/// Completions from workspace state alone, without the .NET CodeAnalysis
/// bridge.
///
/// [`completions_full`] is what the LSP and daemon entry points call; this is
/// the half of it that needs no bridge, which is what the benches and the
/// integration tests want.
pub fn completions_native(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Result<Vec<CompletionEntry>, al_workspace::WorkspaceStateError> {
    let Some(text) = workspace.documents.get_text_arc(uri) else {
        return Ok(Vec::new());
    };
    if let Some(items) = declaration_items(workspace, uri, &text, position, Scope::Workspace)? {
        return Ok(items);
    }
    Ok(expression_items(workspace, uri, &text, position)?.unwrap_or_default())
}

/// Complete from the current document and the bundled AL catalog during
/// startup. `None` means the caller must wait for the index. An empty list
/// means the cursor is in a context where suggestions would be incorrect.
pub fn completions_before_index(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    position: Position,
) -> Result<Option<Vec<CompletionEntry>>, al_workspace::WorkspaceStateError> {
    if let Some(items) = declaration_items(workspace, uri, text, position, Scope::Document)? {
        return Ok(Some(items));
    }
    if !matches!(
        detect_context(text, position.into()),
        CompletionContext::Default | CompletionContext::TypePosition
    ) {
        return Ok(None);
    }
    let mut items = super::argument_completions::argument_items(
        workspace,
        uri,
        text,
        position,
        Scope::Document,
    )?;
    if let Some(items) = &mut items {
        finalize_completion_items(items);
    }
    Ok(items)
}

/// An editor parse is a hint for where scanning may safely start. Never
/// parse a document just to provide that hint, or use a tree captured for
/// a different edit (even if it has the same client version).
pub(super) fn cached_parse(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
) -> Option<(std::sync::Arc<String>, tree_sitter::Tree)> {
    if text.len() < al_syntax::context::MIN_BLOCK_SCAN_BYTES {
        return None;
    }
    let (source, tree) = workspace.documents.get_cached_parse(uri)?;
    std::ptr::eq(source.as_str(), text).then_some((source, tree))
}

/// The same dispatch is used with or without the compiler. An empty list
/// from a declaration or a literal is a complete answer, even after a dot.
fn declaration_items(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    position: Position,
    scope: Scope,
) -> Result<Option<Vec<CompletionEntry>>, al_workspace::WorkspaceStateError> {
    let index = (scope == Scope::Workspace).then_some((workspace, uri));
    let parsed = cached_parse(workspace, uri, text);
    let tree = parsed.as_ref().map(|(_, tree)| tree);
    let mut items = super::property_completions::property_completions(index, text, position, tree)?;
    if let Some(items) = &mut items {
        finalize_completion_items(items);
    }
    Ok(items)
}

/// `None` means there is an unresolved member access for the compiler.
/// `Some` is the native answer, including a known empty completion list.
fn expression_items(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    position: Position,
) -> Result<Option<Vec<CompletionEntry>>, al_workspace::WorkspaceStateError> {
    let context = detect_context(text, position.into());
    tracing::debug!(
        context = ?context, line = position.line, character = position.character,
        "completion: detected context"
    );

    let mut items = Vec::new();

    match context {
        CompletionContext::MemberAccess => {
            if let Some((file_text, tree)) =
                al_source::parsing::get_or_parse(&workspace.documents, uri)
            {
                let site = super::call_context::CallContext::new(
                    workspace, uri, &file_text, &tree, position,
                );
                if let Some((receiver, list)) = site.completion_receiver()? {
                    let edit =
                        al_syntax::context::prefix_at(site.text, position.line, position.character)
                            .and_then(|prefix| {
                                super::call_context::ValueEdit::at(site.text, prefix.len())
                            });
                    let mut lsp_items = resolution::completion::member_items(
                        workspace,
                        &receiver,
                        Some((uri, position)),
                        list,
                        site.edit_score(edit.as_ref()),
                    )?;
                    // Code[20] has no instance members in the AL catalogue.
                    // A semantic lookup returns the same empty set, but
                    // has to compile the project on the first keystroke.
                    if lsp_items.is_empty()
                        && resolution::type_text::strip_length(&receiver.type_name)
                            .eq_ignore_ascii_case("Code")
                    {
                        return Ok(Some(Vec::new()));
                    }
                    // `Cust."Lo`: the user already opened the quote, so
                    // the member goes in bare.
                    if typed_open_quote(text, position) {
                        for item in &mut lsp_items {
                            item.insert_text = None;
                        }
                    }
                    if !lsp_items.is_empty() {
                        if let Some(mut filtered) = super::argument_completions::member_value_items(
                            &site,
                            edit.as_ref(),
                            &lsp_items,
                        )? {
                            finalize_completion_items(&mut filtered);
                            return Ok(Some(filtered));
                        }
                    }
                    items.extend(lsp_items.into_iter().map(from_lsp_completion));
                }
            }
            if items.is_empty() {
                return Ok(None);
            }
        }
        CompletionContext::EnumAccess => {
            if let Some((file_text, tree)) =
                al_source::parsing::get_or_parse(&workspace.documents, uri)
            {
                use resolution::access_path::{completion_operator, value_path};
                let site = super::call_context::CallContext::new(
                    workspace, uri, &file_text, &tree, position,
                );
                if let Some(path) = completion_operator(&file_text, position, &site.resolver)
                    .and_then(|prefix| value_path(&tree, prefix.strip_suffix("::")?))
                {
                    use resolution::members::{AccessTarget, MemberAccess};
                    let receiver_expr = path.text;
                    let field = if path.chain.is_none()
                        && resolution::type_text::split_last(receiver_expr, ".").is_none()
                        && resolution::type_text::split_last(receiver_expr, "::").is_none()
                    {
                        site.value_field(receiver_expr, path.start)?
                    } else {
                        None
                    };
                    let enum_type = match field {
                        Some(AccessTarget::Member {
                            via: MemberAccess::ScopedField(field),
                            ..
                        }) => field.type_info,
                        Some(_) => return Ok(Some(Vec::new())),
                        None => match path.chain {
                            Some(chain) => {
                                use super::receivers::ChainValue;
                                match site.chain_value(chain)? {
                                    Some(ChainValue::Bound { ty, .. }) => Some(ty),
                                    Some(ChainValue::Inaccessible) => return Ok(Some(Vec::new())),
                                    None => None,
                                }
                            }
                            None => site.resolve_text(receiver_expr)?,
                        },
                    }
                    .unwrap_or_else(|| resolution::ResolvedType {
                        type_name: receiver_expr.to_owned(),
                        type_subtype: Some(resolution::type_text::source_object_name(
                            receiver_expr,
                        )),
                    });
                    let mut lsp_items = resolution::enum_completion_items(
                        workspace,
                        &enum_type,
                        Some((uri, position)),
                    )?;
                    if typed_open_quote(text, position) {
                        for item in &mut lsp_items {
                            item.insert_text = None;
                        }
                    }
                    items.extend(lsp_items.into_iter().map(from_lsp_completion));
                }
            }
        }
        // The declaration scanner already handled real type slots. The
        // line-only heuristic also matches case labels and earlier parameters.
        CompletionContext::TypePosition | CompletionContext::Default => {
            if let Some(mut arguments) = super::argument_completions::argument_items(
                workspace,
                uri,
                text,
                position,
                Scope::Workspace,
            )? {
                finalize_completion_items(&mut arguments);
                return Ok(Some(arguments));
            }
            // Include implicit trigger variables (Rec, xRec, CurrPage, etc.) in the
            // default context. A dedicated TriggerBody detection pass would be needed
            // to offer these only inside trigger bodies, but default context is safe.
            let object_kind = enclosing_object_kind(workspace, uri, position);
            for var in al_syntax::language_data::implicit_variables() {
                if !implicit_variable_applies(&var.name, object_kind.as_deref()) {
                    continue;
                }
                items.push(CompletionEntry {
                    label: var.name.clone(),
                    kind: CompletionKind::Variable,
                    detail: Some(format!("{} — {}", var.r#type, var.description)),
                    documentation: None,
                    insert_text: None,
                    sort_text: None,
                    deprecated: false,
                });
            }
            add_default_completions(workspace, uri, position, &mut items)?;
            // The type resolver also lists CurrPage and CurrReport as trigger
            // variables for every object kind, so filter the merged list. Only
            // variable items are filtered, so a procedure named CurrPage stays.
            items.retain(|item| {
                item.kind != CompletionKind::Variable
                    || implicit_variable_applies(&item.label, object_kind.as_deref())
            });
        }
    }

    if !items.is_empty() {
        finalize_completion_items(&mut items);
    }
    Ok(Some(items))
}

/// Full completions: native resolution first, then .NET CodeAnalysis bridge for member access.
///
/// This is the single code path for all entry points (LSP and daemon).
/// SemanticBridge already enforces a 30s internal timeout — no outer wrapper needed.
pub async fn completions_full(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Result<Vec<CompletionEntry>, CompletionError> {
    let Some(text) = workspace.documents.get_text_arc(uri) else {
        return Ok(Vec::new());
    };
    if let Some(items) = declaration_items(workspace, uri, &text, position, Scope::Workspace)? {
        return Ok(items);
    }
    // A cold compiler can be busy with project diagnostics. Only expression
    // completion needs its type catalogue, so properties never queue behind it.
    al_workspace::ensure_builtins_loaded(workspace).await?;
    if let Some(items) = expression_items(workspace, uri, &text, position)? {
        return Ok(items);
    }

    let Some(guard) = al_workspace::get_or_init_bridge(workspace).await else {
        return Ok(Vec::new());
    };
    let Some(bridge) = guard.as_ref() else {
        return Ok(Vec::new());
    };
    let bridge_generation = bridge.generation();
    let Ok(path) = uri.to_file_path() else {
        return Ok(Vec::new());
    };
    // The bridge uses the same zero-based coordinates as LSP.
    let pos = (position.line, position.character);
    // Inside its project the file is looked up in the project compilation, so
    // objects from other project files are known.
    let project = al_workspace::semantic_project_context(workspace, &path).await;
    // Open-document text takes precedence over on-disk content.
    let unsaved_text = workspace.documents.get_text(uri);
    let configured_package_cache = workspace.config.read().await.package_cache_path.clone();
    let package_cache = match configured_package_cache {
        Some(path) => Some(path),
        None => workspace
            .project
            .read()
            .await
            .as_ref()
            .map(|project| project.packages_dir.clone()),
    };
    let bridge_items = match bridge
        .completions_at_with_package_cache(
            &path,
            pos,
            unsaved_text.as_deref(),
            package_cache.as_deref(),
            project.as_ref(),
        )
        .await
    {
        Ok(v) => v,
        // Another bridge call, such as a project analysis, holds the bridge:
        // answer without it.
        Err(error) if error.is_temporarily_unavailable() => return Ok(Vec::new()),
        Err(e) => {
            tracing::debug!(error = %e, "completions_full: bridge error");
            let restart = al_workspace::restart_can_help(&e);
            drop(guard);
            if restart {
                if let Err(restart_error) =
                    al_workspace::restart_bridge_if_current(workspace, bridge_generation).await
                {
                    tracing::warn!(error = %restart_error, "completions_full: bridge restart failed");
                }
            }
            return Err(CompletionError::Bridge(e));
        }
    };
    if bridge_items.is_empty() {
        return Ok(Vec::new());
    }

    fn completion_kind_from_str(s: &str) -> CompletionKind {
        match s {
            "Method" | "Function" => CompletionKind::Method,
            "Property" | "Field" => CompletionKind::Field,
            "Variable" => CompletionKind::Variable,
            "Enum" | "EnumMember" => CompletionKind::EnumMember,
            "Class" | "Struct" => CompletionKind::Class,
            "Module" | "Namespace" => CompletionKind::Module,
            "Keyword" => CompletionKind::Keyword,
            "Snippet" => CompletionKind::Snippet,
            _ => CompletionKind::Text,
        }
    }

    tracing::debug!(
        count = bridge_items.len(),
        "completions_full: bridge results"
    );
    Ok(bridge_items
        .into_iter()
        .map(|item| CompletionEntry {
            sort_text: Some(format!("2_{}", item.label.to_ascii_lowercase())),
            deprecated: false,
            kind: completion_kind_from_str(&item.kind),
            detail: item.detail,
            documentation: item.documentation,
            label: item.label,
            insert_text: None,
        })
        .collect())
}

/// Keyword of the object declaration that contains `position` (`codeunit`,
/// `pageextension`, ...), or `None` outside every object.
///
/// Routes checked: `TypeResolver::find_enclosing_object` has the same lookup
/// but is private and returns a node, and journey-23 (c4d00747) added no
/// enclosing-object detection. The resolver also pushes CurrPage and CurrReport
/// for every object kind, so there is no per-kind knowledge to reuse.
fn enclosing_object_kind(workspace: &Workspace, uri: &Url, position: Position) -> Option<String> {
    let (_, tree) = al_source::parsing::get_or_parse(&workspace.documents, uri)?;
    let row = position.line as usize;
    let root = tree.root_node();
    let mut cursor = root.walk();
    let object = root
        .children(&mut cursor)
        .filter(|child| child.kind() == "object_declaration")
        .find(|child| child.start_position().row <= row && row <= child.end_position().row)?;
    let kind = object.child_by_field_name("kind")?.kind();
    Some(
        kind.strip_prefix("kw_")
            .unwrap_or(kind)
            .to_ascii_lowercase(),
    )
}

/// CurrPage exists only in pages and page extensions, CurrReport only in
/// reports and report extensions. Other implicit variables are unfiltered.
fn implicit_variable_applies(name: &str, object_kind: Option<&str>) -> bool {
    let allowed: &[&str] = if name.eq_ignore_ascii_case("CurrPage") {
        &["page", "pageextension"]
    } else if name.eq_ignore_ascii_case("CurrReport") {
        &["report", "reportextension"]
    } else {
        return true;
    };
    object_kind.is_some_and(|kind| allowed.contains(&kind))
}

pub(super) fn quoted_name(name: &str) -> String {
    if needs_quoting(name) {
        format!("\"{}\"", name.replace('"', "\"\""))
    } else {
        name.to_string()
    }
}

pub(super) fn procedure_item(
    child: &al_syntax::SyntaxDocumentSymbol,
    declaration: Option<tree_sitter::Node>,
    text: &str,
) -> CompletionEntry {
    let attributes =
        resolution::completion::ProcedureAttributes::read(declaration, text.as_bytes());
    CompletionEntry {
        label: child.name.clone(),
        kind: CompletionKind::Function,
        detail: child.detail.clone(),
        documentation: None,
        insert_text: needs_quoting(&child.name).then(|| quoted_name(&child.name)),
        sort_text: None,
        deprecated: attributes.deprecated,
    }
}

pub(super) fn builtin_item(
    function: resolution::globals::Function<'_>,
    deprecated: bool,
) -> CompletionEntry {
    CompletionEntry {
        label: function.name().to_owned(),
        kind: CompletionKind::Function,
        detail: Some(function.signature()),
        documentation: function
            .docs()
            .filter(|d| !d.description.is_empty())
            .map(|d| d.description.clone()),
        insert_text: None,
        sort_text: None,
        deprecated,
    }
}

/// Keep declaration precedence between groups (locals before globals).
/// Within one group the best fitting overload supplies the menu detail and tag.
pub(super) fn append_overloads(
    items: &mut Vec<CompletionEntry>,
    ranked: &mut Vec<(Option<usize>, CompletionEntry)>,
) {
    ranked.sort_by_key(|(score, item)| (std::cmp::Reverse(*score), item.deprecated));
    items.extend(ranked.drain(..).map(|(_, item)| item));
}

fn add_default_completions(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    items: &mut Vec<CompletionEntry>,
) -> Result<(), al_workspace::WorkspaceStateError> {
    items.extend(super::property_completions::booleans());
    let kw_data = al_syntax::language_data::keywords();
    for entry in kw_data.control.iter().chain(kw_data.operator.iter()) {
        items.push(CompletionEntry {
            label: entry.keyword.clone(),
            kind: CompletionKind::Keyword,
            detail: None,
            documentation: None,
            insert_text: None,
            sort_text: None,
            deprecated: false,
        });
    }

    let parsed = al_source::parsing::get_or_parse(&workspace.documents, uri);
    let site = parsed.as_ref().map(|(text, tree)| {
        let mut site = super::call_context::CallContext::new(workspace, uri, text, tree, position);
        site.use_document_symbols();
        site
    });
    let score = site.as_ref().map(|site| {
        let edit = al_syntax::context::prefix_at(site.text, position.line, position.character)
            .and_then(|prefix| super::call_context::ValueEdit::at(site.text, prefix.len()));
        site.edit_score(edit.as_ref())
    });
    let mut ranked = Vec::new();
    if let (Some(site), Some(score)) = (&site, &score) {
        for procedure in site.procedures() {
            let declaration = site.procedure_node(procedure);
            ranked.push((
                score(resolution::completion::Callable::Source(
                    procedure,
                    declaration,
                )),
                procedure_item(procedure, declaration, site.text),
            ));
        }
        append_overloads(items, &mut ranked);
        let vars = site.resolver.variables_at(position.into());
        for var in &vars {
            let ty = resolution::type_text::variable_type_detail(var);
            let label = super::scope_label(&var.scope);
            items.push(CompletionEntry {
                label: var.name.clone(),
                kind: CompletionKind::Variable,
                detail: Some(format!("{ty} ({label})")),
                documentation: None,
                insert_text: None,
                sort_text: Some(format!("0_{}", var.name)),
                deprecated: false,
            });
        }
    }

    // Object names (tables, pages, codeunits) are not offered here: a bare
    // object name cannot start a statement, and `Record`/`Codeunit` variables
    // are already listed above. Type positions offer them through
    // `matching_object_symbols`. Standard route checked: the symbol index search
    // used there; it needs a typed prefix, which a statement start lacks.
    let builtins = super::signature::builtin_types(workspace)?;
    let target = resolution::target_for(workspace, uri);
    let deprecated = resolution::globals::deprecation_check(workspace, Some(uri));
    for function in resolution::globals::functions(&builtins, target) {
        ranked.push((
            score
                .as_ref()
                .and_then(|score| score(resolution::completion::Callable::Builtin(function))),
            builtin_item(function, deprecated(function)),
        ));
    }
    append_overloads(items, &mut ranked);

    // Static system objects (`Database`, `Session`, `System`, `TaskScheduler`)
    // can start an expression. The bridge lists each as `<Name>Class`, the same
    // convention `resolve_expression_type` uses. Names that are also a type of
    // their own (`Integer`/`IntegerClass`) and instance classes are skipped,
    // so builtin type names that cannot start a statement stay out.
    for bt in builtins.iter() {
        let Some(stem) = bt.name.strip_suffix("Class") else {
            continue;
        };
        if stem.is_empty()
            || stem.ends_with("Instance")
            // `FieldClass` is the table field property type, not a global object.
            || stem == "Field"
            || builtins.iter().any(|t| t.name.eq_ignore_ascii_case(stem))
        {
            continue;
        }
        items.push(CompletionEntry {
            label: stem.to_string(),
            kind: CompletionKind::Module,
            detail: Some("system object".to_string()),
            documentation: None,
            insert_text: None,
            sort_text: None,
            deprecated: false,
        });
    }
    Ok(())
}

/// Whether the member being typed at `position` already has its opening quote.
fn typed_open_quote(text: &str, position: Position) -> bool {
    let Some(line) = text.lines().nth(position.line as usize) else {
        return false;
    };
    let cursor = al_syntax::utf16_col_to_byte_offset(line, position.character as usize);
    al_syntax::context::completion_identifier(line, cursor).is_some_and(|name| name.inside_quotes)
}

/// True when AL requires the name to be written in quotes.
pub(crate) fn needs_quoting(name: &str) -> bool {
    name.is_empty()
        || name.chars().next().is_some_and(|c| c.is_ascii_digit())
        || !name.chars().all(|c| c.is_alphanumeric() || c == '_')
}

pub(super) struct ObjectMatch {
    pub name: String,
    pub id: i32,
    pub deprecated: bool,
}

/// All matches of one object kind. Completion arrays are complete in
/// LSP, so clients cannot recover a name lost to a server-side cap.
pub(super) fn matching_object_symbols(
    workspace: &Workspace,
    kind: al_symbols::ObjectKind,
    prefix: &str,
    accept: impl Fn(&al_symbols::SymbolEntry) -> bool,
) -> Vec<ObjectMatch> {
    use al_syntax::binding::ObsoleteState;
    let prefix_lower = prefix.to_lowercase();
    let rank = |name: &str| {
        let lower = name.to_lowercase();
        if lower.starts_with(&prefix_lower) {
            Some((0, lower))
        } else if lower.contains(&prefix_lower) {
            Some((1, lower))
        } else {
            None
        }
    };
    let mut ranked = Vec::new();
    for object in workspace.symbols.get_by_kind(kind) {
        if !object.is_declared_object()
            || al_symbols::source_availability::is_workspace_package(&object.package)
        {
            continue;
        }
        if let Some(key) = rank(&object.name).filter(|_| accept(&object)) {
            ranked.push((
                key,
                ObjectMatch {
                    id: object.id,
                    name: object.name.clone(),
                    deprecated: object
                        .properties
                        .iter()
                        .any(al_symbols::PropertyValue::is_pending),
                },
            ));
        }
    }
    // The file index follows unsaved edits, including ObsoleteState changes.
    // A call graph rebuild is not required, nor a synthetic SymbolEntry per
    // workspace declaration.
    for file in workspace.file_index.object_infos.iter() {
        for info in file.value() {
            if info.kind.parse::<al_symbols::ObjectKind>().ok() != Some(kind)
                || info
                    .obsolete_state
                    .is_some_and(ObsoleteState::is_unavailable)
            {
                continue;
            }
            if let Some(key) = rank(&info.name) {
                ranked.push((
                    key,
                    ObjectMatch {
                        id: info.id.and_then(|id| i32::try_from(id).ok()).unwrap_or(0),
                        name: info.name.clone(),
                        deprecated: info.obsolete_state == Some(ObsoleteState::Pending),
                    },
                ));
            }
        }
    }
    ranked.sort_by(|left, right| left.0.cmp(&right.0));
    ranked.into_iter().map(|(_, object)| object).collect()
}

fn finalize_completion_items(items: &mut Vec<CompletionEntry>) {
    // Sort so that non-keyword items precede keywords before dedup, ensuring
    // a workspace procedure with the same name as a keyword is not shadowed.
    items.sort_by_key(|item| {
        if item.kind == CompletionKind::Keyword {
            1u8
        } else {
            0u8
        }
    });
    // A record overload can offer both the field "True" and the literal
    // true. Keep their edits distinct without giving keywords a separate key.
    use std::collections::hash_map::Entry;
    let mut seen = std::collections::HashMap::new();
    items.retain(|item| {
        let quoted_field = item.kind == CompletionKind::Field
            && item.insert_text.as_deref().is_some_and(|s| s.starts_with('"'));
        let literal = item.kind == CompletionKind::Value
            && item.detail.as_deref() == Some("Boolean");
        let kind = (quoted_field || literal).then_some(item.kind);
        match seen.entry(item.label.to_lowercase()) {
            Entry::Vacant(slot) => {
                slot.insert(kind);
                true
            }
            Entry::Occupied(mut slot)
                if matches!((*slot.get(), kind), (Some(a), Some(b)) if a != b) =>
            {
                slot.insert(None);
                true
            }
            _ => false,
        }
    });

    for item in items.iter_mut() {
        if item.sort_text.is_some() {
            continue;
        }
        let label_lower = item.label.to_lowercase();
        let is_callable = matches!(item.kind, CompletionKind::Function | CompletionKind::Method);
        if is_callable {
            let pc = item
                .detail
                .as_deref()
                .map(|d| super::parse_detail_params(d).len())
                .unwrap_or(0);
            item.sort_text = Some(format!("1_{pc:02}_{label_lower}"));
        } else {
            item.sort_text = Some(format!("1_{label_lower}"));
        }
    }

    // sort_text is now populated for every item, so the fallback
    // to a redundant label lowercase comparison is unnecessary.
    items.sort_by(|a, b| {
        a.sort_text
            .as_deref()
            .unwrap_or("")
            .cmp(b.sort_text.as_deref().unwrap_or(""))
    });
}

/// Convert a tower-lsp CompletionItem to our transport-agnostic type.
pub(super) fn from_lsp_completion(item: resolution::CompletionCandidate) -> CompletionEntry {
    let kind = match item.kind {
        resolution::CompletionCandidateKind::Variable => CompletionKind::Variable,
        resolution::CompletionCandidateKind::Method { .. } => CompletionKind::Method,
        resolution::CompletionCandidateKind::Field => CompletionKind::Field,
        resolution::CompletionCandidateKind::EnumMember => CompletionKind::EnumMember,
    };
    CompletionEntry {
        label: item.label,
        kind,
        detail: item.detail,
        documentation: item.documentation,
        insert_text: item.insert_text,
        sort_text: item.sort_text,
        deprecated: item.deprecated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_workspace::Workspace;

    #[test]
    fn completion_scans_use_only_the_cached_parse_of_the_captured_buffer() {
        let ws = Workspace::new();
        let uri = test_uri();
        let src = "codeunit 1 A { procedure P() begin Foo(1, 2); end; }";
        ws.documents.open(uri.clone(), src.to_owned()).unwrap();
        let (small, _) = al_source::parsing::get_or_parse(&ws.documents, &uri).unwrap();
        assert!(cached_parse(&ws, &uri, &small).is_none());

        let src = format!(
            "//{}\n{src}",
            "x".repeat(al_syntax::context::MIN_BLOCK_SCAN_BYTES)
        );
        ws.documents.open(uri.clone(), src.clone()).unwrap();
        let original = ws.documents.get_text_arc(&uri).unwrap();
        assert!(cached_parse(&ws, &uri, &original).is_none());
        al_source::parsing::get_or_parse(&ws.documents, &uri).unwrap();
        assert!(cached_parse(&ws, &uri, &original).is_some());

        ws.documents.close(&uri);
        ws.documents
            .open(uri.clone(), src.replace("Foo", "Other"))
            .unwrap();
        let (current, _) = al_source::parsing::get_or_parse(&ws.documents, &uri).unwrap();
        assert!(cached_parse(&ws, &uri, &original).is_none());
        assert!(cached_parse(&ws, &uri, &current).is_some());
    }

    fn completions(workspace: &Workspace, uri: &Url, position: Position) -> Vec<CompletionEntry> {
        super::completions_native(workspace, uri, position).unwrap()
    }

    /// Keep declaration precedence between groups (locals before globals).
    /// Within one group the best fitting overload supplies the menu detail and tag.
    pub(super) fn append_overloads(
        items: &mut Vec<CompletionEntry>,
        ranked: &mut Vec<(Option<usize>, CompletionEntry)>,
    ) {
        ranked.sort_by_key(|(score, item)| (std::cmp::Reverse(*score), item.deprecated));
        items.extend(ranked.drain(..).map(|(_, item)| item));
    }

    fn add_default_completions(
        workspace: &Workspace,
        uri: &Url,
        position: Position,
        items: &mut Vec<CompletionEntry>,
    ) {
        super::add_default_completions(workspace, uri, position, items).unwrap();
    }

    fn test_uri() -> Url {
        Url::parse("file:///test/src/Test.al").unwrap()
    }

    #[test]
    fn add_default_completions_signature_is_transport_agnostic() {
        // Compile-time guard against re-introducing the lsp_types boundary leak
        // at this boundary. If anyone widens the parameter back to
        // tower_lsp::lsp_types::Position the function pointer coercion below
        // will fail to type-check.
        let _: fn(&Workspace, &Url, Position, &mut Vec<CompletionEntry>) = add_default_completions;
    }

    #[test]
    fn needs_quoting_matches_al_identifier_rules() {
        assert!(!needs_quoting("Customer"));
        assert!(!needs_quoting("My_Table2"));
        assert!(needs_quoting("Sales Header"));
        assert!(needs_quoting("Sales-Post"));
        assert!(needs_quoting("2Fast"));
    }

    /// `get_by_kind` returns the per-kind vector in index insertion order, so
    /// taking the first 50 of thousands of Base Application tables offered
    /// whichever loaded first and the client had no way to recover the rest.
    #[test]
    fn type_position_filters_by_what_has_been_typed_and_ranks_prefix_matches() {
        let workspace = Workspace::new();
        let mut entries: Vec<al_symbols::SymbolEntry> = (0..80)
            .map(|index| al_symbols::SymbolEntry {
                kind: al_symbols::ObjectKind::Table,
                id: 50_000 + index,
                name: format!("Zzz Filler {index:02}"),
                ..Default::default()
            })
            .collect();
        for (id, name) in [
            (18, "Customer"),
            (36, "Sales Header"),
            (112, "Posted Customer Entry"),
        ] {
            entries.push(al_symbols::SymbolEntry {
                kind: al_symbols::ObjectKind::Table,
                id,
                name: name.to_string(),
                ..Default::default()
            });
        }
        workspace.symbols.add_entries_owned(entries);

        let names = |prefix: &str| {
            matching_object_symbols(&workspace, al_symbols::ObjectKind::Table, prefix, |_| true)
                .into_iter()
                .map(|arc| arc.name)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            names("Cust"),
            vec!["Customer".to_string(), "Posted Customer Entry".to_string()],
            "a prefix match outranks a mid-name match, and nothing else matches"
        );
        assert_eq!(names("Sales He"), vec!["Sales Header".to_string()]);
        assert!(names("Vendor").is_empty());
        assert_eq!(names("").len(), 83, "an empty prefix offers every table");
        assert_eq!(
            names("")[0],
            "Customer",
            "an empty prefix still sorts alphabetically"
        );
    }

    /// The label always carried the quotes, so a user who had typed `Cust` got
    /// no match from a client filtering against `"Customer"`.
    #[test]
    fn type_position_labels_are_bare_and_quote_only_in_insert_text() {
        let workspace = Workspace::new();
        workspace.symbols.add_entries_owned(vec![
            al_symbols::SymbolEntry {
                kind: al_symbols::ObjectKind::Table,
                id: 18,
                name: "Customer".to_string(),
                ..Default::default()
            },
            al_symbols::SymbolEntry {
                kind: al_symbols::ObjectKind::Table,
                id: 36,
                name: "Sales Header".to_string(),
                ..Default::default()
            },
        ]);

        let uri = test_uri();
        let source = "codeunit 50100 X\n{\n    var\n        C: Record \n}\n";
        workspace
            .documents
            .open(uri.clone(), source.to_string())
            .unwrap();
        let items = completions(
            &workspace,
            &uri,
            Position {
                line: 3,
                character: 19,
            },
        );

        let find = |label: &str| {
            items
                .iter()
                .find(|item| item.label == label)
                .unwrap_or_else(|| {
                    panic!(
                        "no completion labelled {label}: {:?}",
                        items.iter().map(|i| &i.label).collect::<Vec<_>>()
                    )
                })
        };
        assert_eq!(find("Customer").insert_text, None, "no quotes needed");
        assert_eq!(
            find("Sales Header").insert_text.as_deref(),
            Some("\"Sales Header\""),
            "a name with a space is inserted quoted"
        );
    }

    #[test]
    fn completion_kind_serializes_to_lsp_integer() {
        assert_eq!(serde_json::to_value(CompletionKind::Function).unwrap(), 3);
        assert_eq!(serde_json::to_value(CompletionKind::Field).unwrap(), 5);
        assert_eq!(serde_json::to_value(CompletionKind::Variable).unwrap(), 6);
        assert_eq!(serde_json::to_value(CompletionKind::Class).unwrap(), 7);
        assert_eq!(serde_json::to_value(CompletionKind::Keyword).unwrap(), 14);
    }

    #[test]
    fn count_params_works() {
        assert_eq!(super::super::parse_detail_params("()").len(), 0);
        assert_eq!(super::super::parse_detail_params("").len(), 0);
        assert_eq!(super::super::parse_detail_params("(A: Text)").len(), 1);
        assert_eq!(
            super::super::parse_detail_params("(A: Text; B: Integer)").len(),
            2
        );
        assert_eq!(
            super::super::parse_detail_params("(A: Text; B: Integer; C: Boolean)").len(),
            3
        );
        assert_eq!(
            super::super::parse_detail_params("(A: List of [Text]; B: Integer)").len(),
            2
        );
        assert_eq!(
            super::super::parse_detail_params("(A: Text): Boolean").len(),
            1
        );
    }

    #[test]
    fn empty_code_completions_do_not_trigger_a_project_compilation() {
        let workspace = Workspace::new();
        let uri = Url::parse("file:///test/dispatch.al").unwrap();
        let text = "codeunit 50100 Ship { procedure Run() var Tracking: Code[20]; begin Tracking.Test(); Unknown.Test(); end; }";
        workspace
            .documents
            .open(uri.clone(), text.to_owned())
            .unwrap();
        let members = |after: &str| {
            let position = Position {
                line: 0,
                character: (text.find(after).unwrap() + after.len()) as u32,
            };
            expression_items(&workspace, &uri, text, position).unwrap()
        };
        assert!(members("Tracking.").is_some_and(|items| items.is_empty()));
        assert!(members("Unknown.").is_none());
    }

    #[test]
    fn completions_empty_for_unopened_document() {
        let ws = Workspace::new();
        let uri = test_uri();
        let pos = Position {
            line: 0,
            character: 0,
        };
        let result = completions_native(&ws, &uri, pos).expect("workspace state is healthy");
        assert!(
            result.is_empty(),
            "unopened document should return empty completions"
        );
    }

    #[test]
    fn completions_on_empty_file() {
        let ws = Workspace::new();
        let uri = test_uri();
        ws.documents.open(uri.clone(), String::new()).unwrap();
        let pos = Position {
            line: 0,
            character: 0,
        };
        let result = completions_native(&ws, &uri, pos).expect("workspace state is healthy");
        // Empty file — may return keywords but should not panic
        let _ = result;
    }

    #[test]
    fn completions_on_malformed_al() {
        let ws = Workspace::new();
        let uri = test_uri();
        ws.documents
            .open(uri.clone(), "{{{{not valid al code}}}}".to_string())
            .unwrap();
        let pos = Position {
            line: 0,
            character: 5,
        };
        let result = completions_native(&ws, &uri, pos).expect("workspace state is healthy");
        // Should not panic on malformed code
        let _ = result;
    }

    #[test]
    fn completions_at_line_beyond_file() {
        let ws = Workspace::new();
        let uri = test_uri();
        ws.documents
            .open(uri.clone(), "codeunit 50100 \"X\" { }".to_string())
            .unwrap();
        // Line 100 doesn't exist — should return empty, not panic
        let pos = Position {
            line: 100,
            character: 0,
        };
        let result = completions_native(&ws, &uri, pos).expect("workspace state is healthy");
        let _ = result; // just ensure no panic
    }

    #[test]
    fn completions_include_keywords_in_begin_block() {
        let ws = Workspace::new();
        let uri = test_uri();
        ws.documents
            .open(
                uri.clone(),
                r#"codeunit 50100 "Test"
{
    procedure Foo()
    begin

    end;
}"#
                .to_string(),
            )
            .unwrap();
        let pos = Position {
            line: 4,
            character: 8,
        }; // inside begin block
        let result = completions_native(&ws, &uri, pos).expect("workspace state is healthy");
        let labels: Vec<&str> = result.iter().map(|c| c.label.as_str()).collect();
        assert!(
            labels.contains(&"if"),
            "should include 'if' keyword, got: {:?}",
            labels
        );
        assert!(
            labels.contains(&"repeat"),
            "should include 'repeat' keyword"
        );
    }

    fn entry(label: &str, kind: CompletionKind) -> CompletionEntry {
        CompletionEntry {
            label: label.to_string(),
            kind,
            detail: None,
            documentation: None,
            insert_text: None,
            sort_text: None,
            deprecated: false,
        }
    }

    #[test]
    fn completion_kind_serializes_all_variants() {
        // Covers every arm of the hand-written Serialize impl, including the
        // less common kinds the original test omitted.
        let cases = [
            (CompletionKind::Text, 1u32),
            (CompletionKind::Method, 2),
            (CompletionKind::Function, 3),
            (CompletionKind::Field, 5),
            (CompletionKind::Variable, 6),
            (CompletionKind::Class, 7),
            (CompletionKind::Module, 9),
            (CompletionKind::Property, 10),
            (CompletionKind::Value, 12),
            (CompletionKind::Enum, 13),
            (CompletionKind::Keyword, 14),
            (CompletionKind::Snippet, 15),
            (CompletionKind::Reference, 18),
            (CompletionKind::EnumMember, 20),
            (CompletionKind::Struct, 22),
        ];
        for (kind, expected) in cases {
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                expected,
                "{kind:?} should serialize to {expected}"
            );
        }
    }

    #[test]
    fn finalize_dedups_case_insensitively() {
        let mut items = vec![
            entry("MyProc", CompletionKind::Function),
            entry("myproc", CompletionKind::Variable),
            entry("Other", CompletionKind::Variable),
        ];
        finalize_completion_items(&mut items);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            labels
                .iter()
                .filter(|l| l.eq_ignore_ascii_case("myproc"))
                .count(),
            1,
            "case-insensitive duplicate labels must collapse to one, got: {labels:?}"
        );
        assert!(labels.contains(&"Other"));
    }

    #[test]
    fn finalize_keeps_non_keyword_over_keyword_on_collision() {
        // A workspace procedure that collides with a keyword name must survive
        // dedup, because non-keywords are sorted ahead of keywords first.
        let mut items = vec![
            entry("if", CompletionKind::Keyword),
            entry("if", CompletionKind::Function),
        ];
        finalize_completion_items(&mut items);
        assert_eq!(items.len(), 1, "collision should leave a single entry");
        assert_eq!(
            items[0].kind,
            CompletionKind::Function,
            "the non-keyword entry must win the collision, not the keyword"
        );
    }

    #[test]
    fn finalize_callable_sort_text_encodes_param_count() {
        // Callables get a "1_<paramcount:02>_<label>" sort key derived from the
        // detail's parameter list, so 0-param overloads sort before 2-param ones.
        let mut zero = entry("Run", CompletionKind::Method);
        zero.detail = Some("()".to_string());
        let mut two = entry("Calc", CompletionKind::Function);
        two.detail = Some("(A: Text; B: Integer)".to_string());
        let mut items = vec![two, zero];
        finalize_completion_items(&mut items);

        let run = items.iter().find(|i| i.label == "Run").unwrap();
        let calc = items.iter().find(|i| i.label == "Calc").unwrap();
        assert_eq!(run.sort_text.as_deref(), Some("1_00_run"));
        assert_eq!(calc.sort_text.as_deref(), Some("1_02_calc"));
    }

    #[test]
    fn finalize_non_callable_sort_text_omits_param_count() {
        let mut items = vec![entry("MyVar", CompletionKind::Variable)];
        finalize_completion_items(&mut items);
        assert_eq!(items[0].sort_text.as_deref(), Some("1_myvar"));
    }

    #[test]
    fn finalize_preserves_existing_sort_text() {
        // Items that already carry a sort_text (e.g. locals tagged "0_") must
        // not be overwritten by the callable/non-callable fallback.
        let mut item = entry("Local", CompletionKind::Variable);
        item.sort_text = Some("0_Local".to_string());
        let mut items = vec![item];
        finalize_completion_items(&mut items);
        assert_eq!(
            items[0].sort_text.as_deref(),
            Some("0_Local"),
            "pre-set sort_text must be preserved"
        );
    }

    #[test]
    fn finalize_orders_by_sort_text() {
        // After finalize, items are sorted by sort_text. A local (0_) precedes a
        // bridge result (2_) precedes a generic keyword/non-callable (1_).
        let mut local = entry("zzz", CompletionKind::Variable);
        local.sort_text = Some("0_zzz".to_string());
        let mut bridge = entry("aaa", CompletionKind::Variable);
        bridge.sort_text = Some("2_aaa".to_string());
        let plain = entry("mmm", CompletionKind::Variable); // becomes "1_mmm"
        let mut items = vec![bridge, plain, local];
        finalize_completion_items(&mut items);
        let order: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(order, vec!["zzz", "mmm", "aaa"]);
    }

    #[test]
    fn from_lsp_completion_maps_all_kinds() {
        use resolution::CompletionCandidateKind as K;
        let cases = [
            (K::Variable, CompletionKind::Variable),
            (K::Method { call_score: None }, CompletionKind::Method),
            (
                K::Method {
                    call_score: Some(0),
                },
                CompletionKind::Method,
            ),
            (K::Field, CompletionKind::Field),
            (K::EnumMember, CompletionKind::EnumMember),
        ];
        for (src, expected) in cases {
            let cand = resolution::CompletionCandidate {
                label: "X".to_string(),
                kind: src,
                deprecated: false,
                detail: None,
                documentation: None,
                insert_text: None,
                sort_text: None,
            };
            assert_eq!(from_lsp_completion(cand).kind, expected, "{src:?}");
        }
    }

    #[test]
    fn from_lsp_completion_passes_through_fields() {
        let cand = resolution::CompletionCandidate {
            label: "Foo".to_string(),
            kind: resolution::CompletionCandidateKind::Method { call_score: None },
            detail: Some("(A: Text)".to_string()),
            documentation: Some("docs".to_string()),
            insert_text: Some("Foo()".to_string()),
            sort_text: Some("1_foo".to_string()),
            deprecated: true,
        };
        let out = from_lsp_completion(cand);
        assert!(out.deprecated);
        assert_eq!(out.label, "Foo");
        assert_eq!(out.detail.as_deref(), Some("(A: Text)"));
        assert_eq!(out.documentation.as_deref(), Some("docs"));
        assert_eq!(out.insert_text.as_deref(), Some("Foo()"));
        assert_eq!(out.sort_text.as_deref(), Some("1_foo"));
    }

    #[test]
    fn completions_include_local_procedures() {
        let ws = Workspace::new();
        let uri = test_uri();
        ws.documents
            .open(
                uri.clone(),
                r#"codeunit 50100 "Test"
{
    procedure Helper()
    begin
    end;

    procedure Caller()
    begin

    end;
}"#
                .to_string(),
            )
            .unwrap();
        let pos = Position {
            line: 8,
            character: 8,
        };
        let result = completions_native(&ws, &uri, pos).expect("workspace state is healthy");
        let labels: Vec<&str> = result.iter().map(|c| c.label.as_str()).collect();
        assert!(
            labels.contains(&"Helper"),
            "should include local procedure 'Helper', got: {:?}",
            labels
        );
    }

    /// Journey-23: a statement start listed 29 index objects and every builtin
    /// type name. It now lists variables, builtin functions and system objects.
    #[test]
    fn statement_start_offers_no_object_names_or_type_names() {
        let ws = Workspace::new();
        ws.symbols.add_entries_owned(vec![
            al_symbols::SymbolEntry {
                kind: al_symbols::ObjectKind::Page,
                id: 1320,
                name: "O365 Activities".to_string(),
                ..Default::default()
            },
            al_symbols::SymbolEntry {
                kind: al_symbols::ObjectKind::Table,
                id: 18,
                name: "Customer".to_string(),
                ..Default::default()
            },
        ]);
        let builtin = |name: &str| al_semantic::BuiltinType {
            name: name.to_string(),
            methods: Vec::new(),
            enum_values: Vec::new(),
        };
        al_workspace::set_builtins(
            &ws,
            [
                "Integer",
                "IntegerClass",
                "Record",
                "DatabaseClass",
                "CodeunitInstanceClass",
            ]
            .map(builtin)
            .to_vec(),
            "test",
        );
        let uri = test_uri();
        let source = "codeunit 50100 X\n{\n    procedure UseIt()\n    var\n        Total: Integer;\n    begin\n        Tot\n    end;\n}\n";
        ws.documents.open(uri.clone(), source.to_string()).unwrap();
        let items = completions_native(
            &ws,
            &uri,
            Position {
                line: 6,
                character: 11,
            },
        )
        .unwrap();
        let has = |label: &str| items.iter().any(|i| i.label == label);
        assert!(has("Total"), "local variable is offered");
        assert!(has("Message"), "builtin function is offered");
        assert!(has("Database"), "static system object is offered");
        assert!(!has("O365 Activities"), "no Page from the index");
        assert!(!has("Customer"), "no Table from the index");
        for type_name in ["Integer", "Record", "IntegerClass", "CodeunitInstance"] {
            assert!(!has(type_name), "{type_name} cannot start a statement");
        }
    }

    fn implicit_labels(source: &str, line: u32, character: u32) -> Vec<String> {
        let ws = Workspace::new();
        let uri = test_uri();
        ws.documents.open(uri.clone(), source.to_string()).unwrap();
        completions_native(&ws, &uri, Position { line, character })
            .unwrap()
            .into_iter()
            .map(|i| i.label)
            .collect()
    }

    fn assert_curr(source: &str, line: u32, curr_page: bool, curr_report: bool) {
        let labels = implicit_labels(source, line, 8);
        assert_eq!(
            labels.iter().any(|l| l == "CurrPage"),
            curr_page,
            "CurrPage"
        );
        assert_eq!(
            labels.iter().any(|l| l == "CurrReport"),
            curr_report,
            "CurrReport"
        );
    }

    /// Journey-23: CurrPage and CurrReport are offered only in their object kinds.
    #[test]
    fn codeunit_offers_neither_curr_page_nor_curr_report() {
        let src = "codeunit 50100 X\n{\n    procedure P()\n    begin\n        \n    end;\n}\n";
        assert_curr(src, 4, false, false);
    }

    #[test]
    fn page_offers_curr_page_only() {
        let src = "page 50100 X\n{\n    trigger OnOpenPage()\n    begin\n        \n    end;\n}\n";
        assert_curr(src, 4, true, false);
    }

    #[test]
    fn page_extension_offers_curr_page_only() {
        let src = "pageextension 50100 X extends \"Customer Card\"\n{\n    trigger OnOpenPage()\n    begin\n        \n    end;\n}\n";
        assert_curr(src, 4, true, false);
    }

    #[test]
    fn report_offers_curr_report_only() {
        let src =
            "report 50100 X\n{\n    trigger OnPreReport()\n    begin\n        \n    end;\n}\n";
        assert_curr(src, 4, false, true);
    }

    #[test]
    fn report_extension_offers_curr_report_only() {
        let src = "reportextension 50100 X extends \"Standard Sales - Invoice\"\n{\n    trigger OnPreReport()\n    begin\n        \n    end;\n}\n";
        assert_curr(src, 4, false, true);
    }

    /// A table added to the workspace is offered before any call graph
    /// build, and a workspace table the index holds from the last build but
    /// the source no longer declares is not.
    #[test]
    fn type_completion_offers_workspace_tables_from_the_file_index() {
        let workspace = Workspace::new();
        workspace.symbols.add_entries(&[al_symbols::SymbolEntry {
            kind: al_symbols::ObjectKind::Table,
            id: 50100,
            name: "Old Table".to_string(),
            package: "workspace".to_string(),
            ..Default::default()
        }]);
        workspace.file_index.add_file(
            std::path::PathBuf::from("/proj/NewTable.al"),
            "table 50101 \"New Table\"\n{\n    fields\n    {\n        field(1; Code; Code[20]) { }\n    }\n}\n"
                .to_string(),
        );
        let names: Vec<String> =
            matching_object_symbols(&workspace, al_symbols::ObjectKind::Table, "", |_| true)
                .into_iter()
                .map(|arc| arc.name)
                .collect();
        assert_eq!(names, vec!["New Table".to_string()]);
    }

    /// Ctrl-space after `Customer.Na` sends no trigger character, so the
    /// context has to come from the `.` before the partial name. It listed
    /// global functions in place of the record's fields.
    #[test]
    fn invoked_completion_after_a_partial_member_name_lists_the_members() {
        use crate::resolution::test_support::{field, table_entry, workspace_with};
        let ws = workspace_with(vec![table_entry(
            18,
            "Customer",
            vec![field(1, "No.", "Code"), field(2, "Name", "Text")],
        )]);
        let uri = test_uri();
        let source = "codeunit 50100 P\n{\n    procedure Run()\n    var\n        Cust: Record Customer;\n    begin\n        Cust.Na\n        Cust.\"Na\n        Cust.SetR\n    end;\n}\n";
        ws.documents.open(uri.clone(), source.to_string()).unwrap();
        let labels = |line: u32, character: u32| -> Vec<String> {
            completions(&ws, &uri, Position { line, character })
                .into_iter()
                .map(|c| c.label)
                .collect()
        };
        let partial = labels(6, 15);
        assert!(partial.iter().any(|l| l == "Name"), "got {partial:?}");
        assert!(
            !partial.iter().any(|l| l == "CompanyName"),
            "got {partial:?}"
        );
        let quoted = labels(7, 16);
        assert!(quoted.iter().any(|l| l == "Name"), "got {quoted:?}");
        let method = labels(8, 17);
        assert!(method.iter().any(|l| l == "SetRange"), "got {method:?}");
    }

    /// After a finished member name and a space the next word is a keyword
    /// or an operator, so the list is the default one.
    #[test]
    fn invoked_completion_after_a_member_name_and_a_space_is_not_member_completion() {
        use crate::resolution::test_support::{field, table_entry, workspace_with};
        let ws = workspace_with(vec![table_entry(
            18,
            "Customer",
            vec![field(1, "No.", "Code"), field(2, "Name", "Text")],
        )]);
        let uri = test_uri();
        let source = "codeunit 50100 P\n{\n    procedure Run()\n    var\n        Cust: Record Customer;\n    begin\n        if Cust.Name \n    end;\n}\n";
        ws.documents.open(uri.clone(), source.to_string()).unwrap();
        let labels: Vec<String> = completions(
            &ws,
            &uri,
            Position {
                line: 6,
                character: 21,
            },
        )
        .into_iter()
        .map(|c| c.label)
        .collect();
        assert!(!labels.iter().any(|l| l == "No."), "got {labels:?}");
        assert!(labels.iter().any(|l| l == "CompanyName"), "got {labels:?}");
        let position = |character| al_syntax::SyntaxPosition { line: 0, character };
        assert_eq!(
            detect_context("    if Cust.Blocked ", position(20)),
            CompletionContext::Default
        );
        assert_eq!(
            detect_context("    if Status::Posting ", position(23)),
            CompletionContext::Default
        );
        assert_eq!(
            detect_context("    Cust. ", position(10)),
            CompletionContext::MemberAccess
        );
    }

    /// A name inside a string literal or a comment is text: a `.` before it
    /// does not make a member access.
    #[test]
    fn a_partial_name_in_a_string_or_comment_is_not_member_completion() {
        let position = |character| al_syntax::SyntaxPosition { line: 0, character };
        for line in [
            "    Message('see site.Ab",
            "    X := 1; // see Cust.Na",
            "    X := 1; /* see Cust.Na",
        ] {
            let column = line.len() as u32;
            assert_eq!(
                detect_context(line, position(column)),
                CompletionContext::Default,
                "{line}"
            );
        }
    }

    /// A `"` inside a single quoted string opens no quoted identifier, so a
    /// member access later on the line is still found.
    #[test]
    fn a_double_quote_in_a_string_does_not_hide_a_later_member_access() {
        use crate::resolution::test_support::{field, table_entry, workspace_with};
        let ws = workspace_with(vec![table_entry(
            18,
            "Customer",
            vec![field(1, "No.", "Code"), field(2, "Name", "Text")],
        )]);
        let uri = test_uri();
        let source = "codeunit 50100 P\n{\n    procedure Run()\n    var\n        Cust: Record Customer;\n    begin\n        Message('a \"b'); Cust.Na\n        Message('/* x'); Cust.\"Na\n    end;\n}\n";
        ws.documents.open(uri.clone(), source.to_string()).unwrap();
        let labels = |line: u32, character: u32| -> Vec<String> {
            completions(&ws, &uri, Position { line, character })
                .into_iter()
                .map(|c| c.label)
                .collect()
        };
        let plain = labels(6, 32);
        assert!(plain.iter().any(|l| l == "Name"), "got {plain:?}");
        let quoted = labels(7, 33);
        assert!(quoted.iter().any(|l| l == "Name"), "got {quoted:?}");
    }

    /// A decimal literal is not a member access.
    #[test]
    fn invoked_completion_after_a_decimal_literal_is_not_member_completion() {
        assert_eq!(
            detect_context(
                "    X := 1.5",
                al_syntax::SyntaxPosition {
                    line: 0,
                    character: 12
                }
            ),
            CompletionContext::Default
        );
    }
}
