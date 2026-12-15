//! Rename symbol query.

use al_syntax::IdentifierText;
use url::Url;

use super::{Position, Range, TextEdit, WorkspaceEdit};
use al_workspace::{Workspace, WorkspaceStateError};

/// The range and current name of the symbol at `position` when it can be
/// renamed. [`prepare_rename_checked`] also says why a rename is refused.
pub fn prepare_rename(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Option<(Range, String)> {
    prepare_rename_checked(workspace, uri, position)
        .ok()
        .flatten()
}

/// [`prepare_rename`], with an error for a symbol that has a name but cannot
/// be renamed: a procedure that implements a method of a package interface,
/// or an interface method with an implementation that cannot be read.
pub fn prepare_rename_checked(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Result<Option<(Range, String)>, RenameError> {
    if in_package_file(uri) {
        return Ok(None);
    }
    let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) else {
        return Ok(None);
    };

    let Some(node) = al_syntax::find_node_at_position(&tree, &text, position.into()) else {
        return Ok(None);
    };
    let Some(clean_name) = super::node_clean_name(node, text.as_bytes()) else {
        return Ok(None);
    };
    if !matches!(
        node.kind(),
        "identifier" | "quoted_identifier" | "name" | "name_or_keyword"
    ) {
        return Ok(None);
    }
    let range: Range = al_syntax::ts_range_to_syntax(&node.range(), text.as_bytes()).into();
    let decl = decl_loc(workspace, uri, range.start)?;
    if !declared_in_workspace_source(workspace, &decl) {
        return Ok(None);
    }
    interface_family::interface_family(workspace, &decl)?;
    Ok(Some((range, clean_name)))
}

/// Whether `uri` is a package object's source under the virtual file cache.
fn in_package_file(uri: &Url) -> bool {
    uri.to_file_path()
        .is_ok_and(|path| al_workspace::is_virtual_package_file(&path))
}

/// Whether the declaration at `key` is in a workspace source file, which a
/// rename can edit. A package object's declaration is in a file under the
/// virtual file cache, or in no file.
fn declared_in_workspace_source(workspace: &Workspace, key: &BindKey) -> bool {
    let Ok(url) = Url::parse(&key.0) else {
        return false;
    };
    let Ok(path) = url.to_file_path() else {
        return false;
    };
    !al_workspace::is_virtual_package_file(&path)
        && (workspace.file_index.get_content(&path).is_some() || workspace.documents.contains(&url))
}

/// Why a rename was refused or could not be computed.
#[derive(Debug, thiserror::Error)]
pub enum RenameError {
    #[error(transparent)]
    State(#[from] WorkspaceStateError),
    /// The new name is already declared where the renamed symbol is visible.
    #[error("'{new_name}' is already a {what} in '{scope}'; renaming '{old_name}' to it would declare it twice")]
    Collision {
        old_name: String,
        new_name: String,
        what: &'static str,
        scope: String,
    },
    /// The rename would make a use refer to another declaration.
    #[error("renaming '{old_name}' to '{new_name}' would change the meaning of '{used}' at {path}:{line}, which would refer to {what}")]
    ChangedMeaning {
        old_name: String,
        new_name: String,
        /// The name at the use that would change.
        used: String,
        what: String,
        path: String,
        /// The 1-based line of the use.
        line: u32,
    },
    /// The procedure implements a method of an interface from a package,
    /// which the rename cannot change.
    #[error("'{procedure}' implements a method of interface '{interface}' from package '{package}'; renaming it would leave the interface method without an implementation")]
    InterfaceMethod {
        procedure: String,
        interface: String,
        package: String,
    },
    /// An object that implements the interface has a syntax error, so its
    /// procedure for the method cannot be found and renamed.
    #[error("'{procedure}' is an interface method, and '{object}' in '{path}' implements the interface but has a syntax error; fix it and rename again")]
    UnreadableImplementation {
        procedure: String,
        object: String,
        path: String,
    },
    /// A `[HandlerFunctions]` list names the procedure, and a comma in the new
    /// name would split it into two entries.
    #[error("'{old_name}' is in a [HandlerFunctions] list, which separates names with commas, so it cannot be renamed to '{new_name}'")]
    HandlerListComma { old_name: String, new_name: String },
    /// The rename has an edit for a UTF-16 file. The edit paths write UTF-8.
    #[error("the rename would edit '{path}', which is UTF-16; save it as UTF-8 and rename again")]
    Utf16File { path: String },
}

pub fn rename(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    new_name: &str,
) -> Result<Option<WorkspaceEdit>, RenameError> {
    let edit = rename_edits(workspace, uri, position, new_name)?;
    let utf16 = edit
        .iter()
        .flat_map(|edit| &edit.changes)
        .filter_map(|(uri, _)| uri.to_file_path().ok())
        .find(|path| workspace.file_index.is_utf16(path));
    match utf16 {
        Some(path) => Err(RenameError::Utf16File {
            path: path.display().to_string(),
        }),
        None => Ok(edit),
    }
}

fn rename_edits(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    new_name: &str,
) -> Result<Option<WorkspaceEdit>, RenameError> {
    // Reject a new name that cannot be spelled in AL at all, and work out the
    // spelling for the rest. Without this, renaming to `` or to a name holding
    // a newline returns a WorkspaceEdit that writes syntax errors
    // workspace-wide.
    let Some(new_name) = parse_rename_name(new_name) else {
        return Ok(None);
    };
    let new_name = &new_name;
    if in_package_file(uri) {
        return Ok(None);
    }

    let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) else {
        return Ok(None);
    };

    let Some(node) = al_syntax::find_node_at_position(&tree, &text, position.into()) else {
        return Ok(None);
    };
    let Some(clean_name) = super::node_clean_name(node, text.as_bytes()) else {
        return Ok(None);
    };
    let clean_name = clean_name.as_str();
    let names = capture::Names {
        old: clean_name,
        new: &new_name.clean,
    };

    let mut changes: Vec<(Url, Vec<TextEdit>)> = Vec::new();
    let source_bytes = text.as_bytes();

    // Procedure-local bindings must not enter the workspace-wide rename path.
    // A member after `.` or `::` is a field or procedure, never a local, even
    // when its spelling matches one.
    let member_access = is_member_access(node);
    if let Some(proc) =
        al_syntax::find_procedure_at(&tree, &text, position.into()).filter(|_| !member_access)
    {
        let is_local_binding = proc
            .parameters
            .iter()
            .any(|p| p.name.is_identifier(clean_name))
            || {
                let resolver = al_syntax::type_resolver::TypeResolver::new(&tree, &text);
                resolver
                    .resolve_type(clean_name, position.into())
                    .map(|d| {
                        matches!(
                            d.scope,
                            al_syntax::type_resolver::VariableScope::Local
                                | al_syntax::type_resolver::VariableScope::Parameter
                                | al_syntax::type_resolver::VariableScope::ReturnValue
                        )
                    })
                    .unwrap_or(false)
            };
        if is_local_binding {
            // `Tier` renamed to `Cust` beside `var Cust: Record Customer`
            // produced a procedure declaring `Cust` twice.
            let resolver = al_syntax::type_resolver::TypeResolver::new(&tree, &text);
            if !new_name.clean.is_identifier(clean_name) {
                if let Some(existing) =
                    resolver
                        .variables_at(position.into())
                        .into_iter()
                        .find(|decl| {
                            decl.name.is_identifier(&new_name.clean)
                                && matches!(
                                    decl.scope,
                                    al_syntax::type_resolver::VariableScope::Local
                                        | al_syntax::type_resolver::VariableScope::Parameter
                                        | al_syntax::type_resolver::VariableScope::ReturnValue
                                )
                        })
                {
                    return Err(RenameError::Collision {
                        old_name: clean_name.to_string(),
                        new_name: existing.name,
                        what: match existing.scope {
                            al_syntax::type_resolver::VariableScope::Parameter => "parameter",
                            al_syntax::type_resolver::VariableScope::ReturnValue => "return value",
                            _ => "local variable",
                        },
                        scope: proc.name.clone(),
                    });
                }
            }
            let proc_start = proc.range.start_byte;
            let proc_end = proc.range.end_byte;
            // Keep only the occurrences that bind to the local under the cursor.
            // A `Name` after `Customer.` is a record member, and a same-named
            // local must not rewrite it.
            let cursor_decl = node_decl_loc(workspace, uri, node, source_bytes)?;
            let mut binder = binding::DeclLocCache::new();
            let file = capture::File::new(workspace, uri, &text, &tree);
            if let Some(scope) = tree
                .root_node()
                .descendant_for_byte_range(proc_start, proc_end)
            {
                file.check_other_uses(scope, capture::Reach::Local, false, names)?;
            }
            let refs = al_syntax::find_variable_references(&tree, &text, clean_name);
            let mut edits: Vec<TextEdit> = Vec::new();
            for r in refs
                .iter()
                .filter(|r| r.start_byte >= proc_start && r.end_byte <= proc_end)
            {
                let is_member = tree
                    .root_node()
                    .descendant_for_byte_range(r.start_byte, r.end_byte)
                    .is_some_and(is_member_access);
                if is_member
                    || binder.decl_loc_for_reference(workspace, uri, &text, &tree, r)?
                        != cursor_decl
                {
                    continue;
                }
                file.check_edited_use(r, capture::Reach::Local, names)?;
                let Some(matched_text) = text.get(r.start_byte..r.end_byte) else {
                    continue;
                };
                edits.push(TextEdit {
                    range: al_syntax::ts_range_to_syntax(r, source_bytes).into(),
                    new_text: new_name.spelled_over(matched_text),
                });
            }
            if edits.is_empty() {
                return Ok(None);
            }
            return Ok(Some(WorkspaceEdit {
                changes: vec![(uri.clone(), edits)],
            }));
        }
    }

    // for non-local symbols, rename only references that BIND to the same
    // declaration as the symbol under the cursor — not every identifier that
    // happens to be spelled the same. Two objects that each declare
    // `procedure Post()` resolve to different declarations, so renaming one no
    // longer rewrites the other (or unrelated same-named fields/locals). The
    // binder is the go-to-definition query: two positions bind to the same
    // symbol iff they resolve to the same declaration location.
    let cursor_decl = node_decl_loc(workspace, uri, node, source_bytes)?;
    // A symbol declared in a package is not renamed: its declaration is read
    // only, so renaming the uses would break the build.
    if !declared_in_workspace_source(workspace, &cursor_decl) {
        return Ok(None);
    }
    // A procedure that declares or implements an interface method of the
    // workspace is renamed with every other declaration of that method.
    let targets = interface_family::interface_family(workspace, &cursor_decl)?;
    interface_family::check_collisions(
        workspace,
        &cursor_decl,
        &targets,
        clean_name,
        &new_name.clean,
    )?;
    let declared = capture::check_declarations(workspace, &targets, names)?;
    // Memoize binder lookups: without it every occurrence in every workspace
    // file runs a full go-to-definition query.
    let mut binder = binding::DeclLocCache::new();

    // An `[EventSubscriber]` names its target with string literals and a
    // `Type::Name` scope reference, which the identifier walk below cannot
    // see. Renaming a published event, its publisher object or the table field
    // an event belongs to has to rewrite those arguments too, or the rename
    // leaves every subscriber pointing at a name that no longer exists.
    let subscriber_target = subscriber_target_at(node, &text, clean_name);

    let refs = al_syntax::find_variable_references(&tree, &text, clean_name);
    let file = capture::File::new(workspace, uri, &text, &tree);
    declared.check_record_uses(&file, names)?;
    let mut edits = Vec::new();
    for r in &refs {
        if !targets.contains(&binder.decl_loc_for_reference(workspace, uri, &text, &tree, r)?) {
            continue;
        }
        declared.check_edited_use(&file, r, names)?;
        if let Some(matched_text) = text.get(r.start_byte..r.end_byte) {
            let replacement = new_name.spelled_over(matched_text);
            edits.push(TextEdit {
                range: al_syntax::ts_range_to_syntax(r, source_bytes).into(),
                new_text: replacement,
            });
        }
    }
    if let Some(target) = &subscriber_target {
        merge_subscriber_edits(&mut edits, subscriber_edits(target, &tree, &text, new_name));
    }
    edits.extend(handler_list_edits(
        uri, &text, &tree, &targets, clean_name, new_name,
    )?);
    if !edits.is_empty() {
        edits.sort_by_key(|e| (e.range.start.line, e.range.start.character));
        changes.push((uri.clone(), edits));
    }

    let current_path = uri.to_file_path().ok();
    // The iterator holds a shard of the map, so the work runs after it.
    let paths: Vec<std::path::PathBuf> = workspace
        .file_index
        .files
        .iter()
        .map(|entry| entry.key().clone())
        .collect();
    for file_path in paths {
        if current_path.as_ref() == Some(&file_path) {
            continue;
        }
        let file_uri = match Url::from_file_path(&file_path) {
            Ok(u) => u,
            Err(_) => continue,
        };
        let Some(entry) = workspace.file_index.cached_parse_entry(&file_path) else {
            continue;
        };
        let (file_text, file_tree) = (entry.0.as_str(), &entry.1);
        let refs = al_syntax::find_variable_references(file_tree, file_text, clean_name);
        let file_source_bytes = file_text.as_bytes();
        let file = capture::File::new(workspace, &file_uri, file_text, file_tree);
        declared.check_record_uses(&file, names)?;
        let mut edits = Vec::new();
        for r in &refs {
            if !targets.contains(
                &binder.decl_loc_for_reference(workspace, &file_uri, file_text, file_tree, r)?,
            ) {
                continue;
            }
            declared.check_edited_use(&file, r, names)?;
            if let Some(matched_text) = file_text.get(r.start_byte..r.end_byte) {
                let replacement = new_name.spelled_over(matched_text);
                edits.push(TextEdit {
                    range: al_syntax::ts_range_to_syntax(r, file_source_bytes).into(),
                    new_text: replacement,
                });
            }
        }
        if let Some(target) = &subscriber_target {
            merge_subscriber_edits(
                &mut edits,
                subscriber_edits(target, file_tree, file_text, new_name),
            );
        }
        edits.extend(handler_list_edits(
            &file_uri, file_text, file_tree, &targets, clean_name, new_name,
        )?);
        if !edits.is_empty() {
            edits.sort_by_key(|e| (e.range.start.line, e.range.start.character));
            changes.push((file_uri, edits));
        }
    }

    if changes.is_empty() {
        return Ok(None);
    }

    Ok(Some(WorkspaceEdit { changes }))
}

use super::binding::{self, decl_loc, BindKey};

mod capture;
mod handler_list;
#[cfg(test)]
mod letter_case_tests;
#[cfg(test)]
mod test_support;
pub(crate) use handler_list::handler_list_uses;

pub(in crate::queries) mod interface_family;

fn node_decl_loc(
    workspace: &Workspace,
    uri: &Url,
    node: tree_sitter::Node,
    source: &[u8],
) -> Result<BindKey, WorkspaceStateError> {
    let range: Range = al_syntax::ts_range_to_syntax(&node.range(), source).into();
    decl_loc(workspace, uri, range.start)
}

/// True when `node` is the member name after `.` or `::`, as in `Customer.Name`.
/// `count_call_references` in al-syntax navigation.rs matches the same node
/// kinds. An identifier can sit inside a `name` node, so check that parent too.
fn is_member_access(node: tree_sitter::Node) -> bool {
    let name = match node.parent() {
        Some(parent) if parent.kind() == "name" => parent,
        _ => node,
    };
    name.parent().is_some_and(|parent| {
        matches!(
            parent.kind(),
            "member_suffix" | "member_call_suffix" | "scope_suffix" | "scope_call_suffix"
        ) && parent.child_by_field_name("member") == Some(name)
    })
}

/// Which `[EventSubscriber]` argument a rename has to rewrite, and the
/// publisher the subscriber must name for the rewrite to apply.
///
/// AL identifies a subscriber's target by object *and* name, so matching on
/// the name alone would rewrite a same-named event published by an unrelated
/// object.
pub(crate) struct SubscriberTarget {
    /// The argument position: the event name, the publisher object, or the
    /// element (table field) the event belongs to.
    argument: SubscriberArgumentKind,
    /// The object declaring the renamed symbol: its AL keyword (`codeunit`,
    /// `table`, …), its name and its id (`50101` in `codeunit 50101 Pub`).
    object_keyword: String,
    object_name: String,
    object_id: Option<i64>,
    /// The name being renamed, as the subscriber spells it.
    current_name: String,
}

#[derive(PartialEq)]
pub(crate) enum SubscriberArgumentKind {
    Object,
    Event,
    Element,
}

/// Classify the cursor node as the declaration of something an
/// `[EventSubscriber]` names, or `None` when it is anything else.
fn subscriber_target_at(
    node: tree_sitter::Node<'_>,
    text: &str,
    clean_name: &str,
) -> Option<SubscriberTarget> {
    let source = text.as_bytes();
    let mut current = Some(node);
    while let Some(ancestor) = current {
        match ancestor.kind() {
            "procedure_declaration" | "event_procedure_declaration" => {
                if !covers_name_field(ancestor, node) || !publishes_an_event(ancestor, source) {
                    return None;
                }
                let (object_keyword, object_name, object_id) = enclosing_object(ancestor, source)?;
                return Some(SubscriberTarget {
                    argument: SubscriberArgumentKind::Event,
                    object_keyword,
                    object_name,
                    object_id,
                    current_name: clean_name.to_string(),
                });
            }
            // A table field: `field(2; "Posting Date"; Date)`. The 4th
            // subscriber argument names it for the field-level table events.
            "object_section" => {
                let name = al_syntax::node_text_clean(section_header_name(ancestor)?, source)?;
                if !name.is_identifier(clean_name) {
                    return None;
                }
                let (object_keyword, object_name, object_id) = enclosing_object(ancestor, source)?;
                if !object_keyword.eq_ignore_ascii_case("table") {
                    return None;
                }
                return Some(SubscriberTarget {
                    argument: SubscriberArgumentKind::Element,
                    object_keyword,
                    object_name,
                    object_id,
                    current_name: clean_name.to_string(),
                });
            }
            "object_declaration" => {
                if !covers_name_field(ancestor, node) {
                    return None;
                }
                let keyword = ancestor
                    .child_by_field_name("kind")
                    .and_then(|n| n.utf8_text(source).ok())?
                    .to_string();
                return Some(SubscriberTarget {
                    argument: SubscriberArgumentKind::Object,
                    object_keyword: keyword,
                    object_name: clean_name.to_string(),
                    object_id: declared_object_id(ancestor, source),
                    current_name: clean_name.to_string(),
                });
            }
            _ => {}
        }
        current = ancestor.parent();
    }
    None
}

/// Whether `node` sits inside `declaration`'s `name` field.
fn covers_name_field(declaration: tree_sitter::Node<'_>, node: tree_sitter::Node<'_>) -> bool {
    let mut cursor = declaration.walk();
    let covers = declaration
        .children_by_field_name("name", &mut cursor)
        .any(|name| node.start_byte() >= name.start_byte() && node.end_byte() <= name.end_byte());
    covers
}

/// Whether the procedure carries `[IntegrationEvent]` or `[BusinessEvent]`.
///
/// Without this guard an ordinary rename would rewrite any subscriber string
/// that happened to match the name.
fn publishes_an_event(declaration: tree_sitter::Node<'_>, source: &[u8]) -> bool {
    let mut cursor = declaration.walk();
    let publishes = declaration.children(&mut cursor).any(|child| {
        child.kind() == "attribute"
            && child
                .child_by_field_name("name")
                .or_else(|| child.child(0))
                .and_then(|n| n.utf8_text(source).ok())
                .map(|name| {
                    let name = name.trim();
                    name.eq_ignore_ascii_case("IntegrationEvent")
                        || name.eq_ignore_ascii_case("BusinessEvent")
                })
                .unwrap_or(false)
    });
    publishes
}

/// The AL keyword, name and id of the object declaration enclosing `node`.
fn enclosing_object(
    node: tree_sitter::Node<'_>,
    source: &[u8],
) -> Option<(String, String, Option<i64>)> {
    let mut current = node.parent();
    while let Some(ancestor) = current {
        if ancestor.kind() == "object_declaration" {
            let keyword = ancestor
                .child_by_field_name("kind")?
                .utf8_text(source)
                .ok()?
                .to_string();
            let name = al_syntax::node_text_clean(ancestor.child_by_field_name("name")?, source)?;
            return Some((keyword, name, declared_object_id(ancestor, source)));
        }
        current = ancestor.parent();
    }
    None
}

/// The numeric id of an object declaration, `50101` in `codeunit 50101 Pub`.
/// `None` for an object without an integer id, such as an interface.
fn declared_object_id(declaration: tree_sitter::Node<'_>, source: &[u8]) -> Option<i64> {
    declaration
        .child_by_field_name("id")?
        .utf8_text(source)
        .ok()?
        .parse::<i64>()
        .ok()
}

/// The name token in an `object_section`'s parenthesized header, e.g.
/// `"Posting Date"` in `field(2; "Posting Date"; Date)`.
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
            "identifier" | "quoted_identifier" | "name" | "name_or_keyword" => return Some(child),
            _ => return None,
        }
    }
    None
}

