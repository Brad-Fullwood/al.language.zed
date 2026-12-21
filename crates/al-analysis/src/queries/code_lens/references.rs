//! Reference counts behind the code lens: every call site and every
//! `[EventSubscriber]` argument in the workspace, bound to the declaration it
//! names.

use al_syntax::IdentifierText;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use al_workspace::Workspace;
use url::Url;

use super::call_site;
use crate::queries::binding::{BindKey, DeclLocCache};
use crate::queries::pass_rows::Same;

/// `(object kind, object name, member name)`, all folded to lowercase.
type MemberKey = (String, String, String);

/// A bare value in an expression can be a field, variable or parameterless
/// procedure. Only ask the binder about names of procedures in this pass.
struct Members<'a, T> {
    by_key: &'a HashMap<MemberKey, T>,
    names: HashSet<&'a str>,
}

impl<'a, T> Members<'a, T> {
    fn new(by_key: &'a HashMap<MemberKey, T>) -> Self {
        Self {
            by_key,
            names: by_key.keys().map(|key| key.2.as_str()).collect(),
        }
    }
}

/// Canonical declaration → the distinct `(uri, line, column)` sites naming it.
type Occurrences = HashMap<BindKey, HashSet<(String, u32, u32)>>;

/// Build a map of canonical declaration binding → distinct reference count by
/// scanning every file in the workspace exactly once.
///
/// Complexity: O(F) where F is the number of workspace files (times the work
/// of walking each file's parse tree).  The caller then does O(P) lookups —
/// total O(F + P) versus the previous O(P * F).
pub(super) fn build_reference_counts(
    workspace: &Workspace,
    current_uri: &Url,
) -> Result<HashMap<BindKey, usize>, String> {
    let mut seen: Occurrences = HashMap::new();
    // EventSubscriber attributes contain string literals rather than normal
    // identifier references, so binding them requires the complete workspace
    // declaration map before reference collection begins.
    let mut member_bindings: HashMap<MemberKey, BindKey> = HashMap::new();

    // One binder for the whole request. `references` and `rename` memoize the
    // same lookups for the same reason: without it every call site in every
    // workspace file runs a full go-to-definition query.
    let mut binder = DeclLocCache::new();

    // Two passes, because a subscriber can precede the event it names.
    for_each_source(workspace, current_uri, |uri, text, tree| {
        crate::queries::pass_rows::note(
            workspace,
            crate::queries::pass_rows::Work::LensDeclarations,
            1,
        );
        record_member_bindings(
            workspace,
            uri,
            text,
            tree,
            &mut binder,
            &mut member_bindings,
        )
    })?;
    let members = Members::new(&member_bindings);
    for_each_source(workspace, current_uri, |uri, text, tree| {
        crate::queries::pass_rows::note(workspace, crate::queries::pass_rows::Work::LensSites, 1);
        record_file(workspace, uri, text, tree, &mut binder, &members, &mut seen)
    })?;

    Ok(seen.into_iter().map(|(k, v)| (k, v.len())).collect())
}

/// The error a cancelled count returns. The request that asked reads nothing.
pub(super) const CANCELLED: &str = "code lens reference count cancelled";

/// The procedure, trigger and event declarations of one file, as
/// [`declarations_of`] lists them, and what the call graph build reads from
/// the file's objects. Equal declarations compare equal while their lines
/// move.
#[derive(Debug, Default)]
pub(crate) struct FileDeclarations {
    members: Vec<MemberKey>,
    keys: Vec<BindKey>,
    signature: Vec<u8>,
    // The call graph fingerprint omits namespaces and parameter defaults.
    namespace: Option<String>,
    arities: Vec<Option<std::ops::RangeInclusive<usize>>>,
}

impl PartialEq for FileDeclarations {
    fn eq(&self, other: &Self) -> bool {
        self.members == other.members
            && self.signature == other.signature
            && self.namespace == other.namespace
            && self.arities == other.arities
    }
}

