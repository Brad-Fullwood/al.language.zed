//! Move a page field's ToolTip to the field it displays. Both edits
//! must be valid in the same snapshots used to locate the two properties.

use al_symbols::{source_availability::is_workspace_package, ObjectKind};
use al_syntax::{binding::section_source, IdentifierText};
use al_workspace::Workspace;
use std::path::PathBuf;
use tree_sitter::{Node, Tree};
use url::Url;

use super::sections::{
    argument, insert_property, property_name, remove_property, section_is, single_value,
};
use super::{
    ActionScope, ActionTargets, CodeActionEntry, CodeActionKind, EditInput, TextEdit, WorkspaceEdit,
};

pub(super) fn move_to_table(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    tree: &Tree,
    scope: ActionScope<'_>,
    targets: &mut ActionTargets,
) -> Option<CodeActionEntry> {
    let property = scope.property?;
    if !property_name(property, text)?.eq_ignore_ascii_case("ToolTip") {
        return None;
    }
    let page = scope.object?;
    let control = scope.section?;
    if page.child_by_field_name("kind")?.kind() != "kw_page"
        || !section_is(control, text, "field")
        || control.has_error()
        || control.child_by_field_name("body") != property.parent()
        || !matches!(
            property.child_by_field_name("value")?.kind(),
            "string" | "verbatim_string"
        )
        || !only_tooltip(property.parent()?, text, Some(property))
    {
        return None;
    }
    let source = section_source(control, text.as_bytes())?;
    let field = al_syntax::node_text_clean(source.member, text.as_bytes())?;
    if let Some(receiver) = source.receiver {
        if !receiver
            .utf8_text(text.as_bytes())
            .ok()?
            .eq_ignore_ascii_case("Rec")
        {
            return None;
        }
    } else {
        // With NoImplicitWith the unqualified name can be a page variable.
        let at = al_syntax::ts_range_to_syntax(&source.member.range(), text.as_bytes()).start;
        if al_syntax::TypeResolver::new(tree, text)
            .resolve_type(&field, at)
            .is_some()
        {
            return None;
        }
    }

    let table = source_table(page, text)?;
    let label = property.utf8_text(text.as_bytes()).ok()?;
    // insert_property reindents label modifiers. Inside a verbatim string
    // that would change the value, so format only the first line and
    // splice the untouched continuation before the generated suffix.
    let mut cursor = property.walk();
    let verbatim = property
        .children_by_field_name("value", &mut cursor)
        .any(|n| n.kind() == "verbatim_string" && n.start_position().row != n.end_position().row);
    let first = if verbatim {
        label.split(['\r', '\n']).next()?
    } else {
        label
    };
    let (target, mut insert, candidates) =
        table_edit(workspace, uri, text, tree, table, &field, first)?;
    if verbatim {
        let end = insert.new_text.find(first)? + first.len();
        insert.new_text.insert_str(end, &label[first.len()..]);
    }
    // The target can belong to an older dependency in the same workspace.
    if target != *uri
        && workspace
            .file_index
            .runtime_for(&target.to_file_path().ok()?)
            .is_some_and(|v| v < (13, 0))
    {
        return None;
    }
    let mut remove = remove_property(text, property);
    // Only this assignment is moving. When it ends an inline sequence,
    // remove its leading separator without leaving trailing whitespace.
    if remove.range.start.character > 0
        && text[property.end_byte()..]
            .split('\n')
            .next()?
            .trim()
            .is_empty()
    {
        let prefix =
            &text[property.start_byte() - property.start_position().column..property.start_byte()];
        remove.range.start.character -=
            (prefix.len() - prefix.trim_end_matches([' ', '\t']).len()) as u32;
    }
    let changes = if target == *uri {
        vec![(uri.clone(), vec![remove, insert])]
    } else {
        vec![(uri.clone(), vec![remove]), (target, vec![insert])]
    };
    targets.tooltip = Some(candidates);
    Some(CodeActionEntry {
        title: format!("Move ToolTip to table field '{field}'"),
        kind: CodeActionKind::Refactor,
        edit: Some(WorkspaceEdit { changes }),
        is_preferred: false,
    })
}

fn conditional(node: Node<'_>, text: &str) -> bool {
    node.kind() == "inactive_code"
        || (node.kind() == "directive"
            && node.utf8_text(text.as_bytes()).is_ok_and(|s| {
                s.trim_start_matches('#')
                    .split_whitespace()
                    .next()
                    .is_some_and(|word| word.eq_ignore_ascii_case("if"))
            }))
}

/// Reject translated alternatives and branches containing a different
/// assignment. The source may contain exactly the selected property.
fn only_tooltip(body: Node<'_>, text: &str, allowed: Option<Node<'_>>) -> bool {
    let mut cursor = body.walk();
    let conflict = body.named_children(&mut cursor).any(|n| {
        conditional(n, text)
            || (Some(n) != allowed
                && n.kind() == "property_assignment"
                && property_name(n, text).is_some_and(|name| {
                    name.eq_ignore_ascii_case("ToolTip") || name.eq_ignore_ascii_case("ToolTipML")
                }))
    });
    !conflict
}

fn source_table<'a>(page: Node<'_>, text: &'a str) -> Option<&'a str> {
    let body = page.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let mut table = None;
    for child in body.named_children(&mut cursor) {
        if conditional(child, text) {
            return None;
        }
        if child.kind() == "property_assignment"
            && property_name(child, text)?.eq_ignore_ascii_case("SourceTable")
        {
            if table.is_some() || child.has_error() {
                return None;
            }
            table = Some(single_value(child, text)?);
        }
    }
    table
}

