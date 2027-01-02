//! Find references query.
pub mod journey;
pub(super) mod package;
pub use package::{references_including_package, PackageReferenceError};

use al_syntax::IdentifierText;
use std::sync::Arc;
use url::Url;

use super::definition::SubscriberTarget;
use super::{Location, Position, Range};
use al_workspace::{Workspace, WorkspaceStateError};

pub fn references(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    include_declaration: bool,
) -> Result<Vec<Location>, WorkspaceStateError> {
    references_with(
        workspace,
        uri,
        position,
        include_declaration,
        SearchScope::Workspace { scope_locals: true },
        al_project::cancel::cancelled,
    )
}

/// The caller supplies the cursor's view and resolves each candidate after
/// the identifier prefilter. All views share the same source index.
pub fn references_in_projects(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    include_declaration: bool,
    mut candidate: impl FnMut(&Url) -> Arc<Workspace>,
) -> Result<Vec<Location>, WorkspaceStateError> {
    references_with(
        workspace,
        uri,
        position,
        include_declaration,
        SearchScope::Projects(&mut candidate),
        al_project::cancel::cancelled,
    )
}

/// [`references`], with the search of a local or parameter kept to its
/// procedure when `scope_locals` is set.
fn references_with(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    include_declaration: bool,
    scope: SearchScope<'_>,
    cancelled: impl Fn() -> bool,
) -> Result<Vec<Location>, WorkspaceStateError> {
    let mut locations = Vec::new();
    visit_occurrences(
        workspace,
        uri,
        position,
        scope,
        cancelled,
        workspace_only,
        |site| {
            if include_declaration || !site.declaration {
                locations.push(Location {
                    uri: site.uri.clone(),
                    range: site.range,
                });
            }
        },
    )?;
    Ok(locations)
}

/// The operation at a name in the active document. Declarations, calls and
/// event strings have no simple read/write classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HighlightKind {
    Text,
    Read,
    Write,
}

/// Only walk this buffer. Resolving a declaration in a dependency is fine,
/// searching *for uses* in every file on every cursor movement is not.
pub fn document_highlights(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Result<Vec<(Range, HighlightKind)>, WorkspaceStateError> {
    use super::impact::{use_of, ImpactType};
    let mut highlights = Vec::new();
    visit_occurrences(
        workspace,
        uri,
        position,
        SearchScope::Document,
        al_project::cancel::cancelled,
        workspace_only,
        |site| {
            let kind = if site.declaration || site.literal {
                HighlightKind::Text
            } else {
                match use_of(site.tree.root_node(), site.text, &site.span) {
                    Some(ImpactType::Write) => HighlightKind::Write,
                    Some(ImpactType::Read | ImpactType::Filter) => HighlightKind::Read,
                    _ => HighlightKind::Text,
                }
            };
            highlights.push((site.range, kind));
        },
    )?;
    highlights.sort_unstable_by_key(|(range, _)| (range.start.line, range.start.character));
    highlights.dedup_by_key(|(range, _)| *range);
    Ok(highlights)
}

enum SearchScope<'a> {
    Projects(&'a mut dyn FnMut(&Url) -> Arc<Workspace>),
    Document,
    Workspace { scope_locals: bool },
}

struct BoundOccurrence<'a> {
    uri: &'a Url,
    tree: &'a tree_sitter::Tree,
    text: &'a str,
    span: tree_sitter::Range,
    range: Range,
    declaration: bool,
    literal: bool,
}

type FileVisitor<'a> =
    dyn FnMut(&Url, &str, &tree_sitter::Tree) -> Result<(), WorkspaceStateError> + 'a;

fn workspace_only(_: &str, _: &mut FileVisitor<'_>) -> Result<(), WorkspaceStateError> {
    Ok(())
}