/// What a site binds to. A declaration of a workspace file is named by the
/// file's place in path order and the declaration's place in its
/// [`FileDeclarations`], which a typed line does not change. A binding
/// outside the workspace files is kept as it is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Target {
    Declared(usize, usize),
    Other(BindKey),
}

/// The sites of one file, distinct, as `(target, line, character)`.
pub(crate) type FileSites = Vec<(Target, u32, u32)>;

/// A file without a call can still declare a receiver or change its type.
/// Keep the parse itself as an invalidation key for files whose declarations
/// we did not read. A changed parse always forces those bindings to be redone.
type SkippedFile = (PathBuf, Same<(String, tree_sitter::Tree)>);

#[derive(PartialEq)]
pub(crate) struct SiteInputs {
    packages: u64,
    symbols: u64,
    pattern: Option<String>,
    paths: Vec<PathBuf>,
    declarations: Vec<Arc<FileDeclarations>>,
    skipped: Vec<SkippedFile>,
}

/// [`build_reference_counts`] from results kept per file. `None` when the
/// open document's text is not the indexed one, which the full walk then
/// counts.
///
/// A file's declarations read the file alone, so they are kept per parse.
/// A file's sites are kept per parse while the [`SiteInputs`] compare equal.
/// A body edit in the open document keeps the declarations equal, so only the
/// edited file is read again, and the sites of the others name their
/// targets by place, which the edit does not move.
pub(super) fn reference_counts_per_file(
    workspace: &Workspace,
    current_uri: &Url,
    proc_names: &[&str],
) -> Result<Option<HashMap<BindKey, usize>>, String> {
    let entries = crate::workspace_sources::coherent_entries_retrying(workspace)
        .map_err(|e| e.to_string())?;
    let current_path = current_uri.to_file_path().ok();
    let indexed = entries
        .iter()
        .find(|file| Some(&file.path) == current_path.as_ref());
    let open = workspace.documents.get_text_and_version(current_uri);
    if let (Some((text, _)), Some(file)) = (&open, indexed) {
        if text.as_str() != file.entry.0 {
            return Ok(None);
        }
    } else if open.is_some() {
        return Ok(None);
    }

    // Both calls and subscriber literals must spell a name from this
    // document. Reject impossible files before either tree walk, but leave
    // all files in the workspace for the normal declaration resolver.
    let filter = crate::queries::identifier_set_prefilter(workspace, proc_names);
    let mut skipped = Vec::new();
    let mut files = Vec::new();
    for file in entries {
        if al_project::cancel::cancelled() {
            return Err(CANCELLED.to_string());
        }
        if current_path.as_ref() != Some(&file.path)
            && filter
                .as_ref()
                .is_some_and(|re| !re.is_match(file.entry.0.as_bytes()))
        {
            skipped.push((file.path, Same(file.entry)));
        } else {
            files.push(file);
        }
    }
    let cache = crate::queries::diagnostics::native_pass_cache(workspace);
    let declarations =
        crate::queries::pass_rows::per_file(&cache.lens_declarations, (), &files, |file| {
            if al_project::cancel::cancelled() {
                return Err(CANCELLED.to_string());
            }
            crate::queries::pass_rows::note(
                workspace,
                crate::queries::pass_rows::Work::LensDeclarations,
                1,
            );
            file_declarations(workspace, file)
        })?;

    let mut targets: HashMap<BindKey, Target> = HashMap::new();
    let mut members: HashMap<MemberKey, Target> = HashMap::new();
    let mut workspace_uris: HashSet<String> = HashSet::new();
    for (file_at, (file, found)) in files.iter().zip(&declarations).enumerate() {
        if let Ok(uri) = Url::from_file_path(&file.path) {
            workspace_uris.insert(uri.to_string());
        }
        for (at, (member, key)) in found.members.iter().zip(&found.keys).enumerate() {
            targets.insert(key.clone(), Target::Declared(file_at, at));
            members.insert(member.clone(), Target::Declared(file_at, at));
        }
    }
    let members = Members::new(&members);
    let inputs = SiteInputs {
        packages: workspace.symbols.package_generation(),
        symbols: workspace.symbols.generation(),
        pattern: filter.as_ref().map(|re| re.as_str().to_owned()),
        paths: files.iter().map(|file| file.path.clone()).collect(),
        declarations: declarations.clone(),
        skipped,
    };
    let sites = crate::queries::pass_rows::per_file(&cache.lens_sites, inputs, &files, |file| {
        if al_project::cancel::cancelled() {
            return Err(CANCELLED.to_string());
        }
        crate::queries::pass_rows::note(workspace, crate::queries::pass_rows::Work::LensSites, 1);
        let uri = Url::from_file_path(&file.path)
            .map_err(|()| format!("{} is not a file URI", file.path.display()))?;
        let mut binder = DeclLocCache::new();
        let (text, tree) = &*file.entry;
        let mut sites = sites_of(text, tree, &members, |range| {
            // A file can mention the name in a comment or contain many
            // unrelated calls. Only the binder can decide actual hits.
            if let Some(re) = &filter {
                if text
                    .as_bytes()
                    .get(range.start_byte..range.end_byte)
                    .is_some_and(|name| !re.is_match(name))
                {
                    return Ok(None);
                }
            }
            let key = binder
                .decl_loc_for_reference(workspace, &uri, text, tree, range)
                .map_err(|error| error.to_string())?;
            // Omit non-declaration positions in a candidate file so
            // their line numbers cannot go stale after a body edit.
            Ok(match targets.get(&key) {
                Some(target) => Some(target.clone()),
                None if workspace_uris.contains(&key.0) => None,
                None => Some(Target::Other(key)),
            })
        })?;
        let mut distinct = HashSet::new();
        sites.retain(|site| distinct.insert(site.clone()));
        Ok::<FileSites, String>(sites)
    })?;

    let mut counts: HashMap<BindKey, usize> = HashMap::new();
    for file_sites in &sites {
        for (target, _, _) in file_sites.iter() {
            let key = match target {
                Target::Declared(file_at, at) => declarations
                    .get(*file_at)
                    .and_then(|found| found.keys.get(*at))
                    .cloned(),
                Target::Other(key) => Some(key.clone()),
            };
            if let Some(key) = key {
                *counts.entry(key).or_default() += 1;
            }
        }
    }
    Ok(Some(counts))
}