fn namespace_of<'a>(root: Node<'_>, text: &'a str) -> Option<&'a str> {
    let mut cursor = root.walk();
    for n in root.named_children(&mut cursor) {
        if n.kind() == "namespace_or_using_declaration"
            && n.child_by_field_name("keyword")?
                .utf8_text(text.as_bytes())
                .ok()?
                .eq_ignore_ascii_case("namespace")
        {
            return property_name(n, text);
        }
    }
    Some("")
}

// A move also depends on files it does not edit. Checking individual
// snapshots alone misses a newly indexed table or extension.
pub(super) struct Candidates {
    name: String,
    id: Option<i64>,
    tables: Vec<PathBuf>,
    namespace_tables: Option<Vec<PathBuf>>,
    extensions: Vec<PathBuf>,
    package_revision: u64,
    pub(super) inputs: Vec<(Url, EditInput)>,
}

impl Candidates {
    pub(super) fn is_current(&self, workspace: &Workspace) -> bool {
        self.package_revision == workspace.package_revision()
            && self.tables == table_paths(workspace, &self.name, self.id)
            && self
                .namespace_tables
                .as_ref()
                .is_none_or(|paths| *paths == table_paths(workspace, &self.name, None))
            && self.extensions == extension_paths(workspace, &self.name)
    }
}

fn table_paths(workspace: &Workspace, name: &str, id: Option<i64>) -> Vec<PathBuf> {
    let mut paths = if let Some(id) = id {
        workspace
            .file_index
            .object_infos
            .iter()
            .filter(|entry| {
                entry
                    .value()
                    .iter()
                    .any(|info| info.id == Some(id) && info.kind.eq_ignore_ascii_case("table"))
            })
            .map(|entry| entry.key().clone())
            .collect()
    } else {
        // The name index spans every object kind, including pages.
        workspace
            .file_index
            .object_paths(name)
            .into_iter()
            .filter(|path| {
                workspace
                    .file_index
                    .object_info_named(path, name, Some("table"))
                    .is_some()
            })
            .collect::<Vec<_>>()
    };
    paths.sort_unstable();
    paths.dedup();
    paths
}

fn extension_paths(workspace: &Workspace, name: &str) -> Vec<PathBuf> {
    // extensions_of returns locations ordered by file and byte offset.
    let mut paths: Vec<_> = workspace
        .file_index
        .extensions_of(name, "tableextension")
        .into_iter()
        .map(|e| e.path)
        .collect();
    paths.dedup();
    paths
}