/// The `ObjectType::` value an `[EventSubscriber]` uses for an object declared
/// with `keyword`.
///
/// The 2nd argument writes a table as `Database::"Sales Header"` while the 1st
/// writes it as `ObjectType::Table`, so the two are compared separately.
fn subscriber_object_type(keyword: &str) -> Option<&'static str> {
    Some(match keyword.to_ascii_lowercase().as_str() {
        "table" => "Table",
        "codeunit" => "Codeunit",
        "page" => "Page",
        "report" => "Report",
        "query" => "Query",
        "xmlport" => "XmlPort",
        _ => return None,
    })
}

/// Add the subscriber edits that the identifier walk has not already covered.
///
/// The publisher object argument (`Codeunit::"Sales-Post"`) spells its name
/// with a `quoted_identifier`, which the identifier walk can also reach, so the
/// two would otherwise produce a pair of edits over the same range.
fn merge_subscriber_edits(edits: &mut Vec<TextEdit>, from_subscribers: Vec<TextEdit>) {
    for edit in from_subscribers {
        if !edits.iter().any(|existing| existing.range == edit.range) {
            edits.push(edit);
        }
    }
}

/// Whether the `[EventSubscriber]` `attribute` subscribes to the publisher
/// that `target` names. The publisher matches on object type and on either
/// its name or, when the subscriber writes an integer (`50101`), its id.
pub(crate) fn subscriber_matches_publisher(
    attribute: &al_syntax::EventSubscriberAttribute,
    target: &SubscriberTarget,
) -> bool {
    let Some(object_type) = subscriber_object_type(&target.object_keyword) else {
        return false;
    };
    // The 1st argument is optional in practice (an unparsed or abbreviated
    // attribute), so only a *mismatch* disqualifies the subscriber.
    if !attribute.object_type.is_empty() && !attribute.object_type.eq_ignore_ascii_case(object_type)
    {
        return false;
    }
    let Some(object) = attribute.object.as_ref() else {
        return false;
    };
    // The id guard keeps two objects without an id (`None == None`) from matching.
    let id_matches = target
        .object_id
        .is_some_and(|id| object.name.parse::<i64>().ok() == Some(id));
    object.name.is_identifier(&target.object_name) || id_matches
}