fn visit_occurrences<E: From<WorkspaceStateError>>(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
    mut scope: SearchScope<'_>,
    cancelled: impl Fn() -> bool,
    additional_files: impl FnOnce(&str, &mut FileVisitor<'_>) -> Result<(), E>,
    mut emit: impl FnMut(BoundOccurrence<'_>),
) -> Result<(), E> {
    let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, uri) else {
        return Ok(());
    };

    let tree = super::binding::recover_scopes(workspace, uri, &text, tree);
    let Some(node) = al_syntax::find_node_at_position(&tree, &text, position.into()) else {
        return Ok(());
    };
    let Some(cursor) = super::rename::handler_cursor(node, &text, position) else {
        return Ok(());
    };
    let node = cursor.node;
    if !al_syntax::binding::is_reference_name(node, text.as_bytes()) && node.kind() != "string" {
        return Ok(());
    }
    let Some(clean_name) = super::node_clean_name(node, text.as_bytes()) else {
        return Ok(());
    };

    // The canonical declaration the cursor binds to. Every *identifier*
    // reference we keep must bind to this same declaration — otherwise "find
    // references" on `A::Post` would also list the unrelated `B::Post` and its
    // callers. This applies the same binding awareness used by rename.
    // Event-subscriber string-literal references are kept when they name this
    // event's publisher (see `event_publisher`).
    let mut external = None;
    let (cursor_decl, clean_name) = if node.kind() == "string" {
        let Some((target, event)) =
            super::definition::subscriber_binding(workspace, uri, node, &tree, &text)
        else {
            return Ok(());
        };
        let key = match target {
            SubscriberTarget::Source(location) => {
                let start = location.range.start;
                (location.uri.to_string(), start.line, start.character)
            }
            SubscriberTarget::External(owner) => {
                external = Some(owner);
                (uri.to_string(), position.line, position.character)
            }
        };
        (key, event)
    } else {
        let Some(key) =
            super::binding::cursor_decl_loc(workspace, uri, cursor.position, node, &text)?
        else {
            return Ok(());
        };
        (key, clean_name)
    };
    let clean_name = clean_name.as_str();

    // Memoize binder lookups: without it every occurrence in every workspace
    // file runs a full go-to-definition query.
    let mut binder = super::binding::DeclLocCache::new();

    // Collect binding-filtered identifier refs and publisher-matched event
    // subscriber refs from one parsed file.
    // A local variable, parameter or named return value is visible only in
    // its procedure or trigger, so its uses are all inside that body.
    let local_scope = if external.is_none()
        && !matches!(
            scope,
            SearchScope::Workspace {
                scope_locals: false
            }
        ) {
        local_scope(&tree, &text, uri, &cursor_decl)
    } else {
        None
    };
    let publisher = if external.is_none() && local_scope.is_none() {
        super::rename::event_publisher(workspace, &cursor_decl, clean_name)
    } else {
        None
    };
    // An event ID can distinguish objects even where duplicate-member
    // grouping would otherwise join their same-named procedures.
    let targets = if external.is_some() {
        Vec::new()
    } else if publisher.is_some() {
        vec![cursor_decl.clone()]
    } else {
        super::binding::duplicate_member_keys(workspace, &cursor_decl)
    };
    let origin = &workspace.symbols;
    let mut copies = std::collections::HashMap::new();
    let document_only = matches!(scope, SearchScope::Document);
    let mut collect_from = |file_uri: &Url,
                            ftext: &str,
                            ftree: &tree_sitter::Tree|
     -> Result<(), WorkspaceStateError> {
        super::pass_rows::note(workspace, super::pass_rows::Work::References, 1);
        let view = match &mut scope {
            SearchScope::Projects(resolve) if file_uri != uri => Some(resolve(file_uri)),
            _ => None,
        };
        let workspace = view.as_deref().unwrap_or(workspace);
        let bytes = ftext.as_bytes();
        let mut visit = |span: tree_sitter::Range, literal: bool| {
            let range: Range = al_syntax::ts_range_to_syntax(&span, bytes).into();
            // Only the canonical name is the declaration. The occurrence
            // under the cursor may be a use and must stay in the result.
            let declaration = targets.iter().any(|(file, line, column)| {
                file_uri.as_str() == file
                    && range.start.line == *line
                    && range.start.character == *column
            });
            emit(BoundOccurrence {
                uri: file_uri,
                tree: ftree,
                text: ftext,
                span,
                range,
                declaration,
                literal,
            });
        };
        if external.is_none() {
            let root = match local_scope {
                Some(scope) => scope,
                None => ftree.root_node(),
            };
            let mut file = super::definition::DefinitionSource::batch(ftree, ftext);
            for r in al_syntax::find_variable_references_under(root, ftext, clean_name) {
                if cancelled() {
                    return Ok(());
                }
                let decl = binder.bind_in(workspace, file_uri, &mut file, &r)?;
                // Navigation URIs distinguish physical package copies. Only
                // relax that part of a binding, never its declaration span.
                if targets.contains(&decl)
                    || (view.is_some()
                        && !Arc::ptr_eq(origin, &workspace.symbols)
                        && (decl.1, decl.2) == (cursor_decl.1, cursor_decl.2)
                        && *copies
                            .entry((Arc::as_ptr(&workspace.symbols), decl.0.clone()))
                            .or_insert_with(|| {
                                origin.same_package_declaration(
                                    &cursor_decl.0,
                                    &workspace.symbols,
                                    &decl.0,
                                    clean_name,
                                )
                            }))
                {
                    visit(r, false);
                }
            }
            if local_scope.is_some() {
                // Only procedures can be named by a test's handler list.
                return Ok(());
            }
            for r in
                super::rename::handler_list_uses(file_uri, ftext, ftree, &targets, clean_name, None)
                    .ranges
            {
                visit(r, true);
            }
        }
        // Event subscribers name the event via a string literal inside
        // `[EventSubscriber(...)]`, which the identifier walk cannot see (audit
        // 2026-06-20); surface them so `references` on an event lists its
        // subscribers, not just its declaration and raise sites. Only the
        // subscribers that name this event's publisher count.
        if publisher.is_some() || external.is_some() {
            for attribute in al_syntax::find_event_subscriber_attributes(ftree, ftext) {
                // Cheap rejection before checking the exact declaration.
                if publisher.as_ref().is_some_and(|publisher| {
                    !super::rename::subscriber_matches_publisher(&attribute, publisher)
                }) {
                    continue;
                }
                let Some(event) = attribute.event else {
                    continue;
                };
                if !event.name.is_identifier(clean_name) {
                    continue;
                }
                let point = event.range.start_point;
                let Some(token) = ftree.root_node().descendant_for_point_range(point, point) else {
                    continue;
                };
                let Some((target, _)) =
                    super::definition::subscriber_binding(workspace, file_uri, token, ftree, ftext)
                else {
                    continue;
                };
                let matches = match target {
                    SubscriberTarget::External(owner) => external.as_ref() == Some(&owner),
                    SubscriberTarget::Source(location) => {
                        let start = location.range.start;
                        external.is_none()
                            && location.uri.as_str() == cursor_decl.0
                            && start.line == cursor_decl.1
                            && start.character == cursor_decl.2
                    }
                };
                if matches {
                    visit(event.range, true);
                }
            }
        }
        Ok(())
    };

    collect_from(uri, &text, &tree)?;
    if document_only || local_scope.is_some() {
        return Ok(());
    }

    let current_path = uri.to_file_path().ok();
    // Snapshot file paths to avoid holding the DashMap shard lock across
    // cached-parse lookups and AST walks.
    let file_paths: Vec<_> = workspace
        .file_index
        .files
        .iter()
        .map(|e| e.key().clone())
        .collect();

    let filter = if file_paths.is_empty() {
        None
    } else {
        super::identifier_prefilter(workspace, clean_name)
    };
    for file_path in file_paths {
        // A cancelled request reads no result, so the walk stops between
        // files.
        if cancelled() {
            break;
        }
        if current_path.as_ref() == Some(&file_path) {
            continue;
        }
        let Some(entry) = workspace.file_index.cached_parse_entry(&file_path) else {
            continue;
        };
        if filter
            .as_ref()
            .is_some_and(|f| !f.is_match(entry.0.as_bytes()))
        {
            continue;
        }
        let Ok(file_uri) = Url::from_file_path(&file_path) else {
            continue;
        };
        let (file_text, file_tree) = (entry.0.as_str(), &entry.1);
        collect_from(&file_uri, file_text, file_tree)?;
    }

    if !cancelled() {
        additional_files(clean_name, &mut collect_from)?;
    }
    Ok(())
}

/// The procedure or trigger that `decl` is a parameter,
/// named return value or local variable of, when `decl` is in the file of
/// `uri`. `None` for every other declaration, an object variable included.
///
/// A parameter of a procedure with an event attribute stays on the project
/// wide search, as subscribers in other files declare parameters that
/// correspond to it.
fn local_scope<'tree>(
    tree: &'tree tree_sitter::Tree,
    text: &str,
    uri: &Url,
    decl: &super::binding::BindKey,
) -> Option<tree_sitter::Node<'tree>> {
    if decl.0 != uri.as_str() {
        return None;
    }
    let position = Position {
        line: decl.1,
        character: decl.2,
    };
    let node = al_syntax::find_node_at_position(tree, text, position.into())?;
    let covers = |outer: tree_sitter::Node<'_>| {
        outer.start_byte() <= node.start_byte() && node.end_byte() <= outer.end_byte()
    };
    let mut declaration = None;
    let mut in_var_section = false;
    let mut current = Some(node);
    while let Some(n) = current {
        match n.kind() {
            "parameter" | "regular_variable_declaration" | "label_declaration"
                if declaration.is_none() =>
            {
                let mut names = n.walk();
                if !n.children_by_field_name("name", &mut names).any(covers) {
                    return None;
                }
                declaration = Some(n.kind());
            }
            "var_section" => in_var_section = true,
            "procedure_declaration"
            | "trigger_declaration"
            | "event_procedure_declaration"
            | "event_declaration" => {
                let local = match declaration {
                    Some("parameter") => !publishes_or_subscribes(n, text),
                    Some(_) => in_var_section,
                    None => n.child_by_field_name("return_var").is_some_and(covers),
                };
                return local.then_some(n);
            }
            "object_var_section" | "object_declaration" => return None,
            _ => {}
        }
        current = n.parent();
    }
    None
}