fn file_declarations(
    workspace: &Workspace,
    file: &al_workspace::IndexedFile,
) -> Result<FileDeclarations, String> {
    let uri = Url::from_file_path(&file.path)
        .map_err(|()| format!("{} is not a file URI", file.path.display()))?;
    let mut binder = DeclLocCache::new();
    let mut declarations =
        declarations_of(workspace, &uri, &file.entry.0, &file.entry.1, &mut binder)?;
    declarations.signature =
        al_insight::calls::collect_workspace_objects_in(&workspace.file_index, &file.path)
            .map(|objects| al_insight::calls::workspace_objects_fingerprint(&objects))
            .unwrap_or_default();
    declarations.namespace = workspace
        .file_index
        .cached_symbol_entry(&file.path)
        .and_then(|syms| {
            crate::resolution::workspace_objects::declared_namespace(&syms)
                .map(IdentifierText::identifier_key)
        });
    Ok(declarations)
}

/// Visit the open document at `current_uri` (its unsaved text), then every
/// other indexed workspace file with a cached parse.
fn for_each_source(
    workspace: &Workspace,
    current_uri: &Url,
    mut visit: impl FnMut(&Url, &str, &tree_sitter::Tree) -> Result<(), String>,
) -> Result<(), String> {
    if let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, current_uri)
    {
        visit(current_uri, &text, &tree)?;
    }
    let current_path = current_uri.to_file_path().ok();
    let file_paths: Vec<std::path::PathBuf> = workspace
        .file_index
        .files
        .iter()
        .map(|entry| entry.key().clone())
        .collect();
    for file_path in file_paths {
        if al_project::cancel::cancelled() {
            return Err(CANCELLED.to_string());
        }
        if current_path.as_ref() == Some(&file_path) {
            continue;
        }
        let Some(entry) = workspace.file_index.cached_parse_entry(&file_path) else {
            continue;
        };
        let (file_text, file_tree) = (entry.0.as_str(), &entry.1);
        if let Ok(file_uri) = Url::from_file_path(&file_path) {
            visit(&file_uri, file_text, file_tree)?;
        }
    }
    Ok(())
}