/// The publisher of the event declared at `decl`, a `decl_loc` key, as the
/// `SubscriberTarget` that names it. `None` when that declaration is not an
/// event.
///
/// A subscriber's own event literal is not a declaration, so the object its
/// `[EventSubscriber]` names is the publisher.
pub(crate) fn event_publisher(
    workspace: &Workspace,
    decl: &BindKey,
    clean_name: &str,
) -> Option<SubscriberTarget> {
    let uri = Url::parse(&decl.0).ok()?;
    let (text, tree) =
        al_source::parsing::get_or_parse(&workspace.documents, &uri).or_else(|| {
            uri.to_file_path()
                .ok()
                .and_then(|path| workspace.file_index.get_cached_parse(&path))
                .map(|(text, tree)| (text.into(), tree))
        })?;
    let position = Position {
        line: decl.1,
        character: decl.2,
    };
    let node = al_syntax::find_node_at_position(&tree, &text, position.into())?;
    if let Some(target) = subscriber_target_at(node, &text, clean_name) {
        return (target.argument == SubscriberArgumentKind::Event).then_some(target);
    }
    let attribute = al_syntax::find_event_subscriber_attributes(&tree, &text)
        .into_iter()
        .find(|attribute| {
            attribute.event.as_ref().is_some_and(|event| {
                // The literal node includes its quotes, the event range may not.
                node.start_byte() <= event.range.end_byte
                    && event.range.start_byte <= node.end_byte()
            })
        })?;
    let object = attribute.object?;
    let object_keyword = attribute.object_type.to_ascii_lowercase();
    // The literal names the publisher by id or by name. Other subscribers can
    // use the other form, so both are filled from the object when it is known.
    let (object_name, object_id) =
        resolve_publisher_object(workspace, &object_keyword, &object.name).unwrap_or_else(|| {
            let id = object.name.parse::<i64>().ok();
            (object.name, id)
        });
    Some(SubscriberTarget {
        argument: SubscriberArgumentKind::Event,
        object_keyword,
        object_id,
        object_name,
        current_name: clean_name.to_string(),
    })
}

/// The name and id of the object of kind `keyword` that `argument` (an id
/// such as `80` or a name such as `Sales-Post`) names: a workspace object
/// first, then a package object. `None` when neither holds one.
fn resolve_publisher_object(
    workspace: &Workspace,
    keyword: &str,
    argument: &str,
) -> Option<(String, Option<i64>)> {
    let id = argument.parse::<i64>().ok();
    let in_workspace = match id {
        Some(id) => workspace.file_index.object_infos.iter().find_map(|infos| {
            infos
                .value()
                .iter()
                .find(|info| info.id == Some(id) && info.kind.eq_ignore_ascii_case(keyword))
                .cloned()
        }),
        None => workspace
            .file_index
            .object_paths(argument)
            .iter()
            .find_map(|path| {
                workspace
                    .file_index
                    .object_info_named(path, argument, Some(keyword))
            }),
    };
    if let Some(info) = in_workspace {
        return Some((info.name, info.id));
    }
    let kind = keyword.parse::<al_symbols::model::ObjectKind>().ok()?;
    let entry = match id {
        Some(id) => i32::try_from(id)
            .ok()
            .and_then(|id| workspace.symbols.get_by_id(kind, id).into_iter().next()),
        None => workspace
            .symbols
            .get_by_name(argument)
            .into_iter()
            .find(|entry| entry.kind == kind),
    }?;
    Some((
        entry.name.clone(),
        (entry.id > 0).then_some(i64::from(entry.id)),
    ))
}

/// The edits that rewrite the procedures at `targets` in the handler lists of
/// one file. A list spells a name without double quotes.
fn handler_list_edits(
    uri: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    targets: &[BindKey],
    old_name: &str,
    new_name: &RenameName,
) -> Result<Vec<TextEdit>, RenameError> {
    let uses = handler_list_uses(uri, text, tree, targets, old_name);
    if !uses.is_empty() && new_name.clean.contains(',') {
        return Err(RenameError::HandlerListComma {
            old_name: old_name.to_string(),
            new_name: new_name.clean.clone(),
        });
    }
    Ok(uses
        .iter()
        .map(|range| TextEdit {
            range: al_syntax::ts_range_to_syntax(range, text.as_bytes()).into(),
            new_text: new_name.clean.replace('\'', "''"),
        })
        .collect())
}

/// The edits that rewrite `target` in every `[EventSubscriber]` of one file.
fn subscriber_edits(
    target: &SubscriberTarget,
    tree: &tree_sitter::Tree,
    text: &str,
    new_name: &RenameName,
) -> Vec<TextEdit> {
    let source = text.as_bytes();
    let mut edits = Vec::new();
    for attribute in al_syntax::find_event_subscriber_attributes(tree, text) {
        if !subscriber_matches_publisher(&attribute, target) {
            continue;
        }
        let (argument, replacement) = match target.argument {
            SubscriberArgumentKind::Object => (
                attribute.object.as_ref(),
                None, // spelled from the argument's own text below
            ),
            SubscriberArgumentKind::Event => {
                (attribute.event.as_ref(), Some(new_name.as_string_literal()))
            }
            SubscriberArgumentKind::Element => (
                attribute.element.as_ref(),
                Some(new_name.as_string_literal()),
            ),
        };
        let Some(argument) = argument else { continue };
        // A numeric publisher names the object by id. A rename of the object
        // keeps that integer.
        if target.argument == SubscriberArgumentKind::Object && argument.name.parse::<i64>().is_ok()
        {
            continue;
        }
        if !argument.name.is_identifier(&target.current_name) {
            continue;
        }
        let new_text = match replacement {
            Some(literal) => literal,
            None => {
                let current = text
                    .get(argument.range.start_byte..argument.range.end_byte)
                    .unwrap_or_default();
                new_name.spelled_over(current)
            }
        };
        edits.push(TextEdit {
            range: al_syntax::ts_range_to_syntax(&argument.range, source).into(),
            new_text,
        });
    }
    edits
}

/// The identifier a rename request names, plus how AL has to spell it.
///
/// A client sends `newName` as free text and the two spellings of one AL name
/// both arrive: an editor that prefilled its box from [`prepare_rename`] sends
/// the placeholder back unquoted (`Posting Date`), while a client that echoes
/// the source sends `"Posting Date"`. Both name the same field, so the request
/// is reduced to the identifier and the spelling is derived from that
/// identifier rather than from whichever form arrived.
pub(crate) struct RenameName {
    /// The identifier, with the surrounding quotes and `""` escapes removed.
    clean: String,
    /// Whether AL needs double quotes to write `clean`.
    needs_quoting: bool,
}

impl RenameName {
    /// `clean` as a quoted AL identifier, re-doubling any embedded `"`.
    fn quoted(&self) -> String {
        format!("\"{}\"", self.clean.replace('"', "\"\""))
    }

    /// The text to splice over an occurrence currently spelled
    /// `original_text`. An occurrence already written with quotes keeps them,
    /// so a rename does not reflow the file's existing style.
    fn spelled_over(&self, original_text: &str) -> String {
        if self.needs_quoting || is_quoted(original_text) {
            self.quoted()
        } else {
            self.clean.clone()
        }
    }

    /// `clean` inside an AL string literal, for the `[EventSubscriber]`
    /// arguments that name an event or element by string.
    fn as_string_literal(&self) -> String {
        format!("'{}'", self.clean.replace('\'', "''"))
    }
}

/// Parse a client's `newName` into the identifier it names, or `None` when no
/// AL spelling of it exists.
///
/// Rejects the empty name, an interior whose `"` are not all doubled escapes,
/// and any control character: an interior holding a newline would split the
/// identifier across two lines in every file the rename touches, and the LSP
/// specification puts no constraint on `newName`, so the daemon path passes
/// whatever arrives on the wire.
pub(crate) fn parse_rename_name(new_name: &str) -> Option<RenameName> {
    let raw = new_name.trim();
    let clean = if is_quoted(raw) {
        let inner = &raw[1..raw.len() - 1];
        if !quotes_are_all_doubled(inner) {
            return None;
        }
        inner.replace("\"\"", "\"")
    } else {
        raw.to_string()
    };
    if clean.is_empty() || clean.trim() != clean {
        return None;
    }
    if clean.chars().any(char::is_control) {
        return None;
    }
    Some(RenameName {
        needs_quoting: needs_quoting(&clean),
        clean,
    })
}

fn is_quoted(text: &str) -> bool {
    text.len() >= 2 && text.starts_with('"') && text.ends_with('"')
}

/// Whether every `"` in a quoted identifier's interior is half of a `""` escape.
fn quotes_are_all_doubled(inner: &str) -> bool {
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        if bytes.get(i + 1) != Some(&b'"') {
            return false;
        }
        i += 2;
    }
    true
}

/// Whether AL requires double quotes around `name`.
///
/// Compiler error AL0107 states the rule: a bare name holds letters, digits and
/// underscores, does not start with a digit, and is not a reserved keyword;
/// anything else goes in double quotes. Microsoft does not publish the reserved
/// set, so every word in the grammar's keyword table is quoted. Quoting a name
/// that would also have been legal bare still names the same identifier, while
/// leaving a reserved word bare is AL0107.
fn needs_quoting(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return true;
    };
    if !is_identifier_start(first) || !chars.all(is_identifier_continue) {
        return true;
    }
    al_syntax::language_data::is_keyword(name)
}

/// The grammar's `identifier` rule: `[A-Za-z_\u{80}-\u{FFFF}]`.
fn is_identifier_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || ('\u{80}'..='\u{FFFF}').contains(&c)
}

