//! Record owners in cross-table property filters. The impact parsers return
//! names, not occurrences: both sides of a comparison can spell the same name.
//! Use the grammar's nested argument blocks to distinguish those occurrences.

use super::members::{record_type, AccessTarget, MemberAccess};
use super::workspace_objects::{page_source_table, unique_receiver};
use al_syntax::binding::{ancestors, is_name_node, next_non_comment, outermost_name};
use al_workspace::Workspace;
use tree_sitter::Node;
use url::Url;

fn previous(node: Node) -> Option<Node> {
    std::iter::successors(node.prev_named_sibling(), |n| n.prev_named_sibling())
        .find(|n| !n.is_extra())
}

fn word(node: Node, source: &[u8], expected: &str) -> bool {
    node.utf8_text(source)
        .is_ok_and(|s| s.eq_ignore_ascii_case(expected))
}

pub(crate) enum Owner<'a> {
    Local,
    Table(String),
    Part(Node<'a>),
    Unresolved,
}

/// Only claim field slots. In particular, a TableRelation IF condition
/// belongs to the source, and SourceTableView has no foreign record.
pub(crate) fn owner<'a>(node: Node<'a>, source: &[u8]) -> Option<Owner<'a>> {
    let name = outermost_name(node);
    let parent = name.parent()?;
    let property = ancestors(name).find(|n| n.kind() != "parenthesized_block")?;
    if property.kind() != "property_assignment" {
        return None;
    }
    let key = property.child_by_field_name("name")?;
    let formula = word(key, source, "CalcFormula");
    let link = word(key, source, "SubPageLink");
    if !(formula || link || word(key, source, "TableRelation")) {
        return None;
    }
    if name == key {
        return None;
    }
    if parent.kind() == "parenthesized_block" {
        let function = previous(parent)?;
        if word(function, source, "field") {
            return Some(Owner::Local);
        }
        if word(function, source, "const") || word(function, source, "filter") {
            return Some(Owner::Unresolved);
        }
    }
    let lhs = next_non_comment(name).is_some_and(|n| word(n, source, "="));
    if link {
        return (lhs && parent == property).then_some(Owner::Part(property));
    }
    let filter = lhs
        && parent.kind() == "parenthesized_block"
        && previous(parent).is_some_and(|n| word(n, source, "where"));
    if !formula {
        if !filter {
            return None;
        }
        // Select the branch immediately before this WHERE, not the first
        // table mentioned by a conditional relation.
        let target = previous(previous(parent)?)?;
        let table = if target.kind() == "qualified_name" {
            target.named_child(0)?
        } else if let Some(dot) = previous(target).filter(|n| word(*n, source, ".")) {
            previous(dot)?
        } else {
            target
        };
        return Some(table_owner(table, source));
    }
    let args = if filter { parent.parent()? } else { parent };
    if args.kind() != "parenthesized_block" || args.parent()? != property {
        return Some(Owner::Unresolved);
    }
    let mut cursor = args.walk();
    let mut tokens = args.named_children(&mut cursor).filter(|n| !n.is_extra());
    let first = tokens.next()?;
    let mut last = first;
    let mut before_last = None;
    while tokens.next().is_some_and(|n| word(n, source, ".")) {
        before_last = Some(last);
        last = tokens.next()?;
    }
    let method = previous(args)?;
    let table = if word(method, source, "count") || word(method, source, "exist") {
        if !filter {
            return None;
        }
        last
    } else {
        if !filter && name != last {
            return None;
        }
        before_last?
    };
    if table == first {
        return Some(table_owner(table, source));
    }
    let raw = source.get(first.start_byte()..table.end_byte())?;
    Some(Owner::Table(super::type_text::source_object_name(
        std::str::from_utf8(raw).ok()?,
    )))
}

fn table_owner<'a>(table: Node<'a>, source: &[u8]) -> Owner<'a> {
    if !is_name_node(table) {
        return Owner::Unresolved;
    }
    table
        .utf8_text(source)
        .ok()
        .map_or(Owner::Unresolved, |raw| {
            Owner::Table(if raw.contains('.') {
                raw.to_owned()
            } else {
                al_syntax::clean_identifier(raw)
            })
        })
}