// The index identifies candidate files only. Never reuse an indexed
// object range after the user has edited its document.
fn visit_candidates(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    tree: &Tree,
    candidates: &[PathBuf],
    inputs: &mut Vec<(Url, EditInput)>,
    mut inspect: impl FnMut(&Url, &str, Node<'_>) -> Option<()>,
) -> Option<()> {
    let current = uri.to_file_path().ok()?;
    inspect(uri, text, tree.root_node())?;
    for path in candidates {
        if path == &current || al_workspace::is_virtual_package_file(path) {
            continue;
        }
        let url = Url::from_file_path(path).ok()?;
        if let Some((doc, tree)) = al_source::parsing::get_or_parse(&workspace.documents, &url) {
            inspect(&url, &doc, tree.root_node())?;
            inputs.push((url, EditInput::Buffer(doc)));
        } else {
            let pair = workspace.file_index.cached_parse_entry(path)?;
            inspect(&url, &pair.0, pair.1.root_node())?;
            inputs.push((url, EditInput::Disk(pair)));
        }
    }
    Some(())
}

/// Navigation can use a preferred match. A refactor must prove there is
/// only one owner, and use live ranges when that owner has unsaved edits.
fn table_edit(
    workspace: &Workspace,
    uri: &Url,
    text: &str,
    tree: &Tree,
    table: &str,
    field: &str,
    label: &str,
) -> Option<(Url, TextEdit, Candidates)> {
    let current = uri.to_file_path().ok()?;
    if al_workspace::is_virtual_package_file(&current) {
        return None;
    }
    let short = al_syntax::name_without_namespace(table);
    let namespace = table.strip_suffix(short)?.strip_suffix('.');
    let name = short.unquote_identifier();
    let id = table.parse::<i64>().ok();
    let package_revision = workspace.package_revision();
    let tables = table_paths(workspace, &name, id);
    let mut inputs = Vec::new();
    // Resolve the base separately: its fields can be split across many
    // extension files, but two matching base tables are always ambiguous.
    let mut base = None;
    let mut target = None;
    visit_candidates(
        workspace,
        uri,
        text,
        tree,
        &tables,
        &mut inputs,
        |url, doc, root| {
            let ns = namespace_of(root, doc)?;
            if namespace.is_some_and(|wanted| !wanted.is_identifier(ns)) {
                return Some(());
            }
            let mut cursor = root.walk();
            for object in root.named_children(&mut cursor).filter(|n| {
                n.child_by_field_name("kind")
                    .is_some_and(|kind| kind.kind() == "kw_table")
            }) {
                let declared = al_syntax::binding::table_name(object, doc.as_bytes())?;
                let matched = if let Some(id) = id {
                    object
                        .child_by_field_name("id")?
                        .utf8_text(doc.as_bytes())
                        .ok()?
                        .parse::<i64>()
                        .ok()
                        == Some(id)
                } else {
                    declared.is_identifier(&name)
                };
                if matched {
                    if base.is_some() {
                        return None;
                    }
                    base = Some((declared, ns.to_owned()));
                    if let Some(edit) = insert_in_field(object, doc, field, label)? {
                        target = Some((url.clone(), edit));
                    }
                }
            }
            Some(())
        },
    )?;

    // A package can supply the base, never the writable field.
    let packages = if let Some(id) = id {
        workspace
            .symbols
            .get_by_id(ObjectKind::Table, id.try_into().ok()?)
    } else {
        workspace.symbols.get_by_name(&name)
    };
    for entry in packages.iter().filter(|entry| {
        entry.kind == ObjectKind::Table
            && !is_workspace_package(&entry.package)
            && namespace.is_none_or(|ns| ns.is_identifier(&entry.namespace))
    }) {
        if base.is_some() || entry.fields.iter().any(|f| f.name.is_identifier(field)) {
            return None;
        }
        base = Some((entry.name.clone(), entry.namespace.clone()));
    }
    let (name, ns) = base?;
    if workspace
        .symbols
        .get_extensions_of(&name)
        .iter()
        .any(|entry| {
            entry.kind == ObjectKind::TableExtension
                && !is_workspace_package(&entry.package)
                && entry.fields.iter().any(|f| f.name.is_identifier(field))
        })
    {
        return None;
    }
    let extensions = extension_paths(workspace, &name);
    let mut namespace_tables = None;
    let mut namespace_inputs = Vec::new();
    visit_candidates(
        workspace,
        uri,
        text,
        tree,
        &extensions,
        &mut inputs,
        |url, doc, root| {
            let mut cursor = root.walk();
            for object in root.named_children(&mut cursor).filter(|n| {
                n.child_by_field_name("kind")
                    .is_some_and(|kind| kind.kind() == "kw_tableextension")
            }) {
                let extends = al_syntax::extension_target(object, doc.as_bytes())?;
                if !extends.name.unquote_identifier().is_identifier(&name)
                    || (!extends.namespace.is_empty() && !extends.namespace.is_identifier(&ns))
                {
                    continue;
                }
                // Resolve imports before inspecting properties. A ToolTip
                // on another namespace's namesake is not a conflict.
                let mut unresolved = false;
                if extends.namespace.is_empty() && (namespace.is_some() || id.is_some()) {
                    // The page can bind by ID while the extension binds by
                    // name. Renaming a competing table or its namespace can
                    // redirect the extension without changing either file.
                    if id.is_some() && namespace_tables.is_none() {
                        let paths = table_paths(workspace, &name, None);
                        let additional: Vec<_> = paths
                            .iter()
                            .filter(|path| tables.binary_search(path).is_err())
                            .cloned()
                            .collect();
                        visit_candidates(
                            workspace,
                            uri,
                            text,
                            tree,
                            &additional,
                            &mut namespace_inputs,
                            |_, _, _| Some(()),
                        )?;
                        namespace_tables = Some(paths);
                    }
                    let symbols = al_syntax::extract_document_symbols_under(root, doc);
                    let visible = crate::resolution::workspace_objects::object_namespace(
                        workspace, &symbols, &name, "record",
                    );
                    if visible.is_some_and(|other| !other.is_identifier(&ns)) {
                        continue;
                    }
                    unresolved = visible.is_none() && !ns.is_empty();
                }
                let Some(edit) = insert_in_field(object, doc, field, label)? else {
                    continue;
                };
                if unresolved || target.is_some() {
                    return None;
                }
                target = Some((url.clone(), edit));
            }
            Some(())
        },
    )?;
    let (url, edit) = target?;
    inputs.extend(namespace_inputs);
    Some((
        url,
        edit,
        Candidates {
            name,
            id,
            tables,
            namespace_tables,
            extensions,
            package_revision,
            inputs,
        },
    ))
}

// Outer None vetoes the entire move. Some(None) means another part
// of the composed table may own this field.
fn insert_in_field(
    table: Node<'_>,
    text: &str,
    field: &str,
    label: &str,
) -> Option<Option<TextEdit>> {
    let body = table.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let mut target = None;
    for group in body
        .named_children(&mut cursor)
        .filter(|n| section_is(*n, text, "fields"))
    {
        let fields = group.child_by_field_name("body")?;
        let mut fields_cursor = fields.walk();
        for child in fields.named_children(&mut fields_cursor) {
            if conditional(child, text) {
                return None;
            }
            if section_is(child, text, "modify")
                && argument(child, text, 0)?.is_identifier(field)
                && (child.has_error()
                    || !only_tooltip(child.child_by_field_name("body")?, text, None))
            {
                return None;
            }
            if !section_is(child, text, "field") || !argument(child, text, 1)?.is_identifier(field)
            {
                continue;
            }
            let block = child.child_by_field_name("body")?;
            if target.is_some() || child.has_error() || !only_tooltip(block, text, None) {
                return None;
            }
            target = Some(insert_property(text, block, label)?);
        }
    }
    Some(target)
}

#[cfg(test)]
mod tests {
    use super::super::{source_actions, test_support::open_doc, Range};
    use super::*;

    const PAGE_WITH_TOOLTIP: &str = r#"page 50100 "My Page"
{
    SourceTable = "My Table";

    layout
    {
        area(Content)
        {
            field(Name; Rec.Name)
            {
                ApplicationArea = All;
                ToolTip = 'Specifies the name.';
            }
        }
    }
    actions
    {
        area(Processing)
        {
            action(DoIt)
            {
                ApplicationArea = All;
                ToolTip = 'Runs the thing.';
            }
        }
    }
}
"#;

    const TABLE_WITHOUT_TOOLTIP: &str = r#"table 50100 "My Table"
{
    fields
    {
        field(1; Name; Text[100])
        {
            DataClassification = CustomerContent;
        }
    }
}
"#;

    fn add_indexed(ws: &Workspace, uri: &Url, code: &str) {
        open_doc(ws, uri, code);
        ws.file_index
            .add_file(uri.to_file_path().unwrap(), code.to_string());
    }

    fn selection(text: &str, needle: &str) -> Range {
        let prefix = &text[..text.find(needle).unwrap()];
        let pos = super::super::Position {
            line: prefix.matches('\n').count() as u32,
            character: prefix.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
        };
        Range {
            start: pos,
            end: pos,
        }
    }

    fn tooltip_at(ws: &Workspace, uri: &Url, text: &str, needle: &str) -> Option<CodeActionEntry> {
        source_actions(ws, uri, selection(text, needle))
            .into_iter()
            .find(|entry| entry.title.starts_with("Move ToolTip"))
    }

    #[test]
    fn tooltip_on_page_field_is_moved_into_the_table_field() {
        let ws = Workspace::new();
        let page_uri = Url::parse("file:///test/MyPage.al").unwrap();
        let table_uri = Url::parse("file:///test/MyTable.al").unwrap();
        add_indexed(&ws, &page_uri, PAGE_WITH_TOOLTIP);
        add_indexed(&ws, &table_uri, TABLE_WITHOUT_TOOLTIP);

        let action = tooltip_at(&ws, &page_uri, PAGE_WITH_TOOLTIP, "ToolTip")
            .expect("should offer move-tooltip on a page field");
        let edit = action.edit.as_ref().expect("has edit");
        assert_eq!(
            edit.changes.len(),
            2,
            "must edit both the page and the table: {:?}",
            edit.changes
        );

        // Each change list is applied to the source of its own URI and every
        // result is re-parsed.
        let updated = super::super::test_support::assert_action_applies_cleanly_to(
            &[
                (&page_uri, PAGE_WITH_TOOLTIP),
                (&table_uri, TABLE_WITHOUT_TOOLTIP),
            ],
            &action,
            "move tooltip",
        );

        assert!(
            !updated[&page_uri].contains("Specifies the name."),
            "page tooltip removed: {}",
            updated[&page_uri]
        );
        assert!(
            updated[&table_uri].contains("ToolTip = 'Specifies the name.';"),
            "tooltip must land in the table field: {}",
            updated[&table_uri]
        );
    }

    /// The client applies the returned edit to its *buffer*. Computing the
    /// table-side line from the indexed on-disk snapshot puts the tooltip
    /// wherever that field used to be.
    #[test]
    fn tooltip_insert_targets_the_open_buffer_not_the_on_disk_snapshot() {
        let ws = Workspace::new();
        let page_uri = Url::parse("file:///test/MyPage.al").unwrap();
        let table_uri = Url::parse("file:///test/MyTable.al").unwrap();
        add_indexed(&ws, &page_uri, PAGE_WITH_TOOLTIP);

        // On disk the table has the field at line 4. The open buffer has three
        // unsaved lines above it, so the field is at line 7.
        ws.file_index.add_file(
            table_uri.to_file_path().unwrap(),
            TABLE_WITHOUT_TOOLTIP.to_string(),
        );
        let edited_table = format!("// unsaved\n// unsaved\n// unsaved\n{TABLE_WITHOUT_TOOLTIP}");
        open_doc(&ws, &table_uri, &edited_table);

        let action = tooltip_at(&ws, &page_uri, PAGE_WITH_TOOLTIP, "ToolTip")
            .expect("should offer move-tooltip on a page field");
        let table_edits = action
            .edit
            .as_ref()
            .expect("has edit")
            .changes
            .iter()
            .find(|(u, _)| u == &table_uri)
            .map(|(_, e)| e.clone())
            .expect("table edit");

        let updated = super::super::test_support::apply_text_edits(&edited_table, &table_edits);
        assert!(
            updated.contains(
                "        field(1; Name; Text[100])\n        {\n            ToolTip = 'Specifies the name.';"
            ),
            "tooltip must land inside the field block of the open buffer:\n{updated}"
        );
        assert!(
            !al_syntax::AlParser::parse_quick(&updated)
                .tree
                .root_node()
                .has_error(),
            "buffer must still parse after the move:\n{updated}"
        );
    }

    /// Never offer an action that would only delete the tooltip.
    #[test]
    fn tooltip_not_offered_when_table_is_not_resolvable() {
        let ws = Workspace::new();
        let page_uri = Url::parse("file:///test/MyPage.al").unwrap();
        add_indexed(&ws, &page_uri, PAGE_WITH_TOOLTIP);

        assert!(
            tooltip_at(&ws, &page_uri, PAGE_WITH_TOOLTIP, "ToolTip").is_none(),
            "no table in the workspace must suppress the action instead of deleting text"
        );
    }

    /// The backward `field(` scan matched any earlier field line, so a ToolTip
    /// inside a page *action* wrongly received the move-to-table action.
    #[test]
    fn tooltip_inside_page_action_is_not_offered() {
        let ws = Workspace::new();
        let page_uri = Url::parse("file:///test/MyPage.al").unwrap();
        let table_uri = Url::parse("file:///test/MyTable.al").unwrap();
        add_indexed(&ws, &page_uri, PAGE_WITH_TOOLTIP);
        add_indexed(&ws, &table_uri, TABLE_WITHOUT_TOOLTIP);

        assert!(
            tooltip_at(&ws, &page_uri, PAGE_WITH_TOOLTIP, "ToolTip = 'Runs").is_none(),
            "a ToolTip inside an action block must not be offered the move-to-table action"
        );
    }

    #[test]
    fn tooltip_not_offered_when_table_field_already_has_one() {
        let ws = Workspace::new();
        let page_uri = Url::parse("file:///test/MyPage.al").unwrap();
        let table_uri = Url::parse("file:///test/MyTable.al").unwrap();
        let table = r#"table 50100 "My Table"
{
    fields
    {
        field(1; Name; Text[100])
        {
            ToolTip = 'Already documented.';
        }
    }
}
"#;
        add_indexed(&ws, &page_uri, PAGE_WITH_TOOLTIP);
        add_indexed(&ws, &table_uri, table);

        assert!(tooltip_at(&ws, &page_uri, PAGE_WITH_TOOLTIP, "ToolTip").is_none());
    }

    #[test]
    fn tooltip_not_offered_outside_page_field() {
        let ws = Workspace::new();
        let al_code = r#"table 50100 "My Table"
{
    fields
    {
        field(1; Name; Text[100])
        {
            ToolTip = 'Specifies the name.';
        }
    }
}
"#;
        let uri = Url::parse("file:///test/MyTable.al").unwrap();
        open_doc(&ws, &uri, al_code);

        let range = Range {
            start: super::super::Position {
                line: 6,
                character: 12,
            },
            end: super::super::Position {
                line: 6,
                character: 12,
            },
        };

        let actions = source_actions(&ws, &uri, range);
        let tt_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                a.title.to_lowercase().contains("tooltip")
                    && a.title.to_lowercase().contains("table")
            })
            .collect();

        assert!(
            tt_actions.is_empty(),
            "Should NOT offer move-to-table action inside a table object"
        );
    }

    #[test]
    fn inline_properties_and_a_trailing_comment_stay_on_the_page() {
        let ws = Workspace::new();
        let page_uri = Url::parse("file:///project/Page.al").unwrap();
        let table_uri = Url::parse("file:///project/Table.al").unwrap();
        let page=PAGE_WITH_TOOLTIP
            .replace("Name; Rec.Name",r#""Shown; Name"; Rec . /*field*/ "Name; Code""#)
            .replace("ToolTip = 'Specifies the name.';","Editable = false; ToolTip = 'Bob''s 📦; name.',\n                    Comment = 'Customer name'; ShowMandatory = true; // retain")
            .replace('\n',"\r\n");
        let table = r#"table 50100 "My Table" { fields { field(1; "Name; Code"; Text[100]) { Caption = 'Name'; } } }"#;
        add_indexed(&ws, &page_uri, &page);
        ws.file_index
            .add_file(table_uri.to_file_path().unwrap(), table.to_string());
        let action = tooltip_at(&ws, &page_uri, &page, "Comment =")
            .expect("a label modifier belongs to its ToolTip");
        assert_eq!(action.title, "Move ToolTip to table field 'Name; Code'");
        let updated = super::super::test_support::assert_action_applies_cleanly_to(
            &[(&page_uri, &page), (&table_uri, table)],
            &action,
            "inline label",
        );
        assert_eq!(
            updated[&page_uri],
            page.replace(
                "ToolTip = 'Bob''s 📦; name.',\r\n                    Comment = 'Customer name'; ",
                ""
            )
        );
        let result = &updated[&table_uri];
        assert!(result.contains("ToolTip = 'Bob''s 📦; name.',"), "{result}");
        assert!(result.contains("Comment = 'Customer name';"), "{result}");
        assert!(!result.contains('\r'), "{result}");
        assert!(!result.contains("ShowMandatory"));
        assert!(tooltip_at(&ws, &page_uri, &page, "ShowMandatory").is_none());
    }

    #[test]
    fn last_inline_property_does_not_leave_trailing_whitespace() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///project/Page.al").unwrap();
        let target = Url::parse("file:///project/T.al").unwrap();
        let page = PAGE_WITH_TOOLTIP
            .replace(
                "ToolTip = 'Specifies",
                "Caption = '📦'; \tToolTip = 'Specifies",
            )
            .replace('\n', "\r\n");
        add_indexed(&ws, &uri, &page);
        add_indexed(&ws, &target, TABLE_WITHOUT_TOOLTIP);
        let action = tooltip_at(&ws, &uri, &page, "ToolTip").unwrap();
        let updated = super::super::test_support::assert_action_applies_cleanly_to(
            &[(&uri, &page), (&target, TABLE_WITHOUT_TOOLTIP)],
            &action,
            "last inline",
        );
        assert_eq!(
            updated[&uri],
            page.replace(" \tToolTip = 'Specifies the name.';", "")
        );
    }

    #[test]
    fn multiple_objects_in_one_unsaved_file_use_the_selected_page_and_table() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///project/Combined.al").unwrap();
        let other = TABLE_WITHOUT_TOOLTIP
            .replace("My Table", "Other Table")
            .replace("50100", "50199");
        let page = PAGE_WITH_TOOLTIP.replace("Name; Rec.Name", "Display; Name");
        let text = format!("namespace Preview;\n{other}\n{page}\n{TABLE_WITHOUT_TOOLTIP}");
        open_doc(&ws, &uri, &text);
        let action = tooltip_at(&ws, &uri, &text, "ToolTip").unwrap();
        let edit = action.edit.as_ref().unwrap();
        assert_eq!(edit.changes.len(), 1);
        assert_eq!(edit.changes[0].1.len(), 2);
        let updated = super::super::test_support::assert_action_applies_cleanly_to(
            &[(&uri, &text)],
            &action,
            "same buffer",
        );
        let result = &updated[&uri];
        assert!(result.starts_with(&format!("namespace Preview;\n{other}")));
        assert!(
            result.ends_with(&TABLE_WITHOUT_TOOLTIP.replace(
                "DataClassification",
                "ToolTip = 'Specifies the name.';\n            DataClassification"
            )),
            "{result}"
        );
    }

    #[test]
    fn a_source_expression_or_another_record_has_no_unambiguous_tooltip_destination() {
        for source in [
            "Rec.Name + ' x'",
            "Rec.\"Name\" + ' x'",
            "CopyStr(Rec.Name,1,3)",
            "Other.Name",
            "xRec.Name",
            "Name",
        ] {
            let ws = Workspace::new();
            let uri = Url::parse("file:///project/Page.al").unwrap();
            let page = PAGE_WITH_TOOLTIP
                .replace("Name; Rec.Name", &format!("Display; {source}"))
                .replace(
                    "\n}\n",
                    "\n    var\n        Other: Record \"My Table\";\n        Name: Text;\n}\n",
                );
            add_indexed(&ws, &uri, &page);
            add_indexed(
                &ws,
                &Url::parse("file:///project/Target.al").unwrap(),
                TABLE_WITHOUT_TOOLTIP,
            );
            assert!(
                tooltip_at(&ws, &uri, &page, "ToolTip").is_none(),
                "{source}"
            );
        }
    }

    #[test]
    fn a_qualified_table_skips_a_same_named_table_in_another_namespace() {
        let page_uri = Url::parse("file:///project/Page.al").unwrap();
        let target_uri = Url::parse("file:///project/Target.al").unwrap();
        let wrong_uri = Url::parse("file:///project/Other.al").unwrap();
        for (src, expected) in [
            (r#"Stock.Warehouse."My Table""#, true),
            ("50100", true),
            (r#""My Table""#, false),
        ] {
            let ws = Workspace::new();
            let page = PAGE_WITH_TOOLTIP.replace("\"My Table\"", src);
            add_indexed(&ws, &page_uri, &page);
            add_indexed(
                &ws,
                &target_uri,
                &format!("namespace Stock.Warehouse;\n{TABLE_WITHOUT_TOOLTIP}"),
            );
            add_indexed(
                &ws,
                &wrong_uri,
                &format!(
                    "namespace Orders;\n{}",
                    TABLE_WITHOUT_TOOLTIP.replace("50100", "50101")
                ),
            );
            let action = tooltip_at(&ws, &page_uri, &page, "ToolTip");
            assert_eq!(action.is_some(), expected, "{src}");
            if let Some(action) = action {
                let changes = action.edit.unwrap().changes;
                assert!(changes.iter().any(|(uri, _)| uri == &target_uri));
                assert!(changes.iter().all(|(uri, _)| uri != &wrong_uri));
            }
        }
    }

    #[test]
    fn duplicate_or_conditional_tooltips_are_left_alone() {
        for extra in [
            "ToolTipML = ENU = 'Old';",
            "#if TRANSLATE\n            ToolTip = 'Other';\n#endif",
            "ToolTip = 'Existing';",
        ] {
            let ws = Workspace::new();
            let uri = Url::parse("file:///project/Page.al").unwrap();
            let table = TABLE_WITHOUT_TOOLTIP.replace(
                "DataClassification",
                &format!("{extra}\n            DataClassification"),
            );
            add_indexed(&ws, &uri, PAGE_WITH_TOOLTIP);
            add_indexed(
                &ws,
                &Url::parse("file:///project/Table.al").unwrap(),
                &table,
            );
            assert!(
                tooltip_at(&ws, &uri, PAGE_WITH_TOOLTIP, "ToolTip").is_none(),
                "{extra}"
            );
        }
    }

    #[test]
    fn verbatim_tooltip_preserves_literal_whitespace_and_line_endings() {
        let ws = Workspace::new();
        let page_uri = Url::parse("file:///project/Card.al").unwrap();
        let table_uri = Url::parse("file:///project/Base.al").unwrap();
        let label = "ToolTip = @'Bob''s 📦\r\n        indented\r\n  last';";
        let page = PAGE_WITH_TOOLTIP.replace("ToolTip = 'Specifies the name.';", label);
        add_indexed(&ws, &page_uri, &page);
        add_indexed(&ws, &table_uri, TABLE_WITHOUT_TOOLTIP);
        let action = tooltip_at(&ws, &page_uri, &page, "ToolTip").unwrap();
        let updated = super::super::test_support::assert_action_applies_cleanly_to(
            &[(&page_uri, &page), (&table_uri, TABLE_WITHOUT_TOOLTIP)],
            &action,
            "verbatim tooltip",
        );
        assert_eq!(
            updated[&table_uri],
            TABLE_WITHOUT_TOOLTIP.replace(
                "DataClassification",
                &format!("{label}\n            DataClassification")
            )
        );
        assert_eq!(
            updated[&page_uri],
            page.replace(&format!("                {label}\n"), "")
        );
    }

    #[test]
    fn extension_field_uses_its_live_declaration_and_never_the_control_name() {
        let page_uri = Url::parse("file:///project/Card.al").unwrap();
        let ext_uri = Url::parse("file:///project/Extra.al").unwrap();
        let page = PAGE_WITH_TOOLTIP.replace("Rec.Name", "Rec.Added");
        let ext = r#"tableextension 50102 Extra extends "My Table" { fields { /* 📦 */ field(50102; Added; Text[50]) { } } }"#;
        for package in ["workspace", "Dependency"] {
            let ws = Workspace::new();
            add_indexed(&ws, &page_uri, &page);
            ws.symbols.add_entries(&[al_symbols::SymbolEntry {
                kind: ObjectKind::Table,
                name: "My Table".into(),
                package: package.into(),
                ..Default::default()
            }]);
            if package == "workspace" {
                add_indexed(
                    &ws,
                    &Url::parse("file:///project/Base.al").unwrap(),
                    TABLE_WITHOUT_TOOLTIP,
                );
            }
            ws.file_index
                .add_file(ext_uri.to_file_path().unwrap(), ext.into());
            let live = format!("// unsaved\n{ext}");
            open_doc(&ws, &ext_uri, &live);
            let action = tooltip_at(&ws, &page_uri, &page, "ToolTip").unwrap();
            let updated = super::super::test_support::assert_action_applies_cleanly_to(
                &[(&page_uri, &page), (&ext_uri, &live)],
                &action,
                "extension field",
            );
            assert_eq!(
                updated[&ext_uri],
                live.replace("{ }", "{ ToolTip = 'Specifies the name.'; }")
            );
            assert_eq!(
                updated[&page_uri],
                page.replace("                ToolTip = 'Specifies the name.';\n", "")
            );
        }
    }

    #[test]
    fn conflicting_extension_or_stale_field_vetoes_the_move() {
        let page_uri = Url::parse("file:///project/Card.al").unwrap();
        let ext_uri = Url::parse("file:///project/Extra.al").unwrap();
        let header = r#"tableextension 50102 Extra extends "My Table""#;
        for (field, declaration) in [
            ("Name", "field(50102; Name; Text[50]) { }"),
            ("Name", "modify(Name) { ToolTip = 'Existing'; }"),
            (
                "Added",
                "field(50102; Added; Text[50]) { ToolTip = 'Existing'; }",
            ),
            ("Added", "field(50102; Renamed; Text[50]) { }"),
        ] {
            let ws = Workspace::new();
            let page = PAGE_WITH_TOOLTIP.replace("Rec.Name", &format!("Rec.{field}"));
            add_indexed(&ws, &page_uri, &page);
            add_indexed(
                &ws,
                &Url::parse("file:///project/Base.al").unwrap(),
                TABLE_WITHOUT_TOOLTIP,
            );
            ws.file_index.add_file(
                ext_uri.to_file_path().unwrap(),
                format!("{header} {{ fields {{ field(50102; Added; Text[50]) {{ }} }} }}"),
            );
            open_doc(
                &ws,
                &ext_uri,
                &format!("{header} {{ fields {{ {declaration} }} }}"),
            );
            assert!(
                tooltip_at(&ws, &page_uri, &page, "ToolTip").is_none(),
                "{declaration}"
            );
        }
    }

    #[test]
    fn imported_namesake_is_resolved_before_checking_modify_tooltips() {
        let page_uri = Url::parse("file:///project/Card.al").unwrap();
        let table_uri = Url::parse("file:///project/Sales.al").unwrap();
        let page = PAGE_WITH_TOOLTIP.replace("\"My Table\"", "Sales.Stock");
        let table = TABLE_WITHOUT_TOOLTIP.replace("\"My Table\"", "Stock");
        for import in ["Purchases", "Sales"] {
            let ws = Workspace::new();
            add_indexed(&ws, &page_uri, &page);
            add_indexed(&ws, &table_uri, &format!("namespace Sales;\n{table}"));
            add_indexed(
                &ws,
                &Url::parse("file:///project/Purchases.al").unwrap(),
                &format!("namespace Purchases;\n{}", table.replace("50100", "50101")),
            );
            add_indexed(&ws, &Url::parse("file:///project/Ext.al").unwrap(),
                &format!("using {import};\ntableextension 50102 Extra extends Stock {{ fields {{ modify(Name) {{ ToolTip = 'Existing'; }} }} }}"));
            let action = tooltip_at(&ws, &page_uri, &page, "ToolTip");
            if import == "Sales" {
                assert!(action.is_none());
            } else {
                let changes = action.unwrap().edit.unwrap().changes;
                assert_eq!(changes.len(), 2);
                assert_eq!(changes[1].0, table_uri);
            }
        }
    }

    #[test]
    fn pending_move_rechecks_changes_and_new_extensions_even_for_a_same_file_move() {
        let page = Url::parse("file:///project/Card.al").unwrap();
        let ext = Url::parse("file:///project/Ext.al").unwrap();
        let conflict = r#"tableextension 50102 Extra extends "My Table" { fields { modify(Name) { ToolTip = 'Existing'; } } }"#;
        for same_file in [false, true] {
            for existing in [false, true] {
                let ws = Workspace::new();
                let mut source = PAGE_WITH_TOOLTIP.to_owned();
                if same_file {
                    source.push_str(TABLE_WITHOUT_TOOLTIP);
                } else {
                    add_indexed(
                        &ws,
                        &Url::parse("file:///project/Base.al").unwrap(),
                        TABLE_WITHOUT_TOOLTIP,
                    );
                }
                add_indexed(&ws, &page, &source);
                if existing {
                    add_indexed(&ws, &ext, &conflict.replace("ToolTip", "Caption"));
                }
                let (actions, targets) = super::super::source_actions_with_targets(
                    &ws,
                    &page,
                    selection(&source, "ToolTip"),
                    |_| true,
                );
                let index = actions
                    .iter()
                    .position(|a| a.title.starts_with("Move ToolTip"))
                    .unwrap();
                let current = |i| targets.dependencies_current(i, &ws, |_, check| check());
                assert!(current(index));
                add_indexed(
                    &ws,
                    &Url::parse("file:///project/Other.al").unwrap(),
                    "tableextension 50103 Other extends Orders { }",
                );
                ws.mark_generation_changed();
                assert!(current(index));
                if existing {
                    ws.documents
                        .replace_or_open(ext.clone(), conflict.into())
                        .unwrap();
                } else {
                    add_indexed(&ws, &ext, conflict);
                }
                assert!(!current(index));
                assert!(current(index + 1));
                assert!(tooltip_at(&ws, &page, &source, "ToolTip").is_none());
            }
        }
    }

    #[test]
    fn pending_move_v3_tracks_namespace_competitors_but_not_namesake_pages() {
        let page = Url::parse("file:///project/Card.al").unwrap();
        let other = Url::parse("file:///project/Other.al").unwrap();
        let sales = Url::parse("file:///project/Sales.al").unwrap();
        let stock = TABLE_WITHOUT_TOOLTIP.replace("\"My Table\"", "Stock");
        for (source_table, before, after, valid) in [
            (
                "Stock",
                "page 50101 Stock { }",
                "page 50101 Stock { Caption = 'Edited'; }",
                true,
            ),
            (
                "50100",
                "namespace Purchases;\ntable 50101 Stock { }",
                "namespace Purchases;\ntable 50101 Renamed { }",
                false,
            ),
            (
                "50100",
                "namespace Purchases;\ntable 50101 Stock { }",
                "namespace Other;\ntable 50101 Stock { }",
                false,
            ),
        ] {
            let ws = Workspace::new();
            let source = PAGE_WITH_TOOLTIP.replace("\"My Table\"", source_table);
            add_indexed(&ws, &page, &source);
            add_indexed(&ws, &sales, &format!("namespace Sales;\n{stock}"));
            add_indexed(&ws, &other, before);
            if source_table == "50100" {
                add_indexed(&ws, &Url::parse("file:///project/Extra.al").unwrap(),
                    "namespace Purchases;\nusing Sales;\ntableextension 50102 Extra extends Stock { fields { modify(Name) { ToolTip = 'Existing'; } } }");
            }

            let (actions, targets) = super::super::source_actions_with_targets(
                &ws,
                &page,
                selection(&source, "ToolTip"),
                |_| true,
            );
            let index = actions
                .iter()
                .position(|a| a.title.starts_with("Move ToolTip"))
                .unwrap();
            let current = || targets.dependencies_current(index, &ws, |_, check| check());
            assert!(current(), "{before}");
            ws.documents
                .replace_or_open(other.clone(), after.into())
                .unwrap();
            ws.file_index
                .add_file(other.to_file_path().unwrap(), after.into());
            ws.mark_generation_changed();
            assert_eq!(current(), valid, "pending move after {after}");
            assert_eq!(
                tooltip_at(&ws, &page, &source, "ToolTip").is_some(),
                valid,
                "fresh move after {after}"
            );
        }
    }

    #[test]
    fn the_target_app_must_also_support_table_tooltips() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        let dep = dir.path().join("dependency");
        std::fs::create_dir(&app).unwrap();
        std::fs::create_dir(&dep).unwrap();
        std::fs::write(app.join("app.json"), r#"{"runtime":"14.0"}"#).unwrap();
        let manifest = dep.join("app.json");
        std::fs::write(&manifest, r#"{"runtime":"12.0"}"#).unwrap();
        let ws = Workspace::new();
        let page = Url::from_file_path(app.join("Card.al")).unwrap();
        let table = Url::from_file_path(dep.join("Data.al")).unwrap();
        add_indexed(&ws, &page, PAGE_WITH_TOOLTIP);
        add_indexed(&ws, &table, TABLE_WITHOUT_TOOLTIP);
        assert!(tooltip_at(&ws, &page, PAGE_WITH_TOOLTIP, "ToolTip").is_none());
        std::fs::write(&manifest, r#"{"runtime":"13.0"}"#).unwrap();
        assert!(ws
            .file_index
            .apply_manifest(ws.file_index.stage_manifest(&manifest).unwrap()));
        assert!(tooltip_at(&ws, &page, PAGE_WITH_TOOLTIP, "ToolTip").is_some());
    }
}