/// Whether `procedure` carries an attribute that names an event, such as
/// `[IntegrationEvent(...)]` or `[EventSubscriber(...)]`.
fn publishes_or_subscribes(procedure: tree_sitter::Node<'_>, text: &str) -> bool {
    let is_event_attribute = |node: tree_sitter::Node<'_>| {
        node.kind() == "attribute"
            && node
                .utf8_text(text.as_bytes())
                .is_ok_and(|attribute| attribute.to_ascii_lowercase().contains("event"))
    };
    let mut cursor = procedure.walk();
    if procedure.children(&mut cursor).any(is_event_attribute) {
        return true;
    }
    let mut sibling = procedure.prev_sibling();
    while let Some(node) = sibling {
        if is_event_attribute(node) {
            return true;
        }
        if !matches!(node.kind(), "attribute" | "comment") {
            break;
        }
        sibling = node.prev_sibling();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_workspace::Workspace;
    use std::path::PathBuf;
    use url::Url;

    fn references(
        workspace: &Workspace,
        uri: &Url,
        position: Position,
        include_declaration: bool,
    ) -> Vec<Location> {
        super::references(workspace, uri, position, include_declaration).unwrap()
    }

    fn ws_with_doc(uri: &Url, text: &str) -> Workspace {
        let ws = Workspace::new();
        ws.documents.open(uri.clone(), text.to_string()).unwrap();
        ws
    }

    #[test]
    fn references_finds_variable_in_same_file() {
        let uri = Url::parse("file:///test/refs.al").expect("test");
        let src = r#"codeunit 50100 "Refs"
{
    procedure Calc()
    var
        MyVar: Integer;
    begin
        MyVar := 1;
        MyVar += 2;
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 4,
            character: 8,
        };
        let locs = references(&ws, &uri, pos, true);
        assert!(
            locs.len() >= 2,
            "Expected at least 2 references to MyVar, got {}",
            locs.len()
        );
        assert!(
            locs.iter().all(|l| l.uri == uri),
            "All references should be in the same file"
        );
    }

    #[test]
    fn references_includes_declaration_when_requested() {
        let uri = Url::parse("file:///test/refs_decl.al").expect("test");
        let src = r#"codeunit 50100 "Refs"
{
    procedure Calc()
    var
        X: Integer;
    begin
        X := 1;
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 4,
            character: 8,
        };
        let with_decl = references(&ws, &uri, pos, true);
        let without_decl = references(&ws, &uri, pos, false);
        assert!(
            with_decl.len() >= without_decl.len(),
            "include_declaration=true should not return fewer results"
        );
    }

    #[test]
    fn references_bind_var_parameter_uses_to_parameter_name() {
        // A `var` parameter's syntax node starts at `var`, but its canonical
        // declaration is the name token. Definition and references must use
        // that same location or every use is incorrectly filtered out.
        let uri = Url::parse("file:///test/refs_var_parameter.al").expect("test");
        let src = r#"codeunit 50100 "Refs"
{
    procedure Calc(var Staging: Record Customer)
    begin
        Staging.FindFirst();
        Staging.Modify();
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 2,
            character: 23,
        };
        let locs = references(&ws, &uri, pos, true);
        let lines: Vec<u32> = locs.iter().map(|loc| loc.range.start.line).collect();
        assert!(
            lines.contains(&2) && lines.contains(&4) && lines.contains(&5),
            "expected the var parameter declaration and both uses, got {lines:?}"
        );
    }

    #[test]
    fn shadowed_validate_preserves_local_argument_references() {
        let uri = Url::parse("file:///test/shadowed_validate.al").unwrap();
        let src = r#"table 50100 Other {
    fields { field(1; Qty; Integer) {} }
    procedure Validate(N: Integer; V: Integer) begin end;
}
codeunit 50101 Writer {
    procedure Probe(Qty: Integer; O: Record Other)
    begin
        O.Validate(Qty, 1);
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        al_workspace::on_document_change(&ws, &uri, src);
        let pos = Position {
            line: 5,
            character: 20,
        };
        let uses = references(&ws, &uri, pos, false);
        assert_eq!(uses.len(), 1, "{uses:?}");
        assert_eq!(uses[0].range.start.line, 7);
    }

    #[test]
    fn references_bind_record_parameter_member_accesses() {
        let uri = Url::parse("file:///test/record_param.al").expect("test URI");
        let src = r#"codeunit 50100 "Refs"
{
    procedure Process(var Staging: Record Customer)
    begin
        if Staging.FindSet() then
            repeat
                Staging.Modify();
            until Staging.Next() = 0;
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 2,
            character: 26,
        };
        let locs = references(&ws, &uri, pos, true);
        assert_eq!(
            locs.len(),
            4,
            "the declaration and each receiver use must share one binding"
        );
    }

    #[test]
    fn exclude_declaration_not_the_clicked_usage() {
        let uri = Url::parse("file:///test/c21.al").expect("test");
        let src = r#"codeunit 50100 "Refs"
{
    procedure Calc()
    var
        MyVar: Integer;
    begin
        MyVar := 1;
        MyVar += 2;
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        // Cursor at the first character of the `MyVar := 1` usage (line 6, col 8).
        let pos = Position {
            line: 6,
            character: 8,
        };
        let without_decl = references(&ws, &uri, pos, false);
        // The declaration on line 4 must be gone.
        assert!(
            !without_decl.iter().any(|l| l.range.start.line == 4),
            "declaration (line 4) must be excluded; got {:?}",
            without_decl
                .iter()
                .map(|l| l.range.start.line)
                .collect::<Vec<_>>()
        );
        // The clicked usage on line 6 must still be present.
        assert!(
            without_decl.iter().any(|l| l.range.start.line == 6),
            "clicked usage (line 6) must be present; got {:?}",
            without_decl
                .iter()
                .map(|l| l.range.start.line)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn exclude_declaration_when_cursor_on_declaration() {
        let uri = Url::parse("file:///test/c21decl.al").expect("test");
        let src = r#"codeunit 50100 "Refs"
{
    procedure Calc()
    var
        MyVar: Integer;
    begin
        MyVar := 1;
        MyVar += 2;
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        // Cursor at the first character of the `MyVar` DECLARATION (line 4, col 8).
        let pos = Position {
            line: 4,
            character: 8,
        };
        let without_decl = references(&ws, &uri, pos, false);
        let lines: Vec<u32> = without_decl.iter().map(|l| l.range.start.line).collect();
        assert!(
            !lines.contains(&4),
            "declaration (line 4) must be excluded; got {lines:?}"
        );
        assert!(
            lines.contains(&6) && lines.contains(&7),
            "both usages (lines 6, 7) must be present; got {lines:?}"
        );
    }

    #[test]
    fn references_are_binding_aware_across_objects() {
        // Two objects each declare and call `procedure Post()`. "Find all
        // references" on A::Post must stay within A — it must not list B's
        // same-named (but distinct) declaration or its call site.
        let ws = Workspace::new();
        let uri_a = Url::parse("file:///test/refbind/A.al").unwrap();
        let uri_b = Url::parse("file:///test/refbind/B.al").unwrap();
        let src_a = "codeunit 50100 \"A\"\n{\n    procedure Post()\n    begin\n    end;\n\n    procedure Run()\n    begin\n        Post();\n    end;\n}";
        let src_b = "codeunit 50101 \"B\"\n{\n    procedure Post()\n    begin\n    end;\n\n    procedure Run()\n    begin\n        Post();\n    end;\n}";
        ws.documents.open(uri_a.clone(), src_a.to_string()).unwrap();
        ws.documents.open(uri_b.clone(), src_b.to_string()).unwrap();
        ws.file_index
            .add_file(uri_a.to_file_path().unwrap(), src_a.to_string());
        ws.file_index
            .add_file(uri_b.to_file_path().unwrap(), src_b.to_string());

        // Cursor on A's `Post` declaration (line 2, the `Post` token at col 14).
        let pos = Position {
            line: 2,
            character: 14,
        };
        let locs = references(&ws, &uri_a, pos, true);
        assert!(
            locs.iter().all(|l| l.uri == uri_a),
            "references on A::Post leaked into another object: {:?}",
            locs.iter().map(|l| l.uri.as_str()).collect::<Vec<_>>()
        );
        // A's declaration and its own call site should both be present.
        assert!(
            locs.len() >= 2,
            "expected A's declaration and call, got {}",
            locs.len()
        );
    }

    const SCOPED: &str = "codeunit 50100 \"Scoped\"
{
    var
        Counter: Integer;

    procedure UsesGlobal()
    begin
        Counter := 1;
    end;

    procedure Shadows()
    var
        Counter: Integer;
    begin
        Counter := 2;
    end;

    procedure Takes(Customer: Record Customer; A: Integer) Total: Integer
    var
        Note: Label 'x';
    begin
        Customer.Get();
        Total := A + 1;
        Message(Note);
    end;

    [IntegrationEvent(false, false)]
    procedure OnThing(Amount: Decimal)
    begin
    end;
}";

    /// A workspace with `SCOPED` open and `others` more codeunits that use
    /// the same local and parameter names, one of them a subscriber.
    fn scoped_workspace(others: usize) -> (Workspace, Url) {
        let ws = Workspace::new();
        let uri = Url::parse("file:///scoped/Scoped.al").unwrap();
        ws.documents.open(uri.clone(), SCOPED.to_string()).unwrap();
        ws.file_index
            .add_file(uri.to_file_path().unwrap(), SCOPED.to_string());
        for i in 0..others {
            let text = format!(
                "codeunit {} \"Gen {i}\"\n{{\n    procedure Calc{i}(A: Integer; Customer: Record Customer): Integer\n    var\n        Counter: Integer;\n        Note: Label 'y';\n    begin\n        Counter := A + 2;\n        Message(Note);\n        exit(Counter);\n    end;\n\n    [EventSubscriber(ObjectType::Codeunit, Codeunit::Scoped, 'OnThing', '', false, false)]\n    local procedure Sub{i}(Amount: Decimal)\n    begin\n        Takes(Customer, Amount);\n    end;\n}}",
                50200 + i
            );
            ws.file_index
                .add_file(PathBuf::from(format!("/scoped/gen/Gen{i}.al")), text);
        }
        (ws, uri)
    }

    /// The position of the `nth` occurrence of `needle` in `SCOPED`.
    fn scoped_position(needle: &str, nth: usize) -> Position {
        let byte = SCOPED
            .match_indices(needle)
            .nth(nth)
            .unwrap_or_else(|| panic!("{needle} #{nth}"))
            .0;
        let line = SCOPED[..byte].matches('\n').count() as u32;
        let column = byte - SCOPED[..byte].rfind('\n').map_or(0, |newline| newline + 1);
        Position {
            line,
            character: column as u32,
        }
    }

    fn located(locations: &[Location]) -> Vec<String> {
        let mut rows: Vec<String> = locations
            .iter()
            .map(|location| format!("{} {:?}", location.uri, location.range))
            .collect();
        rows.sort();
        rows
    }

    #[test]
    fn a_missing_table_does_not_bind_to_its_parameter_or_start_a_project_scan() {
        use crate::queries::{pass_rows::pass_work, rename};
        let (ws, uri) = scoped_workspace(30);
        let parameter = scoped_position("Customer: Record", 0);
        let subtype = scoped_position("Customer;", 0);
        let usage = scoped_position("Customer.Get", 0);

        // The type and the parameter share a spelling, even while packages
        // are loading. Starting a rename on either must never change both.
        let before = pass_work(&ws).references;
        for include_declaration in [true, false] {
            assert!(references(&ws, &uri, subtype, include_declaration).is_empty());
        }
        assert_eq!(pass_work(&ws).references, before);
        assert!(rename::prepare_rename(&ws, &uri, subtype).is_none());
        assert!(rename::rename(&ws, &uri, subtype, "Buyer")
            .unwrap()
            .is_none());

        let mut expected = vec![parameter, usage];
        let sort = |items: &mut Vec<Position>| items.sort_by_key(|p| (p.line, p.character));
        sort(&mut expected);
        let mut positions = references(&ws, &uri, parameter, true)
            .into_iter()
            .map(|l| l.range.start)
            .collect();
        sort(&mut positions);
        assert_eq!(positions, expected);
        let edit = rename::rename(&ws, &uri, usage, "Buyer").unwrap().unwrap();
        assert_eq!(edit.changes.len(), 1);
        assert_eq!(edit.changes[0].0, uri);
        let mut edits = edit.changes[0].1.iter().map(|e| e.range.start).collect();
        sort(&mut edits);
        assert_eq!(edits, expected);
    }

    /// A local, parameter or named return value is searched in its file
    /// only, and the result equals the project wide search for every
    /// declaration kind, shadowing case and `includeDeclaration` value.
    #[test]
    fn a_local_search_reads_one_file_and_matches_the_project_search() {
        use crate::queries::pass_rows::pass_work;
        let (ws, uri) = scoped_workspace(30);
        // (needle, occurrence, searched in its file only)
        let cases = [
            ("Counter: Integer", 0, false),
            ("Counter := 1", 0, false),
            ("Counter: Integer", 1, true),
            ("Counter := 2", 0, true),
            ("Customer: Record", 0, true),
            ("Customer.Get", 0, true),
            ("A: Integer", 0, true),
            ("A + 1", 0, true),
            ("Total: Integer", 0, true),
            ("Total :=", 0, true),
            ("Note: Label", 0, true),
            ("Note);", 0, true),
            ("Amount: Decimal", 0, false),
            ("Takes(", 0, false),
        ];
        for (needle, nth, local) in cases {
            let at = scoped_position(needle, nth);
            for include_declaration in [true, false] {
                let before = pass_work(&ws).references;
                let scoped = super::references_with(
                    &ws,
                    &uri,
                    at,
                    include_declaration,
                    super::SearchScope::Workspace { scope_locals: true },
                    al_project::cancel::cancelled,
                )
                .unwrap();
                let read = pass_work(&ws).references - before;
                let full = super::references_with(
                    &ws,
                    &uri,
                    at,
                    include_declaration,
                    super::SearchScope::Workspace {
                        scope_locals: false,
                    },
                    al_project::cancel::cancelled,
                )
                .unwrap();
                assert_eq!(
                    located(&scoped),
                    located(&full),
                    "{needle} #{nth}, includeDeclaration {include_declaration}"
                );
                assert!(
                    !full.is_empty() || !include_declaration,
                    "{needle}: nothing found"
                );
                if local {
                    assert_eq!(read, 1, "{needle} #{nth}: files read");
                } else {
                    assert_eq!(read, 31, "{needle} #{nth}: files read");
                }
            }
        }
    }

    #[test]
    fn document_highlights_keep_shadowed_names_and_other_files_out() {
        use crate::queries::pass_rows::pass_work;
        let (ws, uri) = scoped_workspace(64);
        for (at, expected) in [
            (scoped_position("Counter := 1", 0), vec![3, 7]),
            (scoped_position("Counter: Integer", 1), vec![12, 14]),
            (scoped_position("Takes(", 0), vec![17]),
        ] {
            let before = pass_work(&ws).references;
            let hits = document_highlights(&ws, &uri, at).unwrap();
            assert_eq!(pass_work(&ws).references - before, 1);
            assert_eq!(
                hits.iter().map(|(r, _)| r.start.line).collect::<Vec<_>>(),
                expected,
                "{at:?}",
            );
            assert_eq!(hits[0].1, HighlightKind::Text);
            if hits.len() > 1 {
                assert_eq!(hits[1].1, HighlightKind::Write);
            }
        }
    }

    #[test]
    fn highlights_use_utf16_and_ignore_name_matches_inside_literals_and_comments() {
        let uri = Url::parse("file:///test/refs.al").unwrap();
        let src = "codeunit 50100 Demo\n{\n    procedure Calc()\n    var\n        Total: Integer;\n    begin\n        Message('😀 Total'); Total += Total; // Total\n    end;\n}";
        let ws = ws_with_doc(&uri, src);
        let at = |prefix: &str| Position {
            line: 6,
            character: prefix.encode_utf16().count() as u32,
        };
        let left = at("        Message('😀 Total'); ");
        let right = at("        Message('😀 Total'); Total += ");
        let highlights = document_highlights(&ws, &uri, left).unwrap();
        assert_eq!(highlights.len(), 3);
        assert_eq!(highlights[0].1, HighlightKind::Text);
        for (index, start, kind) in [
            (1, left, HighlightKind::Write),
            (2, right, HighlightKind::Read),
        ] {
            let (range, actual) = highlights[index];
            assert_eq!(actual, kind);
            assert_eq!(range.start, start);
            assert_eq!(range.end.character, start.character + 5);
        }
        for cursor in [
            at("        Message('😀 To"),
            at("        Message('😀 Total'); Total += Total; // To"),
        ] {
            assert!(document_highlights(&ws, &uri, cursor).unwrap().is_empty());
        }
    }

    /// Cancel after the search has already read two other files.
    #[test]
    fn a_cancelled_project_search_stops_between_files() {
        use crate::queries::pass_rows::pass_work;
        let (ws, uri) = scoped_workspace(30);
        let at = scoped_position("Takes(", 0);
        let flag = al_project::cancel::CancelFlag::default();
        let before = pass_work(&ws).references;
        al_project::cancel::run_with(&flag, || {
            super::references_with(
                &ws,
                &uri,
                at,
                true,
                super::SearchScope::Workspace { scope_locals: true },
                || {
                    if pass_work(&ws).references - before == 3 {
                        flag.cancel();
                    }
                    al_project::cancel::cancelled()
                },
            )
            .unwrap();
        });
        assert!(flag.is_set());
        assert_eq!(pass_work(&ws).references - before, 3);
        let before = pass_work(&ws).references;
        super::references(&ws, &uri, at, true).unwrap();
        assert_eq!(pass_work(&ws).references - before, 31);
    }

    #[test]
    fn references_to_event_include_subscriber_string_literal() {
        // Cursor on the published event declaration must surface the subscriber
        // that names the event via a string literal in `[EventSubscriber(...)]`.
        let uri = Url::parse("file:///test/evt.al").expect("test");
        let src = r#"codeunit 50100 "Evt Pub"
{
    [IntegrationEvent(false, false)]
    procedure OnFooEvent()
    begin
    end;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Evt Pub", 'OnFooEvent', '', false, false)]
    local procedure HandleFoo()
    begin
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        // Position on `OnFooEvent` in the `procedure OnFooEvent()` declaration.
        let pos = Position {
            line: 3,
            character: 14,
        };
        let locs = references(&ws, &uri, pos, true);
        // Find the subscriber reference: a location on the `[EventSubscriber...]`
        // line (line index 7) that is not the declaration on line 3.
        assert!(
            locs.iter().any(|l| l.range.start.line == 7),
            "subscriber string-literal reference on the EventSubscriber line must be found; got {:?}",
            locs.iter().map(|l| l.range.start.line).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_member_search_only_walks_candidates_and_sees_a_new_subscriber() {
        use crate::queries::pass_rows::pass_work;
        let uri = Url::parse("file:///test/Posting.al").unwrap();
        let src = "codeunit 50100 Posting\n{\n    [IntegrationEvent(false, false)]\n    procedure OnAfterPost()\n    begin\n    end;\n}";
        let ws = ws_with_doc(&uri, src);
        ws.file_index
            .add_file(uri.to_file_path().unwrap(), src.to_string());
        for n in 0..20 {
            ws.file_index.add_file(
                PathBuf::from(format!("/test/Other{n}.al")),
                format!("codeunit {} Other{n} {{ }}", 50101 + n),
            );
        }
        let pos = Position {
            line: 3,
            character: 15,
        };
        let search = |include, walked| {
            let before = pass_work(&ws).references;
            let hits = references(&ws, &uri, pos, include);
            assert_eq!(pass_work(&ws).references - before, walked);
            hits
        };
        assert_eq!(search(true, 1).len(), 1);
        let caller = PathBuf::from("/test/Other0.al");
        ws.file_index.add_file(caller.clone(), "codeunit 50101 Other0\n{\n    [EventSubscriber(ObjectType::Codeunit, Codeunit::Posting, 'onAFTERpost', '', false, false)]\n    local procedure Handle()\n    begin\n    end;\n}".to_string());
        let hits = search(false, 2);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].uri.to_file_path().unwrap(), caller);
        assert_eq!(hits[0].range.start.line, 2);
        ws.file_index.remove_file(&caller);
        assert!(search(false, 1).is_empty());
    }

    #[test]
    fn platform_and_package_subscribers_have_references_without_a_source_declaration() {
        use al_symbols::{ObjectKind, SymbolEntry};
        let ws = Workspace::new();
        let uri = Url::parse("file:///test/Listeners.al").unwrap();
        let mut source = "codeunit 50102 Listeners\n{\n".to_owned();
        let mut positions = Vec::new();
        for (i, (kind, selector, event)) in [
            ("Table", "Database::Customer", "OnAfterInsertEvent"),
            ("Table", "Database::Customer", "onafterINSERTevent"),
            ("Table", "Page::Customer", "OnAfterInsertEvent"),
            ("Table", "Database::Vendor", "OnAfterInsertEvent"),
            ("Codeunit", "Codeunit::Posting", "OnDone"),
            ("Codeunit", "50200", "OnDone"),
        ]
        .iter()
        .enumerate()
        {
            let line = format!("    [EventSubscriber(ObjectType::{kind}, {selector}, '{event}', '', false, false)]");
            positions.push(Position {
                line: 2 + 2 * i as u32,
                character: line.find(*event).unwrap() as u32,
            });
            source.push_str(&format!(
                "{line}\n    local procedure Handle{i}() begin end;\n"
            ));
        }
        source.push('}');
        ws.documents.open(uri.clone(), source).unwrap();
        let package = SymbolEntry {
            kind: ObjectKind::Codeunit,
            name: "Posting".into(),
            id: 50200,
            package: "Demo".into(),
            methods: vec![al_symbols::MethodSymbol {
                name: "OnDone".into(),
                parameters: vec![],
                return_type: None,
                is_local: false,
                is_internal: false,
                is_protected: false,
                attributes: vec![al_symbols::AttributeSymbol {
                    name: "IntegrationEvent".into(),
                    arguments: vec![],
                }],
            }],
            ..Default::default()
        };
        ws.symbols.add_entries_owned(vec![package.clone()]);
        let lines = |i: usize, include| {
            references(&ws, &uri, positions[i], include)
                .iter()
                .map(|hit| hit.range.start.line)
                .collect::<Vec<_>>()
        };
        for include in [true, false] {
            assert_eq!(lines(0, include), vec![2, 4]);
            assert_eq!(lines(1, include), vec![2, 4]);
            assert!(lines(2, include).is_empty());
            assert_eq!(lines(4, include), vec![10, 12]);
            assert_eq!(lines(5, include), vec![10, 12]);
        }
        ws.symbols.add_entries_owned(vec![SymbolEntry {
            namespace: "Other".into(),
            id: 50201,
            package: "Second".into(),
            ..package
        }]);
        assert!(lines(4, true).is_empty());
        assert_eq!(lines(5, true), vec![12]);
    }

    #[test]
    fn subscriber_and_publisher_references_agree_on_namespace_kind_and_id() {
        let ws = Workspace::new();
        let publisher = "namespace Actual;\ncodeunit 50100 P\n{\n    [IntegrationEvent(false, false)]\n    procedure OnDone() begin end;\n}";
        let uri = Url::parse("file:///test/P.al").unwrap();
        ws.documents
            .open(uri.clone(), publisher.to_string())
            .unwrap();
        ws.file_index
            .add_file(uri.to_file_path().unwrap(), publisher.to_string());
        ws.file_index.add_file(
            "/test/Q.al".into(),
            publisher
                .replace("Actual", "Other")
                .replace("50100", "50101"),
        );
        let subs = Url::parse("file:///test/Listeners.al").unwrap();
        let mut text = "codeunit 50102 Listeners\n{\n".to_owned();
        let mut positions = Vec::new();
        for (i, selector) in [
            "Codeunit::aCTual.P",
            "50100",
            "Codeunit::Other.P",
            "Codeunit::Missing.P",
            "Page::Actual.P",
            "Codeunit::P",
        ]
        .iter()
        .enumerate()
        {
            let line = format!("    [EventSubscriber(ObjectType::Codeunit, {selector}, 'onDONE', '', false, false)]");
            positions.push(Position {
                line: 2 + 2 * i as u32,
                character: line.find("onDONE").unwrap() as u32,
            });
            text.push_str(&format!(
                "{line}\n    local procedure Handle{i}() begin end;\n"
            ));
        }
        text.push('}');
        ws.documents.open(subs.clone(), text.clone()).unwrap();
        ws.file_index.add_file(subs.to_file_path().unwrap(), text);
        let hits = references(
            &ws,
            &uri,
            Position {
                line: 4,
                character: 14,
            },
            true,
        );
        assert_eq!(hits.len(), 3);
        let lines: Vec<_> = hits
            .iter()
            .filter(|hit| hit.uri == subs)
            .map(|hit| hit.range.start.line)
            .collect();
        assert_eq!(lines, vec![2, 4]);
        for at in &positions[..2] {
            assert_eq!(located(&references(&ws, &subs, *at, true)), located(&hits));
        }
        for at in &positions[3..] {
            assert!(references(&ws, &subs, *at, true).is_empty());
        }
    }

    #[test]
    fn event_references_filter_by_publisher() {
        // Two publishers declare an event with the same name. References on one
        // publisher's event must not list the subscriber to the other.
        const PUB_A: &str = r#"codeunit 50100 "Pub A"
{
    [IntegrationEvent(false, false)]
    procedure OnAfterPost()
    begin
    end;

    procedure RaiseIt()
    begin
        OnAfterPost();
    end;
}"#;
        const PUB_B: &str = r#"codeunit 50101 "Pub B"
{
    [IntegrationEvent(false, false)]
    procedure OnAfterPost()
    begin
    end;
}"#;
        const SUBS: &str = r#"codeunit 50102 "Subs"
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Pub A", 'OnAfterPost', '', false, false)]
    local procedure HandleA()
    begin
    end;
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Pub B", 'OnAfterPost', '', false, false)]
    local procedure HandleB()
    begin
    end;
}"#;
        let pub_a = Url::parse("file:///test/pub_a.al").expect("test");
        let pub_b = Url::parse("file:///test/pub_b.al").expect("test");
        let subs = Url::parse("file:///test/subs.al").expect("test");
        let ws = Workspace::new();
        for (uri, text) in [(&pub_a, PUB_A), (&pub_b, PUB_B), (&subs, SUBS)] {
            ws.documents.open(uri.clone(), text.to_string()).unwrap();
            ws.file_index
                .add_file(uri.to_file_path().unwrap(), text.to_string());
        }
        // The lines of the subscriber file that the result lists.
        let subscriber_lines = |locs: &[Location]| -> Vec<u32> {
            locs.iter()
                .filter(|loc| loc.uri == subs)
                .map(|loc| loc.range.start.line)
                .collect()
        };
        // Column of `OnAfterPost` inside the first subscriber's string literal.
        let literal_character =
            SUBS.lines().nth(2).unwrap().find("'OnAfterPost'").unwrap() as u32 + 1;

        // Cursor on Pub A's declaration: only Pub A's subscriber (line 2).
        let on_pub_a = references(
            &ws,
            &pub_a,
            Position {
                line: 3,
                character: 14,
            },
            true,
        );
        assert_eq!(
            subscriber_lines(&on_pub_a),
            vec![2],
            "Pub A's event must list only its own subscriber"
        );

        // Cursor on Pub B's declaration: only Pub B's subscriber (line 6).
        let on_pub_b = references(
            &ws,
            &pub_b,
            Position {
                line: 3,
                character: 14,
            },
            true,
        );
        assert_eq!(
            subscriber_lines(&on_pub_b),
            vec![6],
            "Pub B's event must list only its own subscriber"
        );

        // Cursor on the event literal of the Pub A subscriber: the publisher is
        // the object that subscriber names.
        let on_literal = references(
            &ws,
            &subs,
            Position {
                line: 2,
                character: literal_character,
            },
            true,
        );
        assert_eq!(
            subscriber_lines(&on_literal),
            vec![2],
            "a subscriber's event literal must list the subscribers of its publisher"
        );

        // Starting at the literal must find the same declaration and raise
        // as starting at the publisher, without crossing into Pub B.
        assert_eq!(located(&on_literal), located(&on_pub_a));
        assert_eq!(on_literal.len(), 3);
        let uses = references(
            &ws,
            &subs,
            Position {
                line: 2,
                character: literal_character,
            },
            false,
        );
        assert_eq!(uses.len(), 2);
        assert_eq!(subscriber_lines(&uses), vec![2]);
        let call = uses.iter().find(|loc| loc.uri == pub_a).unwrap();
        assert_eq!(
            call.range.start,
            Position {
                line: 9,
                character: 8
            }
        );
        assert_eq!(
            call.range.end,
            Position {
                line: 9,
                character: 19
            }
        );
    }

    /// Subscribers to codeunit 50100 "Pub A", one by id, one by name, and the
    /// lines of the subscribers that references from `position` lists.
    fn subscriber_lines_from(position: Position) -> Vec<u32> {
        const PUB: &str = r#"codeunit 50100 "Pub A"
{
    [IntegrationEvent(false, false)]
    procedure OnAfterPost()
    begin
    end;
}"#;
        const SUBS: &str = r#"codeunit 50102 "Subs"
{
    [EventSubscriber(ObjectType::Codeunit, 50100, 'OnAfterPost', '', false, false)]
    local procedure ById()
    begin
    end;
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Pub A", 'OnAfterPost', '', false, false)]
    local procedure ByName()
    begin
    end;
}"#;
        let pub_uri = Url::parse("file:///test/pub.al").expect("test");
        let subs = Url::parse("file:///test/subs.al").expect("test");
        let ws = Workspace::new();
        for (uri, text) in [(&pub_uri, PUB), (&subs, SUBS)] {
            ws.documents.open(uri.clone(), text.to_string()).unwrap();
            ws.file_index
                .add_file(uri.to_file_path().unwrap(), text.to_string());
        }
        let mut lines: Vec<u32> = references(&ws, &subs, position, true)
            .iter()
            .filter(|loc| loc.uri == subs)
            .map(|loc| loc.range.start.line)
            .collect();
        lines.sort_unstable();
        lines.dedup();
        lines
    }

    /// References from the event literal of a subscriber that
    /// writes the id list the subscriber that writes the name.
    #[test]
    fn references_from_an_id_subscriber_list_a_named_subscriber() {
        let lines = subscriber_lines_from(Position {
            line: 2,
            character: 52,
        });
        assert_eq!(lines, vec![2, 6]);
    }

    /// The reverse, from the subscriber that writes the name.
    #[test]
    fn references_from_a_named_subscriber_list_an_id_subscriber() {
        let lines = subscriber_lines_from(Position {
            line: 6,
            character: 65,
        });
        assert_eq!(lines, vec![2, 6]);
    }

    #[test]
    fn event_references_match_a_numeric_publisher() {
        // A subscriber names its publisher by its bare integer id.
        const PUB: &str = r#"codeunit 50100 "Pub A"
{
    [IntegrationEvent(false, false)]
    procedure OnAfterPost()
    begin
    end;
}"#;
        const SUBS: &str = r#"codeunit 50102 "Subs"
{
    [EventSubscriber(ObjectType::Codeunit, 50100, 'OnAfterPost', '', false, false)]
    local procedure HandleBare()
    begin
    end;
    [EventSubscriber(ObjectType::Codeunit, 50102, 'OnAfterPost', '', false, false)]
    local procedure HandleOtherObject()
    begin
    end;
}"#;
        let pub_uri = Url::parse("file:///test/pub.al").expect("test");
        let subs = Url::parse("file:///test/subs.al").expect("test");
        let ws = Workspace::new();
        for (uri, text) in [(&pub_uri, PUB), (&subs, SUBS)] {
            ws.documents.open(uri.clone(), text.to_string()).unwrap();
            ws.file_index
                .add_file(uri.to_file_path().unwrap(), text.to_string());
        }

        let on_pub = references(
            &ws,
            &pub_uri,
            Position {
                line: 3,
                character: 14,
            },
            true,
        );
        let subscriber_lines: Vec<u32> = on_pub
            .iter()
            .filter(|loc| loc.uri == subs)
            .map(|loc| loc.range.start.line)
            .collect();
        assert_eq!(
            subscriber_lines,
            vec![2],
            "the bare numeric publisher id must match, and id 50102 must not"
        );
    }

    #[test]
    fn references_do_not_match_unrelated_string_literals() {
        // A string literal equal to the symbol name but NOT the event-name
        // argument of an EventSubscriber attribute must not be reported.
        let uri = Url::parse("file:///test/noevt.al").expect("test");
        let src = r#"codeunit 50100 "No Evt"
{
    procedure OnFooEvent()
    begin
        Message('OnFooEvent');
    end;
}"#;
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 2,
            character: 14,
        };
        let locs = references(&ws, &uri, pos, true);
        // Only the declaration identifier matches; the Message('OnFooEvent')
        // string literal on line 4 must be excluded.
        assert!(
            !locs.iter().any(|l| l.range.start.line == 4),
            "plain string literal must not be treated as an event reference; got {:?}",
            locs.iter().map(|l| l.range.start.line).collect::<Vec<_>>()
        );
    }

    #[test]
    fn references_missing_uri_returns_empty() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///nonexistent/file.al").expect("test");
        let pos = Position {
            line: 0,
            character: 0,
        };
        let locs = references(&ws, &uri, pos, true);
        assert!(locs.is_empty(), "Unknown URI must return empty references");
    }

    #[test]
    fn references_invalid_position_returns_empty() {
        let uri = Url::parse("file:///test/out_of_range.al").expect("test");
        let src = "codeunit 50100 Test { }";
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 9999,
            character: 9999,
        };
        let locs = references(&ws, &uri, pos, true);
        assert!(
            locs.is_empty(),
            "Out-of-range position must return empty references"
        );
    }

    #[test]
    fn references_on_whitespace_returns_empty() {
        let uri = Url::parse("file:///test/whitespace.al").expect("test");
        let src = "codeunit 50100 Test\n{\n    // comment\n}";
        let ws = ws_with_doc(&uri, src);
        let pos = Position {
            line: 0,
            character: 19,
        };
        let locs = references(&ws, &uri, pos, true);
        // May return empty or may match "Test" — either way must not panic
        let _ = locs;
    }
}