fn record_member_bindings(
    workspace: &Workspace,
    file_uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    binder: &mut DeclLocCache,
    member_bindings: &mut HashMap<MemberKey, BindKey>,
) -> Result<(), String> {
    let found = declarations_of(workspace, file_uri, text, tree, binder)?;
    member_bindings.extend(found.members.into_iter().zip(found.keys));
    Ok(())
}

/// The procedure, trigger and event declarations of one file inside an
/// object, in document order: the member each declares and the binding of
/// its name.
fn declarations_of(
    workspace: &Workspace,
    file_uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    binder: &mut DeclLocCache,
) -> Result<FileDeclarations, String> {
    let mut found = FileDeclarations::default();
    let objects = al_syntax::find_object_declarations(tree, text);
    if objects.is_empty() {
        return Ok(found);
    }
    let source = text.as_bytes();
    let mut declarations = Vec::new();
    al_syntax::walk_tree(tree.root_node(), &mut |node| {
        if !matches!(
            node.kind(),
            "procedure_declaration" | "trigger_declaration" | "event_procedure_declaration"
        ) {
            return;
        }
        if let Some(name_node) = node.child_by_field_name("name") {
            if let Ok(name) = name_node.utf8_text(source) {
                declarations.push((
                    name_node.range(),
                    name,
                    crate::resolution::calls::parameter_counts(node),
                ));
            }
        }
    });
    for (name_range, name, arities) in declarations {
        // Attribute the member to the object whose range contains it: a
        // file declaring a table then its card page has members in both.
        let start = name_range.start_byte;
        let Some(object) = objects
            .iter()
            .find(|object| start >= object.range.start_byte && start < object.range.end_byte)
        else {
            continue;
        };
        let declaration = binder
            .decl_loc_for_reference(workspace, file_uri, text, tree, &name_range)
            .map_err(|error| error.to_string())?;
        found.members.push((
            object.kind.to_lowercase(),
            object.name.identifier_key(),
            al_syntax::clean_identifier(name).identifier_key(),
        ));
        found.keys.push(declaration);
        found.arities.push(arities);
    }
    Ok(found)
}

/// Walk a single file's parse tree once, recording the *name* of every
/// call site (`Foo()`, `obj.Foo()`, `T::Foo()`) into `seen`.
///
/// Previously this counted every `identifier` / `quoted_identifier` /
/// `name` node, which conflated declaration sites, type references and
/// bare field references with actual call sites — a procedure declared
/// once and never called appeared as "1 reference" because of the
/// declaration itself, and any field with the same name doubled the
/// count.
///
/// AL grammar shapes (mirrors `al_syntax::is_call_reference`):
/// - bare call `Foo()`: `identifier → name → primary_expression`,
///   whose `postfix_expression` parent has a `call_suffix` child;
/// - method call `obj.Foo()`: `identifier → name → member_call_suffix`
///   as the `member` field;
/// - scope call `T::Foo()`: `identifier → name → scope_call_suffix`
///   as the `member` field.
fn record_file(
    workspace: &Workspace,
    file_uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    binder: &mut DeclLocCache,
    member_bindings: &Members<'_, BindKey>,
    seen: &mut Occurrences,
) -> Result<(), String> {
    let uri_str = file_uri.to_string();
    let sites = sites_of(text, tree, member_bindings, |range| {
        binder
            .decl_loc_for_reference(workspace, file_uri, text, tree, range)
            .map(Some)
            .map_err(|error| error.to_string())
    })?;
    for (declaration, line, character) in sites {
        seen.entry(declaration)
            .or_default()
            .insert((uri_str.clone(), line, character));
    }
    Ok(())
}