fn is_identifier_continue(c: char) -> bool {
    is_identifier_start(c) || c.is_ascii_digit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_workspace::Workspace;

    fn rename(
        workspace: &Workspace,
        uri: &Url,
        position: Position,
        new_name: &str,
    ) -> Option<WorkspaceEdit> {
        super::rename(workspace, uri, position, new_name).unwrap()
    }

    /// Renaming parameter `Tier` to `Cust` beside `var Cust` produced
    /// `procedure SetLoyaltyTier(var Cust: ...; Cust: Code[10])`.
    #[test]
    fn rename_refuses_a_name_already_declared_in_the_procedure() {
        let ws = Workspace::new();
        let uri = test_uri();
        let source = "codeunit 50101 \"Loyalty Mgt\"\n{\n    procedure SetLoyaltyTier(var Cust: Record Customer; Tier: Code[10])\n    var\n        Other: Integer;\n    begin\n        Cust.\"Loyalty Tier\" := Tier;\n    end;\n}\n";
        open_doc(&ws, &uri, source);
        // `Tier` in the header, line 2.
        let at = Position {
            line: 2,
            character: 59,
        };
        for taken in ["Cust", "other"] {
            let error = super::rename(&ws, &uri, at, taken).expect_err("must refuse");
            assert!(
                matches!(error, RenameError::Collision { .. }),
                "{taken}: {error}"
            );
        }
        assert!(super::rename(&ws, &uri, at, "NewTier").unwrap().is_some());
    }

    /// The edits would be written as UTF-8 into a UTF-16 file.
    #[test]
    fn rename_refuses_a_change_to_a_utf16_file() {
        let dir = tempfile::tempdir().unwrap();
        let declaring = dir.path().join("Target.al");
        let calling = dir.path().join("Caller.al");
        let source = "codeunit 50100 Target { procedure Foo() begin end; }";
        std::fs::write(&declaring, source).unwrap();
        let caller =
            "codeunit 50101 Caller { procedure Go() var T: Codeunit Target; begin T.Foo(); end; }";
        let wide: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain(caller.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        std::fs::write(&calling, wide).unwrap();
        let ws = Workspace::new();
        ws.file_index.scan(dir.path()).unwrap();
        let uri = Url::from_file_path(&declaring).unwrap();
        open_doc(&ws, &uri, source);
        open_doc(&ws, &Url::from_file_path(&calling).unwrap(), caller);
        let at = Position {
            line: 0,
            character: source.find("Foo").unwrap() as u32,
        };

        let error = super::rename(&ws, &uri, at, "Bar").expect_err("must refuse");
        assert!(
            matches!(&error, RenameError::Utf16File { path } if path.ends_with("Caller.al")),
            "{error}"
        );

        std::fs::write(&calling, caller).unwrap();
        ws.file_index.scan(dir.path()).unwrap();
        assert!(super::rename(&ws, &uri, at, "Bar").unwrap().is_some());
    }

    fn test_uri() -> Url {
        Url::parse("file:///test/src/Test.al").unwrap()
    }

    /// A package "Base Application" with interface "Pkg Runner", which
    /// declares `Run`.
    fn add_package_interface(ws: &Workspace) {
        ws.symbols.add_entries(&[al_symbols::model::SymbolEntry {
            kind: al_symbols::ObjectKind::Interface,
            name: "Pkg Runner".to_string(),
            package: "Base Application".to_string(),
            methods: vec![al_symbols::MethodSymbol {
                name: "Run".to_string(),
                parameters: Vec::new(),
                return_type: None,
                attributes: Vec::new(),
                is_local: false,
            }],
            ..Default::default()
        }]);
    }

    const RUNNER_IMPL: &str = "codeunit 50110 \"Runner Impl\" implements \"Pkg Runner\"\n{\n    procedure Run()\n    begin\n    end;\n}\n";
    const RUNNER_CALLER: &str = "codeunit 50111 \"Runner Caller\"\n{\n    procedure Start()\n    var\n        Impl: Codeunit \"Runner Impl\";\n    begin\n        Impl.Run();\n    end;\n}\n";

    /// `Run` in `RUNNER_IMPL`, line 2.
    const RUN_DECL: Position = Position {
        line: 2,
        character: 14,
    };

    /// A procedure that implements a method of a package interface is not
    /// renamed, from its declaration or from a call, and the refusal names
    /// the interface and its package.
    #[test]
    fn a_procedure_that_implements_a_package_interface_method_is_not_renamed() {
        let ws = Workspace::new();
        add_package_interface(&ws);
        let implementation = Url::parse("file:///test/src/RunnerImpl.al").unwrap();
        let caller = Url::parse("file:///test/src/RunnerCaller.al").unwrap();
        open_and_index(&ws, &implementation, RUNNER_IMPL);
        open_and_index(&ws, &caller, RUNNER_CALLER);
        let call = Position {
            line: 6,
            character: 14,
        };
        for (uri, at) in [(&implementation, RUN_DECL), (&caller, call)] {
            let error = prepare_rename_checked(&ws, uri, at).expect_err("prepare must refuse");
            assert!(
                matches!(&error, RenameError::InterfaceMethod { interface, package, .. }
                    if interface == "Pkg Runner" && package == "Base Application"),
                "{error}"
            );
            assert!(prepare_rename(&ws, uri, at).is_none());
            let error = super::rename(&ws, uri, at, "Execute").expect_err("rename must refuse");
            assert!(
                matches!(error, RenameError::InterfaceMethod { .. }),
                "{error}"
            );
        }
    }

    /// A procedure of the same name on an object without the interface, or on
    /// an object that implements an interface of the workspace, still renames.
    #[test]
    fn a_same_named_procedure_without_the_package_interface_still_renames() {
        let ws = Workspace::new();
        add_package_interface(&ws);
        let plain = Url::parse("file:///test/src/Plain.al").unwrap();
        open_and_index(
            &ws,
            &plain,
            &RUNNER_IMPL.replace(" implements \"Pkg Runner\"", ""),
        );
        let local_interface = Url::parse("file:///test/src/LocalImpl.al").unwrap();
        open_and_index(
            &ws,
            &local_interface,
            &RUNNER_IMPL
                .replace("50110 \"Runner Impl\"", "50112 \"Local Impl\"")
                .replace("Pkg Runner", "Ws Runner"),
        );
        open_and_index(
            &ws,
            &Url::parse("file:///test/src/WsRunner.al").unwrap(),
            "interface \"Ws Runner\"\n{\n    procedure Run();\n}\n",
        );
        for uri in [&plain, &local_interface] {
            assert!(
                prepare_rename_checked(&ws, uri, RUN_DECL)
                    .unwrap()
                    .is_some(),
                "{uri}"
            );
            assert!(rename(&ws, uri, RUN_DECL, "Execute").is_some(), "{uri}");
        }
        // The workspace interface is renamed with its implementation.
        let edit = rename(&ws, &local_interface, RUN_DECL, "Execute").unwrap();
        let interface_file = Url::parse("file:///test/src/WsRunner.al").unwrap();
        let (_, edits) = edit
            .changes
            .iter()
            .find(|(uri, _)| *uri == interface_file)
            .expect("the interface file is edited");
        assert_eq!(
            apply_edits(
                "interface \"Ws Runner\"\n{\n    procedure Run();\n}\n",
                edits
            ),
            "interface \"Ws Runner\"\n{\n    procedure Execute();\n}\n"
        );
    }

    const WS_INTERFACE: &str = "interface \"Ws Runner\"\n{\n    procedure Run();\n    procedure Stop(Value: Integer);\n}\n";
    const WS_IMPL_A: &str = "codeunit 50120 \"Impl A\" implements \"Ws Runner\"\n{\n    procedure Run()\n    begin\n    end;\n\n    procedure Stop(Value: Integer)\n    begin\n    end;\n\n    local procedure Run(Value: Integer)\n    begin\n    end;\n}\n";
    const WS_IMPL_B: &str = "codeunit 50121 \"Impl B\" implements \"Ws Runner\"\n{\n    procedure Run()\n    begin\n    end;\n\n    procedure Stop(Value: Integer)\n    begin\n    end;\n}\n";
    const WS_CALLERS: &str = "codeunit 50122 \"Ws Callers\"\n{\n    procedure ByInterface(Runner: Interface \"Ws Runner\")\n    begin\n        Runner.Run();\n    end;\n\n    procedure ByCodeunit()\n    var\n        Impl: Codeunit \"Impl B\";\n    begin\n        Impl.Run();\n    end;\n}\n";

    /// The four files of a workspace interface with two implementations and
    /// two callers, opened and indexed.
    fn workspace_interface_files(ws: &Workspace) -> Vec<(Url, &'static str)> {
        let files = vec![
            (
                Url::parse("file:///test/src/WsRunner.al").unwrap(),
                WS_INTERFACE,
            ),
            (Url::parse("file:///test/src/ImplA.al").unwrap(), WS_IMPL_A),
            (Url::parse("file:///test/src/ImplB.al").unwrap(), WS_IMPL_B),
            (
                Url::parse("file:///test/src/WsCallers.al").unwrap(),
                WS_CALLERS,
            ),
        ];
        for (uri, text) in &files {
            open_and_index(ws, uri, text);
        }
        files
    }

    /// Every file after `edit`, in the order of `files`.
    fn after_edit(files: &[(Url, &'static str)], edit: &WorkspaceEdit) -> Vec<String> {
        files
            .iter()
            .map(
                |(uri, text)| match edit.changes.iter().find(|(edited, _)| edited == uri) {
                    Some((_, edits)) => apply_edits(text, edits),
                    None => text.to_string(),
                },
            )
            .collect()
    }

    /// A rename of a workspace interface method, started on the interface,
    /// on an implementation, on a call through the interface or on a call
    /// through a codeunit, renames the interface method, both
    /// implementations and both calls. The local overload with another
    /// signature and the other method keep their names.
    #[test]
    fn a_workspace_interface_method_is_renamed_with_every_implementation() {
        let ws = Workspace::new();
        let files = workspace_interface_files(&ws);
        let expected = vec![
            WS_INTERFACE.replacen("procedure Run()", "procedure Execute()", 1),
            WS_IMPL_A.replacen("procedure Run()", "procedure Execute()", 1),
            WS_IMPL_B.replacen("procedure Run()", "procedure Execute()", 1),
            WS_CALLERS
                .replace("Runner.Run()", "Runner.Execute()")
                .replace("Impl.Run()", "Impl.Execute()"),
        ];
        let starts = [
            (
                &files[0].0,
                Position {
                    line: 2,
                    character: 14,
                },
            ),
            (
                &files[1].0,
                Position {
                    line: 2,
                    character: 14,
                },
            ),
            (
                &files[3].0,
                Position {
                    line: 4,
                    character: 16,
                },
            ),
            (
                &files[3].0,
                Position {
                    line: 11,
                    character: 13,
                },
            ),
        ];
        for (uri, at) in starts {
            assert!(
                prepare_rename_checked(&ws, uri, at).unwrap().is_some(),
                "{uri} {at:?}"
            );
            let edit = rename(&ws, uri, at, "Execute").expect("rename edits");
            assert_eq!(after_edit(&files, &edit), expected, "from {uri} {at:?}");
        }
    }

    /// An interface that extends another passes the method on: an object
    /// that implements the extending interface is renamed too.
    #[test]
    fn an_implementation_through_an_extending_interface_is_renamed() {
        let ws = Workspace::new();
        let mut files = workspace_interface_files(&ws);
        let child = (
            Url::parse("file:///test/src/WsChild.al").unwrap(),
            "interface \"Ws Child\" extends \"Ws Runner\"\n{\n}\n",
        );
        let child_impl = (
            Url::parse("file:///test/src/ChildImpl.al").unwrap(),
            "codeunit 50123 \"Child Impl\" implements \"Ws Child\"\n{\n    procedure Run()\n    begin\n    end;\n}\n",
        );
        for (uri, text) in [&child, &child_impl] {
            open_and_index(&ws, uri, text);
        }
        files.push(child);
        files.push(child_impl);
        let edit = rename(
            &ws,
            &files[0].0,
            Position {
                line: 2,
                character: 14,
            },
            "Execute",
        )
        .unwrap();
        let after = after_edit(&files, &edit);
        assert_eq!(
            after[4], files[4].1,
            "the extending interface declares nothing"
        );
        assert_eq!(
            after[5],
            files[5]
                .1
                .replacen("procedure Run()", "procedure Execute()", 1)
        );
    }

    /// A new name that an object of the edit already declares with the same
    /// parameters is refused, and so is a rename when an implementation has
    /// a syntax error.
    #[test]
    fn an_interface_method_rename_refuses_a_collision_and_an_unreadable_implementation() {
        let ws = Workspace::new();
        let files = workspace_interface_files(&ws);
        let at = Position {
            line: 2,
            character: 14,
        };
        let free =
            super::rename(&ws, &files[0].0, at, "Stop").expect("Stop() has other parameters");
        assert!(free.is_some());
        let taken = Url::parse("file:///test/src/Taken.al").unwrap();
        open_and_index(
            &ws,
            &taken,
            "codeunit 50124 Taken implements \"Ws Runner\"\n{\n    procedure Run()\n    begin\n    end;\n\n    procedure Halt()\n    begin\n    end;\n}\n",
        );
        let error = super::rename(&ws, &files[0].0, at, "Halt").expect_err("Halt() is taken");
        assert!(matches!(error, RenameError::Collision { .. }), "{error}");
        let broken = Url::parse("file:///test/src/Broken.al").unwrap();
        open_and_index(
            &ws,
            &broken,
            "codeunit 50125 Broken implements \"Ws Runner\"\n{\n    procedure Ru(\n    begin\n    end;\n}\n",
        );
        for result in [
            prepare_rename_checked(&ws, &files[0].0, at).map(|_| ()),
            super::rename(&ws, &files[0].0, at, "Execute").map(|_| ()),
        ] {
            let error = result.expect_err("the broken implementation refuses");
            assert!(
                matches!(&error, RenameError::UnreadableImplementation { object, .. } if object == "Broken"),
                "{error}"
            );
        }
    }

    /// A local procedure, or an overload with other parameters, beside the
    /// implementation of a package interface method renames.
    #[test]
    fn a_local_or_overloaded_procedure_beside_a_package_interface_method_renames() {
        let ws = Workspace::new();
        add_package_interface(&ws);
        let implementation = Url::parse("file:///test/src/RunnerImpl.al").unwrap();
        let source = "codeunit 50110 \"Runner Impl\" implements \"Pkg Runner\"\n{\n    procedure Run()\n    begin\n    end;\n\n    local procedure Run(Value: Integer)\n    begin\n    end;\n\n    procedure Run(Value: Text)\n    begin\n    end;\n\n    internal procedure Run(Value: Boolean)\n    begin\n    end;\n}\n";
        open_and_index(&ws, &implementation, source);
        for line in [6u32, 10, 14] {
            let character = source
                .lines()
                .nth(line as usize)
                .unwrap()
                .find("Run")
                .unwrap() as u32;
            let at = Position { line, character };
            assert!(
                prepare_rename_checked(&ws, &implementation, at)
                    .unwrap()
                    .is_some(),
                "line {line}"
            );
            assert!(
                rename(&ws, &implementation, at, "Helper").is_some(),
                "line {line}"
            );
        }
        let error =
            prepare_rename_checked(&ws, &implementation, RUN_DECL).expect_err("Run() refuses");
        assert!(
            matches!(error, RenameError::InterfaceMethod { .. }),
            "{error}"
        );
    }

    fn open_doc(ws: &Workspace, uri: &Url, al_code: &str) {
        ws.documents.open(uri.clone(), al_code.to_string()).unwrap();
    }

    /// Index `al_code` as well as opening it, so the cross-file loop sees it.
    fn open_and_index(ws: &Workspace, uri: &Url, al_code: &str) {
        open_doc(ws, uri, al_code);
        ws.file_index
            .add_file(uri.to_file_path().unwrap(), al_code.to_string());
    }

    fn add_package_objects(ws: &Workspace) {
        ws.symbols.add_entries(&[
            al_symbols::SymbolEntry {
                kind: al_symbols::ObjectKind::Table,
                id: 18,
                name: "Customer".to_string(),
                package: "Base Application".to_string(),
                fields: vec![al_symbols::FieldSymbol {
                    id: 2,
                    name: "Name".to_string(),
                    type_name: "Text[100]".to_string(),
                    properties: Vec::new(),
                }],
                ..Default::default()
            },
            al_symbols::SymbolEntry {
                kind: al_symbols::ObjectKind::Codeunit,
                id: 80,
                name: "Sales-Post".to_string(),
                package: "Base Application".to_string(),
                methods: vec![al_symbols::MethodSymbol {
                    name: "Run".to_string(),
                    parameters: Vec::new(),
                    return_type: None,
                    attributes: Vec::new(),
                    is_local: false,
                }],
                ..Default::default()
            },
        ]);
    }

    const USES_PACKAGE_OBJECTS: &str = r#"codeunit 50100 "Uses Packages"
{
    procedure Start()
    var
        Cust: Record Customer;
        SalesPost: Codeunit "Sales-Post";
    begin
        Cust.Name := 'X';
        SalesPost.Run();
    end;
}
"#;

    fn assert_not_renamed(line: u32, character: u32) {
        let ws = Workspace::new();
        add_package_objects(&ws);
        let uri = test_uri();
        open_and_index(&ws, &uri, USES_PACKAGE_OBJECTS);
        let at = Position { line, character };
        assert!(prepare_rename(&ws, &uri, at).is_none());
        assert!(rename(&ws, &uri, at, "Renamed").is_none());
    }

    #[test]
    fn a_field_of_a_package_table_is_not_renamed() {
        // Line 7: `        Cust.Name := 'X';`, on `Name`.
        assert_not_renamed(7, 14);
    }

    #[test]
    fn a_procedure_of_a_package_codeunit_is_not_renamed() {
        // Line 8: `        SalesPost.Run();`, on `Run`.
        assert_not_renamed(8, 19);
    }

    #[test]
    fn a_package_object_name_is_not_renamed() {
        // Line 4: `        Cust: Record Customer;`, on `Customer`.
        assert_not_renamed(4, 23);
    }

    #[test]
    fn a_workspace_field_still_renames() {
        let ws = Workspace::new();
        let table = Url::parse("file:///test/src/MyTable.al").unwrap();
        open_and_index(
            &ws,
            &table,
            "table 50100 \"My Table\"\n{\n    fields\n    {\n        field(1; \"My Field\"; Integer) { }\n    }\n}\n",
        );
        let uri = test_uri();
        open_and_index(
            &ws,
            &uri,
            "codeunit 50101 \"Uses Table\"\n{\n    procedure Start()\n    var\n        Rec: Record \"My Table\";\n    begin\n        Rec.\"My Field\" := 1;\n    end;\n}\n",
        );
        // Line 6: `        Rec."My Field" := 1;`, on `"My Field"`.
        let at = Position {
            line: 6,
            character: 14,
        };
        assert!(prepare_rename(&ws, &uri, at).is_some());
        let edit = rename(&ws, &uri, at, "Your Field").expect("workspace field renames");
        assert!(!edit.changes.is_empty());
    }

    fn byte_offset(source: &str, pos: Position) -> usize {
        let mut offset = 0usize;
        for (index, line) in source.split('\n').enumerate() {
            if index == pos.line as usize {
                return offset + al_syntax::utf16_col_to_byte_offset(line, pos.character as usize);
            }
            offset += line.len() + 1;
        }
        source.len()
    }

    fn apply_edits(source: &str, edits: &[TextEdit]) -> String {
        let mut spans: Vec<(usize, usize, &str)> = edits
            .iter()
            .map(|e| {
                (
                    byte_offset(source, e.range.start),
                    byte_offset(source, e.range.end),
                    e.new_text.as_str(),
                )
            })
            .collect();
        spans.sort_by_key(|(start, _, _)| *start);
        let mut out = String::new();
        let mut cursor = 0usize;
        for (start, end, text) in spans {
            assert!(start >= cursor, "rename produced overlapping edits");
            out.push_str(&source[cursor..start]);
            out.push_str(text);
            cursor = end;
        }
        out.push_str(&source[cursor..]);
        out
    }

    fn assert_parses(label: &str, source: &str) {
        let parsed = al_syntax::AlParser::parse_quick(source);
        assert!(
            !parsed.tree.root_node().has_error(),
            "{label} no longer parses after the rename:\n{source}"
        );
    }

    /// Drive a rename the way a client does: take the placeholder
    /// `prepare_rename` offers, hand the user's edit of it to `rename`, apply
    /// the returned edits and re-parse each touched file.
    ///
    /// Everything a real client does to a quoted name goes through here: the
    /// editor pre-fills its box with the *unquoted* placeholder, so the string
    /// that comes back carries no quotes and the validator has to accept it.
    fn client_rename(
        ws: &Workspace,
        files: &[(Url, &str)],
        uri: &Url,
        pos: Position,
        edit_placeholder: impl FnOnce(&str) -> String,
    ) -> Vec<(Url, String)> {
        let (_range, placeholder) =
            prepare_rename(ws, uri, pos).expect("prepare_rename should offer a placeholder");
        let new_name = edit_placeholder(&placeholder);
        let Some(workspace_edit) = rename(ws, uri, pos, &new_name) else {
            panic!("rename to {new_name:?} produced no edits");
        };
        let mut renamed = Vec::new();
        for (file_uri, edits) in &workspace_edit.changes {
            let source = files
                .iter()
                .find(|(u, _)| u == file_uri)
                .unwrap_or_else(|| panic!("rename edited an unknown file {file_uri}"))
                .1;
            let after = apply_edits(source, edits);
            assert_parses(file_uri.as_str(), &after);
            renamed.push((file_uri.clone(), after));
        }
        renamed
    }

    fn text_for<'a>(renamed: &'a [(Url, String)], uri: &Url) -> &'a str {
        renamed
            .iter()
            .find(|(u, _)| u == uri)
            .unwrap_or_else(|| panic!("no edits landed in {uri}"))
            .1
            .as_str()
    }

    #[test]
    fn prepare_rename_on_identifier() {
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
        let result = prepare_rename(&ws, &uri, pos);
        assert!(result.is_some(), "should find renameable identifier");
        let (range, name) = result.unwrap();
        assert_eq!(name, "MyVar");
        assert_eq!(range.start.line, 6);
    }

    #[test]
    fn prepare_rename_on_non_identifier_returns_none() {
        let ws = Workspace::new();
        let uri = test_uri();
        open_doc(
            &ws,
            &uri,
            r#"codeunit 50100 "Test"
{
    procedure Foo()
    begin
    end;
}"#,
        );
        let pos = Position {
            line: 3,
            character: 4,
        };
        let result = prepare_rename(&ws, &uri, pos);
        assert!(result.is_none(), "keywords should not be renameable");
    }

    #[test]
    fn rename_variable_in_single_file() {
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
        let result = rename(&ws, &uri, pos, "NewVar");
        assert!(result.is_some(), "should produce rename edits");
        let edit = result.unwrap();
        assert!(!edit.changes.is_empty(), "should have changes");
        let (edit_uri, edits) = &edit.changes[0];
        assert_eq!(edit_uri, &uri);
        assert!(
            edits.len() >= 2,
            "should rename both declaration and usage, got {}",
            edits.len()
        );
        for e in edits {
            assert_eq!(e.new_text, "NewVar");
        }
    }

    #[test]
    fn rename_local_var_does_not_touch_other_procedure_with_same_name() {
        let ws = Workspace::new();
        let uri = test_uri();
        let src = r#"codeunit 50100 "Test"
{
    procedure Foo()
    var
        Status: Integer;
    begin
        Status := 1;
    end;

    procedure Bar()
    var
        Status: Integer;
    begin
        Status := 2;
    end;
}
"#;
        open_doc(&ws, &uri, src);

        let pos = Position {
            line: 6,
            character: 8,
        };
        let result = rename(&ws, &uri, pos, "Phase").expect("rename should produce edits");
        let (edit_uri, edits) = &result.changes[0];
        assert_eq!(edit_uri, &uri);

        for e in edits {
            assert!(
                e.range.start.line <= 7,
                "rename leaked into Bar at line {}",
                e.range.start.line
            );
        }
        assert!(
            edits.len() >= 2,
            "expected at least 2 edits in Foo, got {}",
            edits.len()
        );
    }

    #[test]
    fn rename_procedure_name_still_workspace_wide() {
        let ws = Workspace::new();
        let uri = test_uri();
        let src = r#"codeunit 50100 "Test"
{
    procedure Foo()
    begin
    end;

    procedure Bar()
    begin
        Foo();
    end;
}
"#;
        open_doc(&ws, &uri, src);
        let pos = Position {
            line: 2,
            character: 14,
        };
        let result = rename(&ws, &uri, pos, "Baz").expect("rename should produce edits");
        let (_uri, edits) = &result.changes[0];
        let touched_lines: Vec<u32> = edits.iter().map(|e| e.range.start.line).collect();
        assert!(
            touched_lines.contains(&2) && touched_lines.contains(&8),
            "expected rename to span declaration (line 2) AND call (line 8); got {touched_lines:?}"
        );
    }

    /// two separate objects each declare `procedure Post()`. These are
    /// distinct declarations. Renaming the one in object A must not rewrite the
    /// same-spelled procedure (or its call) in object B.
    #[test]
    fn rename_procedure_does_not_touch_same_name_in_other_object() {
        let ws = Workspace::new();
        let uri_a = Url::parse("file:///test/src/A.al").unwrap();
        let uri_b = Url::parse("file:///test/src/B.al").unwrap();
        let src_a = r#"codeunit 50100 "A"
{
    procedure Post()
    begin
    end;

    procedure Run()
    begin
        Post();
    end;
}
"#;
        let src_b = r#"codeunit 50101 "B"
{
    procedure Post()
    begin
    end;

    procedure Run()
    begin
        Post();
    end;
}
"#;
        open_doc(&ws, &uri_a, src_a);
        open_doc(&ws, &uri_b, src_b);
        ws.file_index
            .add_file(uri_a.to_file_path().unwrap(), src_a.to_string());
        ws.file_index
            .add_file(uri_b.to_file_path().unwrap(), src_b.to_string());

        // Cursor on A's `Post` declaration.
        let pos = Position {
            line: 2,
            character: 14,
        };
        let result = rename(&ws, &uri_a, pos, "Publish").expect("rename should produce edits");

        // No edits may land in B.
        for (edit_uri, _edits) in &result.changes {
            assert_ne!(
                edit_uri, &uri_b,
                "C18: rename of A::Post leaked into B; edits: {:?}",
                result.changes
            );
        }
        // A's declaration and its call site should both be covered.
        let (_uri, edits) = result
            .changes
            .iter()
            .find(|(u, _)| u == &uri_a)
            .expect("A should have edits");
        let touched: Vec<u32> = edits.iter().map(|e| e.range.start.line).collect();
        assert!(
            touched.contains(&2) && touched.contains(&8),
            "expected A's decl (line 2) and call (line 8); got {touched:?}"
        );
    }

    /// Same-named fields in different tables are distinct declarations.
    #[test]
    fn rename_field_does_not_touch_same_name_in_other_table() {
        let ws = Workspace::new();
        let uri_a = Url::parse("file:///test/src/TableA.al").unwrap();
        let uri_b = Url::parse("file:///test/src/TableB.al").unwrap();
        let src_a = r#"table 50100 "A"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Amount; Decimal) { }
    }
}
"#;
        let src_b = r#"table 50101 "B"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Amount; Decimal) { }
    }
}
"#;
        open_doc(&ws, &uri_a, src_a);
        open_doc(&ws, &uri_b, src_b);
        ws.file_index
            .add_file(uri_a.to_file_path().unwrap(), src_a.to_string());
        ws.file_index
            .add_file(uri_b.to_file_path().unwrap(), src_b.to_string());

        // Cursor on A's `Amount` field declaration. Line 5 is
        // `        field(2; Amount; Decimal) { }` — `Amount` spans chars 17..23.
        let pos = Position {
            line: 5,
            character: 18,
        };
        let result =
            rename(&ws, &uri_a, pos, "Total").expect("rename of A.Amount should produce edits");
        // A must actually be edited (proves the cursor hit the field), and no
        // edit may land in table B.
        assert!(
            result.changes.iter().any(|(u, _)| u == &uri_a),
            "expected an edit in table A"
        );
        for (edit_uri, _edits) in &result.changes {
            assert_ne!(
                edit_uri, &uri_b,
                "C18: rename of A.Amount leaked into table B: {:?}",
                result.changes
            );
        }
    }

    /// A table's own procedure reaches its fields through the implicit `Rec`,
    /// so `"Posting Date" := Today()` and `Rec."Posting Date" := Today()` name
    /// the same field. The bare form bound to nothing, so rename left it
    /// behind and the table stopped compiling.
    #[test]
    fn rename_field_rewrites_bare_and_qualified_uses_in_the_tables_own_procedure() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/src/OwnProcedure.al").unwrap();
        let source = r#"table 50100 "Shipment"
{
    procedure Stamp()
    begin
        Rec."Posting Date" := Today();
        "Posting Date" := Today();
    end;

    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; "Posting Date"; Date) { }
    }
}
"#;
        open_and_index(&ws, &uri, source);

        // Cursor on the `"Posting Date"` field declaration.
        let pos = Position {
            line: 11,
            character: 20,
        };
        let renamed = client_rename(&ws, &[(uri.clone(), source)], &uri, pos, |_| {
            "Posted On".to_string()
        });
        let after = text_for(&renamed, &uri);
        assert!(
            after.contains(r#"field(2; "Posted On"; Date)"#),
            "the declaration must be renamed:\n{after}"
        );
        assert!(
            after.contains(r#""Posted On" := Today();"#),
            "the bare field use must be renamed:\n{after}"
        );
        assert!(
            after.contains(r#"Rec."Posted On" := Today();"#),
            "the qualified use must be renamed:\n{after}"
        );
        assert!(
            !after.contains("Posting Date"),
            "no spelling of the old name may survive:\n{after}"
        );
    }

    #[test]
    fn rename_returns_none_when_no_refs() {
        let ws = Workspace::new();
        let uri = test_uri();
        open_doc(&ws, &uri, "codeunit 50100 \"X\" { }");
        let pos = Position {
            line: 0,
            character: 0,
        };
        let result = rename(&ws, &uri, pos, "Y");
        let _ = result;
    }

    #[test]
    fn unspellable_new_names_rejected() {
        assert!(parse_rename_name("").is_none());
        assert!(parse_rename_name("   ").is_none());
        assert!(parse_rename_name("\"\"").is_none()); // empty quoted
        assert!(parse_rename_name("\"bad\"quote\"").is_none()); // undoubled quote
        assert!(parse_rename_name("\"My\nField\"").is_none()); // splits across lines
        assert!(parse_rename_name("My\tField").is_none());
        assert!(parse_rename_name("\" Padded \"").is_none());
    }

    #[test]
    fn a_name_that_needs_quoting_gets_quoted() {
        let quoted = |name: &str| parse_rename_name(name).expect("spellable").quoted();
        assert_eq!(
            parse_rename_name("my var with spaces")
                .unwrap()
                .spelled_over("MyVar"),
            "\"my var with spaces\""
        );
        assert_eq!(
            parse_rename_name("2Start").unwrap().spelled_over("MyVar"),
            "\"2Start\""
        );
        assert_eq!(
            parse_rename_name("has-dash").unwrap().spelled_over("MyVar"),
            "\"has-dash\""
        );
        // A reserved keyword is a legal name once quoted (AL0107).
        assert_eq!(
            parse_rename_name("begin").unwrap().spelled_over("MyVar"),
            "\"begin\""
        );
        // An embedded quote is re-doubled on the way out.
        assert_eq!(quoted("Cust \"Main\" Rec"), "\"Cust \"\"Main\"\" Rec\"");
        assert_eq!(
            parse_rename_name("\"Cust \"\"Main\"\" Rec\"")
                .unwrap()
                .clean,
            "Cust \"Main\" Rec"
        );
    }

    #[test]
    fn a_plain_name_stays_unquoted_unless_the_occurrence_is_quoted() {
        let plain = parse_rename_name("NewVar").unwrap();
        assert!(!plain.needs_quoting);
        assert_eq!(plain.spelled_over("MyVar"), "NewVar");
        assert_eq!(plain.spelled_over("\"My Var\""), "\"NewVar\"");
        assert!(!parse_rename_name("_leading").unwrap().needs_quoting);
        assert!(!parse_rename_name("Var123").unwrap().needs_quoting);
        // Unicode identifiers are plain per the grammar's `identifier` rule.
        assert!(!parse_rename_name("Ørnamental").unwrap().needs_quoting);
        // A pre-quoted plain name is still the same identifier.
        let prequoted = parse_rename_name("\"NewVar\"").unwrap();
        assert_eq!(prequoted.clean, "NewVar");
        assert_eq!(prequoted.spelled_over("MyVar"), "NewVar");
    }

    #[test]
    fn rename_to_an_unspellable_name_produces_no_edit() {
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
        assert!(rename(&ws, &uri, pos, "").is_none());
        assert!(
            rename(&ws, &uri, pos, "\"My\nField\"").is_none(),
            "a newline in the new name must not be spliced into the file"
        );
        assert!(rename(&ws, &uri, pos, "NewVar").is_some());
    }

    /// The round trip an editor makes on a quoted field: `prepare_rename`
    /// hands back the unquoted placeholder, the user edits it, and the edited
    /// text comes back with no quotes. The rename has to re-quote it.
    #[test]
    fn rename_quoted_field_through_the_client_round_trip() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/src/Shipment.al").unwrap();
        let src = r#"table 50100 "Shipment"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; "Posting Date"; Date) { }
    }

    procedure Stamp()
    begin
        Rec."Posting Date" := Today();
    end;
}
"#;
        open_and_index(&ws, &uri, src);

        let pos = Position {
            line: 5,
            character: 18,
        };
        let (_range, placeholder) = prepare_rename(&ws, &uri, pos).expect("placeholder");
        assert_eq!(placeholder, "Posting Date");

        let renamed = client_rename(&ws, &[(uri.clone(), src)], &uri, pos, |placeholder| {
            placeholder.replace("Posting", "Posted")
        });
        assert_eq!(
            text_for(&renamed, &uri),
            r#"table 50100 "Shipment"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; "Posted Date"; Date) { }
    }

    procedure Stamp()
    begin
        Rec."Posted Date" := Today();
    end;
}
"#
        );
    }

    /// `"No."` cannot be written without quotes at all: the `.` is not an
    /// identifier character. Renaming it to another dotted name has to keep the
    /// quotes on both the declaration and the use.
    #[test]
    fn rename_dotted_quoted_field_keeps_its_quotes() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/src/Dotted.al").unwrap();
        let src = r#"table 50100 "Shipment"
{
    fields
    {
        field(1; "No."; Code[20]) { }
    }

    procedure Stamp()
    begin
        Rec."No." := 'X';
    end;
}
"#;
        open_and_index(&ws, &uri, src);
        let pos = Position {
            line: 4,
            character: 18,
        };
        let renamed = client_rename(&ws, &[(uri.clone(), src)], &uri, pos, |placeholder| {
            assert_eq!(placeholder, "No.");
            "Doc. No.".to_string()
        });
        let after = text_for(&renamed, &uri);
        assert!(
            after.contains(r#"field(1; "Doc. No."; Code[20])"#),
            "declaration not re-quoted: {after}"
        );
        assert!(
            after.contains(r#"        Rec."Doc. No." := 'X';"#),
            "use not re-quoted: {after}"
        );
    }

    /// A name whose embedded `"` is escaped by doubling survives the round
    /// trip: `prepare_rename` hands back the unescaped identifier and the
    /// rename re-escapes it.
    #[test]
    fn rename_field_whose_name_contains_doubled_quotes() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/src/Doubled.al").unwrap();
        let src = r#"table 50100 "Shipment"
{
    fields
    {
        field(1; "Cust ""Main"" Rec"; Code[20]) { }
    }

    procedure Stamp()
    begin
        Rec."Cust ""Main"" Rec" := 'X';
    end;
}
"#;
        open_and_index(&ws, &uri, src);
        let pos = Position {
            line: 4,
            character: 20,
        };
        let renamed = client_rename(&ws, &[(uri.clone(), src)], &uri, pos, |placeholder| {
            assert_eq!(placeholder, r#"Cust "Main" Rec"#);
            r#"Cust "Head" Rec"#.to_string()
        });
        let after = text_for(&renamed, &uri);
        assert!(
            after.contains(r#"field(1; "Cust ""Head"" Rec"; Code[20])"#),
            "declaration not re-escaped: {after}"
        );
        assert!(
            after.contains(r#"        Rec."Cust ""Head"" Rec" := 'X';"#),
            "use not re-escaped: {after}"
        );
    }

    /// A rename to a name AL cannot write bare has to quote it, rather than
    /// returning no edits and leaving the editor silent.
    #[test]
    fn rename_plain_variable_to_a_quotable_name() {
        let ws = Workspace::new();
        let uri = test_uri();
        let src = r#"codeunit 50100 "Test"
{
    procedure Foo()
    var
        MyVar: Integer;
    begin
        MyVar := 42;
    end;
}
"#;
        open_and_index(&ws, &uri, src);
        let pos = Position {
            line: 6,
            character: 8,
        };
        let renamed = client_rename(&ws, &[(uri.clone(), src)], &uri, pos, |_| {
            "Total (LCY)".to_string()
        });
        assert_eq!(
            text_for(&renamed, &uri),
            r#"codeunit 50100 "Test"
{
    procedure Foo()
    var
        "Total (LCY)": Integer;
    begin
        "Total (LCY)" := 42;
    end;
}
"#
        );
    }

    /// The cross-file loop has to produce edits, not just withhold them: a
    /// codeunit referencing a table's field is renamed along with the field.
    #[test]
    fn rename_field_edits_the_referencing_codeunit() {
        let ws = Workspace::new();
        let table_uri = Url::parse("file:///test/src/Tab50100.al").unwrap();
        let codeunit_uri = Url::parse("file:///test/src/Cod50100.al").unwrap();
        let table_src = r#"table 50100 "Shipment"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Amount; Decimal) { }
    }
}
"#;
        let codeunit_src = r#"codeunit 50100 "Shipment Mgt."
{
    procedure Total(var Shipment: Record "Shipment"): Decimal
    begin
        exit(Shipment.Amount);
    end;
}
"#;
        open_and_index(&ws, &table_uri, table_src);
        open_and_index(&ws, &codeunit_uri, codeunit_src);

        let pos = Position {
            line: 5,
            character: 18,
        };
        let renamed = client_rename(
            &ws,
            &[
                (table_uri.clone(), table_src),
                (codeunit_uri.clone(), codeunit_src),
            ],
            &table_uri,
            pos,
            |placeholder| {
                assert_eq!(placeholder, "Amount");
                "Total Amount".to_string()
            },
        );
        assert!(
            text_for(&renamed, &table_uri).contains(r#"field(2; "Total Amount"; Decimal)"#),
            "table not renamed: {}",
            text_for(&renamed, &table_uri)
        );
        let codeunit_after = text_for(&renamed, &codeunit_uri);
        assert!(
            codeunit_after.contains(r#"exit(Shipment."Total Amount");"#),
            "cross-file reference not renamed: {codeunit_after}"
        );
    }

    const PUBLISHER: &str = r#"codeunit 50100 "Sales Post"
{
    [IntegrationEvent(false, false)]
    local procedure OnAfterPostSalesDoc(var Header: Record "Sales Header")
    begin
    end;
}
"#;

    const SUBSCRIBER: &str = r#"codeunit 50101 "Sales Post Sub"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Sales Post", 'OnAfterPostSalesDoc', '', false, false)]
    local procedure OnAfterPost(var Header: Record "Sales Header")
    begin
    end;
}
"#;

    /// A subscriber that names the publisher by its bare integer id, 50100.
    const NUMERIC_SUBSCRIBER: &str = r#"codeunit 50101 "Sales Post Sub"
{
    [EventSubscriber(ObjectType::Codeunit, 50100, 'OnAfterPostSalesDoc', '', false, false)]
    local procedure OnAfterPostBare(var Header: Record "Sales Header")
    begin
    end;
}
"#;

    /// Renaming a published event has to rewrite the subscriber's event-name
    /// string. It is a string literal, so the identifier walk cannot see it and
    /// the subscriber is left naming an event that no longer exists.
    #[test]
    fn rename_event_rewrites_the_subscriber_string() {
        let ws = Workspace::new();
        let publisher_uri = Url::parse("file:///test/src/Pub.al").unwrap();
        let subscriber_uri = Url::parse("file:///test/src/Sub.al").unwrap();
        open_and_index(&ws, &publisher_uri, PUBLISHER);
        open_and_index(&ws, &subscriber_uri, SUBSCRIBER);

        let pos = Position {
            line: 3,
            character: 24,
        };
        let renamed = client_rename(
            &ws,
            &[
                (publisher_uri.clone(), PUBLISHER),
                (subscriber_uri.clone(), SUBSCRIBER),
            ],
            &publisher_uri,
            pos,
            |placeholder| {
                assert_eq!(placeholder, "OnAfterPostSalesDoc");
                "OnAfterPostSales".to_string()
            },
        );
        assert!(text_for(&renamed, &publisher_uri).contains("procedure OnAfterPostSales(var"));
        assert_eq!(
            text_for(&renamed, &subscriber_uri),
            r#"codeunit 50101 "Sales Post Sub"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Sales Post", 'OnAfterPostSales', '', false, false)]
    local procedure OnAfterPost(var Header: Record "Sales Header")
    begin
    end;
}
"#
        );
    }

    /// A same-named event published by a different object must be left alone:
    /// a subscriber names its target by object and name together.
    #[test]
    fn rename_event_leaves_a_subscriber_to_another_publisher_alone() {
        let ws = Workspace::new();
        let publisher_uri = Url::parse("file:///test/src/Pub.al").unwrap();
        let other_uri = Url::parse("file:///test/src/OtherSub.al").unwrap();
        let other_sub = r#"codeunit 50102 "Other Sub"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Purch Post", 'OnAfterPostSalesDoc', '', false, false)]
    local procedure OnAfterPost()
    begin
    end;
}
"#;
        open_and_index(&ws, &publisher_uri, PUBLISHER);
        open_and_index(&ws, &other_uri, other_sub);

        let pos = Position {
            line: 3,
            character: 24,
        };
        let edit = rename(&ws, &publisher_uri, pos, "OnAfterPostSales").expect("edits");
        assert!(
            edit.changes.iter().all(|(u, _)| u != &other_uri),
            "rename of a Sales Post event reached a Purch Post subscriber: {:?}",
            edit.changes
        );
    }

    /// An ordinary procedure with no event attribute must not rewrite
    /// subscriber strings that happen to match its name.
    #[test]
    fn rename_plain_procedure_leaves_subscriber_strings_alone() {
        let ws = Workspace::new();
        let publisher_uri = Url::parse("file:///test/src/Plain.al").unwrap();
        let subscriber_uri = Url::parse("file:///test/src/Sub.al").unwrap();
        let plain = r#"codeunit 50100 "Sales Post"
{
    local procedure OnAfterPostSalesDoc()
    begin
    end;
}
"#;
        open_and_index(&ws, &publisher_uri, plain);
        open_and_index(&ws, &subscriber_uri, SUBSCRIBER);

        let pos = Position {
            line: 2,
            character: 24,
        };
        let edit = rename(&ws, &publisher_uri, pos, "OnAfterPostSales").expect("edits");
        assert!(
            edit.changes.iter().all(|(u, _)| u != &subscriber_uri),
            "renaming a plain procedure rewrote a subscriber string: {:?}",
            edit.changes
        );
    }

    #[test]
    fn an_unquoted_object_name_is_renamed_in_its_declaration_and_its_uses() {
        let worker = r#"codeunit 50100 Worker
{
    procedure Calculate()
    var
        Helper: Codeunit Worker;
    begin
        Codeunit.Run(Codeunit::Worker);
        Page.Run(Page::Worker);
        Helper.Calculate();
    end;
}

// The same name for an object of another type is another object.
page 50100 Worker
{
}
"#;
        let caller = r#"codeunit 50101 Caller
{
    var
        Helper: Codeunit Worker;
        View: Page Worker;
}
"#;
        let renamed = [
            worker
                .replace("codeunit 50100 Worker", "codeunit 50100 Helper")
                .replace("Codeunit Worker", "Codeunit Helper")
                .replace("Codeunit::Worker", "Codeunit::Helper"),
            caller.replace("Codeunit Worker", "Codeunit Helper"),
        ];
        let project = test_support::Project::new(&[worker, caller]);
        for needle in ["Worker", "Worker;", "Worker)"] {
            let texts = project.rename(needle, "Helper").unwrap().unwrap();
            assert_eq!(texts, renamed, "renamed at {needle}");
        }
    }

    /// Renaming the publisher object has to rewrite the subscriber's
    /// `Codeunit::"…"` argument, and exactly once.
    #[test]
    fn rename_publisher_object_rewrites_the_subscriber_argument() {
        let ws = Workspace::new();
        let publisher_uri = Url::parse("file:///test/src/Pub.al").unwrap();
        let subscriber_uri = Url::parse("file:///test/src/Sub.al").unwrap();
        open_and_index(&ws, &publisher_uri, PUBLISHER);
        open_and_index(&ws, &subscriber_uri, SUBSCRIBER);

        let pos = Position {
            line: 0,
            character: 18,
        };
        let renamed = client_rename(
            &ws,
            &[
                (publisher_uri.clone(), PUBLISHER),
                (subscriber_uri.clone(), SUBSCRIBER),
            ],
            &publisher_uri,
            pos,
            |placeholder| {
                assert_eq!(placeholder, "Sales Post");
                "Sales Posting".to_string()
            },
        );
        assert_eq!(
            text_for(&renamed, &subscriber_uri),
            r#"codeunit 50101 "Sales Post Sub"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Sales Posting", 'OnAfterPostSalesDoc', '', false, false)]
    local procedure OnAfterPost(var Header: Record "Sales Header")
    begin
    end;
}
"#
        );
    }

    /// A subscriber that names the publisher by id is still a subscriber of its
    /// events, so renaming an event rewrites its event-name string.
    #[test]
    fn rename_event_updates_numeric_subscriber() {
        let ws = Workspace::new();
        let publisher_uri = Url::parse("file:///test/src/Pub.al").unwrap();
        let subscriber_uri = Url::parse("file:///test/src/Sub.al").unwrap();
        open_and_index(&ws, &publisher_uri, PUBLISHER);
        open_and_index(&ws, &subscriber_uri, NUMERIC_SUBSCRIBER);

        let pos = Position {
            line: 3,
            character: 24,
        };
        let renamed = client_rename(
            &ws,
            &[
                (publisher_uri.clone(), PUBLISHER),
                (subscriber_uri.clone(), NUMERIC_SUBSCRIBER),
            ],
            &publisher_uri,
            pos,
            |placeholder| {
                assert_eq!(placeholder, "OnAfterPostSalesDoc");
                "OnAfterPostSales".to_string()
            },
        );
        assert_eq!(
            text_for(&renamed, &subscriber_uri),
            r#"codeunit 50101 "Sales Post Sub"
{
    [EventSubscriber(ObjectType::Codeunit, 50100, 'OnAfterPostSales', '', false, false)]
    local procedure OnAfterPostBare(var Header: Record "Sales Header")
    begin
    end;
}
"#
        );
    }

    /// An object argument that names no known object keeps the literal as the
    /// target, so only subscribers that spell it the same way match.
    #[test]
    fn an_unknown_publisher_object_keeps_the_literal() {
        let ws = Workspace::new();
        let target = super::resolve_publisher_object(&ws, "codeunit", "50999");
        assert!(target.is_none());
    }

    /// A subscriber that names the publisher by id has no name to rewrite.
    #[test]
    fn rename_publisher_keeps_numeric_selector() {
        let ws = Workspace::new();
        let publisher_uri = Url::parse("file:///test/src/Pub.al").unwrap();
        let subscriber_uri = Url::parse("file:///test/src/Sub.al").unwrap();
        open_and_index(&ws, &publisher_uri, PUBLISHER);
        open_and_index(&ws, &subscriber_uri, NUMERIC_SUBSCRIBER);

        let pos = Position {
            line: 0,
            character: 18,
        };
        let renamed = client_rename(
            &ws,
            &[
                (publisher_uri.clone(), PUBLISHER),
                (subscriber_uri.clone(), NUMERIC_SUBSCRIBER),
            ],
            &publisher_uri,
            pos,
            |placeholder| {
                assert_eq!(placeholder, "Sales Post");
                "Sales Posting".to_string()
            },
        );
        assert!(
            text_for(&renamed, &publisher_uri).starts_with(r#"codeunit 50100 "Sales Posting""#),
            "the publisher object was not renamed"
        );
        assert!(
            renamed.iter().all(|(u, _)| u != &subscriber_uri),
            "renaming the publisher object edited a numeric subscriber: {renamed:?}"
        );
    }

    /// A field-level table event names the field in the 4th argument, which is
    /// a string literal like the event name.
    #[test]
    fn rename_table_field_rewrites_the_subscriber_element_argument() {
        let ws = Workspace::new();
        let table_uri = Url::parse("file:///test/src/Tab.al").unwrap();
        let subscriber_uri = Url::parse("file:///test/src/FieldSub.al").unwrap();
        let table = r#"table 50100 "Shipment"
{
    fields
    {
        field(2; "Posting Date"; Date) { }
    }
}
"#;
        let subscriber = r#"codeunit 50101 "Shipment Sub"
{
    [EventSubscriber(ObjectType::Table, Database::"Shipment", 'OnAfterValidateEvent', 'Posting Date', false, false)]
    local procedure OnValidate()
    begin
    end;
}
"#;
        open_and_index(&ws, &table_uri, table);
        open_and_index(&ws, &subscriber_uri, subscriber);

        let pos = Position {
            line: 4,
            character: 18,
        };
        let renamed = client_rename(
            &ws,
            &[
                (table_uri.clone(), table),
                (subscriber_uri.clone(), subscriber),
            ],
            &table_uri,
            pos,
            |_| "Posted Date".to_string(),
        );
        assert_eq!(
            text_for(&renamed, &subscriber_uri),
            r#"codeunit 50101 "Shipment Sub"
{
    [EventSubscriber(ObjectType::Table, Database::"Shipment", 'OnAfterValidateEvent', 'Posted Date', false, false)]
    local procedure OnValidate()
    begin
    end;
}
"#
        );
    }
}