fn part_table(workspace: &Workspace, uri: &Url, property: Node, source: &[u8]) -> Option<String> {
    let section = ancestors(property).find(|n| n.kind() == "object_section")?;
    if !word(section.child_by_field_name("keyword")?, source, "part") {
        return None;
    }
    let mut cursor = section.walk();
    let head = section
        .named_children(&mut cursor)
        .find(|n| n.kind() == "parenthesized_block")?;
    let mut cursor = head.walk();
    let mut tokens = head.named_children(&mut cursor).filter(|n| !n.is_extra());
    tokens.next()?;
    if tokens.next()?.kind() != "semicolon" {
        return None;
    }
    let page = tokens.next()?;
    if !is_name_node(page) || tokens.next().is_some() {
        return None;
    }
    let page = al_syntax::node_text_clean(page, source)?;
    if !unique_receiver(workspace, uri, &page, "Page") {
        return None;
    }
    page_source_table(workspace, uri, &page)
}

pub(super) fn access(
    workspace: &Workspace,
    uri: &Url,
    node: Node,
    source: &[u8],
    owner: Owner,
) -> Option<AccessTarget> {
    let table = match owner {
        Owner::Table(table) => table,
        Owner::Local => {
            let object = ancestors(node).find(|n| n.kind() == "object_declaration")?;
            if al_syntax::binding::is_table(object) {
                al_syntax::binding::table_name(object, source)?
            } else {
                match al_syntax::binding::implicit_records(node, source)
                    .into_iter()
                    .next()?
                {
                    al_syntax::binding::RecordScope::Table(table) => table,
                    al_syntax::binding::RecordScope::SourceTableOf(page) => {
                        page_source_table(workspace, uri, &page)?
                    }
                    _ => return None,
                }
            }
        }
        Owner::Part(property) => part_table(workspace, uri, property, source)?,
        Owner::Unresolved => return None,
    };
    if !unique_receiver(workspace, uri, &table, "Record") {
        return None;
    }
    let receiver = record_type(table);
    Some(AccessTarget::Member {
        receiver,
        name: al_syntax::node_text_clean(node, source)?,
        via: MemberAccess::RecordField,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries::{
        definition::definition,
        references::references,
        rename::{prepare_rename, rename},
        Position, Range,
    };

    // Each letter identifies the declaration of the next occurrence in
    // source order. '-' marks an occurrence with no provable field owner.
    #[test]
    fn property_fields_bind_both_directions_and_only_edit_exact_spans() {
        check_fields(r#""Run Id""#);
        check_fields("MatchCode");
    }

    fn check_fields(spelling: &str) {
        let files = [
            (
                "Shelf",
                "STTSTSTSS",
                r#"table 50100 Shelf
{
    fields
    {
        field(1; "Run Id"; Integer) { }
        field(2; LastRun; Integer)
        {
            FieldClass = FlowField;
            CalcFormula = lookup("Stock Line"."Run Id" where("Run Id" = field("Run Id")));
        }
        field(3; Total; Integer)
        {
            FieldClass = FlowField;
            CalcFormula = COUNT("stock LINE" WHERE(/* key */ "RUN ID" = FIELD("run id")));
        }
        field(4; Selected; Integer)
        {
            TableRelation = "Stock Line".Number where("Run Id" = field("Run Id"));
        }
    }
    procedure ReadRun(): Integer
    begin
        exit(Rec."Run Id");
    end;
}"#,
            ),
            (
                "Stock",
                "T",
                r#"table 50101 "Stock Line"
{
    fields
    {
        field(1; "Run Id"; Integer) { }
        field(2; Number; Integer) { }
    }
}"#,
            ),
            (
                "Box",
                "C",
                r#"table 50102 Box { fields { field(1; "Run Id"; Integer) { } } }"#,
            ),
            (
                "List",
                "TT",
                r#"page 50101 "Line List"
{
    PageType = ListPart;
    SourceTable = "Stock Line";
    SourceTableView = sorting("Run Id") where("Run Id" = const(1));
}"#,
            ),
            (
                "Card",
                "TS-S",
                r#"page 50100 ShelfCard
{
    SourceTable = Shelf;
    layout
    {
        area(Content)
        {
            part(Lines; "Line List") { SubPageLink = "Run Id" = field("Run Id"); }
            part(Other; MissingPart) { SubPageLink = "Run Id" = field("Run Id"); }
        }
    }
}"#,
            ),
            (
                "Unknown",
                "-S-S-S",
                r#"tableextension 50103 MoreFields extends Shelf
{
    fields
    {
        field(50100; Missing; Integer)
        {
            FieldClass = FlowField;
            CalcFormula = count(Absent where("Run Id" = field("Run Id")));
        }
        field(50101; Unclear; Integer)
        {
            FieldClass = FlowField;
            CalcFormula = count(Repeated where("Run Id" = field("Run Id")));
        }
        field(50102; Other; Integer)
        {
            TableRelation = Absent where("Run Id" = field("Run Id"));
        }
    }
}"#,
            ),
            (
                "First",
                "A",
                r#"table 50104 Repeated { fields { field(1; "Run Id"; Integer) { } } }"#,
            ),
            (
                "Second",
                "B",
                r#"table 50105 Repeated { fields { field(1; "Run Id"; Integer) { } } }"#,
            ),
        ];
        let ws = Workspace::new();
        let mut sites = Vec::new();
        for (file, owners, text) in files {
            let text = text
                .replace(r#""Run Id""#, spelling)
                .replace(r#""RUN ID""#, &spelling.to_ascii_uppercase())
                .replace(r#""run id""#, &spelling.to_ascii_lowercase());
            let uri = Url::parse(&format!("file:///ws/{file}.al")).unwrap();
            ws.documents.open(uri.clone(), text.clone()).unwrap();
            ws.file_index
                .add_file(uri.to_file_path().unwrap(), text.clone());
            assert!(
                !al_syntax::AlParser::parse_quick(&text)
                    .tree
                    .root_node()
                    .has_error(),
                "{file}"
            );
            let mut labels = owners.chars();
            for (line, row) in text.lines().enumerate() {
                for (column, token) in row
                    .to_ascii_lowercase()
                    .match_indices(spelling.to_ascii_lowercase().as_str())
                {
                    let start = Position {
                        line: line as u32,
                        character: column as u32,
                    };
                    let end = Position {
                        character: start.character + token.len() as u32,
                        ..start
                    };
                    sites.push((labels.next().unwrap(), uri.clone(), Range { start, end }));
                }
            }
            assert_eq!(labels.next(), None, "{file}");
        }
        for (owner, uri, range) in &sites {
            let at = Position {
                character: range.start.character + 2,
                ..range.start
            };
            let def = definition(&ws, uri, at).unwrap();
            let refs = references(&ws, uri, at, true).unwrap();
            let edit = rename(&ws, uri, at, "Batch Id").unwrap();
            let selection = prepare_rename(&ws, uri, at);
            if *owner == '-' {
                assert!(
                    def.is_none() && refs.is_empty() && edit.is_none() && selection.is_none(),
                    "{uri} {at:?}"
                );
                continue;
            }
            let expected: Vec<_> = sites.iter().filter(|(key, _, _)| key == owner).collect();
            let declaration = expected
                .iter()
                .find(|(_, file, _)| {
                    file.path()
                        == match owner {
                            'S' => "/ws/Shelf.al",
                            'T' => "/ws/Stock.al",
                            'A' => "/ws/First.al",
                            'B' => "/ws/Second.al",
                            _ => "/ws/Box.al",
                        }
                })
                .unwrap();
            let def = def.unwrap();
            assert_eq!(def.len(), 1);
            assert_eq!(
                (&def[0].uri, def[0].range),
                (&declaration.1, declaration.2),
                "{uri} {at:?}"
            );
            assert_eq!(selection.unwrap().0, *range);
            let edit = edit.unwrap();
            let edits: Vec<_> = edit
                .changes
                .iter()
                .flat_map(|(file, changes)| changes.iter().map(move |e| (file, e)))
                .collect();
            assert_eq!(refs.len(), expected.len(), "{uri} {at:?} {refs:?}");
            assert_eq!(edits.len(), expected.len(), "{uri} {at:?}");
            for (_, file, span) in expected {
                assert!(
                    refs.iter().any(|r| &r.uri == file && r.range == *span),
                    "{file} {span:?}"
                );
                assert!(
                    edits.iter().any(|(u, e)| *u == file
                        && e.range == *span
                        && e.new_text == r#""Batch Id""#),
                    "{file} {span:?}"
                );
            }
        }
    }
}