/// The call sites and `[EventSubscriber]` arguments of one file, each with
/// what it binds to, as `(target, line, character)`. `member` maps a
/// subscriber's `(kind, object, event)` and `bind` a call's name range to the
/// target. Sites they map to `None` are left out.
fn sites_of<T: Clone>(
    text: &str,
    tree: &tree_sitter::Tree,
    members: &Members<'_, T>,
    mut bind: impl FnMut(&tree_sitter::Range) -> Result<Option<T>, String>,
) -> Result<Vec<(T, u32, u32)>, String> {
    let source_bytes = text.as_bytes();
    let mut sites = Vec::new();
    let mut call_sites = Vec::new();
    al_syntax::traversal::walk_with_ancestors(tree.root_node(), |node, ancestors| {
        if node.kind() == "attribute" {
            if let Some((key, line, character)) = event_subscriber_reference(node, source_bytes) {
                if let Some(target) = members.by_key.get(&key) {
                    sites.push((target.clone(), line, character));
                }
            }
        } else if call_site::is_call_site(node, ancestors)
            || (call_site::is_value(node, ancestors)
                && al_syntax::node_text_clean(node, source_bytes)
                    .is_some_and(|name| members.names.contains(name.identifier_key().as_str()))
                && crate::resolution::calls::argument_count(node) == Some(0))
        {
            call_sites.push(node.range());
        }
        true
    });
    for ts_range in call_sites {
        if al_project::cancel::cancelled() {
            return Err(CANCELLED.to_string());
        }
        if let Some(target) = bind(&ts_range)? {
            let lsp_range = al_syntax::ts_range_to_syntax(&ts_range, source_bytes);
            sites.push((target, lsp_range.start.line, lsp_range.start.character));
        }
    }
    Ok(sites)
}

/// The `(kind, object, event)` an `[EventSubscriber]` attribute names, and
/// the range of its event argument.
fn event_subscriber_reference(
    node: tree_sitter::Node<'_>,
    source: &[u8],
) -> Option<(MemberKey, u32, u32)> {
    let attr_name = node
        .child_by_field_name("name")
        .or_else(|| node.child(0))
        .and_then(|n| n.utf8_text(source).ok())
        .unwrap_or("");
    if !attr_name.trim().eq_ignore_ascii_case("EventSubscriber") {
        return None;
    }
    let mut cursor = node.walk();
    let arg_list = node
        .children(&mut cursor)
        .find(|child| child.kind() == "attribute_argument_list")?;
    let mut arg_cursor = arg_list.walk();
    let args: Vec<_> = arg_list
        .children(&mut arg_cursor)
        .filter(|child| child.kind() == "attribute_argument")
        .collect();
    let (Some(kind_arg), Some(object_arg), Some(event_arg)) =
        (args.first(), args.get(1), args.get(2))
    else {
        return None;
    };
    let clean = |arg: &tree_sitter::Node<'_>| {
        arg.utf8_text(source)
            .ok()
            .map(al_syntax::clean_attr_arg)
            .unwrap_or_default()
            .identifier_key()
    };
    let member_key = (clean(kind_arg), clean(object_arg), clean(event_arg));
    let range = al_syntax::ts_range_to_syntax(&event_arg.range(), source);
    Some((member_key, range.start.line, range.start.character))
}