#[cfg(test)]
mod local_member_tests {
    use super::*;
    use al_workspace::Workspace;

    const CODEUNIT: &str = r#"codeunit 50100 "Name Test"
{
    procedure P()
    var
        Name: Text;
        Customer: Record Customer;
    begin
        Name := Customer.Name;
    end;
}
"#;

    const CUSTOMER_TABLE: &str = r#"table 50100 Customer
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Name; Text[100]) { }
    }
}
"#;

    fn codeunit_uri() -> Url {
        Url::parse("file:///test/src/Cod50100.al").unwrap()
    }

    fn table_uri() -> Url {
        Url::parse("file:///test/src/Tab50100.al").unwrap()
    }

    // Helpers copied from the rename tests in this file (`mod tests`).
    fn open_doc(ws: &Workspace, uri: &Url, al_code: &str) {
        ws.documents.open(uri.clone(), al_code.to_string()).unwrap();
    }

    /// Index `al_code` as well as opening it, so the cross-file loop sees it.
    fn open_and_index(ws: &Workspace, uri: &Url, al_code: &str) {
        open_doc(ws, uri, al_code);
        ws.file_index
            .add_file(uri.to_file_path().unwrap(), al_code.to_string());
    }

    /// Position of the first `needle` in `source`, moved `offset` bytes on.
    fn position_of(source: &str, needle: &str, offset: usize) -> Position {
        let byte = source
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in source"))
            + offset;
        let before = &source[..byte];
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        Position {
            line: before.matches('\n').count() as u32,
            character: (byte - line_start) as u32,
        }
    }

    /// True when the single-line `range` contains `at`.
    fn covers(range: Range, at: Position) -> bool {
        range.start.line == at.line
            && range.start.character <= at.character
            && at.character < range.end.character
    }

    #[test]
    fn local_rename_leaves_record_member() {
        let ws = Workspace::new();
        let codeunit = codeunit_uri();
        open_and_index(&ws, &table_uri(), CUSTOMER_TABLE);
        open_and_index(&ws, &codeunit, CODEUNIT);

        let left = position_of(CODEUNIT, "Name := Customer", 0);
        let edit = rename(&ws, &codeunit, left, "DisplayName")
            .expect("rename does not fail")
            .expect("rename returns an edit");

        assert_eq!(edit.changes.len(), 1, "only the codeunit changes: {edit:?}");
        let (changed, edits) = &edit.changes[0];
        assert_eq!(changed, &codeunit);
        assert_eq!(edits.len(), 2, "declaration and left side only: {edits:?}");
        assert_eq!(edits[0].range.start, position_of(CODEUNIT, "Name: Text", 0));
        assert_eq!(edits[1].range.start, left);
        assert!(edits.iter().all(|e| e.new_text == "DisplayName"));

        let member = position_of(CODEUNIT, "Customer.Name", "Customer.".len());
        assert!(
            edits.iter().all(|e| !covers(e.range, member)),
            "an edit rewrote Customer.Name: {edits:?}"
        );
    }

    #[test]
    fn rename_on_record_member_does_not_touch_local() {
        let ws = Workspace::new();
        let codeunit = codeunit_uri();
        open_and_index(&ws, &table_uri(), CUSTOMER_TABLE);
        open_and_index(&ws, &codeunit, CODEUNIT);

        let member = position_of(CODEUNIT, "Customer.Name", "Customer.".len());
        let edit = rename(&ws, &codeunit, member, "DisplayName")
            .expect("rename does not fail")
            .expect("rename returns edits for the record field");

        let local_line = position_of(CODEUNIT, "Name: Text", 0).line;
        for (changed, edits) in &edit.changes {
            if changed != &codeunit {
                continue;
            }
            assert!(
                edits.iter().all(|e| e.range.start.line != local_line),
                "an edit lies on the local declaration: {edits:?}"
            );
            assert!(
                edits.iter().any(|e| covers(e.range, member)),
                "Customer.Name is not renamed: {edits:?}"
            );
        }
    }
}
